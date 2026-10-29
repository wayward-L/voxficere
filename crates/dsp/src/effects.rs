// SPDX-License-Identifier: AGPL-3.0-or-later
//! 把 UI 的效果值（0–10）真正写进 [`Play`] 的效果链。
//!
//! 上游这一步在 `ptutil/dfxp/dfxpComm.cpp` 的 `dfxp_Communicate*` 系列里：
//! MIDI 值先按 music mode 变形（speech/music2 的衰减或放大），再查量化表，
//! 最后写进各子模块的参数区。这里把同样的事做在 Rust 侧，唯一区别是直接
//! 调子模块的 setter，而不是往共享内存写数字。

//! 在整条链里的位置：`Processor::apply` 收到 `EffectValue`/`EffectOn`/`Mode`/`Bypass`
//! 后更新 `values`/`switches`/`mode`，再调用 [`Effects::apply`] 把参数写进 [`Play`]；
//! 音频线程的 `Play::process` 才按 Aural → Lex → Wide → bass → headphone → Maximizer 执行。
//! 因此本模块全部运行在控制线程，可以建表/分配；`compute` 是纯函数，`apply` 只写参数。
use crate::mapping::{
    AmbienceParameters, BassBoostTable, EffectQuantizers, MIDI_MAX_VALUE, PLAIN_LEX_ROOM_SIZE_MIDI,
    ui_to_midi,
};
use crate::play::{BassCoefficients, Play};

/// 上游 `DFX_UI_MUSIC_MODE_*`。
///
/// 注意两套编号：[`MusicMode::code`] 是上游按钮值 1/2/3，而
/// `DspCommand::Mode` 用的是 0/1/2，由 `Processor::mode_from_code` 转换；
/// 两者不要混用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MusicMode {
    /// `DFX_UI_MUSIC_MODE_MUSIC1`：不额外变形。
    #[default]
    Music1,
    /// `DFX_UI_MUSIC_MODE_MUSIC2`：ambience / dynamic boost 会衰减。
    Music2,
    /// `DFX_UI_MUSIC_MODE_SPEECH`：fidelity 放大、bass 衰减。
    Speech,
}

impl MusicMode {
    /// 上游的整数编码（1 / 2 / 3，按钮值从 1 开始）。
    /// 上游 `DFX_UI_MUSIC_MODE_*` 的按钮编号（1/2/3）。
    ///
    /// `DspCommand::Mode` 的 0/1/2 是另一套编号，见 `crate::command`；
    /// `Processor::mode_from_code` 负责把 1..=3 映射成这里的枚举。
    pub fn code(self) -> i32 {
        match self {
            MusicMode::Music1 => 1,
            MusicMode::Music2 => 2,
            MusicMode::Speech => 3,
        }
    }
}

/// 五个 UI 旋钮的值，范围与 `model::Effect` 一致：0–10。
///
/// 每个字段独立 0–10（UI 旋钮的原始值）；非有限值会在 `compute` 里经
/// `ui_to_midi` 被当成 0，不需要调用方预处理。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct EffectValues {
    pub fidelity: f32,
    pub ambience: f32,
    pub surround: f32,
    pub dynamic_boost: f32,
    pub bass: f32,
}

/// 效果开关 + 全局 bypass。
///
/// `bypass` 是全局总开关：为 true 时 `compute` 把所有 `*_on` 置 false、`gain_boost`
/// 归 0，但它**不**清零派生参数（`aural_drive`/`ambience` 等仍算出来），
/// 这样 bypass 解除后可以立刻恢复。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectSwitches {
    pub bypass: bool,
    pub fidelity: bool,
    pub ambience: bool,
    pub surround: bool,
    pub dynamic_boost: bool,
    pub bass: bool,
}

impl Default for EffectSwitches {
    fn default() -> Self {
        Self {
            bypass: false,
            fidelity: true,
            ambience: true,
            surround: true,
            dynamic_boost: true,
            bass: true,
        }
    }
}

