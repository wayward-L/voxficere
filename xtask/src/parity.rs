// SPDX-License-Identifier: AGPL-3.0-or-later
//! golden 对拍：用上游 C++ 参考实现（`reference/dfx-ref`）生成标准答案。
//!
//! 这一步只负责「造出可信的标准答案」：确定性的输入、确定性的预设、确定性的输出。
//! Rust 侧的 `voxficere-dsp` 之后按模块逐个接入比对，接一个模块就把对应用例的
//! `compared` 标记打开。
//!
//! # 现状（与上面那句早期设计的关系）
//!
//! `compared` 标记最终没有落地，Rust 侧的比对也没有塞进本模块，而是拆成了
//! `stage_eq` / `stage_aural` / `stage_wide` / `stage_lex` / `stage_dly8` /
//! `stage_play` / `stage_spectrum` / `stage_mapping` 各自一条子命令。本模块因此只做两件事：
//!
//! 1. 用 `reference/dfx-ref` 跑完整预设（`--preset`）生成一整条链的 golden WAV；
//! 2. 把这些 WAV 的**指纹**写进 `tests/golden/parity.json`，让 `cargo xtask ci` 能发现
//!    「参考实现悄悄变了 / golden 生成链路坏了」。
//!
//! # 为什么 golden 入库的是指纹而不是 PCM
//!
//! 6 个预设 × 4 个输入 × 1 秒 × 48 kHz × 立体声 × f32 ≈ 十几 MB，塞进 git 既慢又无法审阅。
//! 指纹（峰均比 + 24 个 Goertzel 频段能量 + f32 位模式的 SHA-256）只有几 KB，能定位漂移，
//! 也足以在 PR 里人眼看出「哪一段能量变了」。完整 WAV 留在 `target/parity/golden/`
//! （gitignore），需要逐样本排查时再去看。
//!
//! # 产物与路径约定
//!
//! - 参考实现：`reference/build/cmake/dfx-ref`（不存在就现场 cmake 构建，需要 cmake + g++）；
//! - 中间产物：`target/parity/`（`in-*.wav`、`presets/*.fac`、`golden/*.wav`）；
//! - 基线：`tests/golden/parity.json`，只有在确认改动是有意的时候才用 `--update` 重写。
//!
//! # `--update` 的正当使用场景
//!
//! 只在这三种情况下重写基线：① 参考实现的预期行为确实变了（上游同步、修了参考侧 bug，
//! 并在提交信息里写清哪一段为什么变）；② 对拍素材/量化规则有意调整；③ 新增用例。
//! 「CI 红了先 `--update` 一下」是禁止的——那等于把门禁改成橡皮图章，也违反
//! `AGENTS.md` 的「禁止直接放宽阈值」。正确的顺序永远是：先定性是参考侧还是移植侧的问题。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, anyhow, bail, ensure};
use serde_json::{Value, json};

/// 对拍用的信号。
pub(crate) const INPUTS: &[(&str, InputKind)] = &[
    ("sine-440", InputKind::Sine(440.0, 0.3)),
    ("sine-80", InputKind::Sine(80.0, 0.3)),
    ("multi", InputKind::Multi),
    ("noise", InputKind::Noise),
];

pub(crate) const RATE: u32 = 48_000;
pub(crate) const CHANNELS: u16 = 2;
const SECONDS: f64 = 1.0;

#[derive(Debug, Clone, Copy)]
pub(crate) enum InputKind {
    /// 单一正弦（频率 Hz，幅度 0..1）。
    Sine(f64, f64),
    /// 三音叠加，检查带内响应。
    Multi,
    /// 确定性伪随机噪声，检查全带与动态处理。
    Noise,
}

