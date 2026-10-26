// SPDX-License-Identifier: AGPL-3.0-or-later
//
//! 版权：FxSound（上游 `reference/dsp-cpp/ptechDsp/Maximizer/Maxi32/Maxi32.c`，逐行移植）。
//!
//! 峰值最大化器：慢速电平估计（0.1 Hz 单极点低通）+ 包络斜坡压限。
//!
//! 与上游保持一致的关键点：
//! - 电平估计只看**左声道**（`in_sqr = in1 * in1`）。
//! - `gain_boost` 每样本按 `target_level / sqrt_level` 重算，钳下限 1.06；否则用静态的
//!   `gain_boost` 参数（1.99526）。
//! - 延迟线写入的是 **已乘 boost 与 max_output** 的样本，读取的是 `max_delay` 帧之前的值，
//!   所以压限一定滞后（这也是拐点圆滑的来源）。
//! - 包络非斜坡时按 `release_time_beta` 指数衰减，并带 `MAXI_ENVELOPE_BIAS` 防止反下溢。
//! - `env > max_output` 才按 `max_output / env` 归一化，否则直通。

/// 上游 `MAXI_MAX_DELAY_LEN`：延迟线数组的物理长度（`max_delay` 只用前 33 个）。
pub const MAX_DELAY_LEN: usize = 96;
/// 上游 `MAXIMIZE_TARGET_LEVEL_SETTING`。
pub const DEFAULT_TARGET_LEVEL: f32 = 0.32;
/// 上游 `MAXI_ENVELOPE_BIAS`。
const ENVELOPE_BIAS: f32 = 1.0e-24;
/// 上游 `MAXIMIZE_NOISE_SEED`。
const NOISE_SEED: u32 = 10_322_234;

/// 抖动类型，对应上游 `KERNOISE_DITHER_*`。
pub const DITHER_NONE: i32 = 0;
pub const DITHER_UNIFORM: i32 = 1;
pub const DITHER_TRIANGULAR: i32 = 2;
pub const DITHER_SHAPED: i32 = 3;

/// 量化位宽，对应上游 `KERNOISE_QUANTIZE_*`。
pub const QUANTIZE_8: i32 = 0;
pub const QUANTIZE_12: i32 = 1;
pub const QUANTIZE_16: i32 = 2;
pub const QUANTIZE_20: i32 = 3;
pub const QUANTIZE_24: i32 = 4;

/// 每个声道的包络/斜坡状态。
impl ChannelState {
    /// 清空延迟线与包络状态（对应上游重新初始化时的 `DSPS_INIT_MEMORY`）。
    fn reset(&mut self, max_delay: usize) {
        self.delay.iter_mut().for_each(|value| *value = 0.0);
        self.write_index = 0;
        self.max_abs = 0.0;
        self.delta = 0.0;
        self.env = 0.0;
        self.ramp_count = 0;
        let _ = max_delay;
    }
}

#[derive(Clone, Debug)]
struct ChannelState {
    delay: [f32; MAX_DELAY_LEN],
    write_index: usize,
    max_abs: f32,
    delta: f32,
    env: f32,
    ramp_count: i32,
}

impl Default for ChannelState {
    fn default() -> Self {
        Self {
            delay: [0.0; MAX_DELAY_LEN],
            write_index: 0,
            max_abs: 0.0,
            delta: 0.0,
            env: 0.0,
            ramp_count: 0,
        }
    }
}

/// 峰值最大化器。
#[derive(Clone, Debug)]
pub struct Maximizer {
    sample_rate: f32,
    /// 电平估计低通系数与增益。
    ///
    /// 上游 `dspMaxiStructType` 里 `level`/`a0`/`filt_gain` 是 **double**（其余状态是 float），
    /// 这里同样用 f64 才能逐样本一致。
    level_filter_a0: f64,
    level_filter_gain: f64,
    level: f64,
    gain_boost: f32,
    max_output: f32,
    max_delay: usize,
    release_time_beta: f32,
    target_level: f32,
    wet_gain: f32,
    dry_gain: f32,
    stereo_input: bool,
    quantize_on: bool,
    num_quant_bits: i32,
    dither_type: i32,
    noise1_old: f32,
    noise2_old: f32,
    noise_seed: u32,
    left: ChannelState,
    right: ChannelState,
}

