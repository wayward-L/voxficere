// SPDX-License-Identifier: AGPL-3.0-or-later
//! 上游 `.fac` 预设格式的读写。
//!
//! `.fac` 是 1990 年代定长文本，没有 schema、没有注释约定，`valsRead()` 还假定第三行
//! 一定是预设名。这里只做**交换格式**用：导入进原生 `.vxf`，或把当前设置导出成
//! `.fac` 给 FxSound 用。
//!
//! 字段语义（与 `DfxDspPreset.cpp` 的 `DFXG_VALS_*_INDEX` 对齐）：
//! `Main 0..5` = Fidelity / Surround / (保留) / Ambience / DynamicBoost / Bass，
//! 取值是 **MIDI 0..100**（UI 的 0–10 ×10，50 为中性）；
//! `Integer[0..4]` = 五个效果的开关；`Integer[6]` = 音乐模式；
//! `Number of EQ Bands` 之后那一行 `1: On/Off Flag` 是 EQ 总开关；
//! 每段 `Band N` 跟 `CF`（中心频率 Hz）与 `Boost/Cut`（dB）。

use std::fmt::Write as _;

use voxficere_model::{EQ_BAND_COUNTS, MAX_EQ_BANDS, Settings};

use crate::FormatError;

/// 效果在 `Main` 里的索引（`Main 2` 上游保留未用）。
const MAIN_FIDELITY: usize = 0;
const MAIN_SURROUND: usize = 1;
const MAIN_AMBIENCE: usize = 3;
const MAIN_DYNAMIC_BOOST: usize = 4;
const MAIN_BASS: usize = 5;

/// `.fac` 里的一段 EQ。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FacBand {
    /// 中心频率（Hz）。
    pub frequency_hz: f32,
    /// 增益（dB）。
    pub gain_db: f32,
}

/// 解析出来的 `.fac` 内容（只用我们关心的部分）。
#[derive(Debug, Clone, PartialEq)]
pub struct FacPreset {
    /// 预设名（文件第三行，可能为空）。
    pub name: String,
    /// 六个 `Main` 槽位，0–10（`Main 2` 上游保留，恒 0）。
    pub effects: [f32; 6],
    /// 五个效果开关。
    pub switches: [bool; 5],
    /// 音乐模式，1 = Music1、2 = Music2、3 = Speech（0 表示文件里没有）。
    pub music_mode: u8,
    /// EQ 总开关。
    pub eq_on: bool,
    /// EQ 各段。
    pub bands: Vec<FacBand>,
}

impl FacPreset {
    /// 把一个 `.fac` 应用到已有设置上（只覆盖 `.fac` 能表达的字段）。
    pub fn apply_to(&self, settings: &Settings) -> Settings {
        let mut settings = settings.clone();
        let values = [
            self.effects[MAIN_FIDELITY],
            self.effects[MAIN_AMBIENCE],
            self.effects[MAIN_SURROUND],
            self.effects[MAIN_DYNAMIC_BOOST],
            self.effects[MAIN_BASS],
        ];
        for (effect, value) in voxficere_model::Effect::ALL.iter().zip(values) {
            settings.effects.set(*effect, value);
        }
        settings.eq.on = self.eq_on;
        if !self.bands.is_empty() && self.bands.len() <= MAX_EQ_BANDS {
            let imported: Vec<_> = self
                .bands
                .iter()
                .map(|band| voxficere_model::EqBand {
                    frequency_hz: band.frequency_hz,
                    gain_db: band.gain_db,
                })
                .collect();
            if EQ_BAND_COUNTS.contains(&imported.len()) {
                settings.eq.bands = imported;
            } else {
                // 段数不是 voxficere 支持的 5/10/15/20/31：保留当前段数，
                // 只把能对上的前 N 段搬过来（`.fac` 里的段是历史遗留网格）。
                for (target, source) in settings.eq.bands.iter_mut().zip(imported) {
                    target.frequency_hz = source.frequency_hz;
                    target.gain_db = source.gain_db;
                }
            }
        }
        settings
    }

    /// 从当前设置造一个 `.fac`。
    pub fn from_settings(name: impl Into<String>, settings: &Settings) -> Self {
        let mut main = [0.0_f32; 6];
        // model 的 0–10 与 `.fac` 的 0–100 是同一个标度，只差 10 倍。
        main[MAIN_FIDELITY] = settings.effects.get(voxficere_model::Effect::Fidelity);
        main[MAIN_SURROUND] = settings.effects.get(voxficere_model::Effect::Surround);
        main[MAIN_AMBIENCE] = settings.effects.get(voxficere_model::Effect::Ambience);
        main[MAIN_DYNAMIC_BOOST] = settings.effects.get(voxficere_model::Effect::DynamicBoost);
        main[MAIN_BASS] = settings.effects.get(voxficere_model::Effect::Bass);
        Self {
            name: name.into(),
            effects: main,
            switches: [true; 5],
            music_mode: 1,
            eq_on: settings.eq.on,
            bands: settings
                .eq
                .bands
                .iter()
                .map(|band| FacBand {
                    frequency_hz: band.frequency_hz,
                    gain_db: band.gain_db,
                })
                .collect(),
        }
    }
}

