// SPDX-License-Identifier: AGPL-3.0-or-later
//! 模块级对拍：Rust `GraphicEq` 对 C++ 参考的 `dfx-ref --stage eq`。
//!
//! 参考输出用 32 位浮点 WAV（`--float`），避免 16 位量化把可测残差压在 −96 dBFS。
//! 判据见 `docs/parity-plan.md`：浮点化模块残差 ≤ −120 dBFS。

use std::path::Path;
use std::process::Command;

use anyhow::{Context, bail, ensure};
use voxficere_dsp::GraphicEq;

use crate::parity::{CHANNELS, INPUTS, RATE, ensure_reference, read_wav, render, write_wav};

/// 允许的最大残差（dBFS，相对参考输出的 RMS）。
const MAX_RESIDUAL_DB: f64 = -120.0;

struct EqCase {
    name: &'static str,
    bands: usize,
    /// (0 基段号, 频率 Hz, 增益 dB)
    settings: &'static [(usize, f32, f32)],
    q_multiplier: f32,
    /// 主增益（dB，上游 `GraphicEqSetMasterGain`）
    master_gain_db: f32,
    /// 左右平衡（dB，上游 `GraphicEqSetBalance`）
    balance_db: f32,
    /// 归一化目标（dB，上游 `GraphicEqSetNormalization`）
    normalization_db: f32,
}

