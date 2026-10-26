// SPDX-License-Identifier: AGPL-3.0-or-later
//! 效果值映射表的对拍：`dfx-ref --dump-qnt` 与 `crates/dsp/src/mapping.rs`。
//!
//! 参考侧把 `dfxpQnt.cpp` 里的五张静态表（MIDI 0–127 → DSP 参数）逐项打印，
//! 这里用 Rust 侧同参数重建后逐项比较。任何一张表对不上都说明量化曲线写错了。

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use voxficere_dsp::EffectQuantizers;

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
