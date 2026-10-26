// SPDX-License-Identifier: AGPL-3.0-or-later
//! 模块级对拍：Rust `Dly8` 对 C++ 参考的 `dfx-ref --stage dly8`。

use std::path::Path;
use std::process::Command;

use anyhow::{Context, bail, ensure};
use voxficere_dsp::Dly8;

use crate::parity::{CHANNELS, RATE, ensure_reference, read_wav, write_wav};

const CHANNELS_USIZE: usize = CHANNELS as usize;
const SECONDS: usize = 1;

/// 允许的最大残差（dBFS，相对参考输出的 RMS）。
const MAX_RESIDUAL_DB: f64 = -120.0;

struct DlyCase {
    name: &'static str,
    /// (抽头, 延迟样本数)
    delays: &'static [(usize, i32)],
    /// (抽头, 反馈)
    feedback: &'static [(usize, f32)],
    /// (抽头, 增益, 左声像, 右声像)
    taps: &'static [(usize, f32, f32, f32)],
    wet: f32,
    dry: f32,
}

const CASES: &[DlyCase] = &[
    DlyCase {
        name: "dry-only",
        delays: &[],
        feedback: &[],
        taps: &[],
        wet: 0.0,
        dry: 1.0,
    },
    DlyCase {
        name: "single-tap",
        delays: &[(0, 2_400)],
        feedback: &[],
        taps: &[(0, 1.0, 1.0, 1.0)],
        wet: 1.0,
        dry: 0.0,
    },
    DlyCase {
        name: "feedback",
        delays: &[(0, 1_200)],
        feedback: &[(0, 0.5)],
        taps: &[(0, 1.0, 1.0, 1.0)],
        wet: 1.0,
        dry: 0.0,
    },
    DlyCase {
        name: "ping-pong",
        delays: &[(0, 1_200), (1, 1_800)],
        feedback: &[],
        taps: &[(0, 1.0, 1.0, 0.0), (1, 1.0, 0.0, 1.0)],
        wet: 1.0,
        dry: 0.0,
    },
    DlyCase {
        name: "multi-tap",
        delays: &[(0, 600), (2, 1_800), (3, 3_000)],
        feedback: &[],
        taps: &[(0, 0.8, 1.0, 0.2), (2, 0.5, 0.3, 1.0), (3, 0.3, 1.0, 1.0)],
        wet: 1.0,
        dry: 0.0,
    },
    DlyCase {
        name: "wet-dry-mix",
        delays: &[(0, 900)],
        feedback: &[(0, 0.25)],
        taps: &[(0, 1.0, 1.0, 1.0)],
        wet: 0.6,
        dry: 0.4,
    },
];

/// 输入渲染函数。
type Render = fn(usize) -> Vec<f32>;

const INPUTS: &[(&str, Render)] = &[
    ("sine-440", sine440),
    ("impulse", impulse),
    ("multi", multi),
    ("noise", noise),
];

fn frames() -> usize {
    SECONDS * RATE as usize
}

fn stereo(left: impl Fn(f32) -> f32, right: impl Fn(f32) -> f32) -> Vec<f32> {
    let total = frames();
    let mut out = Vec::with_capacity(total * CHANNELS_USIZE);
    for frame in 0..total {
        let t = frame as f32 / RATE as f32;
        out.push(left(t));
        out.push(right(t));
    }
    out
}

fn sine440(_seconds: usize) -> Vec<f32> {
    stereo(
        |t| 0.3 * (std::f32::consts::TAU * 440.0 * t).sin(),
        |t| 0.3 * (std::f32::consts::TAU * 440.0 * t).sin(),
    )
}

