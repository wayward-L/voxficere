// SPDX-License-Identifier: AGPL-3.0-or-later
//! 8 元素多抽头延迟（DYNAMIC BOOST 链路里负责延迟/梳状/乒乓效应的积木）。
//!
//! 对应上游 `ptechDsp/Dly32/Dly832/dly8p32.c` 的 `dspsDly8Init` /
//! `dspsDly8Process32`。8 条延迟线各占 `LINE_LEN` 个样本，共用一块连续内存；
//! 每次处理一个缓冲时指针在每条线内循环。

/// 延迟线数量（`dly_num.h` 的 `NUM_ELEMS`）。
pub const NUM_ELEMENTS: usize = 8;

/// 每条延迟线的样本数：上游 `DSPS_SOFT_MEM_DELAY_LENGTH / NUM_ELEMS`
/// （262144 / 8）。
pub const LINE_LEN: usize = 32_768;

/// 抽头最大延迟（样本数）＝一条延迟线的长度。
pub const MAX_DELAY: i32 = LINE_LEN as i32;

/// 默认延迟（上游 init 把 8 个抽头都设成 1）。
pub const DEFAULT_DELAY: i32 = 1;

/// 8 元素多抽头延迟。
///
/// 抽头 `j` 读自己那条延迟线里 `delay[j]` 个样本之前的内容，把
/// `in + feedback[j] * 读到的值` 写回当前槽位；偶数抽头取左声道、奇数抽头取
/// 右声道（上游就是这么接的）。输出是各抽头按 `gain` 与左右声像加权求和。
#[derive(Clone, Debug)]
pub struct Dly8 {
    sample_rate: f32,
    delay: [i32; NUM_ELEMENTS],
    feedback: [f32; NUM_ELEMENTS],
    gain: [f32; NUM_ELEMENTS],
    pan_left: [f32; NUM_ELEMENTS],
    pan_right: [f32; NUM_ELEMENTS],
    wet_gain: f32,
    dry_gain: f32,
    stereo: bool,
    /// 8 条延迟线首尾相接存放在一起。
    memory: Vec<f32>,
    /// 当前写指针在一条延迟线内的下标。
    index: usize,
}

impl Default for Dly8 {
    fn default() -> Self {
        Self::new(48_000.0)
    }
}

impl Dly8 {
    /// 建立一条静音的延迟链（抽头增益与反馈都是 0，干湿比 0，等价于哑音）。
    #[must_use]
    pub fn new(sample_rate: f32) -> Self {
        Self {
            sample_rate: if sample_rate.is_finite() && sample_rate > 0.0 {
                sample_rate
            } else {
                48_000.0
            },
            delay: [DEFAULT_DELAY; NUM_ELEMENTS],
            feedback: [0.0; NUM_ELEMENTS],
            gain: [0.0; NUM_ELEMENTS],
            pan_left: [0.0; NUM_ELEMENTS],
            pan_right: [0.0; NUM_ELEMENTS],
            wet_gain: 0.0,
            dry_gain: 0.0,
            stereo: true,
            memory: vec![0.0; NUM_ELEMENTS * LINE_LEN],
            index: 0,
        }
    }

