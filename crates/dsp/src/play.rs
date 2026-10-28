// SPDX-License-Identifier: AGPL-3.0-or-later
//! DFX 的 `ply0`：把各个 DSP 模块按上游顺序串成一条处理链。
//!
//! 上游 `Play32.c` 的 `DSPS_PLAY_PROCESS` 顺序是：
//!
//! ```text
//! bypass?                                  直接返回
//! 人声消除（vocal_elim_on，DFX 默认关）
//! Aural（activator_on）                     fidelity
//! Lex 混响（ambience_on）                   ambience
//! Wide（widener_on）                        surround
//! bass boost 单段 biquad（bassboost_on）     bass
//! 耳机交叉馈入 + Dly8（headphone_on）
//! Maximizer                                永远执行
//! ```
//!
//! 人声消除是一段 4 阶巴特沃斯带阻 + 中置相减，只在 `vocal_elim_on` 且
//! `vocal_elim_val != 0` 时跑，DFX 默认两者都是 0，所以这里暂不移植。

use crate::aural::Aural;
use crate::dly8::Dly8;
use crate::lex::Lex;
use crate::maximizer::Maximizer;
use crate::wide::Wide;

/// 耳机交叉馈入的延迟（秒）。上游注释：0.227 ms 在 44.1 kHz 下是 10 个样本。
pub const HEAD_DELAY_SECONDS: f32 = 0.227e-3;

/// 交叉馈入增益（`PLY_HEADPHONE_CROSSGAIN`）。
pub const CROSSFEED_GAIN: f32 = 0.707;

/// 上游把交叉馈入整段放在 `#ifdef PLY_DO_CROSS_FEED` 里，而该宏在整个仓库里
/// 从未定义过 —— 也就是说实际发行版（我们的参考实现也是）只跑 Dly8，不做
/// 交叉馈入。这里如实反映构建结果，开关留给以后真要启用时用。
pub const CROSS_FEED_ENABLED: bool = false;

/// 单段 biquad 的系数，对应 `DSP_PLAY_B0/B1/B2/A1/A2`。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BassCoefficients {
    pub b0: f32,
    pub b1: f32,
    pub b2: f32,
    pub a2: f32,
}

impl Default for BassCoefficients {
    fn default() -> Self {
        // 上游 init 里是单位增益的单位冲激响应。
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a2: 0.0,
        }
    }
}

/// 串好的处理链。
pub struct Play {
    sample_rate: f32,
    stereo: bool,
    aural: Aural,
    lex: Lex,
    wide: Wide,
    dly8: Dly8,
    maximizer: Maximizer,
    bass: BassCoefficients,
    bass_state: [[f32; 2]; 2],
    aural_on: bool,
    lex_on: bool,
    wide_on: bool,
    bass_on: bool,
    headphone_on: bool,
    head_delay: usize,
    head_buffer: Vec<f32>,
    head_index: usize,
}

impl Play {
    /// 按采样率建一条链，各模块用上游的默认参数。
    pub fn new(sample_rate: f32) -> Self {
        let rate = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };

        let mut aural = Aural::new(rate);
        aural.set_wet_gain(0.377_953);
        aural.set_dry_gain(0.622_047);

        let mut lex = Lex::new(rate);
        lex.set_wet_gain(0.21 * 1.3);
        lex.set_dry_gain(0.69 * 1.3);

        let mut maximizer = Maximizer::new(rate);
        maximizer.set_wet_gain(1.0);
        maximizer.set_dry_gain(0.0);

