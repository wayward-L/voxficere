// SPDX-License-Identifier: AGPL-3.0-or-later
//! 效果值映射：把 UI 的 0–10 旋钮换算成 DSP 内部参数。
//!
//! 上游分三层：
//!
//! 1. UI 值（`DFX_UI_MIN_VALUE 0.0 .. DFX_UI_MAX_VALUE 10.0`）经 `qntRToIInit`
//!    线性量化成 MIDI 值（`MIDI_MIN_VALUE 0 .. MIDI_MAX_VALUE 127`）。
//! 2. MIDI 值经 `qntIToRCalc` 查表得到 DSP 参数（表在 `dfxpQnt.cpp` 里初始化，
//!    响应曲线 LINEAR / EXP / MAXI_BOOST_DSP 三种）。
//! 3. `dfxpComm.cpp` 的 `dfxp_Communicate*` 再把表值组合成模块参数（例如
//!    ambience 会按 room size 取幂、再按 liveliness 算 wet/dry）。
//!
//! 本模块复刻 1、2、3 里的前四路（fidelity / ambience / surround / dynamic
//! boost）。bass boost 走的是 `qntIToBoostCutInit` 的滤波系数表，另行移植。

/// MIDI 值下界。
pub const MIDI_MIN_VALUE: i32 = 0;
/// MIDI 值上界。
pub const MIDI_MAX_VALUE: i32 = 127;
/// UI 旋钮下界。
pub const DFX_UI_MIN_VALUE: f32 = 0.0;
/// UI 旋钮上界。
pub const DFX_UI_MAX_VALUE: f32 = 10.0;

/// `DSP_AURAL_DRIVE_MAX_VALUE = (realtype)(TWO_PI/4 * 1.8 * 2.0 * 0.75)`。
///
/// 上游是「double 算式再截成 float」，字面量硬写会差 1 ULP，量化表跟着差 1 ULP。
const AURAL_DRIVE_MAX: f32 = (std::f64::consts::TAU / 4.0 * 1.8 * 2.0 * 0.75) as f32;
/// `PLY_FIDELITY_INTENSITY_MAX_SCALE`。
const PLY_FIDELITY_INTENSITY_MAX_SCALE: f32 = 0.8;
/// `PLY_DECAY_MIN_VALUE` / `PLY_DECAY_MAX_VALUE`。
const PLY_DECAY_MIN: f32 = 0.095;
const PLY_DECAY_MAX: f32 = 0.95;
/// `DSP_MAXIMIZE_GAIN_BOOST_MAX_VALUE`（dB）。
const MAXI_GAIN_BOOST_MAX_DB: f32 = 30.0;
/// `DSP_WID_INTENSITY_MAX_VALUE * PLY_WIDENER_BOOST_MAX_SCALE`。
const WID_INTENSITY_MAX: f32 = 1.0;
const PLY_WIDENER_BOOST_MAX_SCALE: f32 = 0.7;
/// `DSP_LEX_ROOM_SIZE_MIN_VALUE` / `MAX_VALUE`。
const LEX_ROOM_SIZE_MIN: f32 = 0.5;
const LEX_ROOM_SIZE_MAX: f32 = 1.5;
/// `DSP_PLAY_LEX_ROOM_SIZE_MIDI`（上游把 room size 硬编码成这个 MIDI 值）。
pub const PLAIN_LEX_ROOM_SIZE_MIDI: i32 = 64;
/// `PLY_OPTIMIZER_BOOST_MAX_SCALE`。
const PLY_OPTIMIZER_BOOST_MAX_SCALE: f32 = 0.7;
/// ambience 的 wet/dry 常量（版本 6 之前的固定值）。
const AMBIENCE_WET_FULL: f32 = 0.21 * 1.3;
const AMBIENCE_DRY_FULL: f32 = 0.69 * 1.3;
/// ambience 在 12 及以下被旁路。
pub const AMBIENCE_BYPASS_MIDI: i32 = 12;

/// 把 UI 的 0–10 换算成 MIDI 0–127（`qntRToIInit` 的线性 + 量化）。
pub fn ui_to_midi(value: f32) -> i32 {
    if !value.is_finite() {
        return MIDI_MIN_VALUE;
    }
    let scale =
        f64::from(MIDI_MAX_VALUE - MIDI_MIN_VALUE) / f64::from(DFX_UI_MAX_VALUE - DFX_UI_MIN_VALUE);
    let clamped = f64::from(value).clamp(f64::from(DFX_UI_MIN_VALUE), f64::from(DFX_UI_MAX_VALUE));
    let raw = (clamped - f64::from(DFX_UI_MIN_VALUE)) * scale;
    let rounded = raw.round();
    (rounded as i32).clamp(MIDI_MIN_VALUE, MIDI_MAX_VALUE)
}

