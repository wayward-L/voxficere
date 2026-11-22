// SPDX-License-Identifier: AGPL-3.0-or-later

//! 频谱显示用的 10 段电平表（上游 `ptutil/DspUtil/spectrum`）。
//!
//! 上游不是 FFT，而是 **10 个固定系数的带通滤波器并联**：每个滤波器吃「相邻样本
//! 差分」的输入，输出平方后做一阶平滑，再用一个位移近似开方得到 0..1 的电平。
//! 系数是 44.1 kHz 下设计好的常量（`bench/spectrumReset.cpp` 里那批
//! `mkfilter -Bu -Bp` 结果），所以这个模块不随采样率重算滤波器；采样率只影响
//! 平滑系数与刷新计时。
//!
//! 三个必须逐位复刻的地方：
//!
//! 信号流（每样本）：双声道相加（单声道直取）→ 减去两样本前的输入 → 10 个并联
//! 二阶带通（直接 I 型）→ 平方 → 功率域一阶平滑 → 位技巧开方；每 40 ms 把 10 段
//! 写进延迟环，再读出 `delay_secs` 之前的那一帧给 UI。
//!
//! 1. 滤波器输入是 `in - in_2`（两样本前），不是 `in` 本身；
//! 2. 内部累加带 `+1e-5` 偏置（防 Intel 反下溢）；
//! 3. 开方用位技巧近似（误差 ≤ 6%），换 `sqrt` 就不再 bit-exact。

// 系数是从上游 C 代码逐字符抄下来的十进制字面量（例如 424.5657595），多余位数
// 对 f32 没有意义，但保留原样便于与 `spectrumReset.cpp` 对照审查。
#![allow(clippy::excessive_precision)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// 频段数（上游固定 10 段，`SPECTRUM_MAX_NUM_BANDS`）。
pub const NUM_BANDS: usize = 10;

/// 上游的最大延迟秒数（`SPECTRUM_MAX_DELAY_SECS`）。
/// UI 延迟对齐的上限：显示最多延后 5 s，用来抵消主机缓冲/链路延迟。
pub const MAX_DELAY_SECS: f32 = 5.0;

/// 上游的最小缓冲区长度（`SPECTRUM_MIN_BUFFER_SIZE`）。
/// 延迟环的最小缓冲粒度；`MAX_BAND_BUFFER_LEN` 用它把秒换算成刷新槽数。
pub const MIN_BUFFER_SIZE: usize = 128;

/// 上游归一化设计采样率（`SPECTRUM_NORMALIZED_SAMP_FREQ`）。
/// 滤波器系数的设计采样率；`new` 用它初始化内部采样率与采样周期。
pub const NORMALIZED_SAMP_FREQ: f32 = 44_100.0;

/// 内部处理用到的最高采样率（`SPECTRUM_MAXIMUM_INTERNAL_SAMP_FREQ`）。
/// 内部处理采样率上限：外部采样率更高时按 2×/4× 抽取（见 `reset`）。
pub const MAXIMUM_INTERNAL_SAMP_FREQ: f32 = 48_000.0;

/// 支持的最高采样率（`SPECTRUM_MAXIMUM_SAMP_FREQ`）。
/// 可接受的最高外部采样率；`set_sample_rate`/`process` 超过即拒绝。
pub const MAXIMUM_SAMP_FREQ: f32 = 192_000.0;

/// 灵敏度内部放大倍数（`SPECTRUM_SENSITIVITY_FACTOR`）。
/// UI 灵敏度 0..10 与内部增益之间的固定放大倍数（`sensitivity` 字段存乘过之后的值）。
pub const SENSITIVITY_FACTOR: f32 = 4.5;

/// 默认时间常数（`SPECTRUM_DEFAULT_TIME_CONSTANT`，秒）。
/// 功率平滑默认时间常数（秒）：决定显示回落快慢；`set_time_constant` 允许 1..200。
pub const DEFAULT_TIME_CONSTANT: f32 = 10.0;

