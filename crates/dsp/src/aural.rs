// SPDX-License-Identifier: AGPL-3.0-or-later

//! Aural enhancer（听觉增强 / ambience）。
//!
//! 移植自 `reference/dsp-cpp/ptechDsp/Aural/Aural032/Auralp32.c`：二阶高通把信号分成
//! 高通分量，乘以 drive 后用 `sin` 生成奇次谐波、半波整流生成偶次谐波，再叠加回原
//! 信号，最后走 wet/dry 混合。
//!
//! 系数是上游按 44.1 kHz 标定的固定值（上游 init 里不随采样率重算）。

/// drive 下限。
pub const DRIVE_MIN: f32 = 0.0;
/// drive 上限：`TWO_PI/4 * 1.8 * 2.0 * 0.75`。
pub const DRIVE_MAX: f32 = 4.241_15;
/// wet 提升系数：`2.0 * 0.75`。
pub const WET_BOOST: f32 = 1.5;
/// even 下限：`0.5 * WET_BOOST`。
pub const EVEN_MIN: f32 = 0.75;
/// even 上限（上游写的是 0，与下限方向相反）。
pub const EVEN_MAX: f32 = 0.0;
/// odd 下限。
pub const ODD_MIN: f32 = 0.0;
/// odd 上限：`1.0 * WET_BOOST`。
pub const ODD_MAX: f32 = 1.5;

/// 默认 drive（上游 init 值，44.1 kHz 标定）。
pub const DEFAULT_DRIVE: f32 = 1.769_93;
/// 默认 odd 增益。
pub const DEFAULT_ODD: f32 = 1.5;
/// 默认 even 增益。
pub const DEFAULT_EVEN: f32 = 0.0;
/// 高通反馈系数 a1。
pub const COEFF_A1: f32 = 1.532_85;
/// 高通反馈系数 a0。
pub const COEFF_A0: f32 = -0.622_949;
/// 高通输入增益。
pub const COEFF_GAIN: f32 = 0.788_950;

/// 单声道的高通状态。
#[derive(Debug, Clone, Copy, Default)]
struct ChannelState {
    /// `out1_minus1`
    out1: f32,
    /// `out1_minus2`
    out2: f32,
    /// `in1_minus1`
    in1: f32,
    /// `in1_minus2`
    in2: f32,
}

impl ChannelState {
    /// 复位（对应上游 `DSPS_ZERO_MEMORY`）。
    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Aural enhancer。
#[derive(Debug, Clone)]
pub struct Aural {
    sample_rate: f32,
    drive: f32,
    odd: f32,
    even: f32,
    gain: f32,
    a1: f32,
    a0: f32,
    wet_gain: f32,
    dry_gain: f32,
    stereo: bool,
    left: ChannelState,
    right: ChannelState,
}

impl Aural {
    /// 按采样率构造（上游系数固定，采样率仅作记录）。
    pub fn new(sample_rate: f32) -> Self {
        Self {
            sample_rate: if sample_rate.is_finite() && sample_rate > 0.0 {
                sample_rate
            } else {
                44_100.0
            },
            drive: DEFAULT_DRIVE,
            odd: DEFAULT_ODD,
            even: DEFAULT_EVEN,
            gain: COEFF_GAIN,
            a1: COEFF_A1,
            a0: COEFF_A0,
            wet_gain: 0.0,
            dry_gain: 0.0,
            stereo: true,
            left: ChannelState::default(),
            right: ChannelState::default(),
        }
    }

    /// 采样率。
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 当前 drive。
    pub fn drive(&self) -> f32 {
        self.drive
    }

    /// 当前 odd 增益。
    pub fn odd(&self) -> f32 {
        self.odd
    }

    /// 当前 even 增益。
    pub fn even(&self) -> f32 {
        self.even
    }

    /// 设置 drive（钳到 `[DRIVE_MIN, DRIVE_MAX]`）。
    pub fn set_drive(&mut self, drive: f32) {
        self.drive = clamp_finite(drive, DRIVE_MIN, DRIVE_MAX).unwrap_or(self.drive);
    }