/// 一个对拍用例：预设里只开被测的那一块。
struct Case {
    name: &'static str,
    eq_on: bool,
    bands: u32,
    /// Main 0..5：0=Fidelity 1=Surround 2=(保留) 3=Ambience 4=DynamicBoost 5=Bass。
    main: [i32; 6],
    /// (段号 0 基, dB) —— 只支持 10 段预设。
    boosts: &'static [(usize, f64)],
    /// Integer[0..6]：0 Fidelity 1 Surround 2 Ambience 3 DynamicBoost 4 Bass 5 Headphone 6 MusicMode。
    ints: [i32; 7],
    /// 额外传给 dfx-ref 的参数（预设不会应用效果值，效果必须走 setter）。
    args: &'static [&'static str],
}

/// 6 个预设，覆盖「只开一块」到「全开」，用来钉住整条链的 golden。
///
/// - `eq-flat`：EQ 打开但全平，验证单位增益时是真正的直通（不是近似）；
/// - `eq-shape`：三段非零（+6 / −4 / +5 dB），覆盖双二阶段系数计算；
/// - `eq-off`：EQ 关闭，验证关闭时确实绕过了滤波器；
/// - `bass`：只开 Bass（`main[5] = 80`、`ints[4] = 1`），`--effect bass=8` 走 setter 改档；
/// - `fidelity`：只开 Fidelity（`main[0] = 70`、`ints[0] = 1`），`--effect fidelity=8`；
/// - `fx-all`：全开（五个效果都设了值），覆盖子模块串联后的整体增益与顺序。
///
/// 为什么 `args` 里还要 `--effect`：`--preset` 只恢复开关与 EQ 曲线，**不会应用效果值**
/// ——上游 `savePreset`/`loadPreset` 只认注册表里的开关状态，命令行 setter 设过的东西
/// 不落盘。不下发 `--effect` 的话，golden 里所有效果都停在默认值，测了等于没测。
const CASES: &[Case] = &[
    Case {
        name: "eq-flat",
        eq_on: true,
        bands: 10,
        main: [0, 0, 0, 0, 0, 0],
        boosts: &[],
        ints: [0, 0, 0, 0, 0, 0, 0],
        args: &[],
    },
    Case {
        name: "eq-shape",
        eq_on: true,
        bands: 10,
        main: [0, 0, 0, 0, 0, 0],
        boosts: &[(1, 6.0), (3, -4.0), (8, 5.0)],
        ints: [0, 0, 0, 0, 0, 0, 0],
        args: &[],
    },
    Case {
        name: "eq-off",
        eq_on: false,
        bands: 10,
        main: [0, 0, 0, 0, 0, 0],
        boosts: &[],
        ints: [0, 0, 0, 0, 0, 0, 0],
        args: &[],
    },
    Case {
        name: "bass",
        eq_on: false,
        bands: 10,
        main: [0, 0, 0, 0, 0, 80],
        boosts: &[],
        ints: [0, 0, 0, 0, 1, 0, 0],
        args: &["--effect", "bass=8"],
    },
    Case {
        name: "fidelity",
        eq_on: false,
        bands: 10,
        main: [70, 0, 0, 0, 0, 0],
        boosts: &[],
        ints: [1, 0, 0, 0, 0, 0, 0],
        args: &["--effect", "fidelity=8"],
    },
    Case {
        name: "fx-all",
        eq_on: true,
        bands: 10,
        main: [70, 60, 0, 40, 50, 80],
        boosts: &[],
        ints: [1, 1, 1, 1, 1, 0, 0],
        args: &[
            "--effect",
            "bass=8",
            "--effect",
            "fidelity=8",
            "--effect",
            "surround=6",
            "--effect",
            "ambience=5",
            "--effect",
            "dynamic_boost=4",
        ],
    },
];