/// `qntIToRCalc` 的查表器：输入 MIDI 值，输出 DSP 参数。
#[derive(Debug, Clone)]
pub struct MidiTable {
    min_input: i32,
    values: Vec<f32>,
}

impl MidiTable {
    fn new(min_input: i32, values: Vec<f32>) -> Self {
        Self { min_input, values }
    }

    /// `QNT_RESPONSE_LINEAR`：首尾线性插值，末项硬设为 `output_max`。
    pub fn linear(min_input: i32, max_input: i32, output_min: f32, output_max: f32) -> Self {
        let size = (max_input - min_input + 1).max(1) as usize;
        let span = (max_input - min_input).max(1) as f32;
        let scale = (output_max - output_min) / span;
        let mut values = Vec::with_capacity(size);
        for index in 0..size {
            values.push(output_min + scale * index as f32);
        }
        if let Some(last) = values.last_mut() {
            *last = output_max;
        }
        Self::new(min_input, values)
    }

    /// `QNT_RESPONSE_EXP`：等比数列，末项硬设为 `output_max`。
    pub fn exponential(min_input: i32, max_input: i32, output_min: f32, output_max: f32) -> Self {
        let size = (max_input - min_input + 1).max(2) as usize;
        let mut values = vec![0.0; size];
        values[0] = output_min;
        // 上游 factor 是 realtype（float）：先算 double 再截断，之后逐项做 float 乘法。
        let factor = f64::from(output_max / output_min).powf(1.0 / (size as f64 - 1.0)) as f32;
        for index in 1..size - 1 {
            values[index] = values[index - 1] * factor;
        }
        values[size - 1] = output_max;
        Self::new(min_input, values)
    }

    /// `QNT_RESPONSE_MAXI_BOOST_DSP`：0–6 dB 每步 0.1、6–12 dB 每步 0.2、
    /// 12–30 dB 每步 0.5，填满后转成线性增益（`10^(db/20)`）。
    pub fn maxi_boost_dsp(min_input: i32, max_input: i32) -> Self {
        let size = (max_input - min_input + 1).max(2) as usize;
        let mut db = vec![0.0f32; size];
        db[0] = 0.0;
        db[size - 1] = MAXI_GAIN_BOOST_MAX_DB;

        let mut index = 0usize;
        let mut value_index = 0i32;
        while value_index as f32 * 0.1 < 6.0 {
            if index >= size {
                break;
            }
            db[index] = value_index as f32 * 0.1;
            index += 1;
            value_index += 1;
        }
        value_index = 0;
        while value_index as f32 * 0.2 + 6.0 < 12.0 {
            if index >= size {
                break;
            }
            db[index] = value_index as f32 * 0.2 + 6.0;
            index += 1;
            value_index += 1;
        }
        value_index = 0;
        while value_index as f32 * 0.5 + 12.0 < MAXI_GAIN_BOOST_MAX_DB {
            if index >= size {
                break;
            }
            db[index] = value_index as f32 * 0.5 + 12.0;
            index += 1;
            value_index += 1;
        }
        // 上游：填充会多出一个点，把它设成末项。
        if size >= 2 {
            db[size - 2] = db[size - 1];
        }
        let values: Vec<f32> = db
            .iter()
            .map(|db_value| 10.0_f64.powf(f64::from(*db_value) / 20.0) as f32)
            .collect();
        Self::new(min_input, values)
    }

    /// `qntIToRCalc`：越界返回 `None`。
    pub fn calc(&self, input: i32) -> Option<f32> {
        let index = input - self.min_input;
        if index < 0 {
            return None;
        }
        self.values.get(index as usize).copied()
    }

