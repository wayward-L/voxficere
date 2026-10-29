// SPDX-License-Identifier: AGPL-3.0-or-later
//! 链级对拍：Rust `Play` 对 C++ 参考的 `dfx-ref --stage play`。
//!
//! # 为什么必须有一条「链级」对拍
//!
//! DFX 在 DSP 里只注册**一个**处理函数 `ply0`（= `Play32.c`），它不是一个效果，而是把
//! 积木串成固定顺序：`bypass → 人声消除（默认关）→ Aural → Lex → Wide → bass biquad →
//! headphone(Dly8) → Maximizer（永远执行）`。子模块单独对拍只能证明每块对，证明不了
//! 「拼起来以后参数区/状态偏移/执行顺序也对」——比如 Lex 的 roomsize 变了必须重建布局、
//! 子模块的 wet/dry 会被 Play 覆盖，这类错误只有链级对拍能抓到。
//!
//! 判据同 `docs/parity-plan.md`：残差 ≤ −120 dBFS。8 种链配置 × 4 种输入 = 32 组。
//!
//! # 两个「参考侧固定值」的由来
//!
//! - headphone 用的 `Dly8` 在参考里被固定成 wet/dry = 0.5/0.5；
//! - `Maximizer` 固定成 wet 1.0 / dry 0.0，且**永远执行**（UI 关掉 dynamic boost 是把
//!   `target_level` 设成单位增益语义，不是跳过这一级）。
//!
//! 所以 `run_rust` 在设完用例参数后还要再写这两个值；不写就会和参考差一大截。
//!
//! # 用例覆盖
//!
//! `all-on` / `fidelity-heavy`（只 Aural，drive 3.2 进饱和区）/ `ambience-only`（只 Lex，
//! 非默认 roomsize/decay/lat6）/ `surround-only`（只 Wide，intensity 1.0）/
//! `bass-only`（只 bass biquad，系数 b1 为负）/ `headphone`（Aural + Dly8 组合）/
//! `all-off`（全关，只剩 Maximizer，验证链条的「空转」路径）/
//! `bypass`（参考直接返回，Rust 侧也直接返回输入，见 `run_rust` 末尾的分支）。
//!
//! 输入沿用四种：440 Hz / 脉冲 / 多音 / 噪声。脉冲对顺序敏感（延迟线错一位就全错），
//! 多音与噪声覆盖互调与宽带，440 Hz 是「有没有声音」的基线。

use std::path::Path;
use std::process::Command;

use anyhow::{Context, bail, ensure};
use voxficere_dsp::{BassCoefficients, Play};

use crate::parity::{CHANNELS, RATE, ensure_reference, read_wav, write_wav};

const CHANNELS_USIZE: usize = CHANNELS as usize;
const SECONDS: usize = 1;

/// 允许的最大残差（dBFS，相对参考输出的 RMS）。
const MAX_RESIDUAL_DB: f64 = -120.0;

struct PlayCase {
    name: &'static str,
    /// 打开的模块：aural / lex / wide / bass / headphone
    flags: &'static [&'static str],
    bypass: bool,
    /// (drive, odd, even)
    aural: (f32, f32, f32),
    /// (roomsize, decay, lat6)
    lex: (f32, f32, f32),
    wide: f32,
    /// (b0, b1, b2, a2)
    bass: (f32, f32, f32, f32),
    max_target: f32,
    wet: f32,
    dry: f32,
}

/// 上游 `Play32.c` 在 `dspsXxxInit` 之后**覆盖**进子模块的默认参数（不是各子模块
/// 自己的 init 值）。Rust 侧 `Play::new` 必须照抄这组数，否则「Fidelity 一开就出声」
/// 会变成「一开就静音」——这个差异 `stage-play` 抓不到（harness 显式设了子模块 wet/dry），
/// 只有 `cargo xtask e2e` 真跑链路才暴露（`docs/parity-plan.md` 末尾有记录）。
const DEFAULT_AURAL: (f32, f32, f32) = (1.769_93, 1.5, 0.0);
const DEFAULT_LEX: (f32, f32, f32) = (1.0, 0.565_664, 0.5);
const DEFAULT_WIDE: f32 = 0.354_331;
const DEFAULT_TARGET: f32 = 0.32;