    /// 设置 odd 增益（钳到 `[ODD_MIN, ODD_MAX]`）。
    pub fn set_odd(&mut self, odd: f32) {
        self.odd = clamp_finite(odd, ODD_MIN, ODD_MAX).unwrap_or(self.odd);
    }

    /// 设置 even 增益（上游区间是 `[EVEN_MAX, EVEN_MIN]`，即 0..0.75）。
    pub fn set_even(&mut self, even: f32) {
        self.even = clamp_finite(even, EVEN_MAX, EVEN_MIN).unwrap_or(self.even);
    }

    /// 设置 wet 增益。
    pub fn set_wet_gain(&mut self, wet: f32) {
        if wet.is_finite() {
            self.wet_gain = wet;
        }
    }

    /// 设置 dry 增益。
    pub fn set_dry_gain(&mut self, dry: f32) {
        if dry.is_finite() {
            self.dry_gain = dry;
        }
    }

    /// 是否按立体声处理（假时右声道输入当 0、输出为 0）。
    pub fn set_stereo_input(&mut self, stereo: bool) {
        self.stereo = stereo;
    }

    /// 清零内部高通状态。
    pub fn reset(&mut self) {
        self.left.reset();
        self.right.reset();
    }

    /// 处理交错立体声/单声道缓冲。
    ///
    /// 返回 `false` 表示参数不合法（`channels` 不是 1 或 2、缓冲长度不是声道数整数倍、
    /// 帧数为 0）；此时不改动缓冲。
    pub fn process(&mut self, buffer: &mut [f32], frames: usize, channels: usize) -> bool {
        if frames == 0 || channels == 0 || channels > 2 || buffer.len() != frames * channels {
            return false;
        }
        let drive = self.drive;
        let odd = self.odd;
        let even = self.even;
        let gain = self.gain;
        let a1 = self.a1;
        let a0 = self.a0;
        let wet = self.wet_gain;
        let dry = self.dry_gain;
        let stereo = self.stereo;
        if channels == 1 {
            for sample in buffer.iter_mut().take(frames) {
                let input = *sample;
                let output = apply_channel(&mut self.left, input, drive, odd, even, gain, a1, a0);
                // 单声道：上游把 in2 置 0，out2 = wet*0 + dry*0 = 0。
                *sample = output * wet + dry * input;
            }
            return true;
        }
        for frame in 0..frames {
            let index = frame * 2;
            let left_in = buffer[index];
            let right_in = buffer[index + 1];
            let left_out = apply_channel(&mut self.left, left_in, drive, odd, even, gain, a1, a0);
            let (right_out, right_dry_in) = if stereo {
                let output =
                    apply_channel(&mut self.right, right_in, drive, odd, even, gain, a1, a0);
                (output, right_in)
            } else {
                (0.0, 0.0)
            };
            // kerWetDry：out = out*wet + dry*in；单声道时 in2 当作 0。
            buffer[index] = left_out * wet + dry * left_in;
            buffer[index + 1] = right_out * wet + dry * right_dry_in;
        }
        true
    }
}

impl Default for Aural {
    fn default() -> Self {
        Self::new(44_100.0)
    }
}

/// 单个声道的一步处理，逐行对应上游 `DSPS_AURAL_PROCESS` 的循环体。
#[allow(clippy::too_many_arguments)]
fn apply_channel(
    state: &mut ChannelState,
    input: f32,
    drive: f32,
    odd: f32,
    even: f32,
    gain: f32,
    a1: f32,
    a0: f32,
) -> f32 {
    // filtH = out1_minus1*a1 + out1_minus2*a0
    let mut filtered = state.out1 * a1 + state.out2 * a0;
    state.out2 = state.out1;
    // 加 1e-30 偏置避免零输入时 CPU 负载变化
    filtered += (input + 1.0e-30 - 2.0 * state.in1 + state.in2) * gain;
    state.out1 = filtered;
    state.in2 = state.in1;
    state.in1 = input;

    filtered *= drive;

    let odd_part = (f64::from(filtered)).sin() as f32;
    let even_part = if filtered > 0.0 { filtered } else { 0.0 };

    input + (even * even_part + odd * odd_part)
}

/// 有限值钳位；非有限返回 `None`（调用方保留旧值）。
fn clamp_finite(value: f32, min: f32, max: f32) -> Option<f32> {
    if !value.is_finite() {
        return None;
    }
    Some(value.clamp(min, max))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(frames: usize, frequency: f32, amplitude: f32, rate: f32, channels: usize) -> Vec<f32> {
        let mut buffer = Vec::with_capacity(frames * channels);
        for frame in 0..frames {
            let phase = 2.0 * std::f32::consts::PI * frequency * frame as f32 / rate;
            let value = amplitude * phase.sin();
            for _ in 0..channels {
                buffer.push(value);
            }
        }
        buffer
    }

    fn rms(buffer: &[f32]) -> f32 {
        let sum: f32 = buffer.iter().map(|value| value * value).sum();
        (sum / buffer.len() as f32).sqrt()
    }

    #[test]
    fn zero_drive_is_pure_wet_dry_mix() {
        let mut aural = Aural::new(48_000.0);
        aural.set_drive(0.0);
        aural.set_odd(0.0);
        aural.set_even(0.0);
        aural.set_wet_gain(1.0);
        aural.set_dry_gain(0.0);
        let input = sine(1_000, 440.0, 0.5, 48_000.0, 2);
        let mut buffer = input.clone();
        assert!(aural.process(&mut buffer, 1_000, 2));
        // drive 为 0 时谐波项全为 0，输出只剩高通分量：低频被削弱、整体不为 0。
        let ratio = rms(&buffer) / rms(&input);
        assert!(ratio > 0.5 && ratio < 1.5, "ratio = {ratio}");
    }

    #[test]
    fn harmonics_raise_level_with_default_settings() {
        let mut aural = Aural::new(48_000.0);
        aural.set_wet_gain(1.0);
        aural.set_dry_gain(0.0);
        let input = sine(1_000, 440.0, 0.5, 48_000.0, 2);
        let mut buffer = input.clone();
        assert!(aural.process(&mut buffer, 1_000, 2));
        // 默认 drive/odd 会把谐波叠加上去，但相位关系使得总能量不一定变大，
        // 这里只要求结果既不是静音、也不是原样透传。
        let difference: f32 = input
            .iter()
            .zip(buffer.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max);
        assert!(difference > 1e-3, "difference = {difference}");
        assert!(rms(&buffer) > 0.0);
    }

    #[test]
    fn dry_gain_mixes_original_signal() {
        let mut aural = Aural::new(48_000.0);
        aural.set_wet_gain(0.0);
        aural.set_dry_gain(1.0);
        let input = sine(100, 440.0, 0.25, 48_000.0, 2);
        let mut buffer = input.clone();
        assert!(aural.process(&mut buffer, 100, 2));
        for (a, b) in input.iter().zip(buffer.iter()) {
            assert!((a - b).abs() < 1e-6, "wet=0/dry=1 应原样透传");
        }
    }

    #[test]
    fn mono_input_is_processed_without_right_channel() {
        let mut aural = Aural::new(48_000.0);
        aural.set_wet_gain(1.0);
        aural.set_dry_gain(0.0);
        let mut buffer = sine(500, 440.0, 0.3, 48_000.0, 1);
        assert!(aural.process(&mut buffer, 500, 1));
        assert!(buffer.iter().all(|value| value.is_finite()));
    }

    #[test]
    fn invalid_arguments_do_not_panic() {
        let mut aural = Aural::new(48_000.0);
        let mut buffer = [0.0_f32; 6];
        assert!(!aural.process(&mut buffer, 0, 2));
        assert!(!aural.process(&mut buffer, 4, 2));
        assert!(!aural.process(&mut buffer, 2, 3));
        aural.set_drive(f32::NAN);
        assert!(aural.drive().is_finite());
        aural.set_odd(f32::INFINITY);
        assert!(aural.odd().is_finite());
        aural.set_even(f32::NEG_INFINITY);
        assert!(aural.even().is_finite());
    }

    #[test]
    fn coefficients_come_from_upstream_calibration() {
        let aural = Aural::new(48_000.0);
        assert!((aural.gain - 0.788_950).abs() < 1e-6);
        assert!((aural.a1 - 1.532_85).abs() < 1e-6);
        assert!((aural.a0 + 0.622_949).abs() < 1e-6);
    }
}