fn impulse(_seconds: usize) -> Vec<f32> {
    let total = frames();
    let mut out = vec![0.0_f32; total * CHANNELS_USIZE];
    out[0] = 0.5;
    out[1] = 0.5;
    out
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
    let mut state: u32 = 0x1234_5678;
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

fn index_values(values: &[(usize, f32)]) -> String {
    let mut parts = Vec::with_capacity(values.len());
    for (index, value) in values {
        parts.push(format!("{index}={value}"));
    }
    parts.join(",")
}

fn run_stage(reference: &Path, input: &Path, output: &Path, case: &DlyCase) -> anyhow::Result<()> {
    let mut command = Command::new(reference);
    command
        .arg("--stage")
        .arg("dly8")
        .arg("--float")
        .arg("--in")
        .arg(input)
        .arg("--out")
        .arg(output)
        .arg("--dly-wet")
        .arg(format!("{}", case.wet))
        .arg("--dly-dry")
        .arg(format!("{}", case.dry));

    if !case.delays.is_empty() {
        let values: Vec<(usize, f32)> = case
            .delays
            .iter()
            .map(|(index, samples)| (*index, *samples as f32))
            .collect();
        command.arg("--dly-delay").arg(index_values(&values));
    }
    if !case.feedback.is_empty() {
        command
            .arg("--dly-feedback")
            .arg(index_values(case.feedback));
    }
    if !case.taps.is_empty() {
        let gain: Vec<(usize, f32)> = case.taps.iter().map(|(i, g, _, _)| (*i, *g)).collect();
        let pan_l: Vec<(usize, f32)> = case.taps.iter().map(|(i, _, l, _)| (*i, *l)).collect();
        let pan_r: Vec<(usize, f32)> = case.taps.iter().map(|(i, _, _, r)| (*i, *r)).collect();
        command
            .arg("--dly-gain")
            .arg(index_values(&gain))
            .arg("--dly-pan-l")
            .arg(index_values(&pan_l))
            .arg("--dly-pan-r")
            .arg(index_values(&pan_r));
    }

    let status = command
        .status()
        .with_context(|| format!("运行 {}", reference.display()))?;
    ensure!(status.success(), "dfx-ref 退出码 {:?}", status.code());
    Ok(())
}

fn run_rust(case: &DlyCase, samples: &[f32], channels: usize) -> anyhow::Result<Vec<f32>> {
    let mut delay = Dly8::new(RATE as f32);
    delay.set_stereo(true);
    for (element, samples) in case.delays {
        ensure!(delay.set_delay(*element, *samples), "抽头下标越界");
    }
    for (element, feedback) in case.feedback {
        ensure!(delay.set_feedback(*element, *feedback), "抽头下标越界");
    }
    for (element, gain, left, right) in case.taps {
        ensure!(delay.set_gain(*element, *gain), "抽头下标越界");
        ensure!(delay.set_pan(*element, *left, *right), "抽头下标越界");
    }
    delay.set_wet_dry(case.wet, case.dry);

    let mut buffer = samples.to_vec();
    let count = buffer.len() / channels;
    ensure!(
        delay.process(&mut buffer, count, channels),
        "Dly8::process 返回 false"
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
    let work = root.join("target/parity/stage-dly8");
    std::fs::create_dir_all(&work).with_context(|| format!("创建 {}", work.display()))?;

    let mut worst = f64::NEG_INFINITY;
    let mut failures = Vec::new();

    for (name, render) in INPUTS {
        let path = work.join(format!("in-{name}.wav"));
        let samples = render(SECONDS);
        write_wav(&path, &samples, RATE, CHANNELS)?;
        let quantized = read_wav(&path)?;

        for case in CASES {
            let expected = work.join(format!("ref-{}__{name}.wav", case.name));
            run_stage(&reference, &path, &expected, case)?;
            let reference_out = read_wav(&expected)?;
            let rust_out = run_rust(case, &quantized, CHANNELS_USIZE)?;

            ensure!(
                reference_out.len() == rust_out.len(),
                "{} / {name}：长度不一致（参考 {}，Rust {}）",
                case.name,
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
            let db = residual(rms_diff, &reference_out);
            worst = worst.max(db);
            println!(
                "stage-dly8: {:<12} {:<10} max|Δ|={max_diff:.3e} 残差={db:.1} dBFS",
                case.name, name
            );
            if db > MAX_RESIDUAL_DB {
                failures.push(format!("{} / {name}: {db:.1} dBFS", case.name));
            }
        }
    }

    if !failures.is_empty() {
        bail!(
            "stage-dly8: {} 个用例残差超过 {MAX_RESIDUAL_DB} dBFS\n  {}",
            failures.len(),
            failures.join("\n  ")
        );
    }
    println!(
        "stage-dly8: 全部 {} 个用例残差 ≤ {MAX_RESIDUAL_DB} dBFS",
        CASES.len() * INPUTS.len()
    );
    Ok(())
}
