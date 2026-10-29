// SPDX-License-Identifier: AGPL-3.0-or-later

//! Wide（surround / 立体声扩展）——上游 `reference/dsp-cpp/ptechDsp/wide/Wide32/Wide32.c`
//! 的 `DSPS_WIDE_PROCESS` 移植。
//!
//! 在 `Play` 链里的位置（见 `crate::play` 的模块文档）：
//! `Aural → Lex →` **`Wide`** `→ bass biquad → headphone/Dly8 → Maximizer`。
//! `surround` 旋钮经 `crate::mapping::EffectQuantizers::apply_surround` 量化成
//! 0..=0.7 的 intensity 后写进本模块（见 `crate::effects`）。
//!
//! 上游文件头标注算法为 "Theremino V2.0.3 - SURROUND SIMPLIFIED AND IMPROVED"。
//! 上游 init 里那套延迟线/色散参数在这版处理里完全没用上，实际算法就是中置/侧向分解：
//!
//! ```text
//! mono = (in1 + in2) * 0.5
//! side = in - mono
//! out  = mono * (1 - 0.3*intensity) + side * (1 + 3.0*intensity)
//! ```
//!
//! 因此这个模块没有内部音频状态（只有两个缓存增益），也不做 wet/dry 混合
//! （上游没有调 `kerWetDry`）。`intensity = 0` 时 center/side 增益都是 1，
//! `mono + side` 恰好还原输入，即恒等。

/// intensity 下限（surround 关到底）。
pub const INTENSITY_MIN: f32 = 0.0;
/// intensity 上限。上游量化表的最大输出是 0.7（`WID_INTENSITY_MAX * PLY_WIDENER_BOOST_MAX_SCALE`），
/// 这里的 1.0 只是防御性钳位，正常链路不会用到。
pub const INTENSITY_MAX: f32 = 1.0;
/// 默认 intensity（上游 init：预设 35，标定为 0.354331）。
pub const DEFAULT_INTENSITY: f32 = 0.354_331;

/// 中置压缩斜率：`1 - 0.3*intensity`。用 f64 保存是为了在 `recompute` 里
/// 先做 double 乘法再落回 f32，与上游的求值顺序一致。
const CENTER_SLOPE: f64 = 0.3;
/// 侧向扩展斜率：`1 + 3.0*intensity`。
const SIDE_SLOPE: f64 = 3.0;

/// Wide（surround）处理器。
///
/// 每个缓冲开头先按 `channels` 重设一次 `stereo` 标志，然后逐帧做中置/侧向分解。
/// 结构里没有延迟线，因此 `reset` 这类操作不存在；换采样率也不影响算法。
#[derive(Debug, Clone)]
pub struct Wide {
    /// 当前强度，0..=1。
    intensity: f32,
    /// 上游 `stereo_in_flag`：false 时把右声道当作 0，且输出整体减半。
    stereo: bool,
    /// 上游 `bypass`：注意它在输出阶段才生效，不影响中间计算。
    bypass: bool,
    /// 缓存的 `1 - 0.3*intensity`（double 算完落 float，与上游一致）。
    center_gain: f32,
    /// 缓存的 `1 + 3.0*intensity`。
    side_gain: f32,
}

impl Wide {
    /// 用上游默认 intensity 构造。
    pub fn new() -> Self {
        let mut wide = Self {
            intensity: DEFAULT_INTENSITY,
            stereo: true,
            bypass: false,
            center_gain: 1.0,
            side_gain: 1.0,
        };
        wide.recompute();
        wide
    }

    /// 当前 intensity。
    pub fn intensity(&self) -> f32 {
        self.intensity
    }

    /// 是否整体旁路。
    pub fn bypass(&self) -> bool {
        self.bypass
    }

    /// 设置 intensity（钳到 `[0, 1]`，非有限值忽略并保留旧值）。
    ///
    /// 上游的合法输入是 `surround` 量化表的输出（0..=0.7），这里放宽到 1.0
    /// 只是防御；真的给到 1.0 时 center 会被压到 0.7、side 放大 4 倍。
    pub fn set_intensity(&mut self, intensity: f32) {
        if !intensity.is_finite() {
            return;
        }
        self.intensity = intensity.clamp(INTENSITY_MIN, INTENSITY_MAX);
        self.recompute();
    }

    /// 设置旁路开关。
    pub fn set_bypass(&mut self, bypass: bool) {
        self.bypass = bypass;
    }

    /// 是否按立体声处理（假时右输入当 0，且输出整体乘 0.5）。
    pub fn set_stereo_input(&mut self, stereo: bool) {
        self.stereo = stereo;
    }

    /// 重算两个增益：上游写在循环外，用 double 算再落 float。
    ///
    /// 必须在 `intensity` 每次变化后调用；若改成在逐样本循环里现算，
    /// 结果虽然数学等价，但 f32 舍入点变了，会破坏与上游的逐位对拍。
    fn recompute(&mut self) {
        let intensity = f64::from(self.intensity);
        self.side_gain = (1.0 + SIDE_SLOPE * intensity) as f32;
        self.center_gain = (1.0 - CENTER_SLOPE * intensity) as f32;
    }