const CASES: &[PlayCase] = &[
    PlayCase {
        name: "all-on",
        flags: &["aural", "lex", "wide"],
        bypass: false,
        aural: DEFAULT_AURAL,
        lex: DEFAULT_LEX,
        wide: DEFAULT_WIDE,
        bass: (1.0, 0.0, 0.0, 0.0),
        max_target: DEFAULT_TARGET,
        wet: 1.0,
        dry: 0.0,
    },
    PlayCase {
        name: "fidelity-heavy",
        flags: &["aural"],
        bypass: false,
        aural: (3.2, 1.5, 0.2),
        lex: DEFAULT_LEX,
        wide: DEFAULT_WIDE,
        bass: (1.0, 0.0, 0.0, 0.0),
        max_target: DEFAULT_TARGET,
        wet: 1.0,
        dry: 0.0,
    },
    PlayCase {
        name: "ambience-only",
        flags: &["lex"],
        bypass: false,
        aural: DEFAULT_AURAL,
        lex: (1.3, 0.8, 0.4),
        wide: DEFAULT_WIDE,
        bass: (1.0, 0.0, 0.0, 0.0),
        max_target: DEFAULT_TARGET,
        wet: 0.7,
        dry: 0.3,
    },
    PlayCase {
        name: "surround-only",
        flags: &["wide"],
        bypass: false,
        aural: DEFAULT_AURAL,
        lex: DEFAULT_LEX,
        wide: 1.0,
        bass: (1.0, 0.0, 0.0, 0.0),
        max_target: DEFAULT_TARGET,
        wet: 1.0,
        dry: 0.0,
    },
    PlayCase {
        name: "bass-only",
        flags: &["bass"],
        bypass: false,
        aural: DEFAULT_AURAL,
        lex: DEFAULT_LEX,
        wide: DEFAULT_WIDE,
        bass: (1.4, -0.3, 0.25, 0.1),
        max_target: DEFAULT_TARGET,
        wet: 1.0,
        dry: 0.0,
    },
    PlayCase {
        name: "headphone",
        flags: &["aural", "headphone"],
        bypass: false,
        aural: DEFAULT_AURAL,
        lex: DEFAULT_LEX,
        wide: DEFAULT_WIDE,
        bass: (1.0, 0.0, 0.0, 0.0),
        max_target: DEFAULT_TARGET,
        wet: 1.0,
        dry: 0.0,
    },
    PlayCase {
        name: "all-off",
        flags: &[],
        bypass: false,
        aural: DEFAULT_AURAL,
        lex: DEFAULT_LEX,
        wide: DEFAULT_WIDE,
        bass: (1.0, 0.0, 0.0, 0.0),
        max_target: DEFAULT_TARGET,
        wet: 1.0,
        dry: 0.0,
    },
    PlayCase {
        name: "bypass",
        flags: &["aural", "lex", "wide"],
        bypass: true,
        aural: DEFAULT_AURAL,
        lex: DEFAULT_LEX,
        wide: DEFAULT_WIDE,
        bass: (1.0, 0.0, 0.0, 0.0),
        max_target: DEFAULT_TARGET,
        wet: 1.0,
        dry: 0.0,
    },
];

fn frames() -> usize {
    RATE as usize * SECONDS
}