    /// 采样率（本模块的延迟以样本数计，保留它只为与其它模块接口一致）。
    #[must_use]
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 设置采样率（不会改变已设定的延迟样本数）。
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        if sample_rate.is_finite() && sample_rate > 0.0 {
            self.sample_rate = sample_rate;
        }
    }

    /// 设置某个抽头的延迟（样本数，钳到 `0..=MAX_DELAY`）。
    pub fn set_delay(&mut self, element: usize, samples: i32) -> bool {
        if element >= NUM_ELEMENTS {
            return false;
        }
        self.delay[element] = samples.clamp(0, MAX_DELAY);
        true
    }

    /// 某个抽头的延迟。
    #[must_use]
    pub fn delay(&self, element: usize) -> Option<i32> {
        self.delay.get(element).copied()
    }

    /// 设置反馈（上游范围 -1..1，这里只钳掉非有限值以外不做压缩）。
    pub fn set_feedback(&mut self, element: usize, feedback: f32) -> bool {
        let Some(slot) = self.feedback.get_mut(element) else {
            return false;
        };
        if !feedback.is_finite() {
            return false;
        }
        *slot = feedback.clamp(-1.0, 1.0);
        true
    }

    /// 设置抽头增益。
    pub fn set_gain(&mut self, element: usize, gain: f32) -> bool {
        let Some(slot) = self.gain.get_mut(element) else {
            return false;
        };
        if !gain.is_finite() {
            return false;
        }
        *slot = gain;
        true
    }

    /// 设置抽头的左右声像增益。
    pub fn set_pan(&mut self, element: usize, left: f32, right: f32) -> bool {
        if element >= NUM_ELEMENTS || !left.is_finite() || !right.is_finite() {
            return false;
        }
        self.pan_left[element] = left;
        self.pan_right[element] = right;
        true
    }

    /// 设置干湿比。
    pub fn set_wet_dry(&mut self, wet: f32, dry: f32) {
        if wet.is_finite() {
            self.wet_gain = wet;
        }
        if dry.is_finite() {
            self.dry_gain = dry;
        }
    }

    /// 是否为立体声（上游 `stereo_in_flag`）。
    pub fn set_stereo(&mut self, stereo: bool) {
        self.stereo = stereo;
    }

    /// 清空所有延迟线内容（上游 `DSPS_ZERO_MEMORY`）。
    pub fn reset(&mut self) {
        self.memory.fill(0.0);
        self.index = 0;
    }

    /// 就地处理一段交错样本。
    ///
    /// 只支持 1 或 2 声道；`frames` 超过缓冲可用长度、声道数不对或为 0 时返回
    /// `false` 且不修改缓冲。
    pub fn process(&mut self, buffer: &mut [f32], frames: usize, channels: usize) -> bool {
        if channels == 0 || channels > 2 || frames == 0 || buffer.len() < frames * channels {
            return false;
        }
        let stereo = self.stereo && channels == 2;
        for frame in 0..frames {
            let base = frame * channels;
            let in1 = buffer[base];
            let mut in2 = if stereo { buffer[base + 1] } else { in1 };

            // 写指针在一条延迟线内循环（上游把它放在样本循环开头）。
            if self.index >= LINE_LEN {
                self.index = 0;
            }
            let cursor = self.index;

            let mut taps = [0.0_f32; NUM_ELEMENTS];
            for (element, slot) in taps.iter_mut().enumerate() {
                let line = element * LINE_LEN;
                let mut read = cursor as i64 - i64::from(self.delay[element]);
                if read < 0 {
                    read += LINE_LEN as i64;
                }
                if read >= LINE_LEN as i64 {
                    read = 0;
                }
                let value = self.memory[line + read as usize];
                *slot = value;
                let input = if element % 2 == 0 { in1 } else { in2 };
                self.memory[line + cursor] = input + self.feedback[element] * value;
            }
            self.index += 1;

            let mut out1 = 0.0_f32;
            let mut out2 = 0.0_f32;
            for (((tap, gain), pan_left), pan_right) in taps
                .iter()
                .zip(self.gain.iter())
                .zip(self.pan_left.iter())
                .zip(self.pan_right.iter())
            {
                let scaled = tap * gain;
                out1 += scaled * pan_left;
                out2 += scaled * pan_right;
            }

            if !stereo {
                in2 = 0.0;
            }

            let out1 = out1 * self.wet_gain + in1 * self.dry_gain;
            let out2 = out2 * self.wet_gain + in2 * self.dry_gain;

            if channels == 2 {
                buffer[base] = out1;
                buffer[base + 1] = out2;
            } else {
                // 上游 dutio.h 在非立体声时把两路输出相加后只写一个样本。
                buffer[base] = out1 + out2;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn impulse(frames: usize) -> Vec<f32> {
        let mut samples = vec![0.0_f32; frames * 2];
        for frame in 0..frames {
            let value = if frame == 0 { 0.5 } else { 0.0 };
            samples[frame * 2] = value;
            samples[frame * 2 + 1] = value;
        }
        samples
    }

    #[test]
    fn dry_path_passes_input_through() {
        let mut delay = Dly8::new(48_000.0);
        delay.set_wet_dry(0.0, 1.0);
        let mut buffer = impulse(256);
        let original = buffer.clone();
        assert!(delay.process(&mut buffer, 256, 2));
        assert_eq!(buffer, original);
    }

    #[test]
    fn single_tap_delays_the_signal() {
        let mut delay = Dly8::new(48_000.0);
        delay.set_delay(0, 64);
        delay.set_gain(0, 1.0);
        delay.set_pan(0, 1.0, 1.0);
        delay.set_wet_dry(1.0, 0.0);
        let mut buffer = impulse(256);
        assert!(delay.process(&mut buffer, 256, 2));
        // 前 63 帧还是 0，第 64 帧出现脉冲。
        for frame in 0..64 {
            assert_eq!(buffer[frame * 2], 0.0, "帧 {frame} 不应有输出");
        }
        assert!((buffer[64 * 2] - 0.5).abs() < 1.0e-6);
        assert!((buffer[64 * 2 + 1] - 0.5).abs() < 1.0e-6);
    }

    #[test]
    fn feedback_creates_repeats() {
        let mut delay = Dly8::new(48_000.0);
        delay.set_delay(0, 32);
        delay.set_feedback(0, 0.5);
        delay.set_gain(0, 1.0);
        delay.set_pan(0, 1.0, 1.0);
        delay.set_wet_dry(1.0, 0.0);
        let mut buffer = impulse(256);
        assert!(delay.process(&mut buffer, 256, 2));
        let first = buffer[32 * 2];
        let second = buffer[64 * 2];
        assert!((first - 0.5).abs() < 1.0e-6);
        assert!((second - 0.25).abs() < 1.0e-6, "第一次反馈应为一半");
    }

    #[test]
    fn pan_splits_between_channels() {
        let mut delay = Dly8::new(48_000.0);
        delay.set_delay(0, 8);
        delay.set_gain(0, 1.0);
        delay.set_pan(0, 1.0, 0.0);
        delay.set_wet_dry(1.0, 0.0);
        let mut buffer = impulse(64);
        assert!(delay.process(&mut buffer, 64, 2));
        assert!((buffer[8 * 2] - 0.5).abs() < 1.0e-6);
        assert!(buffer[8 * 2 + 1].abs() < 1.0e-9);
    }

    #[test]
    fn rejects_bad_arguments() {
        let mut delay = Dly8::new(48_000.0);
        let mut buffer = vec![0.0_f32; 8];
        assert!(!delay.process(&mut buffer, 0, 2));
        assert!(!delay.process(&mut buffer, 8, 3));
        assert!(!delay.process(&mut buffer, 16, 2));
        assert!(!delay.set_delay(8, 10));
        assert!(!delay.set_feedback(9, 0.1));
        assert!(!delay.set_gain(9, 0.1));
        assert!(!delay.set_pan(9, 0.1, 0.1));
    }

    #[test]
    fn delay_is_clamped_to_line_length() {
        let mut delay = Dly8::new(48_000.0);
        assert!(delay.set_delay(0, 1_000_000));
        assert_eq!(delay.delay(0), Some(MAX_DELAY));
    }
}
