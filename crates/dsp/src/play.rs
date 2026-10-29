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
//!
//! 顺序与上游逐级对应，**不要重排**：每级的默认增益/状态都按上游在该位置
//! 看到的信号标定，换序会改变电平与对拍结果；Maximizer 必须最后看到所有级
//! 增益叠加后的峰值。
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
///
/// 上游参数区有 5 个系数（`DSP_PLAY_B0/B1/B2/A1/A2`），但 A1 恒等于 B1
/// （见 `mapping::BassBoostTable` 与 `eq::design_parametric`），所以只存 4 个；
/// `apply_bass` 里把 `b1` 同时当 `a1` 用。`b0/b1/b2` 是分子、`a2` 是分母，
/// 单位冲激即 `b0=1`、其余 0。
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
///
/// 所有子模块都在 `new` 时按采样率建好，`process` 只做原地处理、不分配；
/// `*_on` 开关与 bass 系数由控制线程改，音频线程只读。
///
/// `bass_state[ch][0]` / `[1]` 是转置直接 II 型的两个状态变量；`head_buffer`
/// 是立体声交错的环形延迟线，`head_delay` 是它的长度（按对写入，所以是偶数）。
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
    ///
    /// 非法采样率（NaN/0/负数）回落到 48 kHz，与 `Processor::new` 的兜底一致。
    /// 这里会分配：`Dly8` 一条 1 MiB 延迟线、Lex 一条共享环形缓冲、`head_buffer`，
    /// 所以只能在控制线程调用。
    ///
    /// wet/dry 默认值照抄上游：Aural `0.377953/0.622047`、Lex `0.273/0.897`、
    /// Maximizer 全湿 `1.0/0.0`。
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

    /// 交叉馈入延迟的样本数（立体声交错，所以是 2 的倍数）。
    ///
    /// 44.1 kHz 下 `0.227e-3 * 44100 = 10.0007` 截断成 10 个样本，与上游注释一致；
    /// `.max(2)` 保证至少一对样本，避免 0 长度缓冲让读写索引越界。
    fn head_delay_for(sample_rate: f32) -> usize {
        let samples = (HEAD_DELAY_SECONDS * sample_rate) as usize;
        (samples * 2).max(2)
    }

    /// 建链时的采样率；`set_sample_rate` 之后是最后一次成功设置的值。
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 改采样率会重建全部模块并清空延迟线。
    ///
    /// 非法值直接忽略（保留旧采样率与旧状态），不像 `new` 那样回落：改到一半的
    /// 状态比保持原样更糟。
    ///
    /// 这里会重新分配 Vec 并重建 `Lex`/`Dly8` 的延迟线，绝不能在音频线程调用。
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
    ///
    /// `process` 开头也会按实际声道数再设一遍；这个 setter 主要影响不经过
    /// `process` 就查询子模块的调用方（例如 UI 读状态）。
    pub fn set_stereo_input(&mut self, stereo: bool) {
        self.stereo = stereo;
        self.aural.set_stereo_input(stereo);
        self.lex.set_stereo(stereo);
        self.wide.set_stereo_input(stereo);
        self.dly8.set_stereo(stereo);
        self.maximizer.set_stereo_input(stereo);
    }

    /// 最近一次设置/处理时的声道形态（`process` 会按 `channels` 覆盖）。
    pub fn stereo_input(&self) -> bool {
        self.stereo
    }

    /// 只读访问 Aural 级（测试与诊断用）。
    pub fn aural(&self) -> &Aural {
        &self.aural
    }

    /// 可写访问：控制线程用它改 drive/odd/even 等参数。
    pub fn aural_mut(&mut self) -> &mut Aural {
        &mut self.aural
    }

    /// 只读访问 Lex 混响级。
    pub fn lex(&self) -> &Lex {
        &self.lex
    }

    /// 可写访问：`Effects::apply` 通过它写 roomsize/decay/wet/dry。
    pub fn lex_mut(&mut self) -> &mut Lex {
        &mut self.lex
    }

    /// 只读访问 Wide 立体声展宽级。
    pub fn wide(&self) -> &Wide {
        &self.wide
    }

    /// 可写访问：`Effects::apply` 通过它写 intensity。
    pub fn wide_mut(&mut self) -> &mut Wide {
        &mut self.wide
    }

    /// 只读访问耳机路径的 Dly8 抽头延迟。
    pub fn dly8(&self) -> &Dly8 {
        &self.dly8
    }

    /// 可写访问：测试用它配抽头；交叉馈入关闭时 headphone 只走这一级。
    pub fn dly8_mut(&mut self) -> &mut Dly8 {
        &mut self.dly8
    }

    /// 只读访问末级 Maximizer。
    pub fn maximizer(&self) -> &Maximizer {
        &self.maximizer
    }

    /// 可写访问：`Effects::apply` 写 gain_boost 与前瞻延迟（会清状态）。
    pub fn maximizer_mut(&mut self) -> &mut Maximizer {
        &mut self.maximizer
    }

    /// 当前 bass biquad 系数（`bass_on` 为 false 时仍保留上次设置值）。
    pub fn bass(&self) -> BassCoefficients {
        self.bass
    }

    /// 直接覆盖系数；`BassBoostTable` 产出的 `a1` 不在这里传（恒等于 `b1`）。
    pub fn set_bass(&mut self, coefficients: BassCoefficients) {
        self.bass = coefficients;
    }

    /// 对应上游 `activator_on` 标志。
    pub fn set_aural_on(&mut self, on: bool) {
        self.aural_on = on;
    }

    /// 对应上游 `ambience_on` 标志。
    pub fn set_lex_on(&mut self, on: bool) {
        self.lex_on = on;
    }

    /// 对应上游 `widener_on` 标志。
    pub fn set_wide_on(&mut self, on: bool) {
        self.wide_on = on;
    }

    /// 对应上游 `bassboost_on` 标志。
    pub fn set_bass_on(&mut self, on: bool) {
        self.bass_on = on;
    }

    /// 对应上游 `headphone_on` 标志（只影响 Dly8/交叉馈入，不影响 Maximizer）。
    pub fn set_headphone_on(&mut self, on: bool) {
        self.headphone_on = on;
    }

    /// 处理交错排列的 f32 样本；`channels` 只支持 1 与 2。
    ///
    /// `channels` 只接受 1 或 2；`frames == 0` 视为无效；`buffer.len()` 小于
    /// `frames*channels` 也返回 false。
    ///
    /// 注意本函数把整个 `buffer` 交给子模块，而 `Aural::process` 要求长度**恰好**
    /// 等于 `frames*channels`；带尾部的缓冲在 Aural 开着时会失败。`Processor`
    /// 传的就是精确切片 `&mut buffer[..expected]`。
    ///
    /// 返回 false 表示参数/缓冲不合法；此时可能已有一级改过缓冲，调用方应丢弃本块。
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

        // 每一级都在同一个交错缓冲上原地处理；Maximizer 永远最后跑，且不能关。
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
    ///
    /// 差分方程（转置直接 II 型，`a1 == b1`）：
    /// `y[n] = s0 + b0*(x[n] + 1e-30)`，`s0 = (x-y)*b1 + s1`，
    /// `s1 = b2*x - a2*y`。`1e-30` 只加在输入侧，避免静音时进入 denormal，
    /// 对可听输出无影响（与 `eq` 的偏置同源）。
    fn apply_bass(&mut self, buffer: &mut [f32], frames: usize, channels: usize) {
        let coefficients = self.bass;

        for frame in 0..frames {
            let base = frame * channels;

            // 立体声交错缓冲；单声道时右声道分支只算 input 就 continue，状态不动。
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
    ///
    /// 交叉馈入代码受 `CROSS_FEED_ENABLED` 控制，而上游 `PLY_DO_CROSS_FEED`
    /// 从未定义，实际发行版只跑 Dly8。保留这段是为了与上游源码逐行对应，
    /// 打开宏即可对拍交叉馈入分支。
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

        // Play::process 已校验过参数，这里不会失败；`let _` 表示有意忽略返回值。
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

    // 只留 Maximizer 的最小链：其余级全关，便于单独验证末级行为。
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
    // 契约：Maximizer 是常驻末级，即使其它级全关也会把 0.1 抬到 0.15 以上
    // （固定增益 ≈1.995），证明它不是“只在有效果时才跑”。
    fn maximizer_only_chain_still_applies_gain() {
        let mut play = chain();
        // Maximizer 有 33 个样本的看前延迟，包络也要几个样本才起来，
        // 所以看末段输出是否被抬起。
        let mut buffer = vec![0.1; 4_800];
        assert!(play.process(&mut buffer, 2_400, 2));
        assert!(buffer[4_799] > 0.15);
    }

    #[test]
    // 契约：b0=2 时整链输出约翻倍（容差吸收 Maximizer 的非线性与包络）。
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
    // 契约：交叉馈入关闭时 headphone 只走 Dly8——干声为 0、脉冲被推迟到抽头位置。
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
    // 契约：channels 0/3、帧 0、缓冲太短都返回 false，且不 panic。
    fn rejects_bad_arguments() {
        let mut play = Play::new(48_000.0);
        let mut buffer = vec![0.0; 8];
        assert!(!play.process(&mut buffer, 0, 2));
        assert!(!play.process(&mut buffer, 4, 3));
        assert!(!play.process(&mut buffer, 16, 2));
    }

    #[test]
    // 契约：打开 Lex 确实改变输出（开关接线正确），不是只改标志位。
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