    /// 就地处理交错立体声/单声道缓冲。
    ///
    /// 返回 `false` 表示参数不合法（`channels` 不是 1 或 2、缓冲长度不是声道数整数倍、
    /// 帧数为 0）；此时不改动缓冲。
    ///
    /// 注意：`channels == 1` 时上游仍按「单声道输入」走同一套式子——`in2` 置 0，
    /// 于是 `mono = side = in/2`，最终输出是被减半的输入；这不是 bug，是上游行为，
    /// `Play` 只在 `channels == 1` 时才会传进来。
    pub fn process(&mut self, buffer: &mut [f32], frames: usize, channels: usize) -> bool {
        if frames == 0 || channels == 0 || channels > 2 || buffer.len() != frames * channels {
            return false;
        }
        let side_gain = self.side_gain;
        let center_gain = self.center_gain;
        let stereo = self.stereo;
        let bypass = self.bypass;

        for frame in 0..frames {
            let index = frame * channels;
            let input_left = buffer[index];
            let input_right = if channels == 2 {
                buffer[index + 1]
            } else {
                input_left
            };
            // 单声道：上游把 in2 置 0，于是 mono = in1*0.5、side = in1*0.5。
            // 注意这里读的 input_right 只用于「回填 bypass 原值」，真正参与分解的
            // 是 right_for_mix —— 两者在 stereo=false 时不同，不能合并。
            let right_for_mix = if stereo { input_right } else { 0.0 };
            let mono = (input_left + right_for_mix) * 0.5;
            let left_side = input_left - mono;
            let right_side = right_for_mix - mono;

            let mono_scaled = mono * center_gain;
            let mut output_left = mono_scaled + side_gain * left_side;
            let mut output_right = mono_scaled + side_gain * right_side;

            // 非立体声时两路都要再乘 0.5（上游在输出前统一做）。
            if !stereo {
                output_left *= 0.5;
                output_right *= 0.5;
            }
            // bypass 放在最后：上游也是先算完所有中间量再覆盖输出，
            // 这里没有内部状态，所以覆盖与否不影响后续帧。
            if bypass {
                output_left = input_left;
                output_right = if channels == 2 { input_right } else { 0.0 };
            }

            buffer[index] = output_left;
            // 单声道缓冲只有一个样本槽；右路结果直接丢弃（上游 dutio.h 同样丢弃）。
            if channels == 2 {
                buffer[index + 1] = output_right;
            }
        }
        true
    }
}

impl Default for Wide {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(frames: usize, frequency: f32, amplitude: f32, rate: f32, channels: usize) -> Vec<f32> {
        let mut buffer = Vec::with_capacity(frames * channels);
        for frame in 0..frames {
            let phase = std::f32::consts::TAU * frequency * frame as f32 / rate;
            let value = amplitude * phase.sin();
            for channel in 0..channels {
                // 右声道错开相位，模拟真实立体声素材。
                let scaled = if channel == 0 { value } else { 0.5 * value };
                buffer.push(scaled);
            }
        }
        buffer
    }

    #[test]
    fn zero_intensity_is_transparent_for_side_signals() {
        let mut wide = Wide::new();
        wide.set_intensity(0.0);
        // intensity = 0 时 center 与 side 增益都是 1，`mono + side` 恰好还原输入。
        let input = sine(200, 440.0, 0.3, 48_000.0, 2);
        let mut buffer = input.clone();
        assert!(wide.process(&mut buffer, 200, 2));
        for (expected, actual) in input.iter().zip(buffer.iter()) {
            assert!((expected - actual).abs() < 1e-6, "intensity=0 应恒等");
        }
    }

    #[test]
    fn default_intensity_widens_without_changing_level_too_much() {
        let mut wide = Wide::new();
        let input = sine(2_000, 440.0, 0.3, 48_000.0, 2);
        let mut buffer = input.clone();
        assert!(wide.process(&mut buffer, 2_000, 2));
        let input_rms = rms(&input);
        let output_rms = rms(&buffer);
        let ratio = output_rms / input_rms;
        assert!(ratio > 1.0 && ratio < 2.0, "ratio = {ratio}");
    }

    #[test]
    fn bypass_restores_input() {
        let mut wide = Wide::new();
        wide.set_bypass(true);
        let input = sine(100, 440.0, 0.3, 48_000.0, 2);
        let mut buffer = input.clone();
        assert!(wide.process(&mut buffer, 100, 2));
        assert_eq!(buffer, input);
    }

    #[test]
    fn mono_input_is_halved() {
        let mut wide = Wide::new();
        wide.set_intensity(0.0);
        wide.set_stereo_input(false);
        let input = sine(100, 440.0, 0.4, 48_000.0, 1);
        let mut buffer = input.clone();
        assert!(wide.process(&mut buffer, 100, 1));
        // mono = in*0.5，side = in - mono = in*0.5，输出 = 0.5*(mono + side) = 0.5*in。
        for (expected, actual) in input.iter().zip(buffer.iter()) {
            assert!((expected * 0.5 - actual).abs() < 1e-6);
        }
    }

    #[test]
    fn invalid_arguments_do_not_panic() {
        let mut wide = Wide::new();
        let mut buffer = [0.0_f32; 6];
        assert!(!wide.process(&mut buffer, 0, 2));
        assert!(!wide.process(&mut buffer, 4, 2));
        assert!(!wide.process(&mut buffer, 2, 3));
        wide.set_intensity(f32::NAN);
        assert!(wide.intensity().is_finite());
        wide.set_intensity(9.0);
        assert!((wide.intensity() - INTENSITY_MAX).abs() < 1e-6);
    }

    fn rms(buffer: &[f32]) -> f32 {
        let sum: f32 = buffer.iter().map(|value| value * value).sum();
        (sum / buffer.len() as f32).sqrt()
    }
}
