// SPDX-License-Identifier: AGPL-3.0-or-later
//! 端到端测试：在私有的 PipeWire 实例里跑一遍真实音频路径。
//!
//! 流程：起 `pipewire` + `wireplumber`（独立 `PIPEWIRE_RUNTIME_DIR`）→ 建一个
//! `null-sink` → 起 `voxficere --device null-sink` → `pw-cat` 灌一段 440 Hz 正弦
//! → 从 `null-sink` 的监听口录回来 → 校验幅度与主频。
//!
//! 这样测的是「应用连到虚拟 sink → 环形缓冲 → 播放流 → 真实 sink」整条路，而不是
//! 只测 DSP 单元。缺 `pipewire` / `wireplumber` / `pw-cat` 直接失败，不静默跳过。

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};

const RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
const TONE_HZ: f64 = 440.0;
const AMPLITUDE: f64 = 0.25;
const APP_SECONDS: u64 = 8;
const SINE_SECONDS: u32 = 3;

/// 运行端到端测试。
pub fn run(root: &Path) -> anyhow::Result<()> {
    let work = root.join("target/e2e");
    if work.exists() {
        fs::remove_dir_all(&work).context("清理旧的 target/e2e 失败")?;
    }
    fs::create_dir_all(work.join("run")).context("创建 e2e 运行目录失败")?;
    for dir in ["config", "state", "data"] {
        fs::create_dir_all(work.join("xdg").join(dir)).context("创建 e2e XDG 目录失败")?;
    }

    let wav_in = work.join("sine.wav");
    write_sine_wav(&wav_in)?;

    let voice = Voice::start(root, &work)?;
    let mut pipewire = spawn(
        Command::new("pipewire")
            .env("PIPEWIRE_RUNTIME_DIR", &voice.run_dir)
            .env("XDG_RUNTIME_DIR", &voice.run_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(work.join("pipewire.log"))?)),
    )?;
    wait_for_socket(&voice.run_dir.join("pipewire-0"), Duration::from_secs(10))
        .context("PipeWire 没能在 10 秒内启动")?;

    let mut wireplumber = spawn(
        Command::new("wireplumber")
            .env("PIPEWIRE_RUNTIME_DIR", &voice.run_dir)
            .env("XDG_RUNTIME_DIR", &voice.run_dir)
            .env("XDG_CONFIG_HOME", &voice.config_dir)
            .env("XDG_STATE_HOME", &voice.state_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(work.join("wireplumber.log"))?)),
    )?;
    sleep(Duration::from_secs(2));

    // 目标设备：一个不会真出声的 null-sink。
    voice.pw_cli(&[
        "create-node",
        "adapter",
        "{ factory.name=support.null-audio-sink node.name=null-sink \
         node.description=\"E2E Null Sink\" media.class=Audio/Sink \
         object.linger=1 audio.position=[FL,FR] }",
    ])?;
    sleep(Duration::from_millis(500));
    let sink_id = null_sink_id(&voice)?;

    // 从 null-sink 的监听口录音。录音流不带 session manager 能识别的目标，
    // 所以显式给 node.target（WirePlumber 按数字 id 匹配），由它接好监听口。
    let mut recorder = spawn(
        Command::new("pw-cat")
            .env("PIPEWIRE_RUNTIME_DIR", &voice.run_dir)
            .env("XDG_RUNTIME_DIR", &voice.run_dir)
            .args([
                "--record",
                "--rate",
                "48000",
                "--channels",
                "2",
                "--format",
                "s16",
                "-P",
                "node.name=e2e-rec",
                "-P",
                &format!("node.target={sink_id}"),
                work.join("recorded.wav").to_str().unwrap_or("recorded.wav"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(work.join("record.log"))?)),
    )?;
    sleep(Duration::from_millis(800));

    // 被测进程：接管私有实例的默认输出，再把音频送到 null-sink。
    let mut app = spawn(
        Command::new(&voice.app)
            .env("PIPEWIRE_RUNTIME_DIR", &voice.run_dir)
            .env("XDG_RUNTIME_DIR", &voice.run_dir)
            .env("XDG_CONFIG_HOME", &voice.config_dir)
            .env("XDG_STATE_HOME", &voice.state_dir)
            .env("XDG_DATA_HOME", &voice.data_dir)
            .args(["--headless", "--device", "null-sink", "--duration"])
            .arg(APP_SECONDS.to_string())
            .stdout(Stdio::from(fs::File::create(work.join("voxficere.log"))?))
            .stderr(Stdio::from(fs::File::create(work.join("voxficere.err"))?)),
    )?;

    sleep(Duration::from_secs(2));
    let mut source = spawn(
        Command::new("pw-cat")
            .env("PIPEWIRE_RUNTIME_DIR", &voice.run_dir)
            .env("XDG_RUNTIME_DIR", &voice.run_dir)
            .args(["--playback", wav_in.to_str().unwrap_or("sine.wav")])
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )?;

    let status = app.wait().context("等待 voxficere 退出失败")?;
    ensure!(
        status.success(),
        "voxficere 退出码 {:?}，看 {}",
        status.code(),
        work.join("voxficere.err").display()
    );
    terminate(&mut source);
    // 录音进程必须优雅退出，否则 WAV 头没写完、数据也不会落盘。
    terminate(&mut recorder);
    terminate(&mut pipewire);
    terminate(&mut wireplumber);

    let recorded = read_wav_mono(&work.join("recorded.wav"))?;
    let analysis = analyse(&recorded);
    println!(
        "e2e: 录制 {} 帧，peak {:.4}，RMS {:.4}，{} Hz 能量 {:.4}，{} Hz 能量 {:.4}",
        analysis.frames,
        analysis.peak,
        analysis.rms,
        TONE_HZ,
        analysis.tone,
        2.0 * TONE_HZ,
        analysis.double
    );

    ensure!(
        analysis.frames > RATE as usize,
        "录制帧数太少（{}），链路没通",
        analysis.frames
    );
    ensure!(
        analysis.peak > 0.15 && analysis.peak < 0.4,
        "峰值 {:.4} 不在预期范围（输入幅度 {AMPLITUDE}）",
        analysis.peak
    );
    ensure!(
        analysis.rms > 0.12,
        "RMS {:.4} 明显偏小（满幅正弦应是 {:.4}）",
        analysis.rms,
        AMPLITUDE / std::f64::consts::SQRT_2
    );
    ensure!(
        analysis.tone > analysis.double * 5.0 + 1e-6,
        "{} Hz 不是主频（{} Hz 反而更强）",
        TONE_HZ,
        2.0 * TONE_HZ
    );
    println!("e2e: 通过");
    Ok(())
}

