// SPDX-License-Identifier: AGPL-3.0-or-later
//! 模块级对拍：Rust `Lex` 对 C++ 参考的 `dfx-ref --stage lex`。

use std::path::Path;
use std::process::Command;

use anyhow::{Context, bail, ensure};
use voxficere_dsp::Lex;

use crate::parity::{CHANNELS, RATE, ensure_reference, read_wav, write_wav};

const CHANNELS_USIZE: usize = CHANNELS as usize;

/// 允许的最大残差（dBFS，相对参考输出的 RMS）。
const MAX_RESIDUAL_DB: f64 = -120.0;

struct LexCase {
    name: &'static str,
    roomsize: f32,
    decay: f32,
    lat5: f32,
    bandwidth: f32,
    damping: f32,
    pre_delay: i32,
    wet: f32,
    dry: f32,
    stereo: bool,
}

const CASES: &[LexCase] = &[
    LexCase {
        name: "default",
        roomsize: -1.0,
        decay: -1.0,
        lat5: -1.0,
        bandwidth: -1.0,
        damping: -1.0,
        pre_delay: -1,
        wet: 1.0,
        dry: 0.0,
        stereo: true,
    },
    LexCase {
        name: "dry-only",
        roomsize: -1.0,
        decay: -1.0,
        lat5: -1.0,
        bandwidth: -1.0,
        damping: -1.0,
        pre_delay: -1,
        wet: 0.0,
        dry: 1.0,
        stereo: true,
    },
    LexCase {
        name: "small-room",
        roomsize: 0.5,
        decay: 0.7,
        lat5: -1.0,
        bandwidth: -1.0,
        damping: -1.0,
        pre_delay: -1,
        wet: 1.0,
        dry: 0.2,
        stereo: true,
    },
    LexCase {
        name: "big-room",
        roomsize: 1.5,
        decay: 0.8,
        lat5: -1.0,
        bandwidth: -1.0,
        damping: -1.0,
        pre_delay: -1,
        wet: 1.0,
        dry: 0.0,
        stereo: true,
    },
    LexCase {
        name: "bright",
        roomsize: 1.0,
        decay: 0.9,
        lat5: 0.3,
        bandwidth: 0.9,
        damping: 0.1,
        pre_delay: 64,
        wet: 1.0,
        dry: 0.0,
        stereo: true,
    },
];

struct InputCase {
    name: &'static str,
    render: fn(usize) -> Vec<f32>,
}

const SECONDS: usize = 1;

const INPUTS: &[InputCase] = &[
    InputCase {
        name: "impulse",
        render: impulse,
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
        let t = frame as f32 / RATE as f32;
        out.push(left(t));
        out.push(right(t));
    }
    out
}

fn impulse(_seconds: usize) -> Vec<f32> {
    // 单脉冲 + 静音：混响尾巴的每个样本都要对上。
    let total = frames();
    let mut out = vec![0.0; total * CHANNELS_USIZE];
    out[0] = 0.5;
    out[1] = -0.5;
    out
}

fn sine_440(_seconds: usize) -> Vec<f32> {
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

fn run_stage(reference: &Path, input: &Path, output: &Path, case: &LexCase) -> anyhow::Result<()> {
    let mut command = Command::new(reference);
    command
        .arg("--stage")
        .arg("lex")
        .arg("--float")
        .arg("--in")
        .arg(input)
        .arg("--out")
        .arg(output)
        .arg("--lex-wet")
        .arg(format!("{}", case.wet))
        .arg("--lex-dry")
        .arg(format!("{}", case.dry));
    if case.roomsize >= 0.0 {
        command
            .arg("--lex-roomsize")
            .arg(format!("{}", case.roomsize));
    }
    if case.decay >= 0.0 {
        command.arg("--lex-decay").arg(format!("{}", case.decay));
    }
    if case.lat5 >= 0.0 {
        command.arg("--lex-lat5").arg(format!("{}", case.lat5));
    }
    if case.bandwidth >= 0.0 {
        command
            .arg("--lex-bandwidth")
            .arg(format!("{}", case.bandwidth));
    }
    if case.damping >= 0.0 {
        command
            .arg("--lex-damping")
            .arg(format!("{}", case.damping));
    }
    if case.pre_delay > 0 {
        command
            .arg("--lex-pre-delay")
            .arg(format!("{}", case.pre_delay));
    }
    debug_assert!(case.stereo);
    let status = command
        .status()
        .with_context(|| format!("运行 {}", reference.display()))?;
    ensure!(status.success(), "dfx-ref 退出码 {:?}", status.code());
    Ok(())
}

fn run_rust(case: &LexCase, samples: &[f32], channels: usize) -> anyhow::Result<Vec<f32>> {
    let mut lex = Lex::new(RATE as f32);
    if case.roomsize >= 0.0 {
        lex.set_roomsize(case.roomsize);
    }
    if case.decay >= 0.0 {
        lex.set_decay(case.decay);
    }
    if case.lat5 >= 0.0 {
        lex.set_lat5_coeff(case.lat5);
    }
    if case.bandwidth >= 0.0 {
        lex.set_bandwidth(case.bandwidth);
    }
    if case.damping >= 0.0 {
        lex.set_damping(case.damping);
    }
    if case.pre_delay > 0 {
        lex.set_pre_delay(case.pre_delay as u32);
    }
    lex.set_wet_gain(case.wet);
    lex.set_dry_gain(case.dry);
    lex.set_stereo(case.stereo);

    let mut buffer = samples.to_vec();
    let count = buffer.len() / channels;
    ensure!(
        lex.process(&mut buffer, count, channels),
        "Lex::process 返回 false"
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
    let work = root.join("target/parity/stage-lex");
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
                "stage-lex: {:<9} {:<9} peak_diff={max_diff:.3e} residual={residual_db:.1} dBFS",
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
            "stage-lex: {} 个用例超出阈值（最差 {worst:.1} dBFS）：{}",
            failures.len(),
            failures.join("，")
        );
    }
    println!("stage-lex: 全部用例残差 ≤ {MAX_RESIDUAL_DB} dBFS（最差 {worst:.1}）");
    Ok(())
}
