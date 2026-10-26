// SPDX-License-Identifier: AGPL-3.0-or-later
//! 把 UI 的效果值（0–10）真正写进 [`Play`] 的效果链。
//!
//! 上游这一步在 `ptutil/dfxp/dfxpComm.cpp` 的 `dfxp_Communicate*` 系列里：
//! MIDI 值先按 music mode 变形（speech/music2 的衰减或放大），再查量化表，
//! 最后写进各子模块的参数区。这里把同样的事做在 Rust 侧，唯一区别是直接
//! 调子模块的 setter，而不是往共享内存写数字。

use crate::mapping::{
    AmbienceParameters, BassBoostTable, EffectQuantizers, MIDI_MAX_VALUE, PLAIN_LEX_ROOM_SIZE_MIDI,
    ui_to_midi,
};
use crate::play::{BassCoefficients, Play};

/// 上游 `DFX_UI_MUSIC_MODE_*`。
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
    pub fn code(self) -> i32 {
        match self {
            MusicMode::Music1 => 1,
            MusicMode::Music2 => 2,
            MusicMode::Speech => 3,
        }
    }
}

/// 五个 UI 旋钮的值，范围与 `model::Effect` 一致：0–10。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct EffectValues {
    pub fidelity: f32,
    pub ambience: f32,
    pub surround: f32,
    pub dynamic_boost: f32,
    pub bass: f32,
}

/// 效果开关 + 全局 bypass。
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
#[derive(Debug, Clone)]
pub struct Effects {
    quantizers: EffectQuantizers,
    bass_table: BassBoostTable,
    sample_rate: f32,
    mode: MusicMode,
}

impl Effects {
    /// 按采样率建表（bass 系数表依赖采样率）。
    pub fn new(sample_rate: f32) -> Self {
        Self {
            quantizers: EffectQuantizers::new(),
            bass_table: BassBoostTable::new(sample_rate),
            sample_rate,
            mode: MusicMode::Music1,
        }
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 采样率变化时重建 bass 表。
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        if sample_rate == self.sample_rate {
            return;
        }
        self.sample_rate = sample_rate;
        self.bass_table = BassBoostTable::new(sample_rate);
    }

    pub fn mode(&self) -> MusicMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: MusicMode) {
        self.mode = mode;
    }

    /// MIDI 值按 music mode 变形（对应上游每个 `dfxp_Communicate*` 开头的 switch）。
    fn warped_midi(&self, value: f32, factor: f32) -> i32 {
        let midi = ui_to_midi(value);
        let warped = (midi as f32 * factor) as i32;
        warped.clamp(0, MIDI_MAX_VALUE)
    }

    /// 计算全部参数但不落到 `Play` 上。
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
            _ => (ui_to_midi(values.ambience) as f32 * MUSIC_MODE2_AMBIENCE_FACTOR) / 12.7,
        };
        let ambience = self
            .quantizers
            .ambience_parameters(ambience_value)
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
            bass_on: bass_on && switches.bass && !switches.bypass,
            aural_on: switches.fidelity && aural_drive > 0.0 && !switches.bypass,
            lex_on: switches.ambience && !ambience.bypassed && !switches.bypass,
            wide_on: switches.surround && wide_intensity > 0.0 && !switches.bypass,
        }
    }

    /// 计算并写进 `Play` 的五个子模块。
    pub fn apply(
        &self,
        play: &mut Play,
        values: &EffectValues,
        switches: &EffectSwitches,
    ) -> AppliedEffects {
        let applied = self.compute(values, switches);

        play.aural_mut().set_drive(applied.aural_drive);
        play.set_aural_on(applied.aural_on);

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

    #[test]
    fn ambience_above_twelve_lights_the_lex() {
        let effects = Effects::new(48_000.0);
        let applied = effects.compute(&full(), &all_on());
        assert!(applied.lex_on);
        assert!((applied.ambience.lat6_coeff - 0.5).abs() < 1e-6);
        assert!(applied.ambience.decay < 1.0 && applied.ambience.decay > 0.0);
    }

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

    #[test]
    fn bass_midi_maps_to_a_boost_filter() {
        let effects = Effects::new(48_000.0);
        let applied = effects.compute(&full(), &all_on());
        assert!(applied.bass_on);
        assert!(applied.bass.b0 > 1.0);
    }

    #[test]
    fn apply_touches_every_submodule() {
        let effects = Effects::new(48_000.0);
        let mut play = Play::new(48_000.0);
        let applied = effects.apply(&mut play, &full(), &all_on());
        assert_eq!(play.aural().drive(), applied.aural_drive);
        assert_eq!(play.wide().intensity(), applied.wide_intensity);
    }
}
