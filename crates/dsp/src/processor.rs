// SPDX-License-Identifier: AGPL-3.0-or-later
//! `Processor`：把 EQ 与 Play 链按上游顺序串起来，并吃 [`DspCommand`] 更新参数。
//!
//! 上游 `dfxpModifyRealtypeSamples` 的顺序是「EQ → 双耳 → 环绕重排 → `ply0`」，
//! 本仓 v1 没有双耳与声道重排，因此就是「EQ → Play」。`power` 关掉即直通
//! （上游 bypass 也是干拷贝）。

use crate::command::DspCommand;
use crate::effects::{EffectSwitches, EffectValues, Effects, MusicMode};
use crate::eq::GraphicEq;
use crate::play::Play;

/// 一条完整的处理流水（EQ + Play）。
pub struct Processor {
    sample_rate: f32,
    eq: GraphicEq,
    play: Play,
    effects: Effects,
    values: EffectValues,
    switches: EffectSwitches,
    mode: MusicMode,
    power: bool,
    eq_on: bool,
}

impl Processor {
    /// 按采样率建一条默认流水（EQ 10 段、效果全开、power 开）。
    pub fn new(sample_rate: f32) -> Self {
        let value = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            crate::eq::DEFAULT_LAST_BAND_HZ.max(48_000.0)
        };
        let mut processor = Self {
            sample_rate: value,
            eq: GraphicEq::new(10, value),
            play: Play::new(value),
            effects: Effects::new(value),
            values: EffectValues::default(),
            switches: EffectSwitches::default(),
            mode: MusicMode::Music1,
            power: true,
            eq_on: true,
        };
        processor.reapply_effects();
        processor
    }

    /// 当前采样率。
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 换采样率（EQ 与 Play 一起重建，避免带旧系数的状态）。
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return;
        }
        self.sample_rate = sample_rate;
        self.eq.set_sample_rate(sample_rate);
        self.play.set_sample_rate(sample_rate);
        self.effects.set_sample_rate(sample_rate);
        self.reapply_effects();
    }

    /// 总开关：关闭即直通。
    pub fn power(&self) -> bool {
        self.power
    }

    /// 设置总开关。
    pub fn set_power(&mut self, power: bool) {
        self.power = power;
    }

    /// EQ 视图。
    pub fn eq(&self) -> &GraphicEq {
        &self.eq
    }

    /// EQ 可变视图。
    pub fn eq_mut(&mut self) -> &mut GraphicEq {
        &mut self.eq
    }

    /// Play 链视图。
    pub fn play(&self) -> &Play {
        &self.play
    }

    /// Play 链可变视图。
    pub fn play_mut(&mut self) -> &mut Play {
        &mut self.play
    }

    /// 效果映射层视图。
    pub fn effects(&self) -> &Effects {
        &self.effects
    }

    /// 应用一条命令；返回是否真的改变了状态（未知效果索引返回 `false`）。
    pub fn apply(&mut self, command: DspCommand) -> bool {
        match command {
            DspCommand::Power(on) => {
                self.power = on;
                true
            }
            DspCommand::MasterGain(db) => {
                self.eq.set_master_gain_db(db);
                true
            }
            DspCommand::Balance(db) => {
                self.eq.set_balance_db(db);
                true
            }
            DspCommand::Leveling(value) => {
                self.eq.set_volume_leveling(value);
                true
            }
            DspCommand::EqOn(on) => {
                self.eq_on = on;
                true
            }
            DspCommand::NumBands(bands) => {
                let bands = usize::from(bands);
                if bands == 0 {
                    return false;
                }
                self.eq = GraphicEq::new(bands, self.sample_rate);
                true
            }
            DspCommand::EqBand {
                index,
                frequency,
                gain_db,
            } => {
                let index = usize::from(index);
                let mut changed = self.eq.set_band_frequency(index, frequency);
                changed |= self.eq.set_band_gain(index, gain_db);
                changed
            }
            DspCommand::EffectValue { effect, value } => {
                let Some(slot) = effect_slot(effect) else {
                    return false;
                };
                set_value(&mut self.values, slot, value);
                self.reapply_effects();
                true
            }
            DspCommand::EffectOn { effect, on } => {
                let Some(slot) = effect_slot(effect) else {
                    return false;
                };
                set_switch(&mut self.switches, slot, on);
                self.reapply_effects();
                true
            }
            DspCommand::Mode(mode) => {
                let Some(mode) = mode_from_code(mode) else {
                    return false;
                };
                self.mode = mode;
                self.effects.set_mode(mode);
                self.reapply_effects();
                true
            }
            DspCommand::Bypass(on) => {
                self.switches.bypass = on;
                self.reapply_effects();
                true
            }
        }
    }

    /// 处理一块交错 f32；`power` 关闭时原样返回 `true`（直通）。
    pub fn process(&mut self, buffer: &mut [f32], frames: usize, channels: usize) -> bool {
        if !self.power || channels == 0 || frames == 0 {
            return true;
        }
        let expected = frames.saturating_mul(channels);
        if buffer.len() < expected {
            return false;
        }
        let block = &mut buffer[..expected];
        if self.eq_on && !self.eq.process(block, channels) {
            return false;
        }
        self.play.process(block, frames, channels)
    }

    fn reapply_effects(&mut self) {
        self.effects.set_mode(self.mode);
        let _ = self
            .effects
            .apply(&mut self.play, &self.values, &self.switches);
    }
}

