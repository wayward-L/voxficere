// SPDX-License-Identifier: AGPL-3.0-or-later
//! 模块级对拍：Rust `Maximizer` 对 C++ 参考的 `dfx-ref --stage maximizer`。
//!
//! 模块级对拍：Rust `Maximizer` 对 C++ 参考的 `dfx-ref --stage maximizer`。
//!
//! 判据同 `docs/parity-plan.md`：浮点化模块残差 ≤ −120 dBFS。
//!
//! # Maximizer 是什么，为什么它是移植里最难的模块
//!
//! 上游 `Maxi32.c` 是**自适应限幅器**（不是压缩器）：用单极点低通估输入功率 `level`，
//! 当 `sqrt(level)*gain_boost` 超过 `target_level` 就把 boost 收到 `target_level/sqrt_level`
//! （下限 1.06），再乘 `gain_boost*max_output` 写进 33 样本环形延迟，送出的旧样本还要按
//! 包络 `env` 归一化。它同时有「瞬时斜坡」和「稳态」两种分支，且 `level`/`a0`/`filt_gain`
//! 在上游是 **double** 而其余状态是 float——按 float 写会在数万样本后整体漂移，
//! 残差只到 −102 dBFS，正好被 −120 的门限拦住（这是门限不能放宽的最直接例子）。
//!
//! 另一个坑：系数要先落 float 再升回 double（上游 `s->a0 = (realtype)d_tmp`），
//! 直接存 double 会差 1 ULP，累积 48000 样本后电平估计差 5e-4、残差反而掉到 −78 dBFS。
//!
//! # 用例矩阵（4 设置 × 6 输入 = 24 组）
//!
//! 设置：`default`（target 0.32）/ `target-05` / `target-02`（更激进的限幅）/
//! `wet-dry`（0.5/0.5，覆盖混合路径）。
//!
//! 输入为什么是这六种：
//! - `sine-440`：常态基线；
//! - `sine-80`：低频大幅度（0.6），让 `level` 估计与峰值检测都动起来；
//! - `loud-sine`（0.95、5 秒）：**唯一能稳定触发限幅的分支**——1 秒素材还没等到增益
//!   收敛就结束了；
//! - `quiet-sine`（0.05、5 秒）：boost 提升方向，覆盖 `gain_boost > 1` 的路径；
//! - `multi` / `noise`：多音与噪声，覆盖包络起伏时的斜坡/稳态切换。
//!
//! `VOXFICERE_MAXI_TRACE=1` 会在失败时打印 Rust 侧的 `a0`/`filt`/`level`/`env` 等内部状态，
//! 用来和参考侧同名的调试输出对齐——**只在排查时开**，正常门禁不开。

use std::path::Path;
use std::process::Command;

use anyhow::{Context, bail, ensure};
use voxficere_dsp::Maximizer;

use crate::parity::{CHANNELS, RATE, ensure_reference, read_wav, write_wav};

const RATE_F32: f32 = RATE as f32;
const CHANNELS_USIZE: usize = CHANNELS as usize;

/// 允许的最大残差（dBFS，相对参考输出的 RMS）。
const MAX_RESIDUAL_DB: f64 = -120.0;

struct MaxiCase {
    name: &'static str,
    target_level: f32,
    wet: f32,
    dry: f32,
}

const CASES: &[MaxiCase] = &[
    MaxiCase {
        name: "default",
        target_level: 0.32,
        wet: 1.0,
        dry: 0.0,
    },
    MaxiCase {
        name: "target-05",
        target_level: 0.5,
        wet: 1.0,
        dry: 0.0,
    },
    MaxiCase {
        name: "target-02",
        target_level: 0.2,
        wet: 1.0,
        dry: 0.0,
    },
    MaxiCase {
        name: "wet-dry",
        target_level: 0.32,
        wet: 0.5,
        dry: 0.5,
    },
];

