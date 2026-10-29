// SPDX-License-Identifier: AGPL-3.0-or-later
//! 模块级对拍：Rust `Wide` 对 C++ 参考的 `dfx-ref --stage wide`。
//!
//! 判据同 `docs/parity-plan.md`：浮点化模块残差 ≤ −120 dBFS。
//!
//! # Wide 的实际算法（上游注释里的 Theremino 旗号是幌子）
//!
//! `Wide32.c` 的 init 里那套延迟线/色散参数在这一版处理里**完全没被用到**，真正跑的只有
//! 中置/侧向分解：`mono = (in1+in2)*0.5`、`side = in - mono`，然后
//! `out = mono*(1-0.3*intensity) + side*(1+3.0*intensity)`。两个增益在循环外用 double
//! 算完再落 float，所以 Rust 侧也必须保持这个精度顺序，否则 intensity=0.5 时差 1 ULP。
//!
//! # 用例为什么要这四种素材
//!
//! - `dual-stereo`（左 440 / 右 660 且带相位差）：side 分量最大，intensity 的作用最明显；
//! - `sine-440`（两声道完全相同）：side 恒为 0，用来证明 intensity **只作用在中置上**，
//!   不会凭空造出侧向能量；
//! - `multi`：左右频谱不同，检验分解在宽带信号上的线性；
//! - `noise`：左右独立噪声，覆盖没有主频时的行为。
//!
//! 设置覆盖 intensity 的 0/0.5/1.0 以及 `default`（不 set，用 init 值 0.354331）与
//! `bypass`（应逐样本直通）。5 × 4 = 20 组。

use std::path::Path;
use std::process::Command;

use anyhow::{Context, bail, ensure};
use voxficere_dsp::Wide;

use crate::parity::{CHANNELS, RATE, ensure_reference, read_wav, write_wav};

const RATE_F32: f32 = RATE as f32;
const CHANNELS_USIZE: usize = CHANNELS as usize;

/// 允许的最大残差（dBFS，相对参考输出的 RMS）。
const MAX_RESIDUAL_DB: f64 = -120.0;

/// 一组 Wide 参数。
struct WideCase {
    name: &'static str,
    /// 负数表示保留上游默认值（init 里是 0.354 331）。
    intensity: f32,
    /// 直通开关：上游 `bypass_flag` 非零时直接输出原始输入，连分解都不做。
    bypass: bool,
}

const CASES: &[WideCase] = &[
    WideCase {
        name: "default",
        intensity: -1.0,
        bypass: false,
    },
    WideCase {
        name: "zero",
        intensity: 0.0,
        bypass: false,
    },
    WideCase {
        name: "half",
        intensity: 0.5,
        bypass: false,
    },
    WideCase {
        name: "full",
        intensity: 1.0,
        bypass: false,
    },
    WideCase {
        name: "bypass",
        intensity: -1.0,
        bypass: true,
    },
];

struct InputCase {
    name: &'static str,
    render: fn(usize) -> Vec<f32>,
}

const SECONDS: usize = 1;

const INPUTS: &[InputCase] = &[
    InputCase {
        name: "dual-stereo",
        render: dual_stereo,
    },
    InputCase {
        name: "sine-440",
        render: sine_440,
    },
    InputCase {
        name: "multi",
        render: multi,
    },
    InputCase {
        name: "noise",
        render: noise,
    },
];

fn frames() -> usize {
    SECONDS * RATE as usize
}

/// 逐帧调 `left` / `right` 两个闭包拼出交错立体声。四种素材都靠它表达「左右不同」，
/// 其中 `dual_stereo` 是左右完全独立的两路正弦——最考验 mono/side 分解的一组。
fn stereo(mut left: impl FnMut(f32) -> f32, mut right: impl FnMut(f32) -> f32) -> Vec<f32> {
    let total = frames();
    let mut out = Vec::with_capacity(total * CHANNELS_USIZE);
    for frame in 0..total {
        let t = frame as f32 / RATE_F32;
        out.push(left(t));
        out.push(right(t));
    }
    out
}

fn dual_stereo(_seconds: usize) -> Vec<f32> {
    stereo(
        |t| 0.3 * (std::f32::consts::TAU * 440.0 * t).sin(),
        |t| 0.3 * (std::f32::consts::TAU * 660.0 * t + 1.0).sin(),
    )
}