/// 生成（或核对）golden 指纹。
///
/// 流程和顺序都有讲究：
/// 1. 先写 4 个 `in-*.wav`——**先落盘再让参考读**，保证两侧输入是同一份量化样本；
/// 2. 每个用例先用 `--save` 生成 `.fac` 预设，再改文本（见 `make_preset`）；
/// 3. 每 case × 每输入跑一次 `dfx-ref --preset`，读回 WAV 算峰均 + 频段能量 + SHA-256；
/// 4. 同一条链跑两遍、逐字节比较——**参考实现自己都不确定的话，golden 毫无意义**，
///    这一步就是为了把「参考侧有随机 / 未初始化状态」挡在入库之前；
/// 5. `--update` 写基线，否则与已入库的 `tests/golden/parity.json` 做全等比较。
///
/// `update = true` 只是「允许重写文件」，不提供任何宽容：前面该失败的地方照样失败。
/// CI 里永远传 `false`。
pub fn run(root: &Path, update: bool) -> anyhow::Result<()> {
    let work = root.join("target/parity");
    let golden = work.join("golden");
    let presets = work.join("presets");
    fs::create_dir_all(&golden).with_context(|| format!("创建 {}", golden.display()))?;
    fs::create_dir_all(&presets).with_context(|| format!("创建 {}", presets.display()))?;

    let reference = ensure_reference(root)?;
    println!("parity: 参考实现 {}", reference.display());

    let golden_file = root.join("tests/golden/parity.json");
    let mut fingerprints = Vec::new();

    for (name, kind) in INPUTS {
        let path = work.join(format!("in-{name}.wav"));
        write_wav(&path, &render(kind), RATE, CHANNELS)?;
    }

    for case in CASES {
        let preset = presets.join(format!("{}.fac", case.name));
        make_preset(&reference, &presets, case)?;
        ensure!(preset.exists(), "预设没有生成：{}", preset.display());

        for (name, _) in INPUTS {
            let input = work.join(format!("in-{name}.wav"));
            let output = golden.join(format!("{}__{name}.wav", case.name));
            run_reference(&reference, &input, &output, Some(&preset), case.args)?;
            let samples = read_wav(&output)?;
            let (peak, rms) = stats(&samples);
            let fingerprint = fingerprint_case(case.name, name, &samples);
            println!(
                "parity: {:<10} {:<9} peak={peak:.4} rms={rms:.4} frames={}",
                case.name,
                name,
                samples.len() / usize::from(CHANNELS)
            );
            fingerprints.push(fingerprint);
        }
    }

    // 同一输入跑两遍必须逐字节相同，否则 golden 不可信。
    let first_input = work.join("in-sine-440.wav");
    let repeat_a = work.join("golden/_repeat_a.wav");
    let repeat_b = work.join("golden/_repeat_b.wav");
    let preset = presets.join("eq-shape.fac");
    run_reference(&reference, &first_input, &repeat_a, Some(&preset), &[])?;
    run_reference(&reference, &first_input, &repeat_b, Some(&preset), &[])?;
    let a = fs::read(&repeat_a)?;
    let b = fs::read(&repeat_b)?;
    ensure!(a == b, "参考实现两次运行结果不一致，golden 不可信");
    fs::remove_file(&repeat_a).ok();
    fs::remove_file(&repeat_b).ok();
    println!("parity: 参考实现两次运行逐字节一致");

    // 指纹入库：门禁里用它拦住「参考实现悄悄变了」。
    let stored = json!({
        "schema": 1,
        "rate": RATE,
        "channels": CHANNELS,
        "cases": fingerprints,
    });
    let rendered = serde_json::to_string_pretty(&stored)?;
    if update {
        if let Some(parent) = golden_file.parent() {
            fs::create_dir_all(parent).with_context(|| format!("创建 {}", parent.display()))?;
        }
        fs::write(&golden_file, rendered + "\n")
            .with_context(|| format!("写入 {}", golden_file.display()))?;
        println!("parity: 已更新 {}", golden_file.display());
    } else if golden_file.exists() {
        let previous: Value = serde_json::from_str(&fs::read_to_string(&golden_file)?)?;
        ensure!(
            previous == stored,
            "golden 指纹与 {} 不一致；确认是有意改动后执行 cargo xtask parity --update",
            golden_file.display()
        );
        println!("parity: golden 指纹一致");
    } else {
        bail!(
            "缺少 {}；先执行 cargo xtask parity --update 生成基线",
            golden_file.display()
        );
    }

    println!(
        "parity: 已生成 {} 个 golden（{}）",
        CASES.len() * INPUTS.len(),
        golden.display()
    );
    println!("parity: Rust 侧比对尚未接入（等 voxficere-dsp 的模块移植就位）");
    Ok(())
}

