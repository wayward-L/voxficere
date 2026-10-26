// SPDX-License-Identifier: AGPL-3.0-or-later
//! 效果值映射表的对拍：`dfx-ref --dump-qnt` 与 `crates/dsp/src/mapping.rs`。
//!
//! 参考侧把 `dfxpQnt.cpp` 里的五张静态表（MIDI 0–127 → DSP 参数）逐项打印，
//! 这里用 Rust 侧同参数重建后逐项比较。任何一张表对不上都说明量化曲线写错了。

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use voxficere_dsp::EffectQuantizers;
use voxficere_dsp::mapping::BassBoostTable;

/// 允许的最大绝对误差。表值本身是 float，理论上应当逐位相同。
const MAX_ABS_DIFF: f32 = 1e-7;

/// 一个表名 + MIDI 值 + 参考值。
struct Row {
    table: String,
    midi: i32,
    value: f32,
}

/// 跑一遍对拍；返回错误信息表示失败。
pub fn run(root: &Path) -> Result<()> {
    let reference = crate::parity::ensure_reference(root)?;
    let out = root.join("target/parity/qnt.csv");
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).context("创建 target/parity 失败")?;
    }

    let status = Command::new(&reference)
        .arg("--dump-qnt")
        .arg(&out)
        .status()
        .context("启动 dfx-ref 失败")?;
    if !status.success() {
        bail!("dfx-ref --dump-qnt 失败");
    }

    let text = std::fs::read_to_string(&out).context("读取 qnt.csv 失败")?;
    let rows = parse(&text)?;
    let quantizers = EffectQuantizers::new();

    let mut failures = Vec::new();
    let mut checked = 0usize;
    for row in rows {
        let rust_value = match table_value(&quantizers, &row.table, row.midi) {
            Some(value) => value,
            None => {
                failures.push(format!("未知表或越界: {} @ {}", row.table, row.midi));
                continue;
            }
        };
        let diff = (rust_value - row.value).abs();
        checked += 1;
        if diff > MAX_ABS_DIFF {
            failures.push(format!(
                "{} @ midi {}: 参考 {:.9} / Rust {:.9}（差 {:.3e}）",
                row.table, row.midi, row.value, rust_value, diff
            ));
        }
    }

    if checked == 0 {
        bail!("参考输出为空");
    }
    if !failures.is_empty() {
        let preview: Vec<String> = failures.iter().take(10).cloned().collect();
        bail!(
            "映射表对拍失败（{}/{} 项超差）:\n{}",
            failures.len(),
            checked,
            preview.join("\n")
        );
    }

    println!("stage-mapping: {checked} 个表项全部一致（最大误差 < {MAX_ABS_DIFF:e}）");

    run_bass(&reference, root)?;
    Ok(())
}

fn parse(text: &str) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split(',');
        let table = parts.next().context("缺少表名")?;
        let midi = parts
            .next()
            .context("缺少 MIDI 值")?
            .parse::<i32>()
            .context("MIDI 值非法")?;
        let value = parts
            .next()
            .context("缺少表值")?
            .parse::<f32>()
            .context("表值非法")?;
        rows.push(Row {
            table: table.to_string(),
            midi,
            value,
        });
    }
    Ok(rows)
}

fn table_value(quantizers: &EffectQuantizers, table: &str, midi: i32) -> Option<f32> {
    let handle = match table {
        "fidelity" => &quantizers.fidelity,
        "ambience" => &quantizers.ambience,
        "dynamic_boost" => &quantizers.dynamic_boost,
        "spaciousness" => &quantizers.spaciousness,
        "room_size" => &quantizers.room_size,
        _ => return None,
    };
    handle.calc(midi)
}

/// bass boost 表：MIDI 0..=127 × (b0,b1,b2,a1,a2,on)。
fn run_bass(reference: &Path, root: &Path) -> Result<()> {
    let out_dir = root.join("target/parity");
    std::fs::create_dir_all(&out_dir).context("创建 target/parity 失败")?;

    let mut checked = 0_usize;
    let mut failures: Vec<String> = Vec::new();

    for rate in [44_100_u32, 48_000_u32] {
        let path = out_dir.join(format!("bass-{rate}.csv"));
        let status = Command::new(reference)
            .arg("--dump-bass")
            .arg(&path)
            .arg("--rate")
            .arg(rate.to_string())
            .status()
            .context("启动 dfx-ref 失败")?;
        if !status.success() {
            bail!("dfx-ref --dump-bass 失败（{rate} Hz）");
        }

        let text = std::fs::read_to_string(&path).context("读取 bass csv 失败")?;
        let table = BassBoostTable::new(rate as f32);
        if table.len() != 128 {
            bail!("bass boost 表长 {} 与上游 128 不符", table.len());
        }

        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split(',');
            let midi: i32 = parts
                .next()
                .context("缺少 MIDI")?
                .parse()
                .context("MIDI 非法")?;
            let mut values = [0.0_f32; 5];
            for (slot, value) in values.iter_mut().zip(parts.by_ref()) {
                *slot = value.parse().context("系数非法")?;
            }
            let on_ref: i32 = parts
                .next()
                .context("缺少 on 标记")?
                .parse()
                .context("on 非法")?;

            let ours = table
                .calc(midi)
                .with_context(|| format!("bass boost 表缺 MIDI {midi}"))?;
            let expected = [
                (ours.b0, values[0]),
                (ours.b1, values[1]),
                (ours.b2, values[2]),
                (ours.a1, values[3]),
                (ours.a2, values[4]),
            ];
            for (index, (mine, theirs)) in expected.iter().enumerate() {
                checked += 1;
                if (mine - theirs).abs() > 1e-6 {
                    failures.push(format!(
                        "bass @ {rate} Hz midi {midi} 系数 {index}: 参考 {theirs:.9} / Rust {mine:.9}"
                    ));
                }
            }
            checked += 1;
            if (on_ref != 0) != ours.on {
                failures.push(format!(
                    "bass @ {rate} Hz midi {midi}: on 标记不一致（参考 {on_ref} / Rust {}）",
                    ours.on as i32
                ));
            }
        }
    }

    if !failures.is_empty() {
        let preview: Vec<String> = failures.iter().take(10).cloned().collect();
        bail!(
            "bass boost 表对拍失败（{}/{} 项超差）:\n{}",
            failures.len(),
            checked,
            preview.join("\n")
        );
    }

    println!("stage-mapping: bass boost 表 {checked} 项全部一致（最大误差 < 1e-6）");
    Ok(())
}