/// 解析 `.fac` 文本。
pub fn parse_fac(text: &str) -> Result<FacPreset, FormatError> {
    let mut name = String::new();
    let mut main = [0.0_f32; 6];
    let mut integers = [0_i32; 7];
    let mut eq_on = true;
    let mut bands: Vec<FacBand> = Vec::new();
    let mut pending_band: Option<FacBand> = None;
    let mut seen_main = false;

    for (line_index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        // 第三行是预设名（`valsRead()` 的硬约定）。
        if line_index == 2 && !line.contains(':') {
            name = line.to_string();
            continue;
        }
        // `Band N` 单独一行，没有冒号。
        if let Some(rest) = line.strip_prefix("Band ") {
            if let Some(band) = pending_band.take() {
                bands.push(band);
            }
            let _index: usize = rest.trim().parse().unwrap_or(0);
            pending_band = Some(FacBand {
                frequency_hz: 0.0,
                gain_db: 0.0,
            });
            continue;
        }
        // 上游格式是 `值: 字段名`（先值后名），别写反。
        let Some((value_part, key_part)) = line.split_once(':') else {
            continue;
        };
        let value = value_part.trim();
        let key = key_part.trim();

        if let Some(rest) = key.strip_prefix("Main ") {
            if let Ok(index) = rest.trim().parse::<usize>()
                && index < main.len()
            {
                main[index] = value.parse().unwrap_or(0.0);
                seen_main = true;
            }
            continue;
        }
        if let Some(rest) = key.strip_prefix("Integer[") {
            let index: usize = rest.trim_end_matches(']').parse().unwrap_or(usize::MAX);
            if index < integers.len() {
                integers[index] = value.parse().unwrap_or(0);
            }
            continue;
        }
        if key == "Number of EQ Bands" {
            continue;
        }
        if key == "On/Off Flag" {
            eq_on = value.parse::<i32>().unwrap_or(1) != 0;
            continue;
        }
        if key == "CF" {
            if let Some(band) = pending_band.as_mut() {
                band.frequency_hz = value.parse().unwrap_or(band.frequency_hz);
            }
            continue;
        }
        if key == "Boost/Cut" {
            if let Some(band) = pending_band.take() {
                bands.push(FacBand {
                    gain_db: value.parse().unwrap_or(0.0),
                    ..band
                });
            }
            continue;
        }
    }
    if let Some(band) = pending_band.take()
        && band.frequency_hz > 0.0
    {
        bands.push(band);
    }

    if !seen_main && bands.is_empty() {
        return Err(FormatError::InvalidPreset(
            "不像 .fac：没有 Main 值也没有 EQ 段".to_string(),
        ));
    }
    let mut effects = [0.0_f32; 6];
    effects[MAIN_FIDELITY] = clamp_main(main[MAIN_FIDELITY]);
    effects[MAIN_SURROUND] = clamp_main(main[MAIN_SURROUND]);
    effects[MAIN_AMBIENCE] = clamp_main(main[MAIN_AMBIENCE]);
    effects[MAIN_DYNAMIC_BOOST] = clamp_main(main[MAIN_DYNAMIC_BOOST]);
    effects[MAIN_BASS] = clamp_main(main[MAIN_BASS]);
    let switches = [
        integers[0] != 0,
        integers[1] != 0,
        integers[2] != 0,
        integers[3] != 0,
        integers[4] != 0,
    ];
    Ok(FacPreset {
        name,
        effects,
        switches,
        music_mode: integers[6].clamp(0, 3) as u8,
        eq_on,
        bands,
    })
}

fn clamp_main(midi: f32) -> f32 {
    (midi / 10.0).clamp(0.0, 10.0)
}