/// 一次性算出的全部参数，便于测试与诊断（上游没有对应结构）。
///
/// `gain_boost == 0.0` 是“关闭”哨兵：`Play::maximizer_mut().set_gain_boost` 会把
/// 小于 1.06 的值钳成 1.06（不提升），所以这里不用 1.0 表示关闭。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AppliedEffects {
    /// Aural drive。
    pub aural_drive: f32,
    /// ambience 派生参数。
    pub ambience: AmbienceParameters,
    /// Wide intensity。
    pub wide_intensity: f32,
    /// Maximizer 的线性增益上限。
    pub gain_boost: f32,
    /// bass biquad 系数。
    pub bass: BassCoefficients,
    /// bass 滤波器是否生效。
    pub bass_on: bool,
    /// 各效果最终是否参与处理（含 music mode / 开关 / 旋钮位置）。
    pub aural_on: bool,
    pub lex_on: bool,
    pub wide_on: bool,
}

/// `dfxp_Communicate*` 的 Rust 版：UI 值 → 模块参数。
///
/// 字段都是控制侧数据：两张表（量化表、bass 系数表）在 `new` 时建好，
/// `compute`/`apply` 只读；`sample_rate` 用于算 Maximizer 的前瞻延迟。
/// 音频线程不持有本结构，所以这里可以放心分配/克隆。
#[derive(Debug, Clone)]
pub struct Effects {
    quantizers: EffectQuantizers,
    bass_table: BassBoostTable,
    sample_rate: f32,
    mode: MusicMode,
}

impl Effects {
    /// 按采样率建表（bass 系数表依赖采样率）。
    ///
    /// `sample_rate` 必须为正有限值（`BassBoostTable` 不校验）；由
    /// `Processor::new` / `Play::new` 的入口保证。非法值会让 bass 系数变成
    /// NaN/inf，进而污染 `Play` 的滤波器状态。
    pub fn new(sample_rate: f32) -> Self {
        Self {
            quantizers: EffectQuantizers::new(),
            bass_table: BassBoostTable::new(sample_rate),
            sample_rate,
            mode: MusicMode::Music1,
        }
    }

