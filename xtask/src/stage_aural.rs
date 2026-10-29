// SPDX-License-Identifier: AGPL-3.0-or-later
//! 模块级对拍：Rust `Aural` 对 C++ 参考的 `dfx-ref --stage aural`。
//!
//! 判据同 `docs/parity-plan.md`：浮点化模块残差 ≤ −120 dBFS。
//!
//! # Aural 是什么，为什么要单独对拍
//!
//! 上游 `Auralp32.c` 是「fidelity」这条效果的核心：二阶高通取高频 → 乘 drive →
//! `sin()` 出奇次谐波 / 半波整流出偶次谐波 → 混回原信号后按 wet/dry 混合。它只有几行
//! 数学，但每一处都可能藏 1 ULP 的偏差（`sin` 走 double 再截 float、系数是 44.1 kHz
//! 标定的固定值、输入侧有 `+1e-30` 偏置），所以必须逐样本对拍而不是「听起来差不多」。
//!
//! # 用例矩阵（6 设置 × 4 输入 = 24 组）
//!
//! - `default`：全部走上游默认值（drive/odd/even 传负数 = 不 set，保留 init 的值）；
//! - `drive-low` / `drive-max`：drive 在线性区与饱和区两端的形状；
//! - `even-only`：odd=0，强制只走偶次谐波分支（`sin` 那一路不参与）；
//! - `mix`：wet/dry 同时非零，验证混合而不是简单相加；
//! - `dry-only`：wet=0、dry=1，输出应逐样本等于输入，是「链路没串味」的基线。
//!
//! 输入是本文件自己的 `INPUTS`（名字与对拍素材一致，但按 Aural 的需要调过幅度）：
//! 440 Hz（0.3，基频在高通拐点附近）、80 Hz（0.6，落在拐点之下，看高通怎么压）、
//! 三音叠加（互调）、噪声（全带）。四种都是左右同值的中置信号——Aural 的串扰/谐波
//! 都发生在单声道内部，用不上左右差异（左右差异留给 `stage_wide`）。

use std::path::Path;
use std::process::Command;

use anyhow::{Context, bail, ensure};
use voxficere_dsp::Aural;

use crate::parity::{CHANNELS, RATE, ensure_reference, read_wav, write_wav};

const RATE_F32: f32 = RATE as f32;
const CHANNELS_USIZE: usize = CHANNELS as usize;

/// 允许的最大残差（dBFS，相对参考输出的 RMS）。
const MAX_RESIDUAL_DB: f64 = -120.0;

/// 一组 Aural 参数；负数表示「保留上游默认值」，与 `dfx-ref` 的参数语义一致。
struct AuralCase {
    name: &'static str,
    /// 驱动量（上游默认 1.769 93）：越大奇次谐波越重。
    drive: f32,
    /// 奇次谐波增益（默认 1.5），走 `sin()` 那一路。
    odd: f32,
    /// 偶次谐波增益（默认 0.0），走半波整流那一路。
    even: f32,
    /// 湿声增益：Aural 自己的 init 把 wet/dry 都设成 0，
    /// 播放链里的 0.377953/0.622047 是 `Play32.c` 后来覆盖的（见 `stage_play`）。
    wet: f32,
    /// 干声增益。
    dry: f32,
}

const CASES: &[AuralCase] = &[
    AuralCase {
        name: "default",
        drive: -1.0,
        odd: -1.0,
        even: -1.0,
        wet: 1.0,
        dry: 0.0,
    },
    AuralCase {
        name: "drive-low",
        drive: 0.5,
        odd: 1.5,
        even: 0.0,
        wet: 1.0,
        dry: 0.0,
    },
    AuralCase {
        name: "drive-max",
        drive: 4.0,
        odd: 1.5,
        even: 0.0,
        wet: 1.0,
        dry: 0.0,
    },
    AuralCase {
        name: "even-only",
        drive: 2.0,
        odd: 0.0,
        even: 0.75,
        wet: 1.0,
        dry: 0.0,
    },
    AuralCase {
        name: "mix",
        drive: 3.0,
        odd: 1.0,
        even: 0.5,
        wet: 0.8,
        dry: 0.2,
    },
    AuralCase {
        name: "dry-only",
        drive: -1.0,
        odd: -1.0,
        even: -1.0,
        wet: 0.0,
        dry: 1.0,
    },
];