    /// 表长（测试与诊断用）。
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// 表是否为空（`len` 的配对方法，实际上不会为空）。
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// `dfxpQnt.cpp` 里初始化的五个表（MIDI 0–127）。
#[derive(Debug, Clone)]
pub struct EffectQuantizers {
    pub fidelity: MidiTable,
    pub ambience: MidiTable,
    pub dynamic_boost: MidiTable,
    pub spaciousness: MidiTable,
    pub room_size: MidiTable,
    pub bass_boost: MidiTable,
}

impl Default for EffectQuantizers {
    fn default() -> Self {
        Self::new()
    }
}

impl EffectQuantizers {
    pub fn new() -> Self {
        Self {
            fidelity: MidiTable::linear(
                MIDI_MIN_VALUE,
                MIDI_MAX_VALUE,
                DFX_UI_MIN_VALUE,
                AURAL_DRIVE_MAX * PLY_FIDELITY_INTENSITY_MAX_SCALE,
            ),
            ambience: MidiTable::exponential(
                MIDI_MIN_VALUE,
                MIDI_MAX_VALUE,
                PLY_DECAY_MIN,
                PLY_DECAY_MAX,
            ),
            dynamic_boost: MidiTable::maxi_boost_dsp(MIDI_MIN_VALUE, MIDI_MAX_VALUE),
            spaciousness: MidiTable::linear(
                MIDI_MIN_VALUE,
                MIDI_MAX_VALUE,
                DFX_UI_MIN_VALUE,
                WID_INTENSITY_MAX * PLY_WIDENER_BOOST_MAX_SCALE,
            ),
            room_size: MidiTable::linear(
                MIDI_MIN_VALUE,
                MIDI_MAX_VALUE,
                LEX_ROOM_SIZE_MIN,
                LEX_ROOM_SIZE_MAX,
            ),
            // bass boost 走 boost/cut 滤波系数表，这里先给出 dB 曲线，供后续移植。
            bass_boost: MidiTable::linear(MIDI_MIN_VALUE, MIDI_MAX_VALUE, 0.0, 15.0),
        }
    }

    /// `dfxp_CommunicateFidelity`：写 Aural 的 drive。
    pub fn apply_fidelity(&self, value: f32) -> Option<f32> {
        let midi = ui_to_midi(value);
        let drive = self.fidelity.calc(midi)?;
        Some(drive)
    }

    /// `dfxp_CommunicateAmbience`：返回 `(wet, dry, decay, lat6_coeff)`。
    ///
    /// 上游把 room size 硬编码成 64，先取对应 roomsize（0.5–1.5），再用
    /// `decay^roomsize` 补偿，lat6 系数 = clamp(decay + 0.15, 0.25, 0.5)。
    pub fn ambience_parameters(&self, value: f32) -> Option<AmbienceParameters> {
        let liveliness = ui_to_midi(value);
        let roomsize = self.room_size.calc(PLAIN_LEX_ROOM_SIZE_MIDI)?;
        let decay = self.ambience.calc(liveliness)?;
        let dsp_decay = f64::from(decay).powf(f64::from(roomsize)) as f32;
        let lat6 = (dsp_decay + 0.15).clamp(0.25, 0.5);
        let (wet, dry) = if liveliness > 40 {
            (AMBIENCE_WET_FULL, AMBIENCE_DRY_FULL)
        } else {
            let wet = (liveliness - 12) as f32 * (1.0 / 28.0) * AMBIENCE_WET_FULL;
            let dry = 0.897 + (40 - liveliness) as f32 * (1.0 / 28.0) * (1.0 - 0.897);
            (wet, dry)
        };
        Some(AmbienceParameters {
            bypassed: liveliness <= AMBIENCE_BYPASS_MIDI,
            decay: dsp_decay,
            lat6_coeff: lat6,
            wet_gain: wet,
            dry_gain: dry,
            midi: liveliness,
        })
    }

    /// `dfxp_CommunicateSpaciousness`：写 Wide 的 intensity（上限 0.7）。
    pub fn apply_surround(&self, value: f32) -> Option<f32> {
        let midi = ui_to_midi(value);
        self.spaciousness.calc(midi)
    }