    /// 当前采样率（bass 系数表与 Maximizer 前瞻延迟都基于它）。
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 采样率变化时重建 bass 表。
    ///
    /// 采样率相同则直接返回：`Processor` 每收到一个 `EffectValue` 都会
    /// `reapply_effects`，不比较的话会反复重建 128 项系数表（控制线程上不必要的分配）。
    /// 注意 `NaN != NaN`，传 NaN 会每次重建；调用方应先校验。
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        if sample_rate == self.sample_rate {
            return;
        }
        self.sample_rate = sample_rate;
        self.bass_table = BassBoostTable::new(sample_rate);
    }

    /// 当前 music mode（决定 `compute` 里各路的 MIDI 变形系数）。
    pub fn mode(&self) -> MusicMode {
        self.mode
    }

    /// 设置 music mode；只影响后续 `compute`，不会自己重写 `Play` 参数
    /// （调用方需要再 `apply` 一次，`Processor::apply` 就是这么做的）。
    pub fn set_mode(&mut self, mode: MusicMode) {
        self.mode = mode;
    }

    /// MIDI 值按 music mode 变形（对应上游每个 `dfxp_Communicate*` 开头的 switch）。
    /// 先 `ui_to_midi` 再乘 `factor`，最后钳回 0..=127。
    ///
    /// `as i32` 是向零截断（上游同样在整数域截断），不是四舍五入；
    /// 例如 midi=127、factor=0.34 → 43.18 → 43。
    fn warped_midi(&self, value: f32, factor: f32) -> i32 {
        let midi = ui_to_midi(value);
        let warped = (midi as f32 * factor) as i32;
        warped.clamp(0, MIDI_MAX_VALUE)
    }

    /// 计算全部参数但不落到 `Play` 上。
    /// 纯函数：不修改 `self`，也不碰 `Play`。`apply` 先调它再逐项写入，
    /// 所以返回值同时也是“本次实际生效参数”的诊断快照。
    ///
    /// 各路计算彼此独立（只依赖 `values`/`switches`/`mode`），顺序沿用上游
    /// `dfxp_Communicate*` 的书写顺序，不影响结果。
    pub fn compute(&self, values: &EffectValues, switches: &EffectSwitches) -> AppliedEffects {
        // Fidelity → Aural drive（speech 模式放大 1.6 倍）。
        let fidelity_midi = match self.mode {
            MusicMode::Speech => self.warped_midi(values.fidelity, SPEECH_FIDELITY_FACTOR),
            _ => ui_to_midi(values.fidelity),
        };
        let aural_drive = self.quantizers.fidelity.calc(fidelity_midi).unwrap_or(0.0);

        // Ambience → Lex（music2/speech 衰减 0.34 倍）。
        let ambience_value = match self.mode {
            MusicMode::Music1 => values.ambience,
            // music2/speech：先量化成 MIDI、乘 0.34，再除以 12.7 换回 0–10 的 UI
            // 尺度——因为 ambience_parameters 内部还会再量化一次，上游就是“衰减后重新量化”。
            _ => (ui_to_midi(values.ambience) as f32 * MUSIC_MODE2_AMBIENCE_FACTOR) / 12.7,
        };
        let ambience = self
            .quantizers
            .ambience_parameters(ambience_value)
            // 量化表覆盖整个 0..=127，理论上不会失败；兜底成“旁路 + 全干声”。
            .unwrap_or(AmbienceParameters {
                bypassed: true,
                decay: 0.0,
                lat6_coeff: 0.25,
                wet_gain: 0.0,
                dry_gain: 1.0,
                midi: 0,
            });

        // Surround → Wide intensity。
        let wide_intensity = self
            .quantizers
            .apply_surround(values.surround)
            .unwrap_or(0.0);

        // Dynamic boost → Maximizer 的线性增益上限（开关关掉或 bypass 时给最小值）。
        // bypass 或开关关掉时给 0（哨兵），而不是 1.0：Maximizer 会把 <1.06 钳成 1.06。
        let gain_boost = if switches.bypass || !switches.dynamic_boost {
            0.0
        } else {
            let midi = match self.mode {
                MusicMode::Music1 => ui_to_midi(values.dynamic_boost),
                _ => self.warped_midi(values.dynamic_boost, MUSIC_MODE2_DYNAMIC_BOOST_FACTOR),
            };
            self.quantizers
                .dynamic_boost_gain(midi as f32 / 12.7)
                .unwrap_or(0.0)
        };

        // Bass → 单段 biquad 系数。
        let bass_midi = match self.mode {
            MusicMode::Speech => self.warped_midi(values.bass, SPEECH_BASS_BOOST_FACTOR),
            _ => ui_to_midi(values.bass),
        };
        // Play 的 bass biquad 只用 b0/b1/b2/a2（a1 恒等于 b1），所以这里不搬 a1。
        let (bass, bass_on) = match self.bass_table.calc(bass_midi) {
            Some(filter) => (
                BassCoefficients {
                    b0: filter.b0,
                    b1: filter.b1,
                    b2: filter.b2,
                    a2: filter.a2,
                },
                filter.on,
            ),
            None => (BassCoefficients::default(), false),
        };

        AppliedEffects {
            aural_drive,
            ambience,
            wide_intensity,
            gain_boost,
            bass,
            // bass_on 用表里的 `on`：0 dB 时上游已把系数写成单位直通并置 false。
            // 其余三个 on 要求参数非零，参数为 0 时直接跳过该级（输出等价，省 CPU）。
            bass_on: bass_on && switches.bass && !switches.bypass,
            aural_on: switches.fidelity && aural_drive > 0.0 && !switches.bypass,
            lex_on: switches.ambience && !ambience.bypassed && !switches.bypass,
            wide_on: switches.surround && wide_intensity > 0.0 && !switches.bypass,
        }
    }

    /// 计算并写进 `Play` 的五个子模块。
    /// 把 `compute` 的结果写进 `Play` 的五个子模块：Aural drive、Lex（roomsize
    /// 固定 64 → 1.0，decay/lat6/wet/dry）、Wide intensity、Maximizer
    /// （gain_boost + 前瞻延迟 `sample_rate*0.00075`）、bass biquad。
    ///
    /// 副作用：`Lex::set_roomsize` 可能重建延迟线，`Maximizer::set_max_delay`
    /// 在值变化时会清空两声道延迟状态。所以不要在音频线程调用，也不要每
    /// quantum 调用；上游同样把这一步放在参数通信里。
    pub fn apply(
        &self,
        play: &mut Play,
        values: &EffectValues,
        switches: &EffectSwitches,
    ) -> AppliedEffects {
        let applied = self.compute(values, switches);

        play.aural_mut().set_drive(applied.aural_drive);
        play.set_aural_on(applied.aural_on);

        // 上游把 ambience 的 room size 硬编码成 MIDI 64（对应 1.0），UI 没有这个旋钮。
        let lex = play.lex_mut();
        lex.set_roomsize(
            self.quantizers
                .room_size
                .calc(PLAIN_LEX_ROOM_SIZE_MIDI)
                .unwrap_or(1.0),
        );
        lex.set_decay(applied.ambience.decay);
        lex.set_lat6_coeff(applied.ambience.lat6_coeff);
        lex.set_wet_gain(applied.ambience.wet_gain);
        lex.set_dry_gain(applied.ambience.dry_gain);
        play.set_lex_on(applied.lex_on);

        play.wide_mut().set_intensity(applied.wide_intensity);
        play.set_wide_on(applied.wide_on);

        play.maximizer_mut().set_gain_boost(applied.gain_boost);
        // 前瞻延迟 ≈ 0.75 ms；48 kHz 下 `as u32` 截断成 36 个样本。
        play.maximizer_mut()
            .set_max_delay((self.sample_rate * MAXI_LOOK_AHEAD_DELAY) as u32);

        play.set_bass(applied.bass);
        play.set_bass_on(applied.bass_on);

        applied
    }
}

