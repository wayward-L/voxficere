// SPDX-License-Identifier: AGPL-3.0-or-later
//! 上游 `.fac` 预设格式的读写。
//!
//! `.fac` 是 1990 年代定长文本，没有 schema、没有注释约定，`valsRead()` 还假定第三行
//! 一定是预设名。这里只做**交换格式**用：导入进原生 `.vxf`，或把当前设置导出成
//! `.fac` 给 FxSound 用（ADR-0009 / ADR-0022）。因此本模块的容错目标是「尽量读进来、
//! 不崩、不静默丢字段」，而不是严格校验：解析器只认得它关心的键，其余行直接跳过。
//!
//! 格式的两个反直觉之处，改代码前务必记住：
//!
//! - 行是 `值: 字段名`（先值后名），不是 `键=值`；
//! - 预设名不带冒号，且固定在第 3 行（`line_index == 2`）；上游注释为空时
//!   `valsSave()` 会干脆不写这一行，于是后面整体错位——这也是「只做交换格式」的
//!   理由之一。
//!
//! 字段语义（与 `DfxDspPreset.cpp` 的 `DFXG_VALS_*_INDEX` 对齐）：
//! `Main 0..5` = Fidelity / Surround / (保留) / Ambience / DynamicBoost / Bass，
//! 取值是 **MIDI 0..100**（UI 的 0–10 ×10，50 为中性）；
//! `Integer[0..4]` = 五个效果的开关；`Integer[6]` = 音乐模式；
//! `Number of EQ Bands` 之后那一行 `1: On/Off Flag` 是 EQ 总开关；
//! 每段 `Band N` 跟 `CF`（中心频率 Hz）与 `Boost/Cut`（dB）。
//!
//! 导入时的段数降级规则见 [`FacPreset::apply_to`]；导出总是写当前段数。`.fac` 不含
//! balance / master gain / filter Q / volume leveling（上游把它们存在 Windows 注册表，
//! 不属于预设），这些字段导入时保持调用方的值。

use std::fmt::Write as _;

use voxficere_model::{EQ_BAND_COUNTS, MAX_EQ_BANDS, Settings};

use crate::FormatError;

/// 效果在 `Main` 里的索引（`Main 2` 上游保留未用）。
///
/// 这组常量是 `.fac` 与模型之间的唯一映射点：模型侧 `Effect::ALL` 的顺序是
/// Fidelity / Ambience / Surround / DynamicBoost / Bass，与 `.fac` 的
/// `Main 0/3/1/4/5` **不同**，[`FacPreset::apply_to`] 与
/// [`FacPreset::from_settings`] 都靠这里的常量对齐，改顺序会静默错位。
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
    ///
    /// 上游是 `Boost/Cut`，范围未在格式里声明；导入时按模型的值域校验，越界会在
    /// `Settings::validate` 处失败。
    pub gain_db: f32,
}

/// 解析出来的 `.fac` 内容（只用我们关心的部分）。
///
/// 没有 `Double Params`、`Param N`、`Application Dependent Reals/Strings` 这些字段：
/// 上游写死了固定值，voxficere 既不读也不写（导出时直接写常量）。这样导入任意
/// 历史 `.fac` 都不会因为多一个段而失败。
#[derive(Debug, Clone, PartialEq)]
pub struct FacPreset {
    /// 预设名（文件第三行，可能为空）。
    pub name: String,
    /// 六个 `Main` 槽位，0–10（`Main 2` 上游保留，恒 0）。
    ///
    /// 顺序与 `.fac` 一致（Fidelity/Surround/保留/Ambience/DynamicBoost/Bass），
    /// **不是**模型的 `Effect::ALL` 顺序；跨用时要经过 [`FacPreset::apply_to`]。
    pub effects: [f32; 6],
    /// 五个效果开关。
    ///
    /// 顺序对应 `Integer[0..4]`，与 `.fac` 的 `Main` 槽位顺序相同；上游这几个开关
    /// 表示「该效果是否参与」，voxficere 目前只解析、不应用（模型没有 per-effect
    /// 开关，只有总 `power`），保留字段是为了往返不丢信息。
    pub switches: [bool; 5],
    /// 音乐模式，1 = Music1、2 = Music2、3 = Speech（0 表示文件里没有）。
    pub music_mode: u8,
    /// EQ 总开关。
    pub eq_on: bool,
    /// EQ 各段。
    ///
    /// 顺序即文件里的 `Band 1..N`；段数不受模型支持时由 [`FacPreset::apply_to`]
    /// 做降级（见 ADR-0022），不要在这里截断。
    pub bands: Vec<FacBand>,
}

impl FacPreset {
    /// 把一个 `.fac` 应用到已有设置上（只覆盖 `.fac` 能表达的字段）。
    ///
    /// 覆盖范围：5 个效果值、EQ 总开关、EQ 段；**不覆盖** balance / master gain /
    /// volume leveling / output_device（`.fac` 没有这些字段）。
    ///
    /// 两个容易踩的点：
    /// 1. 效果值要按 [`MAIN_*`](MAIN_FIDELITY) 常量重排：`.fac` 的顺序是
    ///    Fidelity/Surround/Ambience/…，模型的 `Effect::ALL` 是
    ///    Fidelity/Ambience/Surround/…，直接 zip 会把环绕和环境声对调。
    /// 2. 段数降级（ADR-0022）：段数不是模型支持的那几档时**不改段数**，只把
    ///    能对上的前 N 段搬过去。上游 `.fac` 用的是历史遗留网格（10 段从
    ///    62.5 Hz 起），整表替换会让 `Settings::validate` 失败；用户也不希望
    ///    导入一个预设就把自己的段数设置改掉。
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