    /// `dfxp_CommunicateDynamicBoost`：先按 0.7 缩放 MIDI 值，再查表得线性增益。
    pub fn dynamic_boost_gain(&self, value: f32) -> Option<f32> {
        let midi = ui_to_midi(value);
        let scaled = (midi as f32 * PLY_OPTIMIZER_BOOST_MAX_SCALE) as i32;
        self.dynamic_boost.calc(scaled)
    }
}

/// ambience 的一整套派生参数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AmbienceParameters {
    /// `true` 表示上游会把 ambience 旁路（liveliness ≤ 12）。
    pub bypassed: bool,
    /// 送进 Lex 的 decay。
    pub decay: f32,
    /// 送进 Lex 的 lat6 系数。
    pub lat6_coeff: f32,
    /// Lex 的 wet gain。
    pub wet_gain: f32,
    /// Lex 的 dry gain。
    pub dry_gain: f32,
    /// 换算后的 MIDI 值（诊断用）。
    pub midi: i32,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn ui_to_midi_hits_both_ends() {
        assert_eq!(ui_to_midi(0.0), 0);
        assert_eq!(ui_to_midi(10.0), 127);
        assert_eq!(ui_to_midi(-3.0), 0);
        assert_eq!(ui_to_midi(99.0), 127);
        assert_eq!(ui_to_midi(5.0), 64);
    }

    #[test]
    fn linear_table_has_exact_endpoints() {
        let table = MidiTable::linear(0, 127, 0.0, 3.392_920_2);
        assert_eq!(table.len(), 128);
        assert_eq!(table.calc(0), Some(0.0));
        assert_eq!(table.calc(127), Some(3.392_920_2));
        assert!(table.calc(128).is_none());
        assert!((table.calc(64).unwrap() - 1.710_1).abs() < 1e-3);
    }

    #[test]
    fn exponential_table_is_geometric() {
        let table = MidiTable::exponential(0, 127, 0.095, 0.95);
        assert_eq!(table.calc(0), Some(0.095));
        assert_eq!(table.calc(127), Some(0.95));
        let first = table.calc(1).unwrap();
        let second = table.calc(2).unwrap();
        let ratio_a = first / 0.095;
        let ratio_b = second / first;
        assert!((ratio_a - ratio_b).abs() < 1e-5, "{ratio_a} vs {ratio_b}");
    }

    #[test]
    fn bass_boost_table_spans_full_midi_range() {
        let table = BassBoostTable::new(48_000.0);
        assert_eq!(table.len(), 128);
        assert!(!table.is_empty());
        assert!(table.calc(-1).is_none());
        assert!(table.calc(128).is_none());

        // MIDI 0 = 0 dB：上游把系数写成单位直通并关段。
        let flat = table.calc(0).expect("midi 0");
        assert!(!flat.on);
        assert_eq!(flat.b0, 1.0);
        assert_eq!(flat.b1, 0.0);
        assert_eq!(flat.a2, 0.0);

        // MIDI 127 = 15 dB：开段，且提升档与平台档系数不同。
        let loud = table.calc(127).expect("midi 127");
        assert!(loud.on);
        assert!(loud.b0 > 1.0);
        assert_ne!(loud.b1, flat.b1);
    }

    #[test]
    fn bass_boost_table_depends_on_sample_rate() {
        let at_44 = BassBoostTable::new(44_100.0).calc(100).expect("44.1k");
        let at_48 = BassBoostTable::new(48_000.0).calc(100).expect("48k");
        assert!(
            (at_44.b0 - at_48.b0).abs() > 1e-6,
            "不同采样率应给出不同系数"
        );
    }

    #[test]
    fn maxi_boost_table_spans_db_curve() {
        let table = MidiTable::maxi_boost_dsp(0, 127);
        assert_eq!(table.len(), 128);
        // 0 dB → 1.0，30 dB → 31.62
        assert!((table.calc(0).unwrap() - 1.0).abs() < 1e-6);
        assert!((table.calc(127).unwrap() - 31.622_776).abs() < 1e-3);
        // 6 dB 出现在第 60 项（0.1 dB 步进到 5.9，共 60 项）
        assert!((table.calc(60).unwrap() - 1.995_262_3).abs() < 1e-4);
    }

    #[test]
    fn fidelity_maps_to_aural_drive() {
        let quantizers = EffectQuantizers::new();
        let drive_zero = quantizers.apply_fidelity(0.0).unwrap();
        let drive_full = quantizers.apply_fidelity(10.0).unwrap();
        assert!(drive_zero.abs() < 1e-6);
        assert!((drive_full - 3.392_920_2).abs() < 1e-4);
    }