        Self {
            sample_rate: rate,
            stereo: true,
            aural,
            lex,
            wide: Wide::new(),
            dly8: Dly8::new(rate),
            maximizer,
            bass: BassCoefficients::default(),
            bass_state: [[0.0; 2]; 2],
            aural_on: true,
            lex_on: true,
            wide_on: true,
            bass_on: false,
            headphone_on: false,
            head_delay: Self::head_delay_for(rate),
            head_buffer: vec![0.0; Self::head_delay_for(rate)],
            head_index: 0,
        }
    }

    fn head_delay_for(sample_rate: f32) -> usize {
        let samples = (HEAD_DELAY_SECONDS * sample_rate) as usize;
        (samples * 2).max(2)
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 改采样率会重建全部模块并清空延迟线。
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return;
        }
        self.sample_rate = sample_rate;
        self.aural = Aural::new(sample_rate);
        self.lex = Lex::new(sample_rate);
        self.dly8 = Dly8::new(sample_rate);
        self.maximizer = Maximizer::new(sample_rate);
        self.bass_state = [[0.0; 2]; 2];
        self.head_delay = Self::head_delay_for(sample_rate);
        self.head_buffer = vec![0.0; self.head_delay];
        self.head_index = 0;
    }

    /// 立体声标志会转发给每个子模块（上游把同一个标志写进每块参数区）。
    pub fn set_stereo_input(&mut self, stereo: bool) {
        self.stereo = stereo;
        self.aural.set_stereo_input(stereo);
        self.lex.set_stereo(stereo);
        self.wide.set_stereo_input(stereo);
        self.dly8.set_stereo(stereo);
        self.maximizer.set_stereo_input(stereo);
    }

    pub fn stereo_input(&self) -> bool {
        self.stereo
    }

    pub fn aural(&self) -> &Aural {
        &self.aural
    }

    pub fn aural_mut(&mut self) -> &mut Aural {
        &mut self.aural
    }

    pub fn lex(&self) -> &Lex {
        &self.lex
    }

    pub fn lex_mut(&mut self) -> &mut Lex {
        &mut self.lex
    }

    pub fn wide(&self) -> &Wide {
        &self.wide
    }

    pub fn wide_mut(&mut self) -> &mut Wide {
        &mut self.wide
    }

    pub fn dly8(&self) -> &Dly8 {
        &self.dly8
    }

    pub fn dly8_mut(&mut self) -> &mut Dly8 {
        &mut self.dly8
    }

    pub fn maximizer(&self) -> &Maximizer {
        &self.maximizer
    }

    pub fn maximizer_mut(&mut self) -> &mut Maximizer {
        &mut self.maximizer
    }

    pub fn bass(&self) -> BassCoefficients {
        self.bass
    }

    pub fn set_bass(&mut self, coefficients: BassCoefficients) {
        self.bass = coefficients;
    }

    pub fn set_aural_on(&mut self, on: bool) {
        self.aural_on = on;
    }

    pub fn set_lex_on(&mut self, on: bool) {
        self.lex_on = on;
    }

    pub fn set_wide_on(&mut self, on: bool) {
        self.wide_on = on;
    }

    pub fn set_bass_on(&mut self, on: bool) {
        self.bass_on = on;
    }

    pub fn set_headphone_on(&mut self, on: bool) {
        self.headphone_on = on;
    }

    /// 处理交错排列的 f32 样本；`channels` 只支持 1 与 2。
    pub fn process(&mut self, buffer: &mut [f32], frames: usize, channels: usize) -> bool {
        if channels == 0 || channels > 2 || frames == 0 {
            return false;
        }
        if buffer.len() < frames * channels {
            return false;
        }

        self.stereo = channels == 2;
        self.aural.set_stereo_input(self.stereo);
        self.lex.set_stereo(self.stereo);
        self.wide.set_stereo_input(self.stereo);
        self.dly8.set_stereo(self.stereo);
        self.maximizer.set_stereo_input(self.stereo);

        if self.aural_on && !self.aural.process(buffer, frames, channels) {
            return false;
        }
        if self.lex_on && !self.lex.process(buffer, frames, channels) {
            return false;
        }
        if self.wide_on && !self.wide.process(buffer, frames, channels) {
            return false;
        }
        if self.bass_on {
            self.apply_bass(buffer, frames, channels);
        }
        if self.headphone_on {
            self.apply_headphone(buffer, frames, channels);
        }
        if !self.maximizer.process(buffer, frames, channels) {
            return false;
        }

        true
    }

    /// 上游 `bassboost_on` 分支：转置直接 II 型，假定 `b1 == a1`。
    fn apply_bass(&mut self, buffer: &mut [f32], frames: usize, channels: usize) {
        let coefficients = self.bass;

        for frame in 0..frames {
            let base = frame * channels;

            for channel in 0..2 {
                let input = if channel < channels {
                    buffer[base + channel]
                } else {
                    0.0
                };
                if channel >= channels {
                    continue;
                }

                let state = &mut self.bass_state[channel];
                let output = state[0] + coefficients.b0 * (input + 1.0e-30);
                state[0] = (input - output) * coefficients.b1 + state[1];
                state[1] = coefficients.b2 * input;
                state[1] -= coefficients.a2 * output;
                buffer[base + channel] = output;
            }
        }
    }

    /// 上游 `headphone_on` 分支：交叉馈入（含 `head_delay` 延迟线）+ Dly8。
    fn apply_headphone(&mut self, buffer: &mut [f32], frames: usize, channels: usize) {
        if CROSS_FEED_ENABLED && channels == 2 && self.head_delay >= 2 {
            for frame in 0..frames {
                let base = frame * channels;
                let in1 = buffer[base];
                let in2 = buffer[base + 1];

                let index = self.head_index;
                let left_delayed = self.head_buffer[index];
                self.head_buffer[index] = in1;
                let right_delayed = self.head_buffer[index + 1];
                self.head_buffer[index + 1] = in2;

                let mut next = index + 2;
                if next >= self.head_delay {
                    next = 0;
                }
                self.head_index = next;

                buffer[base] = in1 + right_delayed * CROSSFEED_GAIN;
                buffer[base + 1] = in2 + left_delayed * CROSSFEED_GAIN;
            }
        }

        let _ = self.dly8.process(buffer, frames, channels);
    }
}