/// 先 SIGTERM 再 SIGKILL：`pw-cat` 收到 TERM 才会正常收尾 WAV。
fn terminate(child: &mut Child) {
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if child.wait().is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn spawn(command: &mut Command) -> anyhow::Result<Child> {
    command.spawn().with_context(|| {
        format!(
            "启动 `{}` 失败（端到端测试需要 PipeWire 全套命令行工具）",
            command.get_program().to_string_lossy()
        )
    })
}

/// 私有实例的路径与被测二进制。
struct Voice {
    app: PathBuf,
    run_dir: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
    data_dir: PathBuf,
}

impl Voice {
    fn start(root: &Path, work: &Path) -> anyhow::Result<Self> {
        let app = build_app(root)?;
        Ok(Self {
            app,
            run_dir: work.join("run"),
            config_dir: work.join("xdg/config"),
            state_dir: work.join("xdg/state"),
            data_dir: work.join("xdg/data"),
        })
    }

    fn pw_cli(&self, args: &[&str]) -> anyhow::Result<()> {
        let output = Command::new("pw-cli")
            .env("PIPEWIRE_RUNTIME_DIR", &self.run_dir)
            .env("XDG_RUNTIME_DIR", &self.run_dir)
            .args(args)
            .output()
            .context("执行 pw-cli 失败")?;
        ensure!(
            output.status.success(),
            "pw-cli {:?} 失败：{}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}

/// 查 null-sink 的 node id（WirePlumber 的 `node.target` 只认数字）。
fn null_sink_id(voice: &Voice) -> anyhow::Result<u32> {
    let output = Command::new("pw-dump")
        .env("PIPEWIRE_RUNTIME_DIR", &voice.run_dir)
        .env("XDG_RUNTIME_DIR", &voice.run_dir)
        .output()
        .context("执行 pw-dump 失败")?;
    ensure!(output.status.success(), "pw-dump 失败");
    let objects: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("解析 pw-dump 输出失败")?;
    let Some(list) = objects.as_array() else {
        bail!("pw-dump 输出不是数组");
    };
    for object in list {
        if object.get("type").and_then(|value| value.as_str()) != Some("PipeWire:Interface:Node") {
            continue;
        }
        let props = &object["info"]["props"];
        if props.get("node.name").and_then(|value| value.as_str()) != Some("null-sink") {
            continue;
        }
        if let Some(id) = object.get("id").and_then(serde_json::Value::as_u64) {
            return u32::try_from(id).context("null-sink id 太大");
        }
    }
    bail!("注册后没找到 null-sink 节点")
}

fn build_app(root: &Path) -> anyhow::Result<PathBuf> {
    let status = Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["build", "--quiet", "--bin", "voxficere"])
        .status()
        .context("构建 voxficere 失败")?;
    ensure!(status.success(), "cargo build --bin voxficere 失败");
    let candidate = root.join("target/debug/voxficere");
    ensure!(
        candidate.is_file(),
        "找不到 {}，端到端测试需要调试构建",
        candidate.display()
    );
    Ok(candidate)
}

fn wait_for_socket(path: &Path, timeout: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return Ok(());
        }
        sleep(Duration::from_millis(100));
    }
    Err(anyhow!("等待 {} 超时", path.display()))
}

/// 写一段 48 kHz 立体声 16 bit 正弦 WAV。
fn write_sine_wav(path: &Path) -> anyhow::Result<()> {
    let frames = RATE * SINE_SECONDS;
    let mut pcm = Vec::with_capacity((frames as usize) * 4);
    for frame in 0..frames {
        let sample = (AMPLITUDE
            * (2.0 * std::f64::consts::PI * TONE_HZ * f64::from(frame) / f64::from(RATE)).sin()
            * f64::from(i16::MAX)) as i16;
        for _ in 0..CHANNELS {
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
    }

    let mut file = std::io::BufWriter::new(
        fs::File::create(path).with_context(|| format!("创建 {} 失败", path.display()))?,
    );
    let data_len = pcm.len() as u32;
    file.write_all(b"RIFF")?;
    file.write_all(&(36 + data_len).to_le_bytes())?;
    file.write_all(b"WAVEfmt ")?;
    file.write_all(&16u32.to_le_bytes())?;
    file.write_all(&1u16.to_le_bytes())?;
    file.write_all(&(CHANNELS as u16).to_le_bytes())?;
    file.write_all(&RATE.to_le_bytes())?;
    file.write_all(&(RATE * CHANNELS * 2).to_le_bytes())?;
    file.write_all(&((CHANNELS * 2) as u16).to_le_bytes())?;
    file.write_all(&16u16.to_le_bytes())?;
    file.write_all(b"data")?;
    file.write_all(&data_len.to_le_bytes())?;
    file.write_all(&pcm)?;
    file.flush()?;
    Ok(())
}

struct Analysis {
    frames: usize,
    peak: f64,
    rms: f64,
    tone: f64,
    double: f64,
}

/// 读 WAV（跳过头部，只取第一个声道的 s16 样本）。
fn read_wav_mono(path: &Path) -> anyhow::Result<Vec<f64>> {
    let bytes = fs::read(path).with_context(|| format!("读 {} 失败", path.display()))?;
    ensure!(bytes.len() > 44, "{} 太小，录音没写成功", path.display());
    ensure!(&bytes[0..4] == b"RIFF", "{} 不是 WAV", path.display());

    // 找 data chunk；头部可能因为 fact chunk 而不固定长度。
    let mut offset = 12;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let body = offset + 8;
        if id == b"data" {
            let end = body.saturating_add(size).min(bytes.len());
            let mut samples = Vec::with_capacity((end - body) / 4);
            let (frames, _) = bytes[body..end].as_chunks::<4>();
            for chunk in frames {
                let value = i16::from_le_bytes([chunk[0], chunk[1]]);
                samples.push(f64::from(value) / f64::from(i16::MAX));
            }
            return Ok(samples);
        }
        offset = body.saturating_add(size).saturating_add(size % 2);
    }
    bail!("{} 里没有 data chunk", path.display())
}

fn analyse(samples: &[f64]) -> Analysis {
    // 录音里含大量静音（录音流比播放先起、后停），只统计有信号的那一段。
    let samples = trim_silence(samples);
    if samples.is_empty() {
        return Analysis {
            frames: 0,
            peak: 0.0,
            rms: 0.0,
            tone: 0.0,
            double: 0.0,
        };
    }
    let peak = samples.iter().fold(0.0_f64, |acc, s| acc.max(s.abs()));
    let rms = (samples.iter().map(|s| s * s).sum::<f64>() / samples.len() as f64).sqrt();
    Analysis {
        frames: samples.len(),
        peak,
        rms,
        tone: goertzel(samples, TONE_HZ),
        double: goertzel(samples, 2.0 * TONE_HZ),
    }
}

/// 掐掉首尾静音，保留中间连续有信号的部分。
fn trim_silence(samples: &[f64]) -> &[f64] {
    let threshold = 0.02;
    let start = samples.iter().position(|s| s.abs() > threshold);
    let end = samples.iter().rposition(|s| s.abs() > threshold);
    match (start, end) {
        (Some(start), Some(end)) if end > start => &samples[start..=end],
        _ => &[],
    }
}

/// 单频能量（Goertzel），足以判断「主频是不是 440 Hz」。
fn goertzel(samples: &[f64], frequency: f64) -> f64 {
    let omega = 2.0 * std::f64::consts::PI * frequency / f64::from(RATE);
    let coeff = 2.0 * omega.cos();
    let mut s_prev = 0.0;
    let mut s_prev2 = 0.0;
    for sample in samples {
        let s = sample + coeff * s_prev - s_prev2;
        s_prev2 = s_prev;
        s_prev = s;
    }
    let power = s_prev2 * s_prev2 + s_prev * s_prev - coeff * s_prev * s_prev2;
    power.sqrt() / samples.len() as f64
}