struct InputCase {
    name: &'static str,
    /// 素材时长：限幅器要「等增益收敛」才看得出分支差异，
    /// 所以响亮/安静的两种正弦特意给 5 秒，其余给 1 秒省时间。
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
        name: "loud-sine",
        seconds: 5,
        render: loud_sine,
    },
    InputCase {
        name: "quiet-sine",
        seconds: 5,
        render: quiet_sine,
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

fn loud_sine(seconds: usize) -> Vec<f32> {
    sine_at(440.0, 0.95, seconds)
}

fn quiet_sine(seconds: usize) -> Vec<f32> {
    sine_at(440.0, 0.05, seconds)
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

/// 让 `dfx-ref` 跑一组 Maximizer 参数。
///
/// 只下发 `--target-level` 与整链 wet/dry，其余状态全部走 init ——「默认值对不对」
/// 正是本文件要守的东西。harness 必须带 `--float`：16 位输出会把残差压到 −96 dBFS，
/// 那比门限还松，任何实现错误都「通过」。
fn run_stage(reference: &Path, input: &Path, output: &Path, case: &MaxiCase) -> anyhow::Result<()> {
    let status = Command::new(reference)
        .arg("--stage")
        .arg("maximizer")
        .arg("--float")
        .arg("--in")
        .arg(input)
        .arg("--out")
        .arg(output)
        .arg("--target-level")
        .arg(format!("{}", case.target_level))
        .arg("--maxi-wet")
        .arg(format!("{}", case.wet))
        .arg("--maxi-dry")
        .arg(format!("{}", case.dry))
        .status()
        .with_context(|| format!("运行 {}", reference.display()))?;
    ensure!(status.success(), "dfx-ref 退出码 {:?}", status.code());
    Ok(())
}

/// 在 Rust 侧重放同一组参数；参考只暴露了 target_level 与湿干比，其余状态全默认。
fn run_rust(case: &MaxiCase, samples: &[f32], channels: usize) -> anyhow::Result<Vec<f32>> {
    let mut maximizer = Maximizer::new(RATE_F32);
    maximizer.set_target_level(case.target_level);
    maximizer.set_wet_gain(case.wet);
    maximizer.set_dry_gain(case.dry);
    let mut buffer = samples.to_vec();
    let count = buffer.len() / channels;
    ensure!(
        maximizer.process(&mut buffer, count, channels),
        "Maximizer::process 返回 false"
    );
    // 只读调试钩子：残差过不去时打开 `VOXFICERE_MAXI_TRACE=1`，把 Rust 侧的内部
    // 状态打出来，和参考侧同名输出逐字段对齐。`a0`/`filt` 打印 17 位小数是为了看
    // float→double 那一步有没有丢精度（见模块文档）。正常门禁不开，避免刷屏。
    if std::env::var_os("VOXFICERE_MAXI_TRACE").is_some() {
        let (level, env, max_abs, delta, ramp, gain_boost) = maximizer.debug_state();
        let (a0, filt) = maximizer.debug_coefficients();
        eprintln!("   rust coeff: a0={a0:.17} filt={filt:.17}");
        eprintln!(
            "   rust state: level={level:.9} gain_boost={gain_boost:.9} env_l={env:.9} max_abs={max_abs:.9} delta={delta:.9} ramp={ramp}"
        );
    }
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
    if rms_diff == 0.0 {
        return f64::NEG_INFINITY;
    }
    if rms == 0.0 {
        return f64::NEG_INFINITY;
    }
    20.0 * (rms_diff / rms).log10()
}

/// 跑 Maximizer 模块级对拍：4 组设置 × 6 种素材 = 24 组。
///
/// `loud-sine` / `quiet-sine` 特意给 5 秒：限幅器的增益要几百毫秒才收敛，1 秒素材
/// 结束时状态还在斜坡中段，两种实现即使都对，也会因为「恰好在斜坡的不同位置」
/// 而差出残差——那种失败是夹具问题，不是移植问题。
pub fn run(root: &Path) -> anyhow::Result<()> {
    let reference = ensure_reference(root)?;
    let work = root.join("target/parity/stage-maximizer");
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
                "stage-maximizer: {:<10} {:<11} peak_diff={max_diff:.3e} residual={residual_db:.1} dBFS",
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
            "stage-maximizer: {} 个用例超出阈值（最差 {worst:.1} dBFS）：{}",
            failures.len(),
            failures.join("，")
        );
    }
    println!("stage-maximizer: 全部用例残差 ≤ {MAX_RESIDUAL_DB} dBFS（最差 {worst:.1}）");
    Ok(())
}