impl Default for Play {
    fn default() -> Self {
        Self::new(48_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain() -> Play {
        let mut play = Play::new(48_000.0);
        play.set_aural_on(false);
        play.set_lex_on(false);
        play.set_wide_on(false);
        play.set_bass_on(false);
        play.set_headphone_on(false);
        play
    }

    #[test]
    fn maximizer_only_chain_still_applies_gain() {
        let mut play = chain();
        // Maximizer 有 33 个样本的看前延迟，包络也要几个样本才起来，
        // 所以看末段输出是否被抬起。
        let mut buffer = vec![0.1; 4_800];
        assert!(play.process(&mut buffer, 2_400, 2));
        assert!(buffer[4_799] > 0.15);
    }

    #[test]
    fn bass_biquad_matches_direct_form_2() {
        // b0=2、其余系数为 0 时输出正好翻倍；链尾的 Maximizer 对 0.1 与 0.2
        // 都还没压限，所以比值应当稳定在 2 附近。
        let mut dry = chain();
        let mut dry_buffer = vec![0.1; 4_800];
        assert!(dry.process(&mut dry_buffer, 2_400, 2));

        let mut boosted = chain();
        boosted.set_bass(BassCoefficients {
            b0: 2.0,
            b1: 0.0,
            b2: 0.0,
            a2: 0.0,
        });
        boosted.set_bass_on(true);
        let mut wet_buffer = vec![0.1; 4_800];
        assert!(boosted.process(&mut wet_buffer, 2_400, 2));

        let ratio = wet_buffer[4_799] / dry_buffer[4_799];
        assert!((ratio - 2.0).abs() < 0.2, "比值 {ratio}");
    }

    #[test]
    fn headphone_path_runs_dly8() {
        let mut play = Play::new(48_000.0);
        play.set_aural_on(false);
        play.set_lex_on(false);
        play.set_wide_on(false);
        play.set_bass_on(false);
        play.set_headphone_on(true);
        // 上游不编译交叉馈入，headphone 只走 Dly8：给一个 8 样本的抽头
        play.dly8_mut().set_wet_dry(1.0, 0.0);
        assert!(play.dly8_mut().set_delay(0, 8));
        play.dly8_mut().set_gain(0, 1.0);
        play.dly8_mut().set_pan(0, 1.0, 1.0);

        let mut buffer = vec![0.0; 4_800];
        buffer[0] = 0.5; // 左声道一个脉冲
        assert!(play.process(&mut buffer, 2_400, 2));
        assert!(buffer[0].abs() < 1.0e-6, "干声被关掉了");
        // 8 个样本的抽头 + 链尾 Maximizer 的 33 样本看前延迟，脉冲会落在后面
        assert!(
            buffer.iter().skip(2).any(|value| value.abs() > 0.2),
            "Dly8 的抽头把脉冲推到了后面"
        )
    }

    #[test]
    fn rejects_bad_arguments() {
        let mut play = Play::new(48_000.0);
        let mut buffer = vec![0.0; 8];
        assert!(!play.process(&mut buffer, 0, 2));
        assert!(!play.process(&mut buffer, 4, 3));
        assert!(!play.process(&mut buffer, 16, 2));
    }

    #[test]
    fn switching_flags_changes_state() {
        let mut play = Play::new(48_000.0);
        play.set_aural_on(false);
        play.set_lex_on(false);
        play.set_wide_on(false);
        let mut quiet = vec![0.01; 4_800];
        assert!(play.process(&mut quiet, 2_400, 2));

        let mut noisy = vec![0.01; 4_800];
        play.set_lex_on(true);
        assert!(play.process(&mut noisy, 2_400, 2));
        assert_ne!(quiet, noisy);
    }
}
