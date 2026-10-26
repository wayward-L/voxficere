// SPDX-License-Identifier: AGPL-3.0-or-later
//! Lex 混响（Fidelity 的空间感）——上游 `ptechDsp/Lex/Lex32/Lex32.c` 的移植。
//!
//! 上游在 DFX 软 DSP 构建（`DSPSOFT_TARGET` + `PT_DSP_BUILD == PT_DSP_DFX`）下关闭了
//! 调制插值分支，因此这里是纯静态延迟网络：一条共享环形缓冲 `master`，`ptr` 依次穿过
//! 前延迟、4 段晶格全通扩散、5 组抽头延迟、两个阻尼低通、两个带抽头晶格与两个抽头延迟，
//! 左右输出在过程中累加，最后乘 0.3（上游写作 `0.6 * 0.5`）并走 wet/dry。

/// 参数表（`ptutil/include/c_lex.h` 的默认值，44.1 kHz 标定）。
const DEFAULT_ROOMSIZE: f32 = 1.0;
const DEFAULT_DECAY: f32 = 0.565_664;
const DEFAULT_LAT1: f32 = 0.75;
const DEFAULT_LAT3: f32 = 0.625;
const DEFAULT_LAT5: f32 = 0.70;
const DEFAULT_LAT6: f32 = 0.5;
const DEFAULT_BANDWIDTH: f32 = 0.350_110;
const DEFAULT_DAMPING: f32 = 0.408_290;
const DEFAULT_PRE_DELAY: u32 = 1;

/// 延迟长度（秒），照抄 `c_lex.h` 的宏。
const PREDELAY_LEN: f64 = 100.0 / 1000.0;
const MODULATION_DELAY_MAX: f64 = 2.0 / 1000.0;
const LAT1_LEN: f64 = 4.77 / 1000.0;
const LAT2_LEN: f64 = 3.595 / 1000.0;
const LAT3_LEN: f64 = 12.73 / 1000.0;
const LAT4_LEN: f64 = 9.31 / 1000.0;
const LAT5_LEN_NOMINAL: f64 = 22.6 / 1000.0;
const LAT7_LEN_NOMINAL: f64 = 30.5 / 1000.0;
const D1_TAP1: f64 = 10.1 / 1000.0;
const D1_TAP2: f64 = 66.9 / 1000.0;
const D1_TAP3: f64 = 121.9 / 1000.0;
const D1_TAP4: f64 = 149.6 / 1000.0;
// 上游就是 6.28 ms 的抽头（不是 2π），不能用 std 常量代替。
#[allow(clippy::approx_constant)]
const LAT6_TAP1: f64 = 6.28 / 1000.0;
const LAT6_TAP2: f64 = 41.26 / 1000.0;
const LAT6_LEN: f64 = 60.5 / 1000.0;
const D2_TAP1: f64 = 35.8 / 1000.0;
const D2_TAP2: f64 = 89.8 / 1000.0;
const D2_TAP3: f64 = 125.0 / 1000.0;
const D3_TAP1: f64 = 10.1 / 1000.0;
const D3_TAP2: f64 = 70.9 / 1000.0;
const D3_TAP3: f64 = 99.9 / 1000.0;
const D3_TAP4: f64 = 141.7 / 1000.0;
const LAT8_TAP1: f64 = 11.25 / 1000.0;
const LAT8_TAP2: f64 = 64.3 / 1000.0;
const LAT8_LEN: f64 = 89.2 / 1000.0;
const D4_TAP1: f64 = 4.065 / 1000.0;
const D4_TAP2: f64 = 67.1 / 1000.0;
const D4_TAP3: f64 = 106.3 / 1000.0;

const OUTPUT_SCALE: f32 = 0.3;

/// 一条共享环形缓冲的所有指针位置都随房间大小/采样率变化，统一放在这里重算。
#[derive(Debug, Clone, Copy)]
struct Layout {
    master_len: usize,
    pre_dly_len: usize,
    lat1_len: usize,
    lat2_len: usize,
    lat3_len: usize,
    lat4_len: usize,
    lat5_len: f32,
    lat5_maxlen: usize,
    d1_tap1: usize,
    d1_tap2: usize,
    d1_tap3: usize,
    d1_tap4: usize,
    lat6_tap1: usize,
    lat6_tap2: usize,
    lat6_len: usize,
    d2_tap1: usize,
    d2_tap2: usize,
    d2_tap3: usize,
    lat7_len: f32,
    lat7_maxlen: usize,
    d3_tap1: usize,
    d3_tap2: usize,
    d3_tap3: usize,
    d3_tap4: usize,
    lat8_tap1: usize,
    lat8_tap2: usize,
    lat8_len: usize,
    d4_tap1: usize,
    d4_tap2: usize,
    d4_tap3: usize,
}

