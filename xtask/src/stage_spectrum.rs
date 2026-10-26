// SPDX-License-Identifier: AGPL-3.0-or-later
//! 模块级对拍：Rust `Spectrum` 对 C++ 参考的 `dfx-ref --stage spectrum`.
//!
//! 参考侧每处理 256 帧就吐一行 `block,v0,...,v9`；这边用同样的分块喂
//! `Spectrum::process`，逐块比较 10 个频段值。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail, ensure};
use voxficere_dsp::{NUM_BANDS, Spectrum};

use crate::parity::{CHANNELS, RATE, ensure_reference, read_wav};

const BLOCK_FRAMES: usize = 256;

/// 参考侧与 Rust 侧的频段值允许的最大差（0..1 标度）。
const MAX_ABS_DIFF: f32 = 1.0e-6;

struct SpectrumCase {
    name: &'static str,
    sensitivity: f32,
    time_constant: f32,
    delay: f32,
}

const CASES: &[SpectrumCase] = &[
    // 上游默认：灵敏度 1.0、时间常数 10 秒、不延迟。
    SpectrumCase {
        name: "default",
        sensitivity: 1.0,
        time_constant: 10.0,
        delay: 0.0,
    },
    SpectrumCase {
        name: "tc-1",
        sensitivity: 1.0,
        time_constant: 1.0,
        delay: 0.0,
    },
    SpectrumCase {
        name: "sens-05",
        sensitivity: 0.5,
        time_constant: 10.0,
        delay: 0.0,
    },
    SpectrumCase {
        name: "delay-02",
        sensitivity: 1.0,
        time_constant: 10.0,
        delay: 0.2,
    },
];

pub fn run(root: &Path) -> anyhow::Result<()> {
    let reference = ensure_reference(root)?;
    let work = root.join("target/parity/stage-spectrum");
    fs::create_dir_all(&work).with_context(|| format!("创建 {}", work.display()))?;

    let inputs = prepare_inputs(root, &work)?;
    for (name, wav) in &inputs {
        let samples = read_wav(wav)?;
        let frames = samples.len() / usize::from(CHANNELS);
        ensure!(frames > 0, "{} 是空文件", wav.display());

        for case in CASES {
            let out = work.join(format!("ref-{}-{}.txt", case.name, name));
            run_reference(&reference, wav, &out, case)?;
            let expected = read_values(&out)?;

            let actual = run_rust(&samples, frames, case)?;
            ensure!(
                expected.len() == actual.len(),
                "{} / {}: 块数不一致，参考 {} 块，Rust {} 块",
                name,
                case.name,
                expected.len(),
                actual.len()
            );

            let mut worst = 0.0_f32;
            for (block, (left, right)) in expected.iter().zip(actual.iter()).enumerate() {
                for band in 0..NUM_BANDS {
                    let diff = (left[band] - right[band]).abs();
                    if diff > worst {
                        worst = diff;
                    }
                    if diff > MAX_ABS_DIFF {
                        bail!(
                            "{} / {}: 第 {block} 块频段 {band} 差 {diff}（参考 {}，Rust {}）",
                            name,
                            case.name,
                            left[band],
                            right[band]
                        );
                    }
                }
            }
            println!(
                "  {:<10} {:<10} {:>5} 块 最大差 {:.3e}",
                name,
                case.name,
                expected.len(),
                worst
            );
        }
    }

    println!("stage-spectrum: 全部用例与参考一致（最大差 < {MAX_ABS_DIFF:.1e}）");
    Ok(())
}

fn run_reference(
    reference: &Path,
    wav: &Path,
    out: &Path,
    case: &SpectrumCase,
) -> anyhow::Result<()> {
    let status = Command::new(reference)
        .arg("--stage")
        .arg("spectrum")
        .arg("--in")
        .arg(wav)
        .arg("--spectrum-out")
        .arg(out)
        .arg("--spectrum-sensitivity")
        .arg(case.sensitivity.to_string())
        .arg("--spectrum-time-constant")
        .arg(case.time_constant.to_string())
        .arg("--spectrum-delay")
        .arg(case.delay.to_string())
        .status()
        .with_context(|| "启动 dfx-ref 失败")?;
    ensure!(status.success(), "dfx-ref --stage spectrum 退出码 {status}");
    Ok(())
}

