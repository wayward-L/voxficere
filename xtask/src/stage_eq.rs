// SPDX-License-Identifier: AGPL-3.0-or-later
//! 模块级对拍：Rust `GraphicEq` 对 C++ 参考的 `dfx-ref --stage eq`。
//!
//! 参考输出用 32 位浮点 WAV（`--float`），避免 16 位量化把可测残差压在 −96 dBFS。
//! 判据见 `docs/parity-plan.md`：浮点化模块残差 ≤ −120 dBFS。
//!
//! # 为什么参考侧和 Rust 侧必须吃同一份「量化后」的 WAV
//!
//! 夹具是按 f32 直接算出来再写成 16 位 PCM 的（`write_wav`），写盘时每个样本都被量化成
//! i16。如果 Rust 侧用内存里那份未量化的 f32，两边输入的差就已经是 −90 dBFS 量级，
//! 残差门限再严也毫无意义（会被输入差异淹没）。所以两边都必须 `read_wav` 回读量化后的
//! 样本——`run()` 里的 `let samples = read_wav(&input)?` 就是这条约束的落点。
//!
//! # `-120 dBFS` 的含义
//!
//! 残差 = `20*log10(rms(参考−Rust) / rms(参考))`，即「误差能量相对信号能量」。
//! −120 dBFS ≈ 信号幅度的百万分之一，是 f32 在 48000 样本累积后仍能保持 bit-exact 时
//! 的噪声地板；一旦哪个系数/运算顺序写错（比如 `tan` 走了 f64 又被提前截断），残差会
//! 立刻掉到 −95…−115 dBFS 这一档——看得见但过不了门限，正好用来区分「实现错了」和
//! 「浮点抖动」。**不能随手放宽**：−100 dBFS 会放过 1 ULP 级的系统性偏差，
//! 而那类偏差在长信号里会累积成可听的失真（见 `docs/parity-plan.md` 里 Maximizer 的例子）。
//!
//! # 用例矩阵
//!
//! `EQ_CASES` 17 种设置 × `parity::INPUTS` 4 种输入 = 68 组；音量均衡还要额外跑 3 组
//! 20 秒长用例（1 秒输入走不到 quiet boost 分支），合计 71 组。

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
    /// 音量均衡控制量（0–4，上游 `GraphicEqSetVolumeLeveling`），0 = 关闭
    leveling: f32,
}

