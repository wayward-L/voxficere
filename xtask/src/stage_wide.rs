// SPDX-License-Identifier: AGPL-3.0-or-later
//! 模块级对拍：Rust `Wide` 对 C++ 参考的 `dfx-ref --stage wide`。
//!
//! 判据同 `docs/parity-plan.md`：浮点化模块残差 ≤ −120 dBFS。

use std::path::Path;
use std::process::Command;

use anyhow::{Context, bail, ensure};
use voxficere_dsp::Wide;

use crate::parity::{CHANNELS, RATE, ensure_reference, read_wav, write_wav};

const RATE_F32: f32 = RATE as f32;
const CHANNELS_USIZE: usize = CHANNELS as usize;

/// 允许的最大残差（dBFS，相对参考输出的 RMS）。
const MAX_RESIDUAL_DB: f64 = -120.0;

struct WideCase {
    name: &'static str,
    /// 负数表示保留上游默认值。
    intensity: f32,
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

pub fn run(root: &Path) -> anyhow::Result<()> {
    let reference = ensure_reference(root)?;
    let work = root.join("target/parity/stage-wide");
    std::fs::create_dir_all(&work).with_context(|| format!("创建 {}", work.display()))?;

    let mut worst = f64::NEG_INFINITY;
    let mut failures = Vec::new();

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