struct InputCase {
    name: &'static str,
    seconds: usize,
    render: fn(usize) -> Vec<f32>,
}

const INPUTS: &[InputCase] = &[
    InputCase {
        name: "sine-440",
        seconds: 1,
        render: sine_440,
    },
    InputCase {
        name: "sine-80",
        seconds: 1,
        render: sine_80,
    },
    InputCase {
        name: "multi",
        seconds: 1,
        render: multi,
    },
    InputCase {
        name: "noise",
        seconds: 1,
        render: noise,
    },
];

fn frames(seconds: usize) -> usize {
    seconds * RATE as usize
}

/// 生成 `seconds` 秒的 `freq` Hz 正弦，左右同值（Aural 内部按单声道处理）。
/// 相位用 `TAU * f * frame / RATE` 直接算而不是逐样本累加：累加会漂，
/// 长素材上两侧相位差一点，残差就会莫名其妙地变大。
fn sine_at(freq: f32, amplitude: f32, seconds: usize) -> Vec<f32> {
    let total = frames(seconds);
    let mut out = Vec::with_capacity(total * CHANNELS_USIZE);
    for frame in 0..total {
        let phase = std::f32::consts::TAU * freq * frame as f32 / RATE_F32;
        let value = amplitude * phase.sin();
        out.push(value);
        out.push(value);
    }
    out
}

fn sine_440(seconds: usize) -> Vec<f32> {
    sine_at(440.0, 0.3, seconds)
}

fn sine_80(seconds: usize) -> Vec<f32> {
    sine_at(80.0, 0.6, seconds)
}

fn multi(seconds: usize) -> Vec<f32> {
    let total = frames(seconds);
    let mut out = Vec::with_capacity(total * CHANNELS_USIZE);
    for frame in 0..total {
        let t = frame as f32 / RATE_F32;
        let value = 0.2 * (std::f32::consts::TAU * 110.0 * t).sin()
            + 0.15 * (std::f32::consts::TAU * 1_000.0 * t).sin()
            + 0.1 * (std::f32::consts::TAU * 8_000.0 * t).sin();
        out.push(value);
        out.push(value);
    }
    out
}

/// 确定性伪随机噪声（xorshift），幅度 ±0.2，左右同值。
/// 覆盖全带的谐波/互调产物：稳态正弦测不出「非线性在高频段的堆积」。
fn noise(seconds: usize) -> Vec<f32> {
    let total = frames(seconds);
    let mut state: u32 = 0x1234_5678;
    let mut out = Vec::with_capacity(total * CHANNELS_USIZE);
    for _ in 0..total {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let value = (state >> 8) as f32 / 8_388_608.0 - 1.0;
        out.push(value * 0.2);
        out.push(value * 0.2);
    }
    out
}

/// 让 `dfx-ref` 跑一组 Aural 参数，输出 32 位浮点 WAV。
///
/// 写法约定：负数表示「这一项不下发」，参考实现就保留自己 `init` 的默认值——
/// 而「默认值对不对」正是 `stage-aural` 要守的东西，所以不能把 -1 真写进去。
/// wet/dry 总是下发：它们在 Aural 自己的 init 里是 0，不下发就整段静音。
fn run_stage(
    reference: &Path,
    input: &Path,
    output: &Path,
    case: &AuralCase,
) -> anyhow::Result<()> {
    let mut command = Command::new(reference);
    command
        .arg("--stage")
        .arg("aural")
        .arg("--float")
        .arg("--in")
        .arg(input)
        .arg("--out")
        .arg(output)
        .arg("--aural-wet")
        .arg(format!("{}", case.wet))
        .arg("--aural-dry")
        .arg(format!("{}", case.dry));
    if case.drive >= 0.0 {
        command.arg("--aural-drive").arg(format!("{}", case.drive));
    }
    if case.odd >= 0.0 {
        command.arg("--aural-odd").arg(format!("{}", case.odd));
    }
    if case.even >= 0.0 {
        command.arg("--aural-even").arg(format!("{}", case.even));
    }
    let status = command
        .status()
        .with_context(|| format!("运行 {}", reference.display()))?;
    ensure!(status.success(), "dfx-ref 退出码 {:?}", status.code());
    Ok(())
}