/// EQ 的 17 组设置，按「想覆盖哪条分支」分组（每组都要跑 4 种输入）：
///
/// - `flat`：全平的直通基线，任何偏差都会先在这里暴露；
/// - `boost-1k` / `cut-60`：单段提升 / 单段衰减，最基础的双二阶段；
/// - `multi`：低提 + 中衰 + 高提，覆盖段间串联后的累积误差；
/// - `b0-60` / `b5-cut9` / `b9-12k`：首段 / 中段 / 末段，覆盖段号边界与固定频率表两端；
/// - `q-mult`：Q 倍数 1.5，覆盖 `Q = sqrt(r)/(r-1) * multiplier`（下限 1.0）这条路径；
/// - `gain-up6` / `gain-dn6`：主增益 ±6 dB，覆盖 `10^(dB/20)` 必须走 `f32::powf` 的精度点；
/// - `bal-right` / `bal-left`：平衡 ±9 dB，覆盖「压另一侧」而不是「抬本侧」的语义；
/// - `norm-dn6`：归一化 −6 dB，覆盖只衰减不提升 + alpha 钳 0.5 的平滑起步；
/// - `bands31`：31 段走指数间距（不是 10 段的固定频率表），覆盖另一条建表分支；
/// - `level2` / `level4` / `level4-boost`：音量均衡控制量 0–4；只有配合 20 秒弱信号
///   长用例才会走到 quiet boost（见 `render_quiet_long`），1 秒输入只覆盖稳态。
const EQ_CASES: &[EqCase] = &[
    EqCase {
        name: "flat",
        bands: 10,
        settings: &[],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "boost-1k",
        bands: 10,
        settings: &[(5, 1000.0, 6.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "cut-60",
        bands: 10,
        settings: &[(0, 60.0, -12.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "multi",
        bands: 10,
        settings: &[(0, 60.0, 6.0), (5, 1000.0, -9.0), (9, 12000.0, 3.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "b0-60",
        bands: 10,
        settings: &[(0, 60.0, 6.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "b5-cut9",
        bands: 10,
        settings: &[(5, 1000.0, -9.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "b9-12k",
        bands: 10,
        settings: &[(9, 12000.0, 3.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "q-mult",
        bands: 10,
        settings: &[(5, 1000.0, 6.0)],
        q_multiplier: 1.5,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "gain-up6",
        bands: 10,
        settings: &[(5, 1000.0, 3.0)],
        q_multiplier: 1.0,
        master_gain_db: 6.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "gain-dn6",
        bands: 10,
        settings: &[(0, 60.0, 4.0)],
        q_multiplier: 1.0,
        master_gain_db: -6.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "bal-right",
        bands: 10,
        settings: &[],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 9.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "bal-left",
        bands: 10,
        settings: &[],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: -9.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "norm-dn6",
        bands: 10,
        settings: &[(5, 1000.0, 2.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: -6.0,
        leveling: 0.0,
    },
    EqCase {
        name: "bands31",
        bands: 31,
        settings: &[(15, 1000.0, 15.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 0.0,
    },
    EqCase {
        name: "level2",
        bands: 10,
        settings: &[],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 2.0,
    },
    EqCase {
        name: "level4",
        bands: 10,
        settings: &[],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 4.0,
    },
    EqCase {
        name: "level4-boost",
        bands: 10,
        settings: &[(5, 1000.0, 6.0)],
        q_multiplier: 1.0,
        master_gain_db: 0.0,
        balance_db: 0.0,
        normalization_db: 0.0,
        leveling: 4.0,
    },
];

/// 跑 EQ 模块级对拍；任何用例超过残差门限就返回错误。
pub fn run(root: &Path) -> anyhow::Result<()> {
    let reference = ensure_reference(root)?;
    let work = root.join("target/parity/stage-eq");
    std::fs::create_dir_all(&work).with_context(|| format!("创建 {}", work.display()))?;

    let mut worst = f64::NEG_INFINITY;
    let mut failures = Vec::new();

    // 素材先落盘再回读：参考与 Rust 两侧必须吃同一份量化后的样本（见模块文档）。
    // 每个用例的顺序固定为「参考 → 读回 → Rust」，失败时可以先看 `ref-*.wav` 判断谁离谱。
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

    // 音量均衡的「安静提升」要连续 10 秒安静 + 2 秒斜坡才启动，
    // 1 秒的输入永远走不到那条路径，单独喂一段 20 秒的弱信号。
    let long_input = work.join("in-quiet-20s.wav");
    write_wav(&long_input, &render_quiet_long(), RATE, CHANNELS)?;
    let long_samples = read_wav(&long_input)?;
    for case in EQ_CASES.iter().filter(|case| case.leveling > 0.0) {
        let expected = work.join(format!("ref-{}__quiet-20s.wav", case.name));
        run_stage(&reference, &long_input, &expected, case)?;
        let reference_out = read_wav(&expected)?;
        let rust_out = run_rust(case, &long_samples)?;

        ensure!(
            reference_out.len() == rust_out.len(),
            "{} / quiet-20s：长度不一致（参考 {}，Rust {}）",
            case.name,
            reference_out.len(),
            rust_out.len()
        );

        let (rms_diff, max_diff) = difference(&reference_out, &rust_out);
        let residual_db = residual(rms_diff, &reference_out);
        worst = worst.max(residual_db);
        println!(
            "stage-eq: {:<12} {:<9} peak_diff={max_diff:.3e} residual={residual_db:.1} dBFS",
            case.name, "quiet-20s"
        );
        if residual_db > MAX_RESIDUAL_DB {
            failures.push(format!(
                "{}/quiet-20s residual {residual_db:.1} dBFS",
                case.name
            ));
        }
    }

    if failures.is_empty() {
        println!(
            "stage-eq: 全部 {} 个用例残差 ≤ {MAX_RESIDUAL_DB} dBFS",
            EQ_CASES.len() * INPUTS.len()
                + EQ_CASES.iter().filter(|case| case.leveling > 0.0).count()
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

/// 20 秒、0.02 幅度、440 Hz：足够安静（RMS < 0.035）但仍有可听峰值，
/// 用来触发音量均衡的 quiet boost 分支。
fn render_quiet_long() -> Vec<f32> {
    let frames = RATE as usize * 20;
    let mut data = Vec::with_capacity(frames * usize::from(CHANNELS));
    for frame in 0..frames {
        let t = frame as f64 / f64::from(RATE);
        let sample = 0.02 * (std::f64::consts::TAU * 440.0 * t).sin();
        for _ in 0..CHANNELS {
            #[allow(clippy::cast_possible_truncation)]
            data.push(sample as f32);
        }
    }
    data
}

/// 让 `dfx-ref` 跑一组 EQ 参数。
///
/// `--eq-band` 的文本格式是 `段号=频率:增益`，段号 0 基；用例里没写的段不下发，
/// 参考就保留该段的默认频率与 0 dB。`--bands` 必须先给：段参数作用于已存在的滤波器
/// 数组（`bands31` 用例就是靠这个先扩到 31 段再设第 15 段）。
/// 所有浮点参数都用 `to_string()` 下发，没有精度损失的顾虑，因为参考侧也解析成 f32。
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
        .arg(case.normalization_db.to_string())
        .arg("--leveling")
        .arg(case.leveling.to_string());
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

/// 在 Rust 侧按同一组参数构造 EQ 并处理输入。
///
/// 段频率/增益用 `ensure!` 包住返回值：setter 返回 false 说明用例里的段号超出了
/// `bands`，属于夹具错误，不能静默跳过（跳过会让该用例「少测一段」还显示通过）。
fn run_rust(case: &EqCase, samples: &[f32]) -> anyhow::Result<Vec<f32>> {
    let mut eq = GraphicEq::new(case.bands, RATE as f32);
    eq.set_q_multiplier(case.q_multiplier);
    eq.set_master_gain_db(case.master_gain_db);
    eq.set_balance_db(case.balance_db);
    eq.set_normalization_db(case.normalization_db);
    eq.set_volume_leveling(case.leveling);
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

/// 残差（dBFS）= `20*log10(rms(参考−Rust) / rms(参考))`。
///
/// 用**参考输出**的 RMS 当分母而不是满刻度或 Rust 输出的 RMS：分母跟着素材走
/// （脉冲 / 正弦 / 噪声），同一条门限才能适用于所有用例；用满刻度当分母会让安静的
/// 素材看起来「很安全」，实际已经错得离谱。恰好逐位相同时返回 `NEG_INFINITY`，
/// 打印成 `-inf dBFS`，一眼就能和「勉强过线」区分开。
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