/// `DFXP_SPEECH_MODE_FIDELITY_FACTOR`。
const SPEECH_FIDELITY_FACTOR: f32 = 1.6;
/// `DFXP_MUSIC_MODE2_AMBIENCE_FACTOR`。
const MUSIC_MODE2_AMBIENCE_FACTOR: f32 = 0.34;
/// `DFXP_MUSIC_MODE2_DYNAMIC_BOOST_FACTOR` / `DFXP_SPEECH_MODE_DYNAMIC_BOOST_FACTOR`。
const MUSIC_MODE2_DYNAMIC_BOOST_FACTOR: f32 = 1.8;
/// `DFXP_SPEECH_MODE_BASS_BOOST_FACTOR`。
const SPEECH_BASS_BOOST_FACTOR: f32 = 0.25;
/// `MAXI_LOOK_AHEAD_DELAY`（秒）。
const MAXI_LOOK_AHEAD_DELAY: f32 = 0.00075;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn all_on() -> EffectSwitches {
        EffectSwitches::default()
    }

    fn full() -> EffectValues {
        EffectValues {
            fidelity: 10.0,
            ambience: 10.0,
            surround: 10.0,
            dynamic_boost: 10.0,
            bass: 10.0,
        }
    }

    // 契约：旋钮全 0 时三个 on 全 false，bass 系数回到单位冲激。
    #[test]
    fn zero_switches_turn_every_module_off() {
        let effects = Effects::new(48_000.0);
        let mut values = EffectValues {
            fidelity: 0.0,
            ..EffectValues::default()
        };
        values.ambience = 0.0;
        values.surround = 0.0;
        values.bass = 0.0;
        let applied = effects.compute(&values, &EffectSwitches::default());
        assert!(!applied.aural_on);
        assert!(!applied.lex_on, "ambience 0 在 12 以下，应当旁路");
        assert!(!applied.wide_on);
        assert_eq!(applied.bass, BassCoefficients::default());
    }

    // 契约：fidelity 10 → Aural drive 3.39292（与上游表一致，容差 1e-3）。
    #[test]
    fn fidelity_reaches_the_same_drive_as_the_reference_table() {
        let effects = Effects::new(48_000.0);
        let applied = effects.compute(&full(), &all_on());
        assert!(
            (applied.aural_drive - 3.392_92).abs() < 1e-3,
            "{}",
            applied.aural_drive
        );
        assert!(applied.aural_on);
    }

    // 契约：speech 模式放大 1.6 倍且被表上限钳住，所以 8 与 10 的 drive 单调不降。
    #[test]
    fn speech_mode_boosts_fidelity_into_saturation() {
        let mut effects = Effects::new(48_000.0);
        effects.set_mode(MusicMode::Speech);
        let quiet = EffectValues {
            fidelity: 8.0,
            ..EffectValues::default()
        };
        let loud = EffectValues {
            fidelity: 10.0,
            ..EffectValues::default()
        };
        assert!(
            effects.compute(&loud, &all_on()).aural_drive
                >= effects.compute(&quiet, &all_on()).aural_drive
        );
    }

    // 契约：ambience 10 → 满 wet，lat6 恰好被钳到 0.5，decay 在 (0,1) 内。
    #[test]
    fn ambience_above_twelve_lights_the_lex() {
        let effects = Effects::new(48_000.0);
        let applied = effects.compute(&full(), &all_on());
        assert!(applied.lex_on);
        assert!((applied.ambience.lat6_coeff - 0.5).abs() < 1e-6);
        assert!(applied.ambience.decay < 1.0 && applied.ambience.decay > 0.0);
    }

    // 契约：surround 10 → Wide intensity 0.7（表上限），且 wide_on。
    #[test]
    fn surround_reaches_the_widener_ceiling() {
        let effects = Effects::new(48_000.0);
        let applied = effects.compute(&full(), &all_on());
        assert!(
            (applied.wide_intensity - 0.7).abs() < 1e-6,
            "{}",
            applied.wide_intensity
        );
        assert!(applied.wide_on);
    }

    // 契约：全局 bypass 时 gain_boost 归 0 且 bass 不生效（参数仍算出，只是不写）。
    #[test]
    fn bypass_zeroes_dynamic_boost_and_bass() {
        let effects = Effects::new(48_000.0);
        let switches = EffectSwitches {
            bypass: true,
            ..EffectSwitches::default()
        };
        let applied = effects.compute(&full(), &switches);
        assert_eq!(applied.gain_boost, 0.0);
        assert!(!applied.bass_on);
    }

    // 契约：bass 10 → 15 dB 提升系数（b0 > 1）且 on。
    #[test]
    fn bass_midi_maps_to_a_boost_filter() {
        let effects = Effects::new(48_000.0);
        let applied = effects.compute(&full(), &all_on());
        assert!(applied.bass_on);
        assert!(applied.bass.b0 > 1.0);
    }

    // 契约：apply 真的写进 Play——Aural drive 与 Wide intensity 与 compute 一致。
    #[test]
    fn apply_touches_every_submodule() {
        let effects = Effects::new(48_000.0);
        let mut play = Play::new(48_000.0);
        let applied = effects.apply(&mut play, &full(), &all_on());
        assert_eq!(play.aural().drive(), applied.aural_drive);
        assert_eq!(play.wide().intensity(), applied.wide_intensity);
    }
}