/// 默认灵敏度（`SPECTRUM_DEFAULT_SENSITIVITY`）。
/// 默认灵敏度（UI 域），构造时乘 [`SENSITIVITY_FACTOR`] 存进字段。
pub const DEFAULT_SENSITIVITY: f32 = 1.0;

/// 刷新周期（DFX 用 40 ms，对应 `DFXP_SPECTRUM_REFRESH_RATE_MSECS`）。
/// 默认刷新周期（40 ms → 25 Hz）；`delay_count = delay_secs / refresh`。
pub const DEFAULT_REFRESH_SECS: f32 = 0.040;

/// 每段在延迟缓冲里占的空位上限（`SPECTRUM_MAX_BAND_BUFFER_LEN`）。
/// 单段在延迟环里占的槽位上限：192k*5/128+1 = 7501。
///
/// `band_buf` 一共 `10 * 7501 = 75010` 个 f32（约 293 KB），只在构造时分配一次。
pub const MAX_BAND_BUFFER_LEN: usize =
    ((MAXIMUM_SAMP_FREQ as usize * MAX_DELAY_SECS as usize) / MIN_BUFFER_SIZE) + 1;

/// 各段带宽加权（`SPECTRUM_BAND_1..10_WARP`）。
/// 带宽/等响加权：低频段带宽窄、高频段带宽宽，用不同系数把各段归一到相近的
/// 视觉动态范围（不是严格的等响曲线，上游凭听感调的）。
const BAND_WARP: [f32; NUM_BANDS] = [0.6, 0.6, 1.0, 1.0, 1.3, 1.3, 1.3, 1.3, 1.5, 1.5];

/// 各段滤波器的 `a1`（44.1 kHz 设计值）。
/// 注意这些系数只在 44.1 kHz 下成立：`a1` 都接近 2、`a2` 都小于 0，二阶极点
/// 贴着单位圆，所以每段都是很窄的带通；`a1` 逐段递减对应中心频率升高。
/// 采样率变了只做抽取对齐，不重算滤波器（上游同样）。
const FILTER_A1: [f32; NUM_BANDS] = [
    1.995_270_797_8,
    1.991_517_337_7,
    1.984_683_513_6,
    1.972_041_007_5,
    1.948_030_593_5,
    1.900_655_074_1,
    1.802_522_534_5,
    1.589_118_661_3,
    1.114_949_749_4,
    0.131_199_792_3,
];

/// 各段滤波器的 `a2`（44.1 kHz 设计值）。
/// 与 `FILTER_A1` 成对的另一组反馈系数（`mkfilter -Bu -Bp` 的输出）。
const FILTER_A2: [f32; NUM_BANDS] = [
    -0.995_334_841_1,
    -0.991_719_487_0,
    -0.985_320_698_9,
    -0.974_044_415_7,
    -0.954_300_946_1,
    -0.920_121_845_4,
    -0.862_077_251_5,
    -0.766_410_618_1,
    -0.615_305_255_0,
    -0.387_442_595_4,
];

/// 各段增益的归一化分母（设计结果的带内增益）。
/// 每个滤波器的带内峰值增益（设计结果）；`gain = sensitivity*warp/(channels*denom)`
/// 用它把各段归一化到 0 dB，否则低频段增益大会直接顶到 1.0。
const FILTER_DENOM: [f32; NUM_BANDS] = [
    424.565_759_5,
    239.196_539_7,
    134.929_637_8,
    76.310_877_58,
    43.343_422_16,
    24.799_513_62,
    14.366_944_55,
    8.490_790_03,
    5.169_741_233,
    3.264_452_631,
];

/// 单段滤波器状态（`struct spectrumFiltType`）。
#[derive(Debug, Clone, Copy, Default)]
///
/// 字段：`a1`/`a2` 二阶带通反馈系数；`gain` 带内归一化增益；`y1`/`y2` 输出历史
/// （直接 I 型）；`out` 本样本滤波输出；`level` 0..1 显示电平；`squared_filtered`
/// 是功率域的一阶平滑状态（先平滑平方再开方，与直接平滑幅度不同）。
struct BandFilter {
    a1: f32,
    a2: f32,
    gain: f32,
    y1: f32,
    y2: f32,
    out: f32,
    level: f32,
    squared_filtered: f32,
}