/// 找到（必要时现场构建）C++ 参考实现 `reference/build/cmake/dfx-ref`。
///
/// 这是整条对拍链路的**唯一外部依赖**：cmake + g++ 缺一个就显式失败（ADR-0013），
/// 而不是让 `stage-*` 变成静默跳过——「没跑」和「跑过且通过」绝不能在 CI 里长得一样。
/// 构建产物落在 `reference/build/`（gitignore），因此第二次跑不再需要 cmake 配置。
pub(crate) fn ensure_reference(root: &Path) -> anyhow::Result<PathBuf> {
    let reference_dir = root.join("reference");
    let build_dir = reference_dir.join("build/cmake");
    let binary = build_dir.join("dfx-ref");
    if binary.exists() {
        return Ok(binary);
    }
    ensure!(
        reference_dir.join("CMakeLists.txt").exists(),
        "缺少 reference/CMakeLists.txt"
    );
    let status = Command::new("cmake")
        .arg("-S")
        .arg(&reference_dir)
        .arg("-B")
        .arg(&build_dir)
        .arg("-DCMAKE_BUILD_TYPE=Release")
        .status()
        .context("运行 cmake 配置；需要安装 cmake 与 g++")?;
    ensure!(status.success(), "cmake 配置失败");
    let status = Command::new("cmake")
        .arg("--build")
        .arg(&build_dir)
        .arg("--parallel")
        .status()
        .context("运行 cmake 构建")?;
    ensure!(status.success(), "cmake 构建失败");
    ensure!(binary.exists(), "构建后仍找不到 {}", binary.display());
    Ok(binary)
}

/// 调一次 `dfx-ref`：`--in` / `--out` 必带，`--preset` 可选，其余参数原样透传。
///
/// 失败时把参考实现的 stderr 带进错误——参考侧是 vendored 的 C++，它报的
/// 「参数不认识」「预设解析失败」只有原文最有信息量，转述只会丢线索。
fn run_reference(
    reference: &Path,
    input: &Path,
    output: &Path,
    preset: Option<&Path>,
    extra: &[&str],
) -> anyhow::Result<()> {
    let mut command = Command::new(reference);
    command.arg("--in").arg(input).arg("--out").arg(output);
    if let Some(preset) = preset {
        command.arg("--preset").arg(preset);
    }
    for arg in extra {
        command.arg(arg);
    }
    let result = command.output().context("运行 dfx-ref")?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        bail!("dfx-ref 失败（{}）：{stderr}", output.display());
    }
    Ok(())
}

