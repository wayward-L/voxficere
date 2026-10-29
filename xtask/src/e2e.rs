// SPDX-License-Identifier: AGPL-3.0-or-later
//! 端到端测试：在私有的 PipeWire 实例里跑一遍真实音频路径。
//!
//! 流程：起 `pipewire` + `wireplumber`（独立 `PIPEWIRE_RUNTIME_DIR`）→ 建一个
//! `null-sink` → 起 `voxficere --device null-sink` → `pw-cat` 灌一段 440 Hz 正弦
//! → 从 `null-sink` 的监听口录回来 → 校验幅度与主频。
//!
//! 这样测的是「应用连到虚拟 sink → 环形缓冲 → 播放流 → 真实 sink」整条路，而不是
//! 只测 DSP 单元。缺 `pipewire` / `wireplumber` / `pw-cat` 直接失败，不静默跳过。
//!
//! # 为什么必须是「私有实例」
//!
//! 用 `PIPEWIRE_RUNTIME_DIR` + `XDG_RUNTIME_DIR` 把 pipewire / wireplumber 指到
//! `target/e2e/run`，再把 `XDG_{CONFIG,STATE,DATA}_HOME` 指到 `target/e2e/xdg`：
//! ① 不碰开发机上真实的会话（`voxficere` 会接管默认输出、改写全局元数据，见 ADR-0018）；
//! ② 每次都是干净状态，不受已有节点/预设/状态文件影响；
//! ③ 可以随时 `rm -rf target/e2e` 重来。
//!
//! # 判据为什么是这四个
//!
//! 录音里既有静音也有信号，`analyse` 先 `trim_silence` 掐头尾，再算：
//! - `frames > RATE`：至少 1 秒有效信号，否则说明链路根本没通（不是「电平小了」）；
//! - `peak ∈ (0.15, 0.4)`：输入是 0.25 幅度，峰值应原样穿过整条链；超出上限说明某级
//!   在偷偷放大或削波，低于下限说明被压掉/接到别处；
//! - `rms > 0.12`：满幅正弦的 RMS 应为 `0.25/√2 ≈ 0.1768`；门槛比它低一档，
//!   容忍少量淡入淡出与量化，但挡住「只漏出一点点」的半通状态；
//! - `440 Hz` 能量 > `880 Hz` 能量的 5 倍：确认主频就是输入的正弦，而不是工频/啸叫/
//!   别的流的串音（若 880 更强，通常是采样率被当成两倍、或重采样接错）。
//!
//! 这些都是**区间**而不是精确值：e2e 走的是真实调度与时钟，不能要求逐样本一致；
//! 精确一致性交给 `stage-*` 的对拍。
//!
//! # 已知的失败模式（看到这些先怀疑环境，不是代码）
//!
//! - 机器上没装 `pipewire`/`wireplumber`/`pw-cat`/`pw-cli`/`pw-dump`（`spawn` 的报错会点名）；
//! - 私有实例 10 秒内没起来：`wait_for_socket` 超时，看 `target/e2e/pipewire.log`；
//! - `recorder` 被直接 SIGKILL：WAV 头没写完，`read_wav_mono` 会报「太小/不是 WAV」，
//!   所以 `terminate` 必须发 SIGTERM 再兜底 kill；
//! - 录音比播放先起后停，头尾各有几百毫秒静音，所以判据都建立在 `trim_silence` 之后；
//! - 默认输出被接管后没还原：进程异常退出会留下状态，`voxficere --restore-default` 可救
//!   （ADR-0020），e2e 里则靠独立的 `XDG_STATE_HOME` 隔离。

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};

const RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
/// 灌进去的正弦频率。选 440 Hz 是因为它远离 50/60 Hz 工频与常见开关电源啸叫，
/// 且二次谐波（880 Hz）足够远，能干净地区分「主频对了」和「被当成两倍采样率重采样了」。
const TONE_HZ: f64 = 440.0;
/// 输入幅度 0.25：留 12 dB 余量，整条链不应放大它，也不该把它压小。
const AMPLITUDE: f64 = 0.25;
/// 被测进程活 8 秒：2 秒等流建好 + 3 秒正弦播完 + 3 秒余量给录音流收尾。
const APP_SECONDS: u64 = 8;
/// 灌入的正弦长度。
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
    // 子进程的 stderr 全部落到 `target/e2e/*.log`：CI 失败时唯一的现场就是这些日志，
    // 不能丢到 /dev/null（stdout 可以丢——pipewire 的正常日志走 stderr）。
    // `wait_for_socket` 只等 socket 文件出现，不用固定 sleep 赌启动时间。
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

/// 统一启动子进程的入口：失败时把程序名带进错误信息，方便在 CI 日志里一眼分清
/// 「工具没装」和「参数写错」——这两类失败的处理方式完全不同（前者是环境问题）。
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

/// 构建被测二进制 `target/debug/voxficere`。
///
/// 用 `env!("CARGO")` 而不是写死 `cargo`：在 rustup / 自建工具链环境下，编译用的那个
/// cargo 才是能复现同一份依赖图的那个。这里刻意用 debug 构建——e2e 验的是链路连通性
/// 与幅度，不是性能，省掉 release 的编译时间。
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

/// 轮询等待 socket 文件出现（每 100 ms 一次，最多 `timeout`），不走固定 sleep。
///
/// 固定 sleep 在慢 CI 上会假失败、在快机器上白等；而这个文件出现的时刻正是
/// «实例已经能接受连接» 的时刻，所以它才是唯一可靠的信号。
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
/// 读录音 WAV 并平均成单声道 f64，供 Goertzel 与峰值/RMS 统计。
/// 录音是 `pw-cat --record --format s16` 写出的 16 位立体声，尺度按 `÷32768` 归一，
/// 与 `AMPLITUDE = 0.25` 在同一标度上，判据里的 0.15/0.4 才有意义。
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

/// 从录音里算四项判据：有效帧数、峰值、RMS、440 Hz 与 880 Hz 的 Goertzel 能量。
///
/// 先 `trim_silence` 掐掉头尾静音再统计——起停顺序决定了录音两端一定有静音，
/// 不掐的话 peak/RMS 会被拉低，判据就变成「看运气」。具体阈值见模块文档。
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
/// 去掉首尾的静音样本，返回切片而不是拷贝（后续 `goertzel` 只读，不必再分配）。
/// 完全静音时返回空切片，`analyse` 因此得到 `frames = 0` 并让判据失败——
/// 这正是想要的「链路没通」信号，而不是一个「RMS 为 0，看着挺安静」的假通过。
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
/// 单个频点的 Goertzel 能量（未归一化，只用于比较两个频点的相对大小）。
/// 用它而不是 FFT：只需要 440 Hz / 880 Hz 两个点，O(N) 一趟就够，
/// 也不必为了「跑个门禁」再引一个 DSP 依赖进来。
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