impl BandFilter {
    /// `spectrum_UpdateFilter()`：二阶带通 + 平方平滑 + 位移近似开方。
    ///
    /// 差分方程 `y[n] = x[n] + a1*y[n-1] + a2*y[n-2]`（直接 I 型，两个状态）；
    /// 功率平滑 `sq = (1-alpha)*y² + alpha*sq`，`alpha = exp(-TC/fs)` 越接近 1 越慢。
    fn update(&mut self, input_sum: f32, alpha: f32, one_minus_alpha: f32) {
        // 上游这里的 1e-5 是给 Intel 反下溢的偏置。
        self.out = input_sum + self.a1 * self.y1 + self.a2 * self.y2 + 1.0e-5;
        self.y2 = self.y1;
        self.y1 = self.out;
        self.out *= self.gain;

        let squared = self.out * self.out;
        self.squared_filtered = one_minus_alpha * squared + alpha * self.squared_filtered;

        if self.squared_filtered > 1.0 {
            self.level = 1.0;
        } else {
            self.level = approx_sqrt(self.squared_filtered);
        }
    }

    /// `spectrum_ResetFilter()`。
    fn reset(&mut self) {
        self.y1 = 0.0;
        self.y2 = 0.0;
        self.out = 0.0;
        self.level = 0.0;
        self.squared_filtered = 0.0;
    }
}

/// 上游的位技巧开方（`union { int32_t tmp; realtype x; }`）。
///
/// 误差约 6%，但比硬件 sqrt 快；换成精确开方就不再与参考逐位一致。
///
/// 原理：把 f32 位模式当整数，`((bits - 2^23) >> 1) + 2^29` 近似“指数减半”，
/// 即平方根；对 0 与次正规数没有定义（会得到极小或错误值），调用方只传
/// `squared_filtered ∈ (0,1]`，且 >1 的情况在 `update` 里已钳成 1.0。
fn approx_sqrt(value: f32) -> f32 {
    let bits = value.to_bits();
    let adjusted = bits - (1_u32 << 23);
    let shifted = (adjusted >> 1) + (1_u32 << 29);
    f32::from_bits(shifted)
}

/// 频谱电平表。
///
/// 输入是处理后的音频（`Play::process` 的输出），输出是 10 个 0..1 的电平值，
/// 与上游 `DfxDsp::getSpectrumBandValues()` 等价。
#[derive(Debug, Clone)]
///
/// 字段分四组：
/// - 采样率/抽取：`sample_rate` 是外部采样率；`internal_sample_rate` 是滤波器实际
///   跑的内部采样率（>48 kHz 时 /2 或 /4）；`internal_rate_ratio` 是抽取比
///   （每处理 1 个内部样本跳过几帧）；`internal_sample_period` 是它对应的秒数。
/// - 延迟/刷新：`refresh_rate_secs`（默认 40 ms）决定多久出一帧；`delay_count` 是
///   延迟几个刷新帧（由 `delay_secs` 换算）；`band_buf` 是延迟环，`buffer_index`
///   是写指针（每次前进 10 个槽）。
/// - 平滑：`time_constant`、`alpha`、`one_minus_alpha`，`alpha` 只作用在功率域。
/// - 状态：`in_1`/`in_2` 是差分输入历史，`filters` 是 10 个并联带通，
///   `band_values` 是最近一次刷新的输出。
pub struct Spectrum {
    num_bands: usize,
    num_channels: usize,
    sample_rate: f32,
    internal_sample_rate: f32,
    internal_sample_period: f32,
    internal_rate_ratio: usize,
    sensitivity: f32,
    delay_secs: f32,
    delay_count: usize,
    buffer_index: usize,
    refresh_rate_secs: f32,
    time_since_last_buffer_store: f32,
    band_values: [f32; NUM_BANDS],
    band_buf: Vec<f32>,
    in_1: f32,
    in_2: f32,
    time_constant: f32,
    alpha: f32,
    one_minus_alpha: f32,
    filters: [BandFilter; NUM_BANDS],
}