    #[test]
    fn ambience_bypasses_below_twelve() {
        let quantizers = EffectQuantizers::new();
        let quiet = quantizers.ambience_parameters(0.5).unwrap();
        assert!(quiet.bypassed);
        assert!(quiet.wet_gain < 0.01);

        let loud = quantizers.ambience_parameters(9.0).unwrap();
        assert!(!loud.bypassed);
        assert!((loud.wet_gain - AMBIENCE_WET_FULL).abs() < 1e-6);
        assert!((loud.dry_gain - AMBIENCE_DRY_FULL).abs() < 1e-6);
        assert!((0.25..=0.5).contains(&loud.lat6_coeff));
    }

    #[test]
    fn surround_and_dynamic_boost_stay_in_range() {
        let quantizers = EffectQuantizers::new();
        assert!(quantizers.apply_surround(0.0).unwrap().abs() < 1e-6);
        assert!((quantizers.apply_surround(10.0).unwrap() - 0.7).abs() < 1e-5);

        let boost_zero = quantizers.dynamic_boost_gain(0.0).unwrap();
        let boost_full = quantizers.dynamic_boost_gain(10.0).unwrap();
        assert!((boost_zero - 1.0).abs() < 1e-6);
        assert!(boost_full > 1.0 && boost_full < 32.0);
    }
}

/// bass boost 的单段滤波系数（上游 `struct filt2ndOrderBoostCutShelfFilterType`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BassBoostFilter {
    pub b0: f32,
    pub b1: f32,
    pub b2: f32,
    /// 上游令 `a1 == b1`（`filtCalcParametric` 里 `f->a1 = f->b1`），这里保留字段以便对拍。
    pub a1: f32,
    pub a2: f32,
    /// 该档是否真的在滤波（boost 为 0 时上游置 false，直接透传）。
    pub on: bool,
}

/// bass boost 的 MIDI → 滤波系数表（`qntIToBoostCutInit` + `filtCalcParametric`）。
///
/// 上游参数（`ptutil/include/c_play.h`）：0–15 dB、中心 90 Hz、Q = 2.5、
/// `FILT_BOOST_CUT`（parametric，不是 shelf）；`boost_factor = 15 / 127`。
#[derive(Debug, Clone)]
pub struct BassBoostTable {
    filters: Vec<BassBoostFilter>,
}

impl BassBoostTable {
    /// `DSP_PLY_BASSBOOST_*` 常量。
    pub const MIN_DB: f32 = 0.0;
    pub const MAX_DB: f32 = 15.0;
    pub const CENTER_HZ: f32 = 90.0;
    pub const Q: f32 = 2.5;

    /// 按采样率建表（`array_size = 128`，MIDI 0..=127）。
    pub fn new(sample_rate: f32) -> Self {
        let size = (MIDI_MAX_VALUE - MIDI_MIN_VALUE + 1) as usize;
        let span = (MIDI_MAX_VALUE - MIDI_MIN_VALUE) as f32;
        // 上游：boost_factor = (max - min) / (realtype)(input_max - input_min)。
        let boost_factor = (Self::MAX_DB - Self::MIN_DB) / span;
        let mut filters = Vec::with_capacity(size);
        for index in 0..size {
            let boost_db = Self::MIN_DB + index as f32 * boost_factor;
            // 上游 `filtCalcParametric`：boost 为 0 时不开段，直接把系数写成单位直通
            // （b0 = 1、其余 0），注释里解释了为什么不能用「原样设计再加旁路」。
            if boost_db == 0.0 {
                filters.push(BassBoostFilter {
                    b0: 1.0,
                    b1: 0.0,
                    b2: 0.0,
                    a1: 0.0,
                    a2: 0.0,
                    on: false,
                });
                continue;
            }
            let design =
                crate::eq::design_parametric(sample_rate, Self::CENTER_HZ, boost_db, Self::Q);
            filters.push(BassBoostFilter {
                b0: design.b0,
                b1: design.b1,
                b2: design.b2,
                a1: design.b1,
                a2: design.a2,
                on: boost_db != 0.0,
            });
        }
        Self { filters }
    }

    /// 查表；越界返回 `None`（上游 `qntIToBoostCutCalc` 越界返回 NOT_OKAY）。
    pub fn calc(&self, midi: i32) -> Option<BassBoostFilter> {
        let index = midi - MIDI_MIN_VALUE;
        if index < 0 || index as usize >= self.filters.len() {
            return None;
        }
        self.filters.get(index as usize).copied()
    }

    /// 表长。
    pub fn len(&self) -> usize {
        self.filters.len()
    }

    /// 表是否为空。
    pub fn is_empty(&self) -> bool {
        self.filters.is_empty()
    }
}