/// 先生成一个空预设，再把 Main 值与 EQ 段值写进去。
///
/// 上游的 `savePreset()` 只认注册表/内存里的状态，命令行直接调 setter 不生效，
/// 因此这里走「存空预设 + 改文本」的路线；`.fac` 是纯文本，改起来是确定的。
fn make_preset(reference: &Path, dir: &Path, case: &Case) -> anyhow::Result<()> {
    let name = case.name;
    let mut command = Command::new(reference);
    command
        .arg("--save")
        .arg(dir)
        .arg("--preset-name")
        .arg(name)
        .arg("--eq")
        .arg(if case.eq_on { "on" } else { "off" })
        .arg("--bands")
        .arg(case.bands.to_string());
    let result = command.output().context("运行 dfx-ref --save")?;
    ensure!(
        result.status.success(),
        "生成预设失败：{}",
        String::from_utf8_lossy(&result.stderr)
    );

    let path = dir.join(format!("{name}.fac"));
    let text = fs::read_to_string(&path).with_context(|| format!("读取 {}", path.display()))?;
    let mut out = String::with_capacity(text.len());
    let mut in_band = false;
    let mut band_index = 0_usize;
    let mut band_line = 0_u8;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Band ") {
            in_band = true;
            band_line = 0;
            band_index = rest.trim().parse::<usize>().unwrap_or(1).saturating_sub(1);
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if in_band && trimmed.ends_with(": CF") {
            band_line = 1;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if in_band && trimmed.ends_with(": Boost/Cut") {
            let boost = case
                .boosts
                .iter()
                .find(|(index, _)| *index == band_index)
                .map_or(0.0, |(_, value)| *value);
            let indent = line.len() - line.trim_start().len();
            out.push_str(&" ".repeat(indent));
            out.push_str(&format!("{boost}: Boost/Cut"));
            out.push('\n');
            band_line = 0;
            in_band = false;
            continue;
        }
        let _ = band_line;
        // "N: Integer[k]" —— 各效果的开关。
        if let Some(index) = parse_integer_index(trimmed) {
            let indent = line.len() - line.trim_start().len();
            out.push_str(&" ".repeat(indent));
            out.push_str(&format!("{}: Integer[{index}]", case.ints[index]));
            out.push('\n');
            continue;
        }
        // "N: Main k" —— 0..5 对应 6 个主参数。
        if let Some(index) = parse_main_index(trimmed) {
            let value = case.main[index];
            let indent = line.len() - line.trim_start().len();
            out.push_str(&" ".repeat(indent));
            out.push_str(&format!("{value}: Main {index}"));
            out.push('\n');
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    fs::write(&path, out).with_context(|| format!("写入 {}", path.display()))?;
    Ok(())
}

/// 认出预设文本里的 `N: Integer[k]` 行并返回 k（0..7）。
/// 只接受「值本身是数字」的行，返回 `None` 就原样保留，避免误改表头或注释。
/// 上限 7 与 `Case::ints` 的长度对齐——两边常量各写一份，改一处必须改两处。
fn parse_integer_index(line: &str) -> Option<usize> {
    let (value, field) = line.split_once(':')?;
    let field = field.trim();
    let index = field
        .strip_prefix("Integer[")?
        .strip_suffix(']')?
        .parse::<usize>()
        .ok()?;
    if index >= 7 {
        return None;
    }
    if value.trim().parse::<f64>().is_err() {
        return None;
    }
    Some(index)
}

fn parse_main_index(line: &str) -> Option<usize> {
    let (value, field) = line.split_once(':')?;
    let field = field.trim();
    let index = field.strip_prefix("Main ")?.trim().parse::<usize>().ok()?;
    if index >= 6 {
        return None;
    }
    // 只接受纯数字的值行。
    if value.trim().parse::<f64>().is_err() {
        return None;
    }
    Some(index)
}

/// 生成 1 秒、48 kHz、立体声的交错 f32 素材。
///
/// 量化成 i16 再转回 f32 是刻意的：真实输入本来就是整数 PCM，夹具只有在**量化之后**
/// 才代表「参考实现看到的东西」。右声道对正弦做 `×0.5`，故意让左右不同——输出一旦
/// 左右颠倒，残差会立刻爆掉，而不是被对称性掩盖。
pub(crate) fn render(kind: &InputKind) -> Vec<f32> {
    let frames = (f64::from(RATE) * SECONDS) as usize;
    let mut data = Vec::with_capacity(frames * usize::from(CHANNELS));
    let mut state = 0x1234_5678_u32;
    for frame in 0..frames {
        let t = frame as f64 / f64::from(RATE);
        let sample = match *kind {
            InputKind::Sine(frequency, amplitude) => {
                amplitude * (std::f64::consts::TAU * frequency * t).sin()
            }
            InputKind::Multi => {
                0.15 * (std::f64::consts::TAU * 440.0 * t).sin()
                    + 0.15 * (std::f64::consts::TAU * 880.0 * t).sin()
                    + 0.15 * (std::f64::consts::TAU * 2000.0 * t).sin()
            }
            InputKind::Noise => {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let value = f64::from(state >> 8) / f64::from(1_u32 << 24);
                (value * 2.0 - 1.0) * 0.2
            }
        };
        let quantized = (sample.clamp(-1.0, 1.0) * f64::from(i16::MAX)).round() as i16;
        for channel in 0..CHANNELS {
            // 右声道用不同相位，便于发现左右颠倒。
            let value = if channel == 1 && matches!(kind, InputKind::Sine(..)) {
                let shifted = sample * 0.5;
                (shifted.clamp(-1.0, 1.0) * f64::from(i16::MAX)).round() as i16
            } else {
                quantized
            };
            data.push(f32::from(value) / f32::from(i16::MAX));
        }
    }
    data
}

/// 写 16 位 PCM 的 RIFF 头 + 小端样本。
///
/// 手写而不是引依赖：对拍夹具只有这一个格式需求，44 字节头足够简单，也避免为了
/// 「能跑门禁」再往依赖图里塞一个 crate（许可证、离线构建都多一份负担）。
/// 写盘时按 `×i16::MAX` 量化——这正是「两侧必须共用同一份量化输入」的由来。
pub(crate) fn write_wav(
    path: &Path,
    samples: &[f32],
    rate: u32,
    channels: u16,
) -> anyhow::Result<()> {
    let data_len = samples.len() * 2;
    let mut bytes = Vec::with_capacity(44 + data_len);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    let byte_rate = rate * u32::from(channels) * 2;
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&(channels * 2).to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data_len as u32).to_le_bytes());
    for sample in samples {
        let value = (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    fs::write(path, bytes).with_context(|| format!("写入 {}", path.display()))?;
    Ok(())
}

/// 读 WAV，统一返回交错 f32（范围约 −1..1）。
///
/// 同时接受 16 位 PCM 与 `--float` 输出的 32 位浮点（format 3）：前者是我们自己写的
/// 输入夹具，后者是 `dfx-ref` 的输出。注意读侧用 `÷32768`（WAV 的通行约定）而写侧用
/// `×32767`，两者并不严格互逆，差约 0.003%——但只要参考与 Rust 读的是**同一个文件**，
/// 这个不一致就是共同缩放，不会进入残差；反过来说，两侧各读各的副本就会出问题。
pub(crate) fn read_wav(path: &Path) -> anyhow::Result<Vec<f32>> {
    let bytes = fs::read(path).with_context(|| format!("读取 {}", path.display()))?;
    ensure!(bytes.len() >= 44, "{} 不是合法 WAV", path.display());
    ensure!(
        &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE",
        "{} 不是 WAV",
        path.display()
    );
    let mut offset = 12_usize;
    let mut data: Option<&[u8]> = None;
    let mut format = 1_u16;
    let mut bits = 16_u16;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into()?) as usize;
        let start = offset + 8;
        if start + size > bytes.len() {
            break;
        }
        if id == b"fmt " && size >= 16 {
            format = u16::from_le_bytes(bytes[start..start + 2].try_into()?);
            bits = u16::from_le_bytes(bytes[start + 14..start + 16].try_into()?);
        }
        if id == b"data" {
            data = Some(&bytes[start..start + size]);
            break;
        }
        offset = start + size + (size % 2);
    }
    let data = data.ok_or_else(|| anyhow!("{} 里没有 data 块", path.display()))?;
    if format == 3 && bits == 32 {
        let mut samples = Vec::with_capacity(data.len() / 4);
        for chunk in data.as_chunks::<4>().0 {
            samples.push(f32::from_le_bytes(*chunk));
        }
        return Ok(samples);
    }
    let mut samples = Vec::with_capacity(data.len() / 2);
    for chunk in data.as_chunks::<2>().0 {
        let value = i16::from_le_bytes(*chunk);
        samples.push(f32::from(value) / 32768.0);
    }
    Ok(samples)
}