impl Default for Spectrum {
    fn default() -> Self {
        // 默认 40 ms 刷新、无额外延迟；宿主缓冲延迟由调用方另传。
        Self::new(DEFAULT_REFRESH_SECS, 0.0)
    }
}

impl Spectrum {
    /// 创建频谱表。`delay_secs` 是主机缓冲延迟（上游用 `l_host_buffer_delay_msecs`）。
    ///
    /// `refresh_rate_secs <= 0`（含 NaN/负）回落到 40 ms；`delay_secs` 钳到 0..=5 s。
    /// 构造会分配 `10 * MAX_BAND_BUFFER_LEN` 个 f32 并复位滤波器，不要放到音频线程里。
    pub fn new(refresh_rate_secs: f32, delay_secs: f32) -> Self {
        let refresh = if refresh_rate_secs > 0.0 {
            refresh_rate_secs
        } else {
            DEFAULT_REFRESH_SECS
        };
        let mut spectrum = Self {
            num_bands: NUM_BANDS,
            num_channels: 2,
            sample_rate: NORMALIZED_SAMP_FREQ,
            internal_sample_rate: NORMALIZED_SAMP_FREQ,
            internal_sample_period: 1.0 / NORMALIZED_SAMP_FREQ,
            internal_rate_ratio: 1,
            sensitivity: DEFAULT_SENSITIVITY * SENSITIVITY_FACTOR,
            delay_secs: delay_secs.clamp(0.0, MAX_DELAY_SECS),
            delay_count: 0,
            buffer_index: 0,
            refresh_rate_secs: refresh,
            time_since_last_buffer_store: refresh,
            band_values: [0.0; NUM_BANDS],
            band_buf: vec![0.0; NUM_BANDS * MAX_BAND_BUFFER_LEN],
            in_1: 0.0,
            in_2: 0.0,
            time_constant: DEFAULT_TIME_CONSTANT,
            alpha: 1.0,
            one_minus_alpha: 0.0,
            filters: [BandFilter::default(); NUM_BANDS],
        };
        spectrum.delay_count = (spectrum.delay_secs / refresh + 0.5) as usize;
        spectrum.reset();
        spectrum
    }

    /// 频段数（上游固定 10）。
    pub fn num_bands(&self) -> usize {
        self.num_bands
    }

    /// 当前采样率。
    /// 外部采样率（最近一次 `set_sample_rate`/`process` 生效的值）。
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 当前时间常数（秒）。
    pub fn time_constant(&self) -> f32 {
        self.time_constant
    }

    /// 当前灵敏度（0..10，上游会再乘 4.5）。
    pub fn sensitivity(&self) -> f32 {
        self.sensitivity / SENSITIVITY_FACTOR
    }

    /// 设置采样率；内部会按上游规则降到 ≤48 kHz 处理。
    ///
    /// 拒绝 NaN、≤0、>192 kHz（返回 `false` 且不改状态）；有效值会 `reset()`，
    /// 清掉滤波器历史与显示（切采样率后电平会先归零再爬升）。
    pub fn set_sample_rate(&mut self, sample_rate: f32) -> bool {
        if sample_rate.is_nan() || sample_rate <= 0.0 || sample_rate > MAXIMUM_SAMP_FREQ {
            return false;
        }
        self.sample_rate = sample_rate;
        self.reset();
        true
    }

    /// 设置灵敏度（0..10）。超出范围时返回 `false` 且不改状态。
    ///
    /// 内部存的是 UI 值 × [`SENSITIVITY_FACTOR`]；会 `reset()` 清显示，需要重新累积。
    pub fn set_sensitivity(&mut self, sensitivity: f32) -> bool {
        if !(0.0..=10.0).contains(&sensitivity) || sensitivity.is_nan() {
            return false;
        }
        self.sensitivity = sensitivity * SENSITIVITY_FACTOR;
        self.reset();
        true
    }