fn stereo<F, G>(left: F, right: G) -> Vec<f32>
where
    F: Fn(f32) -> f32,
    G: Fn(f32) -> f32,
{
    let total = frames();
    let mut out = Vec::with_capacity(total * CHANNELS_USIZE);
    for index in 0..total {
        let t = index as f32 / RATE as f32;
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

/// 输入渲染函数：帧数 → 交错立体声样本。
type Render = fn(usize) -> Vec<f32>;

const INPUTS: &[(&str, Render)] = &[
    ("sine-440", sine440),
    ("impulse", impulse),
    ("multi", multi),
    ("noise", noise),
];

/// 让 `dfx-ref` 跑一条完整播放链（`--stage play`，即 `ply0`）。
///
/// `--play-wet/--play-dry` 是**整条链**的干湿，子模块各自的 wet/dry 另算，两者混了
/// 会得到「听感差不多、残差 −20 dBFS」的结果——这正是链级对拍最难排查的一类错误。
fn run_stage(reference: &Path, input: &Path, output: &Path, case: &PlayCase) -> anyhow::Result<()> {
    let mut command = Command::new(reference);
    command
        .arg("--stage")
        .arg("play")
        .arg("--float")
        .arg("--in")
        .arg(input)
        .arg("--out")
        .arg(output)
        .arg("--play-wet")
        .arg(format!("{}", case.wet))
        .arg("--play-dry")
        .arg(format!("{}", case.dry))
        .arg("--play-aural")
        .arg(format!(
            "{},{},{}",
            case.aural.0, case.aural.1, case.aural.2
        ))
        .arg("--play-lex")
        .arg(format!("{},{},{}", case.lex.0, case.lex.1, case.lex.2))
        .arg("--play-wide")
        .arg(format!("{}", case.wide))
        .arg("--play-bass")
        .arg(format!(
            "{},{},{},{}",
            case.bass.0, case.bass.1, case.bass.2, case.bass.3
        ))
        .arg("--play-max")
        .arg(format!("{}", case.max_target));

    if case.flags.is_empty() {
        command.arg("--play-flags").arg("none");
    } else {
        command.arg("--play-flags").arg(case.flags.join(","));
    }
    if case.bypass {
        command.arg("--play-bypass");
    }

    let status = command
        .status()
        .with_context(|| format!("运行 {}", reference.display()))?;
    ensure!(status.success(), "dfx-ref 退出码 {:?}", status.code());
    Ok(())
}

/// 在 Rust 侧搭出同一条链并处理输入。
///
/// `bypass` 分支直接返回输入（对应参考 `ply0` 开头就返回），不构造任何子模块状态——
/// 这样连「bypass 时仍然跑了 Maximizer」这类低级错误也能被这一组用例抓住。
fn run_rust(case: &PlayCase, samples: &[f32], channels: usize) -> anyhow::Result<Vec<f32>> {
    let mut play = Play::new(RATE as f32);
    play.set_stereo_input(channels == 2);

    play.set_aural_on(case.flags.contains(&"aural"));
    play.set_lex_on(case.flags.contains(&"lex"));
    play.set_wide_on(case.flags.contains(&"wide"));
    play.set_bass_on(case.flags.contains(&"bass"));
    play.set_headphone_on(case.flags.contains(&"headphone"));

    play.aural_mut().set_drive(case.aural.0);
    play.aural_mut().set_odd(case.aural.1);
    play.aural_mut().set_even(case.aural.2);
    play.aural_mut().set_wet_gain(case.wet);
    play.aural_mut().set_dry_gain(case.dry);

    play.lex_mut().set_roomsize(case.lex.0);
    play.lex_mut().set_decay(case.lex.1);
    play.lex_mut().set_lat6_coeff(case.lex.2);
    play.lex_mut().set_wet_gain(case.wet);
    play.lex_mut().set_dry_gain(case.dry);

    play.wide_mut().set_intensity(case.wide);

    play.set_bass(BassCoefficients {
        b0: case.bass.0,
        b1: case.bass.1,
        b2: case.bass.2,
        a2: case.bass.3,
    });

    // 参考侧把耳机用的 Dly8 固定成 0.5/0.5，Maximizer 固定成 1.0/0.0——这两处是
    // `Play32.c` 里写死的，不随用例的 wet/dry 走，所以必须在这里单独覆盖；
    // 漏掉任何一处都会和参考差出可听的量，而不是 1 ULP 级别。
    play.dly8_mut().set_wet_dry(0.5, 0.5);
    play.maximizer_mut().set_wet_gain(1.0);
    play.maximizer_mut().set_dry_gain(0.0);
    play.maximizer_mut().set_target_level(case.max_target);

    if case.bypass {
        // 参考在 bypass 时直接返回，等价于把整条链都"不处理"。
        return Ok(samples.to_vec());
    }

    let mut buffer = samples.to_vec();
    let count = buffer.len() / channels;
    ensure!(
        play.process(&mut buffer, count, channels),
        "Play::process 返回 false"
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

/// 跑链级对拍：8 种链配置 × 4 种素材 = 32 组。
///
/// 这是最后一层防线：子模块都对、但「拼起来不对」（顺序、状态偏移、wet/dry 被覆盖）
/// 只会在这里暴露。失败时先看 `bypass` 与 `all-off` 两组——它们是链的边界条件，
/// 边界错说明问题在 `Play` 本身，而不是某个效果。
pub fn run(root: &Path) -> anyhow::Result<()> {
    let reference = ensure_reference(root)?;
    let work = root.join("target/parity/stage-play");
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
                "stage-play: {:<15} {:<10} max|Δ|={max_diff:.3e} 残差={db:.1} dBFS",
                case.name, name
            );
            if db > MAX_RESIDUAL_DB {
                failures.push(format!("{} / {name}: {db:.1} dBFS", case.name));
            }
        }
    }

    if !failures.is_empty() {
        bail!(
            "stage-play: {} 个用例残差超过 {MAX_RESIDUAL_DB} dBFS\n  {}",
            failures.len(),
            failures.join("\n  ")
        );
    }
    println!(
        "stage-play: 全部 {} 个用例残差 ≤ {MAX_RESIDUAL_DB} dBFS（最差 {worst:.1}）",
        CASES.len() * INPUTS.len()
    );
    Ok(())
}