/// 单个用例的指纹：峰均比 + 24 个对数分布频段的能量 + 输出 SHA-256。
///
/// 用指纹而不是整段 PCM 入库，是为了既能在门禁里发现漂移，又不用提交
/// 十几 MB 的二进制；完整 WAV 留在 target/parity/golden/ 里按需人工比对。
fn fingerprint_case(case: &str, input: &str, samples: &[f32]) -> Value {
    let (peak, rms) = stats(samples);
    let left = deinterleave(samples, 0);
    let bands = band_energies(&left);
    json!({
        "case": case,
        "input": input,
        "frames": samples.len() / usize::from(CHANNELS),
        "peak": (peak * 1e6).round() / 1e6,
        "rms": (rms * 1e6).round() / 1e6,
        "bands": bands.iter().map(|v| (v * 1e6).round() / 1e6).collect::<Vec<f64>>(),
        "sha256": sha256_hex(samples),
    })
}

/// 取出一个声道的样本（`channel` 0 = 左）。指纹只对左声道做频段分析：
/// 素材的右声道要么是左声道的缩放、要么是独立信号，两个都算会把「左右互换」
/// 这类错误平均掉——而左右互换恰恰是最常见、也最该被抓住的移植错误。
fn deinterleave(samples: &[f32], channel: usize) -> Vec<f32> {
    samples
        .iter()
        .skip(channel)
        .step_by(usize::from(CHANNELS))
        .copied()
        .collect()
}