fn run_rust(case: &AuralCase, samples: &[f32], channels: usize) -> anyhow::Result<Vec<f32>> {
    let mut aural = Aural::new(RATE_F32);
    aural.set_wet_gain(case.wet);
    aural.set_dry_gain(case.dry);
    if case.drive >= 0.0 {
        aural.set_drive(case.drive);
    }
    if case.odd >= 0.0 {
        aural.set_odd(case.odd);
    }
    if case.even >= 0.0 {
        aural.set_even(case.even);
    }
    let mut buffer = samples.to_vec();
    let count = buffer.len() / channels;
    ensure!(
        aural.process(&mut buffer, count, channels),
        "Aural::process 返回 false"
    );
    Ok(buffer)
}

fn difference(reference: &[f32], actual: &[f32]) -> (f64, f64) {
    let mut sum = 0.0_f64;
    let mut max = 0.0_f64;
    for (expected, value) in reference.iter().zip(actual.iter()) {
        let diff = f64::from(*value) - f64::from(*expected);
        sum += diff * diff;
        max = max.max(diff.abs());
    }
    let len = reference.len().max(1) as f64;
    ((sum / len).sqrt(), max)
}

fn residual(rms_diff: f64, reference: &[f32]) -> f64 {
    let energy: f64 = reference
        .iter()
        .map(|value| f64::from(*value) * f64::from(*value))
        .sum();
    let rms = (energy / reference.len().max(1) as f64).sqrt();
    if rms_diff == 0.0 || rms == 0.0 {
        return f64::NEG_INFINITY;
    }
    20.0 * (rms_diff / rms).log10()
}

/// 跑 Aural 模块级对拍：6 组参数 × 4 种素材 = 24 组。
///
/// 素材先写盘、再回读量化后的样本，保证参考与 Rust 吃的是同一份输入。
/// 残差超门限的用例收集到 `failures` 里一起报，而不是第一个失败就返回——
/// 对拍失败时最需要的信息是「是不是只有某一种素材错」，单点 bail 会把它吞掉。
pub fn run(root: &Path) -> anyhow::Result<()> {
    let reference = ensure_reference(root)?;
    let work = root.join("target/parity/stage-aural");
    std::fs::create_dir_all(&work).with_context(|| format!("创建 {}", work.display()))?;

    let mut worst = f64::NEG_INFINITY;
    let mut failures = Vec::new();

    for input in INPUTS {
        let path = work.join(format!("in-{}.wav", input.name));
        let samples = (input.render)(input.seconds);
        write_wav(&path, &samples, RATE, CHANNELS)?;
        // 参考与 Rust 用同一份量化后的输入。
        let quantized = read_wav(&path)?;

        for case in CASES {
            let expected = work.join(format!("ref-{}__{}.wav", case.name, input.name));
            run_stage(&reference, &path, &expected, case)?;
            let reference_out = read_wav(&expected)?;
            let rust_out = run_rust(case, &quantized, CHANNELS_USIZE)?;

            ensure!(
                reference_out.len() == rust_out.len(),
                "{} / {}：长度不一致（参考 {}，Rust {}）",
                case.name,
                input.name,
                reference_out.len(),
                rust_out.len()
            );

            if let Some(index) = reference_out
                .iter()
                .zip(rust_out.iter())
                .position(|(a, b)| (a - b).abs() > 1.0e-6)
            {
                eprintln!(
                    "  首个差异 #{index}: ref={:.9e} rust={:.9e}",
                    reference_out[index], rust_out[index]
                );
            }
            let (rms_diff, max_diff) = difference(&reference_out, &rust_out);
            let residual_db = residual(rms_diff, &reference_out);
            worst = worst.max(residual_db);
            println!(
                "stage-aural: {:<10} {:<11} peak_diff={max_diff:.3e} residual={residual_db:.1} dBFS",
                case.name, input.name
            );
            if residual_db > MAX_RESIDUAL_DB {
                failures.push(format!(
                    "{}/{} residual {residual_db:.1} dBFS",
                    case.name, input.name
                ));
            }
        }
    }

    if !failures.is_empty() {
        bail!(
            "stage-aural: {} 个用例超出阈值（最差 {worst:.1} dBFS）：{}",
            failures.len(),
            failures.join("，")
        );
    }
    println!("stage-aural: 全部用例残差 ≤ {MAX_RESIDUAL_DB} dBFS（最差 {worst:.1}）");
    Ok(())
}