fn read_values(path: &Path) -> anyhow::Result<Vec<[f32; NUM_BANDS]>> {
    let text = fs::read_to_string(path).with_context(|| format!("读取 {}", path.display()))?;
    let mut blocks = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split(',');
        let _index = fields.next();
        let mut values = [0.0_f32; NUM_BANDS];
        for (band, field) in fields.enumerate() {
            ensure!(band < NUM_BANDS, "第 {} 行字段太多", blocks.len());
            let parsed: f64 = field
                .parse()
                .with_context(|| format!("第 {} 行第 {band} 段不是数字", blocks.len()))?;
            values[band] = parsed as f32;
        }
        blocks.push(values);
    }
    ensure!(!blocks.is_empty(), "{} 里没有数据", path.display());
    Ok(blocks)
}

fn run_rust(
    samples: &[f32],
    frames: usize,
    case: &SpectrumCase,
) -> anyhow::Result<Vec<[f32; NUM_BANDS]>> {
    let channels = usize::from(CHANNELS);
    let mut spectrum = Spectrum::new(0.040, case.delay);
    ensure!(
        spectrum.set_sensitivity(case.sensitivity),
        "set_sensitivity({}) 失败",
        case.sensitivity
    );
    ensure!(
        spectrum.set_time_constant(case.time_constant),
        "set_time_constant({}) 失败",
        case.time_constant
    );

    let mut blocks = Vec::new();
    let mut offset = 0;
    while offset < frames {
        let count = BLOCK_FRAMES.min(frames - offset);
        let start = offset * channels;
        let end = start + count * channels;
        ensure!(
            spectrum.process(
                &samples[start..end],
                count,
                CHANNELS as usize,
                RATE as f32,
                true,
            ),
            "process 失败"
        );
        let mut values = [0.0_f32; NUM_BANDS];
        for (band, value) in spectrum.band_values().iter().enumerate() {
            values[band] = *value;
        }
        blocks.push(values);
        offset += count;
    }
    Ok(blocks)
}

/// 夹具输入：复用对拍里已有的素材，再加两条更轻的正弦（1e-3、1e-5），
/// 用来覆盖「没有顶到 1.0」的平滑区间。
fn prepare_inputs(root: &Path, work: &Path) -> anyhow::Result<Vec<(&'static str, PathBuf)>> {
    let parity = root.join("target/parity");
    let mut inputs: Vec<(&'static str, PathBuf)> = Vec::new();
    for name in ["sine-440", "sine-80", "multi", "noise"] {
        let path = parity.join(format!("in-{name}.wav"));
        ensure!(path.exists(), "缺少对拍素材 {}", path.display());
        inputs.push((name, path));
    }
    for (name, amplitude) in [("quiet", 1.0e-3_f32), ("tiny", 1.0e-5_f32)] {
        let path = work.join(format!("in-{name}.wav"));
        write_sine_pcm16(&path, amplitude, 440.0_f32)?;
        inputs.push((name, path));
    }
    Ok(inputs)
}

/// 写 1 秒、48 kHz、双声道的 16 位 PCM 正弦。
fn write_sine_pcm16(path: &Path, amplitude: f32, frequency: f32) -> anyhow::Result<()> {
    let channels = usize::from(CHANNELS);
    let frames = RATE as usize;
    let mut data = Vec::with_capacity(frames * channels * 2);
    for frame in 0..frames {
        let phase = std::f32::consts::TAU * frequency * frame as f32 / RATE as f32;
        let sample = (amplitude * phase.sin() * 32767.0) as i32;
        let sample = sample.clamp(-32768, 32767) as i16;
        for _ in 0..channels {
            data.extend_from_slice(&sample.to_le_bytes());
        }
    }
    let mut bytes = Vec::with_capacity(44 + data.len());
    let data_len = u32::try_from(data.len())?;
    let riff_len = 36 + data_len;
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&riff_len.to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&(channels as u16).to_le_bytes());
    bytes.extend_from_slice(&RATE.to_le_bytes());
    let byte_rate = RATE * channels as u32 * 2;
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&((channels * 2) as u16).to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    bytes.extend_from_slice(&data);
    fs::write(path, bytes).with_context(|| format!("写入 {}", path.display()))?;
    Ok(())
}