/// 24 个近似对数分布的频段（Goertzel），只用于指纹，不做门限判断。
fn band_energies(samples: &[f32]) -> Vec<f64> {
    const BANDS: usize = 24;
    let mut out = Vec::with_capacity(BANDS);
    let low = 40.0_f64;
    let high = 18_000.0_f64;
    for index in 0..BANDS {
        let ratio = index as f64 / (BANDS - 1) as f64;
        let frequency = low * (high / low).powf(ratio);
        let coefficient = 2.0 * (std::f64::consts::TAU * frequency / f64::from(RATE)).cos();
        let mut s1 = 0.0_f64;
        let mut s2 = 0.0_f64;
        for sample in samples {
            let s0 = f64::from(*sample) + coefficient * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let power = (s1 * s1 + s2 * s2 - coefficient * s1 * s2).max(0.0);
        let magnitude = power.sqrt() / samples.len().max(1) as f64;
        out.push((magnitude * 1e6).round() / 1e6);
    }
    out
}

/// 输出 PCM 的 SHA-256（FIPS 180-4，纯 Rust，避免引入新依赖）。
fn sha256_hex(samples: &[f32]) -> String {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for sample in samples {
        bytes.extend_from_slice(&sample.to_bits().to_le_bytes());
    }
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = bytes;
    let bit_len = (message.len() as u64) * 8;
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (index, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[index] = u32::from_be_bytes(*word);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        for byte in word.to_be_bytes() {
            out.push_str(&format!("{byte:02x}"));
        }
    }
    out
}

/// 返回 `(peak, rms)`，按交错样本全体统计（左右声道一起算）。
/// 这两个数进指纹，是为了给「能量层面的大变化」一个比 SHA-256 更可读的信号：
/// SHA 只会说「不一样」，peak/rms 能说「变响了多少」——PR 里看 diff 时差别很大。
fn stats(samples: &[f32]) -> (f64, f64) {
    let mut peak = 0.0_f64;
    let mut sum = 0.0_f64;
    for sample in samples {
        let value = f64::from(*sample);
        peak = peak.max(value.abs());
        sum += value * value;
    }
    let rms = if samples.is_empty() {
        0.0
    } else {
        (sum / samples.len() as f64).sqrt()
    };
    (peak, rms)
}