fn sine_440(_seconds: usize) -> Vec<f32> {
    // 两声道完全相同：side 恒为 0，用来验证 intensity 只作用在中置上。
    stereo(
        |t| 0.3 * (std::f32::consts::TAU * 440.0 * t).sin(),
        |t| 0.3 * (std::f32::consts::TAU * 440.0 * t).sin(),
    )
}

fn multi(_seconds: usize) -> Vec<f32> {
    stereo(
        |t| {
            0.2 * (std::f32::consts::TAU * 110.0 * t).sin()
                + 0.15 * (std::f32::consts::TAU * 1_000.0 * t).sin()
        },
        |t| {
            0.1 * (std::f32::consts::TAU * 8_000.0 * t).sin()
                - 0.18 * (std::f32::consts::TAU * 260.0 * t).sin()
        },
    )
}

fn noise(_seconds: usize) -> Vec<f32> {
    let total = frames();
    let mut state: u32 = 0x9e37_79b9;
    let mut out = Vec::with_capacity(total * CHANNELS_USIZE);
    for _ in 0..total {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let left = (state >> 8) as f32 / 8_388_608.0 - 1.0;
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let right = (state >> 8) as f32 / 8_388_608.0 - 1.0;
        out.push(left * 0.2);
        out.push(right * 0.2);
    }
    out
}

/// 让 `dfx-ref` 跑一组 Wide 参数。
///
/// `--wide-bypass` 是布尔开关，只在 `case.bypass` 时下发；intensity 为负同样表示
/// 「不设、用 init 默认值 0.354331」。Rust 侧 `run_rust` 必须保持同样的下发顺序，
/// 否则「先设 intensity 再开 bypass」和「先 bypass 再设」在参考里是两种结果。
fn run_stage(reference: &Path, input: &Path, output: &Path, case: &WideCase) -> anyhow::Result<()> {
    let mut command = Command::new(reference);
    command
        .arg("--stage")
        .arg("wide")
        .arg("--float")
        .arg("--in")
        .arg(input)
        .arg("--out")
        .arg(output);
    if case.intensity >= 0.0 {
        command
            .arg("--wide-intensity")
            .arg(format!("{}", case.intensity));
    }
    if case.bypass {
        command.arg("--wide-bypass");
    }
    let status = command
        .status()
        .with_context(|| format!("运行 {}", reference.display()))?;
    ensure!(status.success(), "dfx-ref 退出码 {:?}", status.code());
    Ok(())
}

/// 在 Rust 侧重放同一组参数：先设 bypass 再设 intensity（与参考侧下发顺序一致），
/// 为负表示保持 `Wide::new()` 的默认值。
fn run_rust(case: &WideCase, samples: &[f32], channels: usize) -> anyhow::Result<Vec<f32>> {
    let mut wide = Wide::new();
    wide.set_bypass(case.bypass);
    if case.intensity >= 0.0 {
        wide.set_intensity(case.intensity);
    }
    let mut buffer = samples.to_vec();
    let count = buffer.len() / channels;
    ensure!(
        wide.process(&mut buffer, count, channels),
        "Wide::process 返回 false"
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

/// 跑 Wide 模块级对拍：`CASES` 5 组 × `INPUTS` 4 种素材 = 20 组。
///
/// 这里只对拍 Wide 单模块；它在播放链里的位置（Lex 之后、bass 之前）与 Play 覆盖的
/// 参数由 `stage-play` 负责。两层都要绿：单模块对拍证明公式对，链级对拍证明挂接对。
pub fn run(root: &Path) -> anyhow::Result<()> {
    let reference = ensure_reference(root)?;
    let work = root.join("target/parity/stage-wide");
    std::fs::create_dir_all(&work).with_context(|| format!("创建 {}", work.display()))?;

    let mut worst = f64::NEG_INFINITY;
    let mut failures = Vec::new();

    // 素材同样先写盘、再回读：参考与 Rust 必须吃同一份量化后的样本，
    // 否则输入差异（−90 dBFS 量级）会直接盖过残差判据。
    for input in INPUTS {
        let path = work.join(format!("in-{}.wav", input.name));
        let samples = (input.render)(SECONDS);
        write_wav(&path, &samples, RATE, CHANNELS)?;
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
                "stage-wide: {:<8} {:<12} peak_diff={max_diff:.3e} residual={residual_db:.1} dBFS",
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
            "stage-wide: {} 个用例超出阈值（最差 {worst:.1} dBFS）：{}",
            failures.len(),
            failures.join("，")
        );
    }
    println!("stage-wide: 全部用例残差 ≤ {MAX_RESIDUAL_DB} dBFS（最差 {worst:.1}）");
    Ok(())
}