    /// 从当前设置造一个 `.fac`（导出用）。
    ///
    /// `name` 由调用方给（命令层用文件名 stem），因为 `Settings` 里没有预设名。
    ///
    /// 写死的常量不是随意填的：`switches = [true; 5]`、`music_mode = 1`
    /// （Music1）是因为 voxficere 模型里没有这些概念，导出时取「全部启用 + 音乐
    /// 模式」这一组上游默认值，保证 FxSound 读回来不是静音。真正有语义的只有
    /// 5 个 `Main` 值、EQ 开关与各段。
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
///
/// 这是一个**宽松**解析器：只认 `值: 字段名` 与 `Band N` 两类行，其余（`CLASS1`、
/// `Version`、`Double Params Flag`、`Param N`、`Number of Application Dependent *`
/// 等）一律跳过。理由见模块文档：格式本身没有 schema，严格校验只会把历史文件拒之
/// 门外。
///
/// 关键规则与顺序敏感处：
///
/// - 第 3 行（`line_index == 2`）且不含冒号 → 预设名。含冒号的是字段行，不能误吃；
/// - `Band N` 开启一段新的 EQ 段；上一段只有在 `Boost/Cut` 出现时才入表
///   （`CF` 先到、`Boost/Cut` 后到），所以 `pending_band` 必须跨行保存；
/// - `Main N` / `Integer[N]` 的索引越界直接忽略（不 panic、不报错）；
/// - 数字解析失败一律退回 0/默认值（`unwrap_or`），单个坏字段不毁掉整份预设；
/// - 结尾兜底：只有 `CF` 没有 `Boost/Cut` 的残段，若频率有效也收下（上游保存
///   中途崩溃可能留下这种文件）；
/// - 完全没有 `Main` 也没有 EQ 段 → 判定「不是 .fac」，返回错误（CLI 的
///   `preset.import_fac` 会把它变成结构化错误，而不是导入一份空预设）。
///
/// 输出侧做了两件归一化：`Main` 值除以 10 夹到 0–10；`music_mode` 夹到 0–3。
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
///
/// 输出是**固定顺序、固定数量**的键值行：上游解析器按「标签: 值」逐行读，
/// 不认 key 名只认顺序（`CLASS1` → `Version` → 名字 → ... → `Band N`），
/// 所以这里全部用常量字符串拼，不要重排、不要省略行。
///
/// 数值单位：`FacPreset.effects` 是 0–10 的 UI 值，`.fac` 里 Main 是 MIDI
/// 0–100，故乘 10（`from_settings` 里再除回去）。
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
    // 前四行是文件头，值几乎无意义但上游解析器依赖它们存在。
    text.push_str("CLASS1 : Effect Type\n");
    text.push_str("9: Version\n");
    let _ = writeln!(text, "{}", preset.name);
    text.push_str("0: Double Params Flag\n");
    // `1: Total number of elements` 后面紧跟的 Main 行数必须与它一致（6 行）。
    text.push_str("1: Total number of elements\n");
    for (index, value) in main.iter().enumerate() {
        // 数组下标对应 MAIN_* 常量（0=Fidelity,1=Surround,2=保留,3=Ambience,
        // 4=DynamicBoost,5=Bass），与 `.fac` 的 `Main N` 顺序一一对应。
        let _ = writeln!(text, "{}: Main {index}", format_number(*value));
    }
    // 每个 Main 下面固定 7 个 Param 行（上游的结构要求，值全 0）。
    text.push_str("0: Element Number\n");
    for index in 0..7 {
        text.push_str(&format!("   0: Param {index}\n"));
    }
    // 三个「Application Dependent」计数：Integers=7 表示后面会读 7 行 Integer，
    // Reals/Strings 都是 0（我们不用）。
    text.push_str("7: Number of Application Dependent Integers\n");
    text.push_str("0: Number of Application Dependent Reals\n");
    text.push_str("0: Number of Application Dependent Strings\n");
    for (index, on) in preset.switches.iter().enumerate() {
        // 开关以 i32 0/1 写出（Integer[0..4]），不是 true/false。
        let _ = writeln!(text, "{}: Integer[{index}]", i32::from(*on));
    }
    // Integer[5] 上游未使用，固定写 0；Integer[6] 是音乐模式（0–3）。
    text.push_str("0: Integer[5]\n");
    let _ = writeln!(text, "{}: Integer[6]", preset.music_mode);
    let _ = writeln!(text, "{}: Number of EQ Bands", preset.bands.len());
    // `On/Off Flag` 是 EQ 总开关：0 时上游会忽略后面的 Band 段。
    let _ = writeln!(text, "{}: On/Off Flag", i32::from(preset.eq_on));
    for (index, band) in preset.bands.iter().enumerate() {
        // 段编号从 1 开始（`Band 1` 是第一个），与解析时 `pending_band` 的
        // 「遇到 Band 开新段」逻辑对称。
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

/// 用一份上游 `Jazz.fac` 的节选做基准：验证字段映射（Main 的 MIDI÷10、Integer
/// 开关、Band 段）、`apply_to` 的段数降级，以及 `to_fac` 写回后能被重新解析。
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// 上游 Jazz.fac 的截断样本：保留 `Main 0..5` 与两条 Band，省略了 Param/
    /// Real/String 行（解析器对未知行是跳过的，所以仍等价）。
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