    /// 设置响应时间常数（1..200 秒）。
    ///
    /// 只重算 `alpha` 与各段增益，不清滤波器状态（与 `reset` 的区别）。
    pub fn set_time_constant(&mut self, time_constant: f32) -> bool {
        if !(1.0..=200.0).contains(&time_constant) || time_constant.is_nan() {
            return false;
        }
        self.time_constant = time_constant;
        self.update_smoothing();
        true
    }

    /// 设置延迟秒数（0..5），会换算成刷新周期数。
    ///
    /// `delay_count = round(delay_secs / refresh_rate_secs)`，最多 5 s / 40 ms = 125 帧；
    /// 只改读指针偏移，不动 `band_buf` 里已写入的历史。
    pub fn set_delay(&mut self, delay_secs: f32) -> bool {
        if !(0.0..=MAX_DELAY_SECS).contains(&delay_secs) || delay_secs.is_nan() {
            return false;
        }
        self.delay_secs = delay_secs;
        self.delay_count = (delay_secs / self.refresh_rate_secs + 0.5) as usize;
        true
    }

    /// 读取当前 10 段电平（上游 `spectrumGetBandValues`）。
    ///
    /// 返回最近一次刷新后的 10 段电平（0..1，没有 dB 换算），UI 直接画柱状图。
    pub fn band_values(&self) -> &[f32; NUM_BANDS] {
        &self.band_values
    }

    /// `spectrumReset()`：重算采样率相关的内部量并清空状态。
    ///
    /// 采样率 >48 kHz 时内部降到 /2 或 /4：`< 192 kHz` 用 2，`== 192 kHz` 用 4；
    /// 然后清 `band_buf`（75010 个 f32）与滤波器。
    pub fn reset(&mut self) {
        if self.sample_rate > MAXIMUM_INTERNAL_SAMP_FREQ {
            if self.sample_rate < MAXIMUM_SAMP_FREQ {
                self.internal_sample_rate = self.sample_rate / 2.0;
                self.internal_rate_ratio = 2;
            } else {
                self.internal_sample_rate = self.sample_rate / 4.0;
                self.internal_rate_ratio = 4;
            }
        } else {
            self.internal_sample_rate = self.sample_rate;
            self.internal_rate_ratio = 1;
        }
        self.internal_sample_period = 1.0 / self.internal_sample_rate;

        self.time_since_last_buffer_store = self.refresh_rate_secs;
        self.delay_count = (self.delay_secs / self.refresh_rate_secs + 0.5) as usize;

        self.update_smoothing();

        self.in_1 = 0.0;
        self.in_2 = 0.0;
        self.becomes_zero();
        self.band_buf.iter_mut().for_each(|v| *v = 0.0);
        self.buffer_index = 0;
    }