/// 效果索引 → `EffectValues` 的槽位（与 `voxficere_model::Effect` 的顺序一致）。
fn effect_slot(effect: u8) -> Option<usize> {
    match effect {
        0..=4 => Some(usize::from(effect)),
        _ => None,
    }
}

fn set_value(values: &mut EffectValues, slot: usize, value: f32) {
    match slot {
        0 => values.fidelity = value,
        1 => values.ambience = value,
        2 => values.surround = value,
        3 => values.dynamic_boost = value,
        4 => values.bass = value,
        _ => {}
    }
}

fn set_switch(switches: &mut EffectSwitches, slot: usize, on: bool) {
    match slot {
        0 => switches.fidelity = on,
        1 => switches.ambience = on,
        2 => switches.surround = on,
        3 => switches.dynamic_boost = on,
        4 => switches.bass = on,
        _ => {}
    }
}

fn mode_from_code(code: u8) -> Option<MusicMode> {
    match code {
        1 => Some(MusicMode::Music1),
        2 => Some(MusicMode::Music2),
        3 => Some(MusicMode::Speech),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn sine(frames: usize, channels: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|frame| {
                let value = (frame as f32 * 0.05).sin() * 0.2;
                std::iter::repeat_n(value, channels)
            })
            .collect()
    }

    #[test]
    fn bypass_is_transparent_copy() {
        let mut processor = Processor::new(48_000.0);
        processor.set_power(false);
        let mut buffer = sine(64, 2);
        let original = buffer.clone();
        assert!(processor.process(&mut buffer, 64, 2));
        assert_eq!(buffer, original);
    }

    #[test]
    fn command_changes_are_applied_and_audible() {
        let mut processor = Processor::new(48_000.0);
        let mut quiet = sine(1024, 2);
        assert!(processor.process(&mut quiet, 1024, 2));

        processor.apply(DspCommand::EffectValue {
            effect: 4,
            value: 10.0,
        });
        let mut loud = sine(1024, 2);
        assert!(processor.process(&mut loud, 1024, 2));
        assert!(loud.iter().any(|value| *value > 0.2));
    }

    #[test]
    fn invalid_effect_index_is_rejected() {
        let mut processor = Processor::new(48_000.0);
        assert!(!processor.apply(DspCommand::EffectValue {
            effect: 9,
            value: 1.0,
        }));
        assert!(!processor.apply(DspCommand::Mode(7)));
    }

    #[test]
    fn eq_band_commands_reach_the_eq() {
        let mut processor = Processor::new(48_000.0);
        assert!(processor.apply(DspCommand::EqBand {
            index: 3,
            frequency: 1_000.0,
            gain_db: 6.0,
        }));
        let gain = processor.eq().band_gain(3).unwrap();
        assert!((gain - 6.0).abs() < 1e-4);
    }
}
