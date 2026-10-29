// SPDX-License-Identifier: AGPL-3.0-or-later
//! 模块级对拍：Rust `Lex` 对 C++ 参考的 `dfx-ref --stage lex`。
//!
//! 判据同 `docs/parity-plan.md`：浮点化模块残差 ≤ −120 dBFS。混响是最容易「听起来对但
//! 逐样本全错」的一块：一条延迟线差 1 个样本（比如 roomsize 的 double 常量被提前截成
//! float），整张晶格网络就错位，残差会从 −inf 掉到 −24 dBFS。
//!
//! # 为什么只对拍立体声
//!
//! 参考 harness 按立体声交错传缓冲，而非立体声分支会改变缓冲步进（`dutio.h` 里
//! `in1 = in2 = 单声道样本`、只写回一个 float），这属于 harness 语义差异，
//! 不是 Lex 本身的差异。单声道语义由 `crates/dsp/src/lex.rs` 的单元测试守住。
//! 因此 `run_stage` 里才有那句 `debug_assert!(case.stereo)`：结构体留着 `stereo` 字段
//! 是为了把「当前只支持立体声」写进类型而不是靠口头约定。
//!
//! # 用例矩阵（5 设置 × 4 输入 = 20 组）
//!
//! - `default`：上游默认值（全不 set）；
//! - `dry-only`：wet=0、dry=1，混响网络仍在跑但输出应等于输入；
//! - `small-room` / `big-room`：roomsize 会触发整块 layout 重建，是最危险的分支；
//! - `bright`：前延迟 64 + 带宽/阻尼同时改，覆盖前延迟与阻尼路径。
//!
//! 输入里特意加了 `impulse`：单脉冲之后的混响尾巴每个样本都要对上，是发现
//! 「延迟线错位 1 个样本」最灵敏的素材；其余三种（正弦/多音/噪声）负责稳态与宽带。

use std::path::Path;
use std::process::Command;

use anyhow::{Context, bail, ensure};
use voxficere_dsp::Lex;

use crate::parity::{CHANNELS, RATE, ensure_reference, read_wav, write_wav};

const CHANNELS_USIZE: usize = CHANNELS as usize;

/// 允许的最大残差（dBFS，相对参考输出的 RMS）。
const MAX_RESIDUAL_DB: f64 = -120.0;

/// 一组 Lex 参数。负数 / `-1` 表示「不设置、保留上游默认值」——这是刻意的：
/// 只有真正走默认值的用例才能守住 init/rebuild 里的默认值没被改错。
struct LexCase {
    name: &'static str,
    /// 房间大小（会触发整块环形内存 layout 重建，最危险的分支）。
    roomsize: f32,
    /// 衰减。
    decay: f32,
    /// 晶格 5（`lat5_coeff`）系数。
    lat5: f32,
    /// 一阶带宽低通系数。
    bandwidth: f32,
    /// 阻尼系数。
    damping: f32,
    /// 前延迟（样本数）：> 0 才传给参考，`-1` = 不设。
    pre_delay: i32,
    /// 湿声增益：和 Aural 不同，这里总是显式设置，因为 dry-only 用例要靠它归零。
    wet: f32,
    /// 干声增益。
    dry: f32,
    /// 当前只对拍立体声（见模块文档），字段留着是为了让「只支持立体声」写进类型。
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

/// 让 `dfx-ref` 跑一组 Lex 参数。
///
/// 约定：五个连续参数（`roomsize`/`decay`/`lat5`/`bandwidth`/`damping`）为负表示
/// 「不下发」，参考保留 init 默认值；`pre_delay` 用 `-1` 表示不设；wet/dry 总是下发，
/// 因为 dry-only 用例要把湿声真的归零。立体声开关跟着 `case.stereo` 走。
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
    // 立体声是当前唯一的对拍形态（见模块文档）：单声道会让参考侧改缓冲步进，
    // 那属于 harness 语义差异而不是 Lex 的差异。真要加单声道用例，得先改参考侧。
    debug_assert!(case.stereo);
    let status = command
        .status()
        .with_context(|| format!("运行 {}", reference.display()))?;
    ensure!(status.success(), "dfx-ref 退出码 {:?}", status.code());
    Ok(())
}

/// 在 Rust 侧重放同一组参数。
///
/// Lex 的 `set_roomsize` 会重建内部延迟线（重新分配 + 清零），必须全部设完再
/// `process`；中途改 roomsize 在参考里同样是「重建」，但重建时机不同会让混响尾音
/// 对不上——这也是 `roomsize` 用例最值得盯的原因。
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

/// 跑 Lex 模块级对拍：5 种设置 × 4 种素材 = 20 组（全部立体声）。
///
/// 每个用例都先写盘再回读：Lex 的混响尾音很长，输入量化误差会被反馈放大，
/// 两侧各用自己那份「近似相同」的输入时残差会莫名其妙地波动，看起来像实现错了。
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
