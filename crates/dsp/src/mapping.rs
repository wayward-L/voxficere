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
///
/// 语义细节：
/// - 非有限输入（NaN/±inf）直接给 0，不参与 `clamp`（NaN 的比较结果不可依赖）；
/// - 中间运算用 f64、最后一次 `round()`：上游 `qntRToIInit` 也是 double 量化，
///   用 f32 会在 5.0 → 63.5 这类边界上差 1；
/// - 最后再钳一次 0..=127 属于兜底（输入已先钳到 0..=10，理论上不会触发）。
pub fn ui_to_midi(value: f32) -> i32 {
    if !value.is_finite() {
        return MIDI_MIN_VALUE;
    }
    // MIDI 跨度 127 / UI 跨度 10 = 12.7；用 f64 让 5.0 → 63.5 后 round 到 64。
    let scale =
        f64::from(MIDI_MAX_VALUE - MIDI_MIN_VALUE) / f64::from(DFX_UI_MAX_VALUE - DFX_UI_MIN_VALUE);
    let clamped = f64::from(value).clamp(f64::from(DFX_UI_MIN_VALUE), f64::from(DFX_UI_MAX_VALUE));
    // 先减下界再缩放：保证 UI 0.0 精确映射到 MIDI 0。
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
    /// `min_input` 是表第一个下标（通常是 0）；`values` 覆盖
    /// `min_input..min_input+len`，之后不再改变。`calc` 用差值为下标，
    /// 所以 `min_input` 允许为负（bass boost 的 filter 表也用它）。
    fn new(min_input: i32, values: Vec<f32>) -> Self {
        Self { min_input, values }
    }

    /// `QNT_RESPONSE_LINEAR`：首尾线性插值，末项硬设为 `output_max`。
    ///
    /// `size = max_input - min_input + 1`（至少 1），`span` 至少 1，避免
    /// `max_input == min_input` 时除零；下标 0 恒等于 `output_min`。
    /// 末项必须硬写 `output_max`：`output_min + scale*(size-1)` 在 f32 下未必
    /// 恰好等于目标（例如 3.392_920_2 的往返），上游也是直接赋值。
    pub fn linear(min_input: i32, max_input: i32, output_min: f32, output_max: f32) -> Self {
        let size = (max_input - min_input + 1).max(1) as usize;
        let span = (max_input - min_input).max(1) as f32;
        let scale = (output_max - output_min) / span;
        let mut values = Vec::with_capacity(size);
        for index in 0..size {
            values.push(output_min + scale * index as f32);
        }
        // 末项硬写：线性外推的最后一点在 f32 下可能与 output_max 差 1 ULP。
        if let Some(last) = values.last_mut() {
            *last = output_max;
        }
        Self::new(min_input, values)
    }

    /// `QNT_RESPONSE_EXP`：等比数列，末项硬设为 `output_max`。
    ///
    /// 等比数列：`factor = (output_max/output_min)^(1/(size-1))`，先在 f64 里算、
    /// 截成 f32 后再逐项做 f32 乘法（复刻上游 `realtype` 语义）。
    /// 要求 `output_min > 0`：否则 `output_max/output_min` 会变成 inf/NaN，factor
    /// 也跟着坏掉；调用方传的是 `PLY_DECAY_MIN = 0.095`，满足这个前提。
    /// 末项同样硬写，因为连乘的累积误差会让最后一项偏离目标。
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
    ///
    /// 三段步进：0–6 dB 每 0.1（60 项）、6–12 dB 每 0.2（30 项）、12–30 dB 每 0.5
    /// （36 项），合计恰好填满 128 项；三段循环都带 `index >= size` 保护，
    /// 表长改小时不会越界。填充完成后上游会多算一个点，所以把倒数第二项覆盖成
    /// 末项（30 dB）——这是上游的原始行为，不是笔误。最后统一 `10^(dB/20)`
    /// 转线性增益（f64 幂再截 f32）。
    pub fn maxi_boost_dsp(min_input: i32, max_input: i32) -> Self {
        let size = (max_input - min_input + 1).max(2) as usize;
        let mut db = vec![0.0f32; size];
        db[0] = 0.0;
        db[size - 1] = MAXI_GAIN_BOOST_MAX_DB;

        let mut index = 0usize;
        let mut value_index = 0i32;
        // 第一段：0–5.9 dB，步进 0.1。
        while value_index as f32 * 0.1 < 6.0 {
            if index >= size {
                break;
            }
            db[index] = value_index as f32 * 0.1;
            index += 1;
            value_index += 1;
        }
        value_index = 0;
        // 第二段：6.0–11.8 dB，步进 0.2。
        while value_index as f32 * 0.2 + 6.0 < 12.0 {
            if index >= size {
                break;
            }
            db[index] = value_index as f32 * 0.2 + 6.0;
            index += 1;
            value_index += 1;
        }
        value_index = 0;
        // 第三段：12.0–29.5 dB，步进 0.5。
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
    ///
    /// 输入小于 `min_input` 或超过表尾都返回 `None`；调用方必须自己兜底
    /// （`EffectQuantizers` 的 `apply_*` 因此都返回 `Option`）。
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
///
/// 每个表都以 MIDI 值为下标：0 ↔ UI 0.0、127 ↔ UI 10.0。
/// `fidelity` → Aural drive（0–3.39292），`ambience` → decay（0.095–0.95），
/// `dynamic_boost` → 线性增益（1.0–31.62），`spaciousness` → Wide intensity（0–0.7），
/// `room_size` → Lex roomsize（0.5–1.5），`bass_boost` → dB 曲线（0–15，供
/// `BassBoostTable` 使用）。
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
    /// 建六个表（上游 `dfxpQntInit` 的一次性初始化）。
    ///
    /// 总共 6×128 个 f32，很小；在控制侧构造（`Effects::new`），音频线程只读。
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
    ///
    /// 返回 `drive ∈ [0, AURAL_DRIVE_MAX * 0.8]`（约 3.39292）；`None` 只在
    /// MIDI 越界时出现（`ui_to_midi` 已钳位，所以实际不会发生）。
    pub fn apply_fidelity(&self, value: f32) -> Option<f32> {
        let midi = ui_to_midi(value);
        let drive = self.fidelity.calc(midi)?;
        Some(drive)
    }

    /// `dfxp_CommunicateAmbience`：返回 `(wet, dry, decay, lat6_coeff)`。
    ///
    /// 上游把 room size 硬编码成 64，先取对应 roomsize（0.5–1.5），再用
    /// `decay^roomsize` 补偿，lat6 系数 = clamp(decay + 0.15, 0.25, 0.5)。
    ///
    /// wet/dry 曲线：liveliness > 40 直接用满值（wet = 0.273、dry = 0.897）；
    /// 12 < liveliness ≤ 40 时 wet 从 0 线性升到 0.273，dry 从 1.0 降到 0.897；
    /// liveliness ≤ 12 时 `bypassed = true`，此时 wet 为 0 或略负（上游就是这样
    /// 算的，调用方应看 `bypassed` 而不是看 wet 正负）。
    /// `bypassed` 与 wet 同时给出是上游结构：旁路判断和增益计算是分开写的。
    pub fn ambience_parameters(&self, value: f32) -> Option<AmbienceParameters> {
        let liveliness = ui_to_midi(value);
        let roomsize = self.room_size.calc(PLAIN_LEX_ROOM_SIZE_MIDI)?;
        let decay = self.ambience.calc(liveliness)?;
        let dsp_decay = f64::from(decay).powf(f64::from(roomsize)) as f32;
        let lat6 = (dsp_decay + 0.15).clamp(0.25, 0.5);
        // 40 以上是“满混响”平台；12–40 之间线性过渡（wet 升、dry 降）。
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
    ///
    /// 0.0 → 0.0、10.0 → 0.7；Wide 内部再乘中心/侧向斜率，
    /// 所以这里不需要额外缩放。
    pub fn apply_surround(&self, value: f32) -> Option<f32> {
        let midi = ui_to_midi(value);
        self.spaciousness.calc(midi)
    }

    /// `dfxp_CommunicateDynamicBoost`：先按 0.7 缩放 MIDI 值，再查表得线性增益。
    ///
    /// 注意缩放用的是 `as i32`（向零截断）而不是四舍五入——上游就是
    /// `(int)(midi * PLY_OPTIMIZER_BOOST_MAX_SCALE)`，改成 `round` 会让若干档
    /// 差一个表项。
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

    // 契约：两端精确命中 0/127，越界钳位，中间 5.0 四舍五入到 64。
    #[test]
    fn ui_to_midi_hits_both_ends() {
        assert_eq!(ui_to_midi(0.0), 0);
        assert_eq!(ui_to_midi(10.0), 127);
        assert_eq!(ui_to_midi(-3.0), 0);
        assert_eq!(ui_to_midi(99.0), 127);
        assert_eq!(ui_to_midi(5.0), 64);
    }

    // 契约：线性表端点精确，64 → 1.7101，越界返回 None。
    #[test]
    fn linear_table_has_exact_endpoints() {
        let table = MidiTable::linear(0, 127, 0.0, 3.392_920_2);
        assert_eq!(table.len(), 128);
        assert_eq!(table.calc(0), Some(0.0));
        assert_eq!(table.calc(127), Some(3.392_920_2));
        assert!(table.calc(128).is_none());
        assert!((table.calc(64).unwrap() - 1.710_1).abs() < 1e-3);
    }

    // 契约：等比表相邻项比值恒定（1e-5 内），端点精确。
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

    // 契约：128 项；MIDI 0 是单位直通的关段，MIDI 127 是开段提升。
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

    // 契约：系数依赖采样率（同一 MIDI 在 44.1k/48k 下不同），所以换率必须重建表。
    #[test]
    fn bass_boost_table_depends_on_sample_rate() {
        let at_44 = BassBoostTable::new(44_100.0).calc(100).expect("44.1k");
        let at_48 = BassBoostTable::new(48_000.0).calc(100).expect("48k");
        assert!(
            (at_44.b0 - at_48.b0).abs() > 1e-6,
            "不同采样率应给出不同系数"
        );
    }

    // 契约：0 dB → 1.0、30 dB → 31.62、第 60 项 ≈ 6 dB（1.9953）。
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

    // 契约：UI 0 → drive 0，UI 10 → drive 上限 3.39292。
    #[test]
    fn fidelity_maps_to_aural_drive() {
        let quantizers = EffectQuantizers::new();
        let drive_zero = quantizers.apply_fidelity(0.0).unwrap();
        let drive_full = quantizers.apply_fidelity(10.0).unwrap();
        assert!(drive_zero.abs() < 1e-6);
        assert!((drive_full - 3.392_920_2).abs() < 1e-4);
    }

    // 契约：≤12 旁路且 wet≈0；9.0 对应满 wet/dry；lat6 落在 0.25–0.5。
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

    // 契约：surround 上限 0.7；dynamic boost 0 → 1.0、10 → (1, 32)。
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
///
/// 系数由 `eq::design_parametric` 按 `(sample_rate, 90 Hz, boost_db, Q=2.5)`
/// 生成；`on == false` 时调用方必须直接透传，不能拿这套系数去滤波。
/// `a1 == b1` 不是笔误：上游 `filtCalcParametric` 里就令 `f->a1 = f->b1`。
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
///
/// 表在构造时按采样率算好 128 组系数，查表 O(1)；换采样率必须重建
/// （`Play::set_sample_rate` 会重建整个 `Play`）。
#[derive(Debug, Clone)]
pub struct BassBoostTable {
    filters: Vec<BassBoostFilter>,
}

impl BassBoostTable {
    /// `DSP_PLY_BASSBOOST_*` 常量。
    /// 增强下限 0 dB：`boost_db == 0` 时写单位直通、`on = false`。
    pub const MIN_DB: f32 = 0.0;
    /// 增强上限 15 dB（`set_bass_boost` 会把 dB 钳到这个区间）。
    pub const MAX_DB: f32 = 15.0;
    /// 搁架滤波器的中心频率（Hz），全表固定不随 MIDI 变化。
    pub const CENTER_HZ: f32 = 90.0;
    /// 搁架滤波器的 Q，固定 2.5（上游常量）。
    pub const Q: f32 = 2.5;

    /// 按采样率建表（`array_size = 128`，MIDI 0..=127）。
    ///
    /// `sample_rate` 必须为正有限值；本函数不校验（上游也不校验），由 `Play` /
    /// `Processor` 的采样率入口保证。`boost_db` 按
    /// `MIN_DB + index * (MAX_DB-MIN_DB)/127` 线性递增，MIDI 0 恰好为 0 dB。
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
            // 上游 filtCalcParametric 里 `a1 = b1`，这里把 b1 同时写进 a1；
            // 不要“修正”成独立系数，否则对拍立刻失败。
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
    ///
    /// `midi < 0` 与 `midi >= 128` 都拒绝；返回的是拷贝（`BassBoostFilter: Copy`），
    /// 调用方可以把它存进每声道状态而不必持有表引用。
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