    /// 输入一段交错音频，更新内部滤波器与（到刷新点时的）电平值。
    ///
    /// `processing_on` 对应上游「没有 bypass 时才算频谱」，关掉时滤波器输入置零。
    /// `channel_count` 只允许 1 或 2。
    ///
    /// 返回 `false` 的情况：`frames == 0`、`channels` 不是 1/2、`samples` 短于
    /// `frames*channels`、采样率非法；失败时不改任何状态。
    ///
    /// 采样率或声道数变化会触发 `reset()`（显示先清零）。`processing_on == false`
    /// 时滤波器输入置 0，但 `in_1`/`in_2` 仍随输入滚动——重新打开时差分是连续的，
    /// 不会因为“历史停住”产生一次尖峰。
    ///
    /// 高采样率时每 `internal_rate_ratio` 帧只处理 1 帧（直接跳采样，没有额外抗混叠
    /// 滤波；带通本身已限带，上游同样这么做）。时间累计用 `frames / loop_inc` 个
    /// 内部样本，所以刷新节奏与外部采样率无关。
    pub fn process(
        &mut self,
        samples: &[f32],
        frames: usize,
        channels: usize,
        sample_rate: f32,
        processing_on: bool,
    ) -> bool {
        if frames == 0 || !(channels == 1 || channels == 2) {
            return false;
        }
        if samples.len() < frames * channels {
            return false;
        }
        if sample_rate.is_nan() || sample_rate <= 0.0 || sample_rate > MAXIMUM_SAMP_FREQ {
            return false;
        }

        if (sample_rate - self.sample_rate).abs() > f32::EPSILON || channels != self.num_channels {
            self.sample_rate = sample_rate;
            self.num_channels = channels;
            self.reset();
            self.update_smoothing();
        }

        let loop_inc = self.internal_rate_ratio;
        let alpha = self.alpha;
        let one_minus_alpha = self.one_minus_alpha;

        let mut index = 0;
        while index < frames {
            let input = if channels == 2 {
                samples[index * 2] + samples[index * 2 + 1]
            } else {
                samples[index]
            };

            let input_sum = if processing_on {
                input - self.in_2
            } else {
                0.0
            };

            for filter in &mut self.filters {
                filter.update(input_sum, alpha, one_minus_alpha);
            }

            self.in_2 = self.in_1;
            self.in_1 = input;

            index += loop_inc;
        }

        self.time_since_last_buffer_store +=
            self.internal_sample_period * (frames as f32) / (loop_inc as f32);

        if self.time_since_last_buffer_store >= self.refresh_rate_secs {
            self.time_since_last_buffer_store -= self.refresh_rate_secs;
            self.store_levels();
        }

        true
    }

    /// 到刷新点时把各段电平写进环形缓冲，并把延迟后的值取出来。
    ///
    /// 先写后读：写入位置是本帧，读出位置是本帧往前 `delay_count` 个刷新帧；
    /// `buffer_index` 每次前进 10 个槽（一段一个），到 `10*MAX_BAND_BUFFER_LEN` 回绕。
    fn store_levels(&mut self) {
        for band in 0..self.num_bands {
            self.band_buf[self.buffer_index + band] = self.filters[band].level;
        }

        let total = self.num_bands * MAX_BAND_BUFFER_LEN;
        let mut delay_index = self.buffer_index as isize - (self.delay_count * NUM_BANDS) as isize;
        if delay_index < 0 {
            delay_index += total as isize;
        }
        if delay_index < 0 {
            delay_index = 0;
        }
        let delay_index = delay_index as usize;

        // 上游在 `!i_processing_on` 时还会往 `band_values[i]` 里逐个清零，但
        // `i` 的取值范围是整个延迟缓冲（band_values 只有 10 个），属于越界写；
        // 这里不复刻那段（它随后就被下面的赋值覆盖，对结果没有影响）。

        for band in 0..self.num_bands {
            self.band_values[band] = self.band_buf[delay_index + band];
        }

        self.buffer_index += NUM_BANDS;
        if self.buffer_index >= total {
            self.buffer_index = 0;
        }
    }

    /// 只清显示与滤波器，不动 `band_buf`（保留延迟环里已有的历史）。
    fn becomes_zero(&mut self) {
        self.band_values = [0.0; NUM_BANDS];
        for filter in &mut self.filters {
            filter.reset();
        }
    }

    /// `spectrumReset()` 里的系数与平滑系数更新。
    ///
    /// `alpha = exp(-time_constant / internal_rate)` 用 f64 算再落 f32（上游是 double）；
    /// `gain` 除以声道数：双声道输入相加后能量是单声道的 2 倍，除回去才与单声道一致。
    fn update_smoothing(&mut self) {
        // 上游：alpha = exp(-time_constant / internal_samp_freq)，用 double 算再落 float。
        let alpha = (-(f64::from(self.time_constant)) / f64::from(self.internal_sample_rate)).exp();
        self.alpha = alpha as f32;
        self.one_minus_alpha = (1.0 - alpha) as f32;

        let sensitivity = self.sensitivity;
        let channels = self.num_channels as f32;
        for band in 0..NUM_BANDS {
            let filter = &mut self.filters[band];
            filter.a1 = FILTER_A1[band];
            filter.a2 = FILTER_A2[band];
            filter.gain = sensitivity * BAND_WARP[band] / (channels * FILTER_DENOM[band]);
        }
    }
}