impl Default for Maximizer {
    fn default() -> Self {
        Self::new(48_000.0)
    }
}

impl Maximizer {
    /// 按上游 `DSPS_MAXI_INIT` 的初值构造。
    pub fn new(sample_rate: f32) -> Self {
        let mut maximizer = Self {
            sample_rate: 0.0,
            level_filter_a0: 0.0,
            level_filter_gain: 0.0,
            level: 0.0,
            gain_boost: 1.995_26,
            max_output: 0.966_051,
            max_delay: 33,
            release_time_beta: 0.997_776,
            target_level: DEFAULT_TARGET_LEVEL,
            wet_gain: 1.0,
            dry_gain: 0.0,
            stereo_input: true,
            quantize_on: false,
            num_quant_bits: QUANTIZE_16,
            dither_type: DITHER_SHAPED,
            noise1_old: 0.0,
            noise2_old: 0.0,
            noise_seed: NOISE_SEED,
            left: ChannelState::default(),
            right: ChannelState::default(),
        };
        maximizer.set_sample_rate(sample_rate);
        maximizer
    }

    /// 采样率（决定电平估计低通的系数）。
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 设置采样率并重算电平估计低通（上游用 double 设计、结果存 float）。
    // 上游写的是 6.283185（截断过的 2π），换成 `f64::consts::TAU` 会改系数，故显式允许。
    #[allow(clippy::approx_constant)]
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return;
        }
        self.sample_rate = sample_rate;
        // 上游：r_omega = 6.283185 * MAXIMIZE_LEVEL_FILT_CUTOFF / r_samp_freq
        let r_omega = 6.283_185_f64 * 0.1 / f64::from(sample_rate);
        let cos_om = r_omega.cos();
        let root_calc = (cos_om * cos_om - 4.0 * cos_om + 3.0).sqrt();
        let d_tmp = 2.0 - cos_om - root_calc;
        // 上游写的是 `(realtype)d_tmp`（realtype = float），再存进 double 字段 → 先落 float 再升回 double。
        self.level_filter_a0 = f64::from(d_tmp as f32);
        self.level_filter_gain = f64::from((1.0 - d_tmp) as f32);
    }

    pub fn target_level(&self) -> f32 {
        self.target_level
    }

    /// 上游 `target_level`：超过它就按 `target/level` 收 boost。
    pub fn set_target_level(&mut self, target_level: f32) {
        if target_level.is_finite() && target_level > 0.0 {
            self.target_level = target_level;
        }
    }

    /// 设置自适应增益的上限（上游 `MAXIMIZE_GAIN_BOOST` 参数）。
    ///
    /// 值来自 `dfxp_CommunicateDynamicBoost` 的量化表，是**线性**增益：
    /// 0 dB → 1.0，30 dB → 31.62。上游 clamp 到 `>= 1.06`，这里保持一致。
    pub fn set_gain_boost(&mut self, gain_boost: f32) {
        let clamped = if gain_boost.is_finite() {
            gain_boost.max(1.06)
        } else {
            1.06
        };
        self.gain_boost = clamped;
    }

    /// 设置看前延迟（上游 `MAXIMIZE_MAX_DELAY`，单位样本）。
    ///
    /// 延迟线物理长度固定为 [`MAX_DELAY_LEN`]；改延迟等于重建环形缓冲，
    /// 因此清空两声道的历史。
    pub fn set_max_delay(&mut self, max_delay: u32) {
        let wanted = (max_delay as usize).clamp(1, MAX_DELAY_LEN);
        if wanted == self.max_delay {
            return;
        }
        self.max_delay = wanted;
        for channel in [&mut self.left, &mut self.right] {
            channel.reset(self.max_delay);
        }
    }

    pub fn set_wet_gain(&mut self, gain: f32) {
        if gain.is_finite() {
            self.wet_gain = gain;
        }
    }

    pub fn set_dry_gain(&mut self, gain: f32) {
        if gain.is_finite() {
            self.dry_gain = gain;
        }
    }

    pub fn set_stereo_input(&mut self, stereo: bool) {
        self.stereo_input = stereo;
    }

    /// 输出量化（DFX 链在 S16 出口会打开它）。
    pub fn set_quantization(&mut self, on: bool, bits: i32, dither_type: i32) {
        self.quantize_on = on;
        if (QUANTIZE_8..=QUANTIZE_24).contains(&bits) {
            self.num_quant_bits = bits;
        }
        if (DITHER_NONE..=DITHER_SHAPED).contains(&dither_type) {
            self.dither_type = dither_type;
        }
    }

    /// 当前电平估计值（测试与诊断用）。
    pub fn level(&self) -> f32 {
        self.level as f32
    }

    /// 诊断：`(a0, filt_gain)`。
    pub fn debug_coefficients(&self) -> (f64, f64) {
        (self.level_filter_a0, self.level_filter_gain)
    }

    /// 诊断快照：`(level, env_l, max_abs_l, delta_l, ramp_count_l, gain_boost)`。
    pub fn debug_state(&self) -> (f32, f32, f32, f32, i32, f32) {
        let left = &self.left;
        (
            self.level as f32,
            left.env,
            left.max_abs,
            left.delta,
            left.ramp_count,
            self.gain_boost,
        )
    }

    /// 处理交错采样。
    ///
    /// `frames * channels` 必须不超过 `buffer.len()`；`channels` 只支持 1 或 2。
    pub fn process(&mut self, buffer: &mut [f32], frames: usize, channels: usize) -> bool {
        if channels == 0 || channels > 2 || frames == 0 {
            return false;
        }
        if buffer.len() < frames * channels {
            return false;
        }
        for frame in 0..frames {
            let index = frame * channels;
            let in1 = buffer[index];
            let in2 = if channels == 2 && self.stereo_input {
                buffer[index + 1]
            } else {
                in1
            };

            // ---- 电平估计（只看左声道）----
            let in_sqr = in1 * in1;
            self.level =
                self.level * self.level_filter_a0 + f64::from(in_sqr) * self.level_filter_gain;
            // 上游 `sqrt_level = (float)sqrt(s->level)`：double 开方后落回 float。
            let sqrt_level = self.level.sqrt() as f32;

            // 上游 `realtype result = s->gain_boost * sqrt_level;`：FLT_EVAL_METHOD=0，float 乘。
            let result = self.gain_boost * sqrt_level;
            let gain_boost = if result > self.target_level {
                let boost = self.target_level / sqrt_level;
                if boost < 1.06 { 1.06 } else { boost }
            } else {
                self.gain_boost
            };

            // ---- 左声道 ----
            let scaled = gain_boost * self.max_output * in1;
            let (dly_l_out, new_abs_l) = self.write_delay(0, scaled);
            let out1 = self.update_envelope(0, dly_l_out, new_abs_l);

            // ---- 右声道 ----
            let out2 = if self.stereo_input && channels == 2 {
                let scaled = gain_boost * self.max_output * in2;
                let (dly_r_out, new_abs_r) = self.write_delay(1, scaled);
                self.update_envelope(1, dly_r_out, new_abs_r)
            } else {
                0.0
            };

            let mut left = out1;
            let mut right = out2;

            if self.quantize_on {
                let (dither1, dither2) = self.dither();
                left = self.quantize(left, dither1);
                right = self.quantize(right, dither2);
            }

            if !(self.stereo_input && channels == 2) {
                // 上游单声道分支：把 right 清零后再相加。
                left += 0.0;
                right = 0.0;
            }

            // kerWetDry
            left = left * self.wet_gain + self.dry_gain * in1;
            right = right * self.wet_gain + self.dry_gain * in2;

            if channels == 2 {
                buffer[index] = left;
                buffer[index + 1] = right;
            } else {
                buffer[index] = left;
            }
        }
        true
    }

    fn channel(&mut self, which: usize) -> &mut ChannelState {
        match which {
            0 => &mut self.left,
            _ => &mut self.right,
        }
    }

    /// 写入延迟线，返回 `max_delay` 帧之前的值与新写入样本的绝对值。
    ///
    /// 上游先读后写；`max_abs` 不在写路径上更新（只在包络更新里更新）。
    fn write_delay(&mut self, which: usize, value: f32) -> (f32, f32) {
        let max_delay = self.max_delay;
        let state = self.channel(which);
        let read = state.delay[state.write_index];
        state.delay[state.write_index] = value;
        state.write_index += 1;
        if state.write_index >= max_delay {
            state.write_index = 0;
        }
        (read, value.abs())
    }

    /// 包络更新 + 归一化，返回输出样本。
    fn update_envelope(&mut self, which: usize, delayed: f32, new_abs: f32) -> f32 {
        let max_delay = self.max_delay;
        let release = self.release_time_beta;
        let max_output = self.max_output;
        let state = self.channel(which);
        let abs_out = delayed.abs();

        if state.ramp_count != 0 {
            if abs_out > state.env {
                state.env = abs_out;
            }
            if new_abs > state.max_abs {
                state.max_abs = new_abs;
                state.ramp_count = max_delay as i32;
                let tmp_delta = (new_abs - state.env) / ((max_delay + 1) as f32);
                if tmp_delta > state.delta {
                    state.delta = tmp_delta;
                }
            } else {
                state.ramp_count -= 1;
            }
            state.env += state.delta;
        } else {
            state.env =
                (f64::from(state.env) * f64::from(release) + f64::from(ENVELOPE_BIAS)) as f32;
            if abs_out > state.env {
                state.env = abs_out;
            }
            if new_abs > state.env {
                state.max_abs = new_abs;
                state.delta = (new_abs - state.env) / ((max_delay + 1) as f32);
                state.env += state.delta;
                state.ramp_count = max_delay as i32;
            }
        }

        if state.env > max_output {
            delayed * max_output / state.env
        } else {
            delayed
        }
    }

    fn dither(&mut self) -> (f32, f32) {
        match self.dither_type {
            DITHER_UNIFORM => {
                let d1 = self.uniform_noise(0.5);
                let d2 = self.uniform_noise(0.5);
                (d1, d2)
            }
            DITHER_TRIANGULAR => {
                let d1 = self.triangular_noise(1.0);
                let d2 = self.triangular_noise(1.0);
                (d1, d2)
            }
            DITHER_SHAPED => {
                let noise1 = self.uniform_noise(0.325);
                let d1 = noise1 - self.noise1_old;
                self.noise1_old = noise1;
                let noise2 = self.uniform_noise(0.325);
                let d2 = noise2 - self.noise2_old;
                self.noise2_old = noise2;
                (d1, d2)
            }
            _ => (0.0, 0.0),
        }
    }

    /// 上游 `kerUniformWhiteNoise`：64 位中间量后取模，再按 int32 解释。
    fn uniform_noise(&mut self, peak: f32) -> f32 {
        let seed = (3_141_592_621_u64
            .wrapping_mul(u64::from(self.noise_seed))
            .wrapping_add(2_718_282_829))
            % 4_294_967_291;
        self.noise_seed = seed as u32;
        let signed = self.noise_seed as i32 as f32;
        signed * (peak * (1.0 / 2_147_483_648.0))
    }

    fn triangular_noise(&mut self, peak: f32) -> f32 {
        let first = self.uniform_noise(peak * 0.5);
        let second = self.uniform_noise(peak * 0.5);
        first + second
    }

    fn quantize(&self, value: f32, dither: f32) -> f32 {
        let peak = match self.num_quant_bits {
            QUANTIZE_8 => 128.0,
            QUANTIZE_12 => 2_048.0,
            QUANTIZE_16 => 32_768.0,
            QUANTIZE_20 => 524_288.0,
            QUANTIZE_24 => 8_388_608.0,
            _ => return value,
        };
        // kerQuantizeAndDither
        let scaled = value * peak + dither;
        let rounded = if scaled >= 0.0 {
            (scaled + 0.5) as i32
        } else {
            (scaled - 0.5) as i32
        };
        rounded as f32 * (1.0 / peak)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn sine(frames: usize, freq: f32, amplitude: f32, rate: f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * 2);
        for frame in 0..frames {
            let phase = std::f32::consts::TAU * freq * frame as f32 / rate;
            let value = amplitude * phase.sin();
            out.push(value);
            out.push(value);
        }
        out
    }

    fn rms(samples: &[f32]) -> f32 {
        let sum: f32 = samples.iter().map(|value| value * value).sum();
        (sum / samples.len() as f32).sqrt()
    }

    #[test]
    fn quiet_signal_gets_fixed_boost() {
        let mut maximizer = Maximizer::new(48_000.0);
        let mut buffer = sine(4_800, 440.0, 0.05, 48_000.0);
        let before = rms(&buffer);
        assert!(maximizer.process(&mut buffer, 4_800, 2));
        let after = rms(&buffer);
        let ratio = after / before;
        // 1.99526 * 0.966051 ≈ 1.9276
        assert!((ratio - 1.9276).abs() < 0.01, "ratio = {ratio}");
    }

    #[test]
    fn loud_signal_is_limited_by_envelope() {
        let mut maximizer = Maximizer::new(48_000.0);
        let mut buffer = sine(48_000, 440.0, 0.95, 48_000.0);
        assert!(maximizer.process(&mut buffer, 48_000, 2));
        let peak = buffer
            .iter()
            .fold(0.0_f32, |acc, value| acc.max(value.abs()));
        assert!(peak <= 0.967, "peak = {peak}");
        assert!(peak > 0.5, "peak = {peak}");
    }

    #[test]
    fn level_filter_tracks_input_power() {
        let mut maximizer = Maximizer::new(48_000.0);
        let mut buffer = sine(48_000 * 30, 440.0, 0.3, 48_000.0);
        assert!(maximizer.process(&mut buffer, 48_000 * 30, 2));
        // 输入功率 0.09 / 2 = 0.045，sqrt ≈ 0.212；30 秒后接近稳态。
        let level = maximizer.level();
        assert!((level - 0.045).abs() < 0.01, "level = {level}");
    }

    #[test]
    fn mono_input_is_processed_without_right_channel() {
        let mut maximizer = Maximizer::new(48_000.0);
        maximizer.set_stereo_input(false);
        let stereo = sine(1_000, 440.0, 0.1, 48_000.0);
        let (pairs, _) = stereo.as_chunks::<2>();
        let mut buffer = pairs.iter().map(|pair| pair[0]).collect::<Vec<f32>>();
        assert!(maximizer.process(&mut buffer, 1_000, 1));
        let peak = buffer
            .iter()
            .fold(0.0_f32, |acc, value| acc.max(value.abs()));
        assert!(peak > 0.15 && peak < 0.25, "peak = {peak}");
    }

    #[test]
    fn invalid_arguments_do_not_panic() {
        let mut maximizer = Maximizer::new(48_000.0);
        let mut buffer = [0.0_f32; 4];
        assert!(!maximizer.process(&mut buffer, 0, 2));
        assert!(!maximizer.process(&mut buffer, 4, 3));
        assert!(!maximizer.process(&mut buffer, 5, 2));
        maximizer.set_sample_rate(f32::NAN);
        maximizer.set_target_level(0.0);
        maximizer.set_wet_gain(f32::INFINITY);
    }

    #[test]
    fn quantization_is_deterministic() {
        let mut first = Maximizer::new(48_000.0);
        let mut second = Maximizer::new(48_000.0);
        for maximizer in [&mut first, &mut second] {
            maximizer.set_quantization(true, QUANTIZE_16, DITHER_SHAPED);
        }
        let mut a = sine(1_000, 440.0, 0.2, 48_000.0);
        let mut b = a.clone();
        assert!(first.process(&mut a, 1_000, 2));
        assert!(second.process(&mut b, 1_000, 2));
        assert_eq!(a, b);
    }
}