const EQ_CASES: &[EqCase] = &[
    EqCase {
        name: "flat",
        bands: 10,
        settings: &[],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
    },
    EqCase {
        name: "boost-1k",
        bands: 10,
        settings: &[(5, 1000.0, 6.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
    },
    EqCase {
        name: "cut-60",
        bands: 10,
        settings: &[(0, 60.0, -12.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
    },
    EqCase {
        name: "multi",
        bands: 10,
        settings: &[(0, 60.0, 6.0), (5, 1000.0, -9.0), (9, 12000.0, 3.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
    },
    EqCase {
        name: "b0-60",
        bands: 10,
        settings: &[(0, 60.0, 6.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
    },
    EqCase {
        name: "b5-cut9",
        bands: 10,
        settings: &[(5, 1000.0, -9.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
    },
    EqCase {
        name: "b9-12k",
        bands: 10,
        settings: &[(9, 12000.0, 3.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
    },
    EqCase {
        name: "q-mult",
        bands: 10,
        settings: &[(5, 1000.0, 6.0)],
        q_multiplier: 1.5,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
    },
    EqCase {
        name: "gain-up6",
        bands: 10,
        settings: &[(5, 1000.0, 3.0)],
        q_multiplier: 1.0,
        master_gain_db: 6.0,
        balance_db: 0.0,
        normalization_db: 0.0,
    },
    EqCase {
        name: "gain-dn6",
        bands: 10,
        settings: &[(0, 60.0, 4.0)],
        q_multiplier: 1.0,
        master_gain_db: -6.0,
        balance_db: 0.0,
        normalization_db: 0.0,
    },
    EqCase {
        name: "bal-right",
        bands: 10,
        settings: &[],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 9.0,
        normalization_db: 0.0,
    },
    EqCase {
        name: "bal-left",
        bands: 10,
        settings: &[],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: -9.0,
        normalization_db: 0.0,
    },
    EqCase {
        name: "norm-dn6",
        bands: 10,
        settings: &[(5, 1000.0, 2.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: -6.0,
    },
    EqCase {
        name: "bands31",
        bands: 31,
        settings: &[(15, 1000.0, 15.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
    },
];

/// 跑 EQ 模块级对拍；任何用例超过残差门限就返回错误。
pub fn run(root: &Path) -> anyhow::Result<()> {
    let reference = ensure_reference(root)?;
    let work = root.join("target/parity/stage-eq");
    std::fs::create_dir_all(&work).with_context(|| format!("创建 {}", work.display()))?;

    let mut worst = f64::NEG_INFINITY;
    let mut failures = Vec::new();

    for (input_name, kind) in INPUTS {
        let input = work.join(format!("in-{input_name}.wav"));
        write_wav(&input, &render(kind), RATE, CHANNELS)?;
        // 量化后的样本才是参考与 Rust 两侧共同的输入。
        let samples = read_wav(&input)?;

        for case in EQ_CASES {
            let expected = work.join(format!("ref-{}__{input_name}.wav", case.name));
            run_stage(&reference, &input, &expected, case)?;
            let reference_out = read_wav(&expected)?;
            let rust_out = run_rust(case, &samples)?;

            ensure!(
                reference_out.len() == rust_out.len(),
                "{} / {}：长度不一致（参考 {}，Rust {}）",
                case.name,
                input_name,
                reference_out.len(),
                rust_out.len()
            );

            let (rms_diff, max_diff) = difference(&reference_out, &rust_out);
            let residual_db = residual(rms_diff, &reference_out);
            worst = worst.max(residual_db);
            println!(
                "stage-eq: {:<8} {:<9} peak_diff={max_diff:.3e} residual={residual_db:.1} dBFS",
                case.name, input_name
            );
            if residual_db > MAX_RESIDUAL_DB {
                failures.push(format!(
                    "{}/{} residual {residual_db:.1} dBFS",
                    case.name, input_name
                ));
            }
        }
    }

    if failures.is_empty() {
        println!(
            "stage-eq: 全部 {} 个用例残差 ≤ {MAX_RESIDUAL_DB} dBFS",
            EQ_CASES.len() * INPUTS.len()
        );
        Ok(())
    } else {
        bail!(
            "stage-eq: {} 个用例超过门限（最差 {worst:.1} dBFS）：\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
}

fn run_stage(reference: &Path, input: &Path, output: &Path, case: &EqCase) -> anyhow::Result<()> {
    let mut command = Command::new(reference);
    command
        .arg("--stage")
        .arg("eq")
        .arg("--float")
        .arg("--in")
        .arg(input)
        .arg("--out")
        .arg(output)
        .arg("--bands")
        .arg(case.bands.to_string())
        .arg("--filter-q")
        .arg(case.q_multiplier.to_string())
        .arg("--master-gain")
        .arg(case.master_gain_db.to_string())
        .arg("--balance")
        .arg(case.balance_db.to_string())
        .arg("--normalization")
        .arg(case.normalization_db.to_string());
    for (index, frequency, gain) in case.settings {
        command
            .arg("--eq-band")
            .arg(format!("{index}={frequency}:{gain}"));
    }
    let result = command.output().context("运行 dfx-ref --stage eq")?;
    ensure!(
        result.status.success(),
        "dfx-ref --stage eq 失败（{}）：{}",
        case.name,
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

fn run_rust(case: &EqCase, samples: &[f32]) -> anyhow::Result<Vec<f32>> {
    let mut eq = GraphicEq::new(case.bands, RATE as f32);
    eq.set_q_multiplier(case.q_multiplier);
    eq.set_master_gain_db(case.master_gain_db);
    eq.set_balance_db(case.balance_db);
    eq.set_normalization_db(case.normalization_db);
    for (index, frequency, gain) in case.settings {
        ensure!(
            eq.set_band_frequency(*index, *frequency),
            "设置第 {index} 段频率 {frequency} 失败"
        );
        ensure!(
            eq.set_band_gain(*index, *gain),
            "设置第 {index} 段增益 {gain} 失败"
        );
    }
    let mut buffer = samples.to_vec();
    ensure!(
        eq.process(&mut buffer, usize::from(CHANNELS)),
        "GraphicEq::process 返回 false"
    );
    Ok(buffer)
}

fn difference(reference: &[f32], actual: &[f32]) -> (f64, f64) {
    let mut sum = 0.0_f64;
    let mut max = 0.0_f64;
    for (a, b) in reference.iter().zip(actual.iter()) {
        let diff = f64::from(*a) - f64::from(*b);
        sum += diff * diff;
        max = max.max(diff.abs());
    }
    let rms = if reference.is_empty() {
        0.0
    } else {
        (sum / reference.len() as f64).sqrt()
    };
    (rms, max)
}

fn residual(rms_diff: f64, reference: &[f32]) -> f64 {
    let sum: f64 = reference
        .iter()
        .map(|v| f64::from(*v) * f64::from(*v))
        .sum();
    let rms = if reference.is_empty() {
        0.0
    } else {
        (sum / reference.len() as f64).sqrt()
    };
    if rms <= 0.0 || rms_diff <= 0.0 {
        return f64::NEG_INFINITY;
    }
    20.0 * (rms_diff / rms).log10()
}