/// 频谱电平的无锁发布槽：音频线程写、控制线程读。
///
/// 音频线程既不能分配也不能加锁（`docs/architecture.md` 的 data-loop 禁令），
/// 控制侧又要在任意时刻读到「最近一帧」，所以这里用 `[AtomicU32; NUM_BANDS]`
/// 存 f32 的位模式：
///
/// - 写侧：每个量子（或每个刷新点）`Relaxed` 覆盖十个字；
/// - 读侧：`Relaxed` 逐字读回，不要求十段属于同一帧。
///
/// 为什么不追求跨字段一致：十段本就在 40 ms 的刷新点成组产生，读侧最多看到
/// 相邻两帧混在一起，那是一帧的显示差异，UI 不可感知；而引入 seqlock 会给音频
/// 线程加一次重试循环，得不偿失。f32 的位模式经 `to_bits`/`from_bits` 往返无损，
/// 不受 NaN payload 规范化影响（生产者只写有限值）。
#[derive(Debug)]
pub struct SpectrumBands {
    values: [AtomicU32; NUM_BANDS],
}

impl SpectrumBands {
    /// 建一个全零的发布槽。返回 `Arc` 是因为写端在音频线程、读端在控制线程。
    ///
    /// 构造会分配一次（`Arc` + 十个原子字），只能在控制线程调用。
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            values: std::array::from_fn(|_| AtomicU32::new(0.0f32.to_bits())),
        })
    }

    /// 发布一帧十段电平（0..1）。非有限值按 0 处理：宁可少画一根柱子，也不让
    /// UI 收到 NaN 后把整块面板画成空白。
    pub fn store(&self, values: &[f32; NUM_BANDS]) {
        for (slot, value) in self.values.iter().zip(values.iter()) {
            let bits = if value.is_finite() {
                value.max(0.0).to_bits()
            } else {
                0.0f32.to_bits()
            };
            slot.store(bits, Ordering::Relaxed);
        }
    }

    /// 读最近一帧十段电平。没有音频图在跑时恒为全零。
    pub fn load(&self) -> [f32; NUM_BANDS] {
        std::array::from_fn(|index| f32::from_bits(self.values[index].load(Ordering::Relaxed)))
    }

    /// 清空成静音。重建播放流时用：新的 `Processor` 从零开始累积，旧柱子不该留在屏幕上。
    pub fn clear(&self) {
        self.store(&[0.0; NUM_BANDS]);
    }
}