/// 序列化成 `.fac` 文本（能被上游 `valsRead()` 读回来）。
pub fn to_fac(preset: &FacPreset) -> String {
    // `Main 2` 上游保留，写 0。
    let main = [
        preset.effects[MAIN_FIDELITY] * 10.0,
        0.0,
        0.0,
        preset.effects[MAIN_AMBIENCE] * 10.0,
        preset.effects[MAIN_DYNAMIC_BOOST] * 10.0,
        preset.effects[MAIN_BASS] * 10.0,
    ];
    let surround_midi = preset.effects[MAIN_SURROUND] * 10.0;
    let mut main = main;
    main[MAIN_SURROUND] = surround_midi;

    let mut text = String::new();
    text.push_str("CLASS1 : Effect Type\n");
    text.push_str("9: Version\n");
    let _ = writeln!(text, "{}", preset.name);
    text.push_str("0: Double Params Flag\n");
    text.push_str("1: Total number of elements\n");
    for (index, value) in main.iter().enumerate() {
        let _ = writeln!(text, "{}: Main {index}", format_number(*value));
    }
    text.push_str("0: Element Number\n");
    for index in 0..7 {
        text.push_str(&format!("   0: Param {index}\n"));
    }
    text.push_str("7: Number of Application Dependent Integers\n");
    text.push_str("0: Number of Application Dependent Reals\n");
    text.push_str("0: Number of Application Dependent Strings\n");
    for (index, on) in preset.switches.iter().enumerate() {
        let _ = writeln!(text, "{}: Integer[{index}]", i32::from(*on));
    }
    text.push_str("0: Integer[5]\n");
    let _ = writeln!(text, "{}: Integer[6]", preset.music_mode);
    let _ = writeln!(text, "{}: Number of EQ Bands", preset.bands.len());
    let _ = writeln!(text, "{}: On/Off Flag", i32::from(preset.eq_on));
    for (index, band) in preset.bands.iter().enumerate() {
        let _ = writeln!(text, "Band {}", index + 1);
        let _ = writeln!(text, "   {}: CF", format_number(band.frequency_hz));
        let _ = writeln!(text, "   {}: Boost/Cut", format_number(band.gain_db));
    }
    text
}

/// 数字格式：整数不带小数点，其余最多 6 位小数（上游是 `%g` 风格）。
fn format_number(value: f32) -> String {
    if (value - value.round()).abs() < 1e-4 {
        format!("{}", value.round() as i64)
    } else {
        let mut text = format!("{value:.6}");
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
        text
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    const SAMPLE: &str = "CLASS1 : Effect Type
9: Version
Jazz
0: Double Params Flag
1: Total number of elements
50: Main 0
20: Main 1
0: Main 2
0: Main 3
60: Main 4
60: Main 5
0: Element Number
   0: Param 0
7: Number of Application Dependent Integers
1: Integer[0]
1: Integer[1]
0: Integer[2]
1: Integer[3]
1: Integer[4]
0: Integer[5]
2: Integer[6]
10: Number of EQ Bands
1: On/Off Flag
Band 1
   62.5: CF
   4.72441: Boost/Cut
Band 2
   115: CF
   0: Boost/Cut
";

    #[test]
    fn parses_upstream_preset() {
        let fac = parse_fac(SAMPLE).unwrap();
        assert_eq!(fac.name, "Jazz");
        // Jazz.fac: Main 1 = 20（surround）、Main 3 = 0（ambience）
        assert_eq!(fac.effects, [5.0, 2.0, 0.0, 0.0, 6.0, 6.0]);
        assert!(fac.eq_on);
        assert_eq!(fac.music_mode, 2);
        assert_eq!(
            fac.bands,
            vec![
                FacBand {
                    frequency_hz: 62.5,
                    gain_db: 4.72441
                },
                FacBand {
                    frequency_hz: 115.0,
                    gain_db: 0.0
                },
            ]
        );
    }

    #[test]
    fn applies_to_settings() {
        let fac = parse_fac(SAMPLE).unwrap();
        let settings = fac.apply_to(&Settings::default());
        assert!((settings.effects.get(voxficere_model::Effect::Fidelity) - 5.0).abs() < 1e-6);
        assert!((settings.effects.get(voxficere_model::Effect::Bass) - 6.0).abs() < 1e-6);
        // 2 段不是受支持的段数，导入时保留默认的 10 段，只搬前 2 段。
        assert_eq!(settings.eq.bands.len(), Settings::default().eq.bands.len());
        assert!((settings.eq.bands[0].frequency_hz - 62.5).abs() < 1e-4);
        assert!((settings.eq.bands[0].gain_db - 4.72441).abs() < 1e-3);
        settings.validate().unwrap();
    }

    #[test]
    fn round_trips_through_the_writer() {
        let fac = parse_fac(SAMPLE).unwrap();
        let text = to_fac(&fac);
        let again = parse_fac(&text).unwrap();
        assert_eq!(again.effects, fac.effects);
        assert_eq!(again.music_mode, fac.music_mode);
        assert_eq!(again.bands.len(), fac.bands.len());
        assert!((again.bands[0].frequency_hz - 62.5).abs() < 1e-4);
        assert!((again.bands[0].gain_db - 4.72441).abs() < 1e-4);
    }

    #[test]
    fn rejects_text_that_is_not_a_preset() {
        assert!(parse_fac("hello world").is_err());
    }
}