pub struct Lex {
    sample_rate: f32,
    roomsize: f32,
    decay: f32,
    lat1_coeff: f32,
    lat3_coeff: f32,
    lat5_coeff: f32,
    lat6_coeff: f32,
    bandwidth: f32,
    one_minus_bandwidth: f32,
    damping: f32,
    one_minus_damping: f32,
    pre_delay: u32,
    wet_gain: f32,
    dry_gain: f32,
    stereo: bool,

    layout: Layout,

    ptr: usize,
    old_bandwidth: f32,
    old_damp1: f32,
    old_damp2: f32,
    d4_out: f32,

    master: Vec<f32>,
}

impl Lex {
    /// 用上游默认参数构造。
    pub fn new(sample_rate: f32) -> Self {
        let mut lex = Self {
            sample_rate,
            roomsize: DEFAULT_ROOMSIZE,
            decay: DEFAULT_DECAY,
            lat1_coeff: DEFAULT_LAT1,
            lat3_coeff: DEFAULT_LAT3,
            lat5_coeff: DEFAULT_LAT5,
            lat6_coeff: DEFAULT_LAT6,
            bandwidth: DEFAULT_BANDWIDTH,
            one_minus_bandwidth: 1.0 - DEFAULT_BANDWIDTH,
            damping: DEFAULT_DAMPING,
            one_minus_damping: 1.0 - DEFAULT_DAMPING,
            pre_delay: DEFAULT_PRE_DELAY,
            wet_gain: 0.0,
            dry_gain: 0.0,
            stereo: true,
            layout: Layout::default(),
            ptr: 0,
            old_bandwidth: 0.0,
            old_damp1: 0.0,
            old_damp2: 0.0,
            d4_out: 0.0,
            master: Vec::new(),
        };
        lex.rebuild();
        lex
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 采样率变化时按新采样率重算缓冲布局并清空状态。
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return;
        }
        self.sample_rate = sample_rate;
        self.rebuild();
    }

    pub fn set_roomsize(&mut self, roomsize: f32) {
        if !roomsize.is_finite() {
            return;
        }
        // 上游默认 1.0，注释说明 1.5 以上会"过于涌动"。
        self.roomsize = roomsize.clamp(0.5, 1.5);
        self.rebuild();
    }

    pub fn set_decay(&mut self, decay: f32) {
        if decay.is_finite() {
            self.decay = decay.clamp(0.0, 1.0);
        }
    }

    pub fn set_lat1_coeff(&mut self, value: f32) {
        if value.is_finite() {
            self.lat1_coeff = value;
        }
    }

    pub fn set_lat3_coeff(&mut self, value: f32) {
        if value.is_finite() {
            self.lat3_coeff = value;
        }
    }

    pub fn set_lat5_coeff(&mut self, value: f32) {
        if value.is_finite() {
            self.lat5_coeff = value;
        }
    }

    pub fn set_lat6_coeff(&mut self, value: f32) {
        if value.is_finite() {
            self.lat6_coeff = value;
        }
    }

    /// `bandwidth` 是高端滚降系数，上游同时维护 `1 - bandwidth`。
    pub fn set_bandwidth(&mut self, bandwidth: f32) {
        if bandwidth.is_finite() {
            self.bandwidth = bandwidth;
            self.one_minus_bandwidth = 1.0 - bandwidth;
        }
    }

    /// `damping` 是高频阻尼系数，上游同时维护 `1 - damping`。
    pub fn set_damping(&mut self, damping: f32) {
        if damping.is_finite() {
            self.damping = damping;
            self.one_minus_damping = 1.0 - damping;
        }
    }

    pub fn set_pre_delay(&mut self, samples: u32) {
        if samples == 0 {
            return;
        }
        self.pre_delay = samples;
    }

    pub fn set_wet_gain(&mut self, value: f32) {
        if value.is_finite() {
            self.wet_gain = value;
        }
    }

    pub fn set_dry_gain(&mut self, value: f32) {
        if value.is_finite() {
            self.dry_gain = value;
        }
    }

    pub fn set_stereo(&mut self, stereo: bool) {
        self.stereo = stereo;
    }

    fn rebuild(&mut self) {
        self.layout = Self::layout(self.sample_rate, self.roomsize);
        self.master = vec![0.0; self.layout.master_len];
        self.ptr = 0;
        self.old_bandwidth = 0.0;
        self.old_damp1 = 0.0;
        self.old_damp2 = 0.0;
        self.d4_out = 0.0;
    }

    fn layout(sample_rate: f32, roomsize: f32) -> Layout {
        let rate = sample_rate;
        // 上游：r_roomsize = roomsize * sample_rate（float 乘），之后所有 tap 用 double 常量乘它。
        let scaled = f64::from(roomsize * rate);
        let taps = |seconds: f64| (seconds * scaled) as usize;

        let by_rate = |seconds: f64| (f64::from(rate) * seconds) as usize;

        let pre_dly_len = by_rate(PREDELAY_LEN);
        let lat1_len = by_rate(LAT1_LEN);
        let lat2_len = by_rate(LAT2_LEN);
        let lat3_len = by_rate(LAT3_LEN);
        let lat4_len = by_rate(LAT4_LEN);

        // 这两段非调制部分必须落在整数上，再各加"roundoff 余量"。
        let lat5_len = (LAT5_LEN_NOMINAL * scaled) as i32 as f32;
        let lat5_maxlen = lat5_len as usize + by_rate(MODULATION_DELAY_MAX) + 1;
        let lat7_len = (LAT7_LEN_NOMINAL * scaled) as i32 as f32;
        let lat7_maxlen = lat7_len as usize + by_rate(MODULATION_DELAY_MAX) + 1;

        let d1_tap1 = taps(D1_TAP1);
        let d1_tap2 = taps(D1_TAP2);
        let d1_tap3 = taps(D1_TAP3);
        let d1_tap4 = taps(D1_TAP4);
        let lat6_tap1 = taps(LAT6_TAP1);
        let lat6_tap2 = taps(LAT6_TAP2);
        let lat6_len = taps(LAT6_LEN);
        let d2_tap1 = taps(D2_TAP1);
        let d2_tap2 = taps(D2_TAP2);
        let d2_tap3 = taps(D2_TAP3);
        let d3_tap1 = taps(D3_TAP1);
        let d3_tap2 = taps(D3_TAP2);
        let d3_tap3 = taps(D3_TAP3);
        let d3_tap4 = taps(D3_TAP4);
        let lat8_tap1 = taps(LAT8_TAP1);
        let lat8_tap2 = taps(LAT8_TAP2);
        let lat8_len = taps(LAT8_LEN);
        let d4_tap1 = taps(D4_TAP1);
        let d4_tap2 = taps(D4_TAP2);
        let d4_tap3 = taps(D4_TAP3);

        let master_len = pre_dly_len
            + lat1_len
            + lat2_len
            + lat3_len
            + lat4_len
            + lat5_maxlen
            + d1_tap4
            + lat6_len
            + d2_tap3
            + lat7_maxlen
            + d3_tap4
            + lat8_len
            + d4_tap3;

        Layout {
            master_len,
            pre_dly_len,
            lat1_len,
            lat2_len,
            lat3_len,
            lat4_len,
            lat5_len,
            lat5_maxlen,
            d1_tap1,
            d1_tap2,
            d1_tap3,
            d1_tap4,
            lat6_tap1,
            lat6_tap2,
            lat6_len,
            d2_tap1,
            d2_tap2,
            d2_tap3,
            lat7_len,
            lat7_maxlen,
            d3_tap1,
            d3_tap2,
            d3_tap3,
            d3_tap4,
            lat8_tap1,
            lat8_tap2,
            lat8_len,
            d4_tap1,
            d4_tap2,
            d4_tap3,
        }
    }

    fn advance(&mut self, len: usize) {
        self.ptr += len;
        if self.ptr > self.layout.master_len - 1 {
            self.ptr -= self.layout.master_len;
        }
    }

    /// 从 `ptr` 往回 `back` 个样本读取（上游用 `ptr - tap` 加一次回绕）。
    fn read_back(&self, back: usize) -> f32 {
        let mut index = self.ptr as i64 - back as i64;
        if index < 0 {
            index += self.layout.master_len as i64;
        }
        self.master[index as usize]
    }

    /// 处理交错多声道数据；只支持 1/2 声道。
    pub fn process(&mut self, buffer: &mut [f32], frames: usize, channels: usize) -> bool {
        if frames == 0 || channels == 0 || channels > 2 || self.layout.master_len < 2 {
            return false;
        }
        if buffer.len() < frames * channels {
            return false;
        }

        let layout = self.layout;
        let decay = self.decay;
        let lat1 = self.lat1_coeff;
        let lat3 = self.lat3_coeff;
        let lat5 = self.lat5_coeff;
        let lat6 = self.lat6_coeff;
        let bandwidth = self.bandwidth;
        let one_minus_bandwidth = self.one_minus_bandwidth;
        let damping = self.damping;
        let one_minus_damping = self.one_minus_damping;
        let pre_delay = self.pre_delay as usize;
        let wet = self.wet_gain;
        let dry = self.dry_gain;
        let stereo = self.stereo;
        let mut old_bandwidth = self.old_bandwidth;
        let mut old_damp1 = self.old_damp1;
        let mut old_damp2 = self.old_damp2;
        let mut d4_out = self.d4_out;
        let mut next_out;

        for frame in 0..frames {
            let base = frame * channels;
            let in1 = buffer[base] + 1.0e-36;
            // 上游 dutio.h：非立体声时 in1 = in2 = 单声道样本。
            let in2 = if stereo {
                buffer[base + 1] + 1.0e-36
            } else {
                in1
            };

            // 前延迟：ptr 先 += pre_dly_len + 1（上游注释：第一次累加要额外 +1）。
            self.advance(layout.pre_dly_len + 1);
            let delayed = self.read_back(pre_delay);
            next_out = self.master[self.ptr];
            self.master[self.ptr] = in1 + in2;

            // 一阶带宽低通。
            let mut tmp_a = delayed * one_minus_bandwidth + bandwidth * old_bandwidth;
            old_bandwidth = tmp_a;

            // 晶格全通扩散 1..4。
            self.advance(layout.lat1_len);
            let mut d_out = next_out;
            let mut d_in = tmp_a - lat1 * d_out;
            next_out = self.master[self.ptr];
            self.master[self.ptr] = d_in;
            let mut tmp_b = d_out + lat1 * d_in;

            self.advance(layout.lat2_len);
            d_out = next_out;
            d_in = tmp_b - lat1 * d_out;
            next_out = self.master[self.ptr];
            self.master[self.ptr] = d_in;
            tmp_a = d_out + lat1 * d_in;

            self.advance(layout.lat3_len);
            d_out = next_out;
            d_in = tmp_a - lat3 * d_out;
            next_out = self.master[self.ptr];
            self.master[self.ptr] = d_in;
            tmp_b = d_out + lat3 * d_in;

            self.advance(layout.lat4_len);
            d_out = next_out;
            d_in = tmp_b - lat3 * d_out;
            self.master[self.ptr] = d_in;
            let input_diffuser_out = d_out + lat3 * d_in;

            // 晶格 5（非调制：读整数延迟）。
            tmp_b = input_diffuser_out + decay * d4_out;
            self.advance(layout.lat5_maxlen);
            let dl_out = self.read_back(layout.lat5_len as usize);
            let dl_in = tmp_b + lat5 * dl_out;
            next_out = self.master[self.ptr];
            self.master[self.ptr] = dl_in;
            tmp_a = dl_out - lat5 * dl_in;

            // D1：4 抽头延迟，第 4 抽头是写位置。
            self.advance(layout.d1_tap4);
            let tap4_out = next_out;
            next_out = self.master[self.ptr];
            self.master[self.ptr] = tmp_a;
            let tap1_out = self.read_back(layout.d1_tap1);
            let tap2_out = self.read_back(layout.d1_tap2);
            let tap3_out = self.read_back(layout.d1_tap3);

            let mut out1 = -tap2_out;
            let mut out2 = tap1_out + tap3_out;

            // 一阶阻尼低通，然后乘 decay。
            tmp_a = tap4_out * one_minus_damping + damping * old_damp1;
            old_damp1 = tmp_a;
            tmp_a *= decay;

            // 晶格 6（带抽头的全通）。
            self.advance(layout.lat6_len);
            d_out = next_out;
            d_in = tmp_a - lat6 * d_out;
            next_out = self.master[self.ptr];
            self.master[self.ptr] = d_in;
            tmp_b = d_out + lat6 * d_in;
            let tap1_out = self.read_back(layout.lat6_tap1);
            let tap2_out = self.read_back(layout.lat6_tap2);

            out1 -= tap1_out;
            out2 -= tap2_out;

            // D2：3 抽头延迟。
            self.advance(layout.d2_tap3);
            let tap3_out = next_out;
            self.master[self.ptr] = tmp_b;
            let tap1_out = self.read_back(layout.d2_tap1);
            let tap2_out = self.read_back(layout.d2_tap2);

            out1 -= tap1_out;
            out2 += tap2_out;

            // 晶格 7（非调制）。
            tmp_b = input_diffuser_out + decay * tap3_out;
            self.advance(layout.lat7_maxlen);
            let dl_out = self.read_back(layout.lat7_len as usize);
            let dl_in = tmp_b + lat5 * dl_out;
            next_out = self.master[self.ptr];
            self.master[self.ptr] = dl_in;
            tmp_a = dl_out - lat5 * dl_in;

            // D3：4 抽头延迟。
            self.advance(layout.d3_tap4);
            let tap4_out = next_out;
            next_out = self.master[self.ptr];
            self.master[self.ptr] = tmp_a;
            let tap1_out = self.read_back(layout.d3_tap1);
            let tap2_out = self.read_back(layout.d3_tap2);
            let tap3_out = self.read_back(layout.d3_tap3);

            out1 += tap1_out + tap3_out;
            out2 -= tap2_out;

            tmp_a = tap4_out * one_minus_damping + damping * old_damp2;
            old_damp2 = tmp_a;
            tmp_a *= decay;

            // 晶格 8（带抽头）。
            self.advance(layout.lat8_len);
            d_out = next_out;
            d_in = tmp_a - lat6 * d_out;
            next_out = self.master[self.ptr];
            self.master[self.ptr] = d_in;
            tmp_b = d_out + lat6 * d_in;
            let tap1_out = self.read_back(layout.lat8_tap1);
            let tap2_out = self.read_back(layout.lat8_tap2);

            out1 -= tap2_out;
            out2 -= tap1_out;

            // D4：3 抽头延迟，第 3 抽头回灌给下一轮的晶格 5。
            self.advance(layout.d4_tap3);
            let tap3_out = next_out;
            self.master[self.ptr] = tmp_b;
            let tap1_out = self.read_back(layout.d4_tap1);
            let tap2_out = self.read_back(layout.d4_tap2);

            out1 += tap2_out;
            out2 -= tap1_out;
            d4_out = tap3_out;

            out1 *= OUTPUT_SCALE;
            out2 *= OUTPUT_SCALE;

            if !stereo {
                out1 *= 0.5;
                out2 *= 0.5;
            }

            // 上游在输出前把非立体声的 in2 清 0，再各乘 0.5。
            let dry2 = if stereo { in2 } else { 0.0 };
            let out1 = out1 * wet + in1 * dry;
            let out2 = out2 * wet + dry2 * dry;

            if channels == 2 {
                buffer[base] = out1;
                buffer[base + 1] = out2;
            } else {
                // 上游 dutio.h 在非立体声时把两路输出相加后只写一个样本。
                buffer[base] = out1 + out2;
            }
        }

        self.old_bandwidth = old_bandwidth;
        self.old_damp1 = old_damp1;
        self.old_damp2 = old_damp2;
        self.d4_out = d4_out;
        true
    }
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            master_len: 0,
            pre_dly_len: 0,
            lat1_len: 0,
            lat2_len: 0,
            lat3_len: 0,
            lat4_len: 0,
            lat5_len: 0.0,
            lat5_maxlen: 0,
            d1_tap1: 0,
            d1_tap2: 0,
            d1_tap3: 0,
            d1_tap4: 0,
            lat6_tap1: 0,
            lat6_tap2: 0,
            lat6_len: 0,
            d2_tap1: 0,
            d2_tap2: 0,
            d2_tap3: 0,
            lat7_len: 0.0,
            lat7_maxlen: 0,
            d3_tap1: 0,
            d3_tap2: 0,
            d3_tap3: 0,
            d3_tap4: 0,
            lat8_tap1: 0,
            lat8_tap2: 0,
            lat8_len: 0,
            d4_tap1: 0,
            d4_tap2: 0,
            d4_tap3: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(frames: usize, rate: f32, amplitude: f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * 2);
        for frame in 0..frames {
            let t = frame as f32 / rate;
            let value = amplitude * (std::f32::consts::TAU * 440.0 * t).sin();
            out.push(value);
            out.push(value);
        }
        out
    }

    #[test]
    fn layout_matches_budget() {
        let lex = Lex::new(48_000.0);
        // 标称房间大小下总延迟约 860 ms（上游注释 859.805 ms）。
        assert!((lex.layout.master_len as f64 / 48_000.0 - 0.86).abs() < 0.02);
        assert!(lex.layout.lat5_len > 1_000.0);
        assert!(lex.layout.lat5_maxlen > lex.layout.lat5_len as usize);
    }

    #[test]
    fn dry_only_passes_input_through() {
        let mut lex = Lex::new(48_000.0);
        lex.set_dry_gain(1.0);
        lex.set_wet_gain(0.0);
        let mut buffer = sine(1_024, 48_000.0, 0.5);
        let expected = buffer.clone();
        assert!(lex.process(&mut buffer, 1_024, 2));
        for (index, value) in buffer.iter().enumerate() {
            assert!((value - expected[index]).abs() < 1.0e-7, "样本 {index}");
        }
    }

    #[test]
    fn wet_path_decays_after_input_stops() {
        let mut lex = Lex::new(48_000.0);
        lex.set_wet_gain(1.0);
        lex.set_dry_gain(0.0);
        lex.set_decay(0.6);
        // 0.25 秒正弦，随后 1.25 秒静音：混响能量必须先涨后落。
        let mut buffer = sine(12_000, 48_000.0, 0.4);
        buffer.resize(72_000 * 2, 0.0);
        assert!(lex.process(&mut buffer, 72_000, 2));
        assert!(buffer.iter().all(|value| value.is_finite()));
        let window = |start: usize, end: usize| {
            let slice = &buffer[start * 2..end * 2];
            (slice.iter().map(|v| v * v).sum::<f32>() / slice.len() as f32).sqrt()
        };
        let late = window(43_200, 48_000);
        let tail = window(67_200, 72_000);
        assert!(
            tail < late * 0.9,
            "混响尾音应当持续衰减（late={late}, tail={tail}）"
        );
    }

    #[test]
    fn rejects_bad_arguments() {
        let mut lex = Lex::new(48_000.0);
        let mut buffer = vec![0.0; 16];
        assert!(!lex.process(&mut buffer, 0, 2));
        assert!(!lex.process(&mut buffer, 8, 3));
        assert!(!lex.process(&mut buffer, 9, 2));
    }

    #[test]
    fn mono_dry_path_is_passthrough() {
        // 上游非立体声路径：in2 = in1、输出两路相加后写单样本；dry=1/wet=0 时应逐样本透传。
        let mut lex = Lex::new(48_000.0);
        lex.set_stereo(false);
        lex.set_wet_gain(0.0);
        lex.set_dry_gain(1.0);
        let mut buffer = vec![0.0_f32; 512];
        for (index, sample) in buffer.iter_mut().enumerate() {
            *sample = (index as f32 * 0.01).sin() * 0.5;
        }
        let original = buffer.clone();
        assert!(lex.process(&mut buffer, 512, 1));
        for (value, expected) in buffer.iter().zip(original.iter()) {
            assert!((value - expected).abs() < 1.0e-6, "{value} != {expected}");
        }
    }

    #[test]
    fn roomsize_rescales_delay_lengths() {
        let mut lex = Lex::new(48_000.0);
        let small = lex.layout.master_len;
        lex.set_roomsize(1.5);
        let large = lex.layout.master_len;
        assert!(large > small, "房间变大延迟应变长");
        lex.set_roomsize(0.1); // 钳到 0.5
        assert!(lex.roomsize >= 0.5);
    }
}