impl Default for SpectrumBands {
    fn default() -> Self {
        Self {
            values: std::array::from_fn(|_| AtomicU32::new(0.0f32.to_bits())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(frames: usize, amplitude: f32, freq: f32, rate: f32) -> Vec<f32> {
        let mut buffer = vec![0.0; frames * 2];
        for frame in 0..frames {
            let value = amplitude * (2.0 * std::f32::consts::PI * freq * frame as f32 / rate).sin();
            buffer[frame * 2] = value;
            buffer[frame * 2 + 1] = value;
        }
        buffer
    }

    #[test]
    fn silence_stays_near_zero() {
        // 上游滤波器每次累加都带 +1e-5 偏置，静音时电平不会精确为 0，
        // 而是停在一个极小的底噪上（-68 dB 量级）。
        let mut spectrum = Spectrum::new(DEFAULT_REFRESH_SECS, 0.0);
        let silence = vec![0.0; 4_800 * 2];
        for chunk in silence.chunks(2 * 1_024) {
            let frames = chunk.len() / 2;
            assert!(spectrum.process(chunk, frames, 2, 48_000.0, true));
        }
        for value in spectrum.band_values() {
            assert!(*value < 0.01, "静音底噪过高: {value}");
        }
    }

    #[test]
    fn a_sine_lights_up_the_matching_band() {
        let mut spectrum = Spectrum::new(DEFAULT_REFRESH_SECS, 0.0);
        assert!(spectrum.set_time_constant(1.0));

        // 1000 Hz 正好落在第 6 段（1000 Hz 是它的 -3 dB 点之一）。
        let tone = sine(48_000, 0.5, 1_000.0, 48_000.0);
        for chunk in tone.chunks(2 * 1_024) {
            let frames = chunk.len() / 2;
            assert!(spectrum.process(chunk, frames, 2, 48_000.0, true));
        }

        let values = spectrum.band_values();
        let loudest = values
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(index, _)| index)
            .unwrap_or(0);
        assert_eq!(loudest, 5, "1000 Hz 应点亮第 6 段，实际 {values:?}");
        assert!(values[5] > 0.05, "电平太小: {values:?}");
    }

    #[test]
    fn bypassed_processing_drains_the_display() {
        let mut spectrum = Spectrum::new(DEFAULT_REFRESH_SECS, 0.0);
        assert!(spectrum.set_time_constant(1.0));
        let tone = sine(48_000, 0.5, 1_000.0, 48_000.0);

        for chunk in tone.chunks(2 * 1_024) {
            let frames = chunk.len() / 2;
            spectrum.process(chunk, frames, 2, 48_000.0, true);
        }
        assert!(spectrum.band_values().iter().any(|v| *v > 0.0));

        // 关掉处理后再跑同样长的时间：滤波器输入被置零，电平按时间常数衰减。
        let before: f32 = spectrum.band_values().iter().sum();
        // 时间常数 1 秒：功率按 e^-3 衰减，而输出是功率开方，所以 3 秒后约到 22%。
        for _ in 0..3 {
            for chunk in tone.chunks(2 * 1_024) {
                let frames = chunk.len() / 2;
                spectrum.process(chunk, frames, 2, 48_000.0, false);
            }
        }
        let after: f32 = spectrum.band_values().iter().sum();
        assert!(after < before * 0.3, "应当明显衰减: {before} -> {after}");
    }

    #[test]
    fn higher_sample_rates_decimate_internally() {
        let mut spectrum = Spectrum::new(DEFAULT_REFRESH_SECS, 0.0);
        assert!(spectrum.set_sample_rate(96_000.0));
        assert_eq!(spectrum.internal_rate_ratio, 2);
        assert!((spectrum.internal_sample_rate - 48_000.0).abs() < f32::EPSILON);

        assert!(spectrum.set_sample_rate(192_000.0));
        assert_eq!(spectrum.internal_rate_ratio, 4);
        assert!((spectrum.internal_sample_rate - 48_000.0).abs() < f32::EPSILON);
    }

    #[test]
    // 非法帧数/声道/长度/采样率/参数都必须返回 false 且不 panic。
    fn rejects_bad_arguments() {
        let mut spectrum = Spectrum::new(DEFAULT_REFRESH_SECS, 0.0);
        let buffer = vec![0.0; 64];
        assert!(!spectrum.process(&buffer, 0, 2, 48_000.0, true));
        assert!(!spectrum.process(&buffer, 32, 3, 48_000.0, true));
        assert!(!spectrum.process(&buffer, 64, 2, 48_000.0, true));
        assert!(!spectrum.set_sample_rate(0.0));
        assert!(!spectrum.set_sample_rate(384_000.0));
        assert!(!spectrum.set_sensitivity(11.0));
        assert!(!spectrum.set_time_constant(0.5));
        assert!(!spectrum.set_delay(9.0));
    }

    #[test]
    // 位技巧开方在 1e-4..1 范围内的相对误差 < 7%（上游语义，别换成 sqrt）。
    fn approx_sqrt_is_close_to_the_real_thing() {
        for value in [0.0001_f32, 0.01, 0.25, 0.5, 0.999] {
            let approx = approx_sqrt(value);
            let exact = value.sqrt();
            let error = ((approx - exact) / exact).abs();
            assert!(error < 0.07, "value {value}: {approx} vs {exact}");
        }
    }
}
