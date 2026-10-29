// SPDX-License-Identifier: AGPL-3.0-or-later
//
//! 版权：FxSound（上游 `reference/dsp-cpp/ptechDsp/Maximizer/Maxi32/Maxi32.c`，逐行移植）。
//!
//! 峰值最大化器：慢速电平估计（0.1 Hz 单极点低通）+ 包络斜坡压限。
//!
//!
//! 信号流（每样本）：电平估计（左声道平方 → 0.1 Hz 单极点低通）→ 算瞬时
//! `gain_boost`（`target/√level`，钳 1.06）→ 样本乘 `boost*max_output` 后写入
//! 延迟线（先读后写）→ 包络斜坡/释放更新 → 若 `env > max_output` 按
//! `max_output/env` 归一化 → 可选量化+抖动 → wet/dry 混合。延迟线让压限滞后
//! `max_delay`（默认 33）个样本，这个滞后就是 look-ahead，也是拐点圆滑的来源。
//!
//! 全部状态定长（延迟线 96 样本/声道），`process` 不分配、不加锁，可在音频线程调用。
//! 与上游保持一致的关键点：
//! - 电平估计只看**左声道**（`in_sqr = in1 * in1`）。
//! - `gain_boost` 每样本按 `target_level / sqrt_level` 重算，钳下限 1.06；否则用静态的
//!   `gain_boost` 参数（1.99526）。
//! - 延迟线写入的是 **已乘 boost 与 max_output** 的样本，读取的是 `max_delay` 帧之前的值，
//!   所以压限一定滞后（这也是拐点圆滑的来源）。
//! - 包络非斜坡时按 `release_time_beta` 指数衰减，并带 `MAXI_ENVELOPE_BIAS` 防止反下溢。
//! - `env > max_output` 才按 `max_output / env` 归一化，否则直通。

/// 上游 `MAXI_MAX_DELAY_LEN`：延迟线数组的物理长度（`max_delay` 只用前 33 个）。
/// `max_delay` 被 `set_max_delay` 钳在 `1..=96`；默认只用前 33 个槽，
/// 但环形回绕周期是 `max_delay` 而不是 96。
pub const MAX_DELAY_LEN: usize = 96;
/// 上游 `MAXIMIZE_TARGET_LEVEL_SETTING`。
pub const DEFAULT_TARGET_LEVEL: f32 = 0.32;
/// 上游 `MAXI_ENVELOPE_BIAS`。
/// 指数释放后加的极小偏置，防止 `env` 衰减进 denormal（会拖慢音频线程）。
const ENVELOPE_BIAS: f32 = 1.0e-24;
/// 上游 `MAXIMIZE_NOISE_SEED`。
/// 抖动 PRNG 的固定初值：同输入两次处理结果完全一致，方便对拍与测试。
const NOISE_SEED: u32 = 10_322_234;

/// 抖动类型，对应上游 `KERNOISE_DITHER_*`（0..=3）。
/// 不抖动：直接四舍五入，量化噪声与信号相关（听感“颗粒”明显）。
pub const DITHER_NONE: i32 = 0;
/// 均匀抖动：加 ±0.5 LSB 的白噪声，把相关失真变成随机噪声。
pub const DITHER_UNIFORM: i32 = 1;
/// 三角抖动：两个独立均匀噪声相加，噪声分布更平滑、无噪声调制。
pub const DITHER_TRIANGULAR: i32 = 2;
/// 一阶高通噪声整形：`noise - noise_old`，把量化噪声推向高频（上游默认）。
pub const DITHER_SHAPED: i32 = 3;

/// 量化位宽，对应上游 `KERNOISE_QUANTIZE_*`（0..=4）。
/// 8 位：峰值刻度 128。
pub const QUANTIZE_8: i32 = 0;
/// 12 位：峰值刻度 2048。
pub const QUANTIZE_12: i32 = 1;
/// 16 位：峰值刻度 32768。
pub const QUANTIZE_16: i32 = 2;
/// 20 位：峰值刻度 524288。
pub const QUANTIZE_20: i32 = 3;
/// 24 位：峰值刻度 8_388_608（此时抖动相对 1 LSB 已可忽略）。
pub const QUANTIZE_24: i32 = 4;

impl ChannelState {
    /// 清空延迟线与包络状态（对应上游重新初始化时的 `DSPS_INIT_MEMORY`）。
    ///
    /// 实现清整条 96 槽（不只 `max_delay` 段）；`max_delay` 参数只为与上游
    /// `DSPS_INIT_MEMORY(mem, len)` 的调用形式对齐，`let _` 是显式忽略。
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

/// 每个声道的包络/斜坡状态与延迟线。
///
/// `delay` 物理长度 [`MAX_DELAY_LEN`]，环形回绕只在前 `max_delay` 个槽内发生；
/// `write_index` 指向当前槽（读写同槽，先读后写）。`max_abs` 是近期写入峰值
/// （判断“有没有更高峰”），`delta` 是斜坡每样本增量，`env` 是当前包络，
/// `ramp_count` 是剩余斜坡样本数（0 表示处于指数释放状态）。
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
///
/// 电平估计的三个字段（`level_filter_a0`/`level_filter_gain`/`level`）用 f64，
/// 因为上游这三个是 `double`，其余状态是 float；混用会破坏逐样本一致。
/// `left`/`right` 各有一条延迟线与包络状态；`quantize_on` 默认关（DFX 的 S16 出口才开）。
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
    /// 48 kHz 默认实例（测试与 `Play::new` 之间的占位路径用）。
    fn default() -> Self {
        Self::new(48_000.0)
    }
}

impl Maximizer {
    /// 按上游 `DSPS_MAXI_INIT` 的初值构造。
    ///
    /// 非法采样率会被 `set_sample_rate` 忽略，构造出的实例 `sample_rate` 仍是 0、
    /// 低通系数为 0（电平恒 0，等价于只做静态 boost）。调用方应传合法值。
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
    /// 采样率（决定电平估计低通的系数；非法构造时为 0）。
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 设置采样率并重算电平估计低通（上游用 double 设计、结果存 float）。
    // 上游写的是 6.283185（截断过的 2π），换成 `f64::consts::TAU` 会改系数，故显式允许。
    #[allow(clippy::approx_constant)]
    ///
    /// 非法值直接忽略（保留旧采样率与旧系数）。公式：`r_omega = 6.283185*0.1/rate`
    /// → 单极点低通 a0 = 2-cos-√(cos²-4cos+3)。`d_tmp as f32` 的截断不能省：
    /// 上游先落 float 再升回 double，去掉截断会改逐样本结果。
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

    /// 目标电平（线性幅度，不是 dB）；默认 0.32，>0 才有效。
    pub fn target_level(&self) -> f32 {
        self.target_level
    }

    /// 上游 `target_level`：超过它就按 `target/level` 收 boost。
    ///
    /// 非法值（NaN/≤0）被忽略；合法值立即影响下一批样本的自适应 boost。
    pub fn set_target_level(&mut self, target_level: f32) {
        if target_level.is_finite() && target_level > 0.0 {
            self.target_level = target_level;
        }
    }

    /// 设置自适应增益的上限（上游 `MAXIMIZE_GAIN_BOOST` 参数）。
    ///
    /// 值来自 `dfxp_CommunicateDynamicBoost` 的量化表，是**线性**增益：
    /// 0 dB → 1.0，30 dB → 31.62。上游 clamp 到 `>= 1.06`，这里保持一致。
    ///
    /// 注意 `EffectValues` 用 0 表示“关闭”，传进来会被这里钳成 1.06（不提升）。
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
    ///
    /// 值钳到 `1..=96`；与当前值相同则直接返回（避免无谓清状态）。改变时会
    /// `reset` 两声道：延迟线与包络一起丢，听感上是一次短暂失步。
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

    /// 设置 wet 混合比例（线性；非有限值忽略）。默认 1.0（全湿）。
    pub fn set_wet_gain(&mut self, gain: f32) {
        if gain.is_finite() {
            self.wet_gain = gain;
        }
    }

    /// 设置 dry 混合比例（线性；非有限值忽略）。默认 0.0（全湿）。
    pub fn set_dry_gain(&mut self, gain: f32) {
        if gain.is_finite() {
            self.dry_gain = gain;
        }
    }

    /// 立体声输入标志：false 时 `in2 = in1` 且右声道输出被清零（上游单声道分支）。
    pub fn set_stereo_input(&mut self, stereo: bool) {
        self.stereo_input = stereo;
    }

    /// 输出量化（DFX 链在 S16 出口会打开它）。
    ///
    /// `on` 总是生效；`bits`/`dither_type` 越界时**保留原值**（不是报错，也不是
    /// 钳位）。抖动幅度按 1 LSB 的比例给，与位深无关（上游如此）。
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
    /// 当前电平估计（长期均方，落回 f32）；测试与诊断用。
    pub fn level(&self) -> f32 {
        self.level as f32
    }

    /// 诊断：`(a0, filt_gain)`。
    /// 诊断：`(a0, filt_gain)`，用于核对采样率变化后的低通系数。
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
    ///
    /// `channels` 只支持 1 或 2；`frames == 0` 或 `buffer.len() < frames*channels`
    /// 返回 false（不改缓冲）。`frames*channels` 用普通乘法，调用方保证不溢出。
    ///
    /// 单声道输入但 2 声道缓冲时：左声道照常处理，右声道输出 0（不是复制左声道）；
    /// 单声道缓冲只写回一个样本。延迟线与包络每样本都推进。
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
            // 电平估计只看左声道（上游已知行为）。别改成 (in1²+in2²)/2，
            // 会改对拍结果；左右电平不一致时增益由左声道决定。
            let in_sqr = in1 * in1;
            // 单极点低通（0.1 Hz）：a0≈1、gain 极小，level 是长期均方而非瞬时功率。
            self.level =
                self.level * self.level_filter_a0 + f64::from(in_sqr) * self.level_filter_gain;
            // 上游 `sqrt_level = (float)sqrt(s->level)`：double 开方后落回 float。
            // double 开方后落 f32，精度顺序与上游 `(float)sqrt()` 一致。
            let sqrt_level = self.level.sqrt() as f32;

            // 上游 `realtype result = s->gain_boost * sqrt_level;`：FLT_EVAL_METHOD=0，float 乘。
            // 静态 boost 会把电平推过目标时，改用 `target/√level` 的自适应 boost，
            // 下限 1.06 防止它在安静段变成衰减器。
            let result = self.gain_boost * sqrt_level;
            let gain_boost = if result > self.target_level {
                let boost = self.target_level / sqrt_level;
                if boost < 1.06 { 1.06 } else { boost }
            } else {
                self.gain_boost
            };

            // ---- 左声道 ----
            // 先乘 boost 与 max_output 再进延迟线：后面包络比较的是“压限后绝对幅度”，
            // 归一化时才能直接用 max_output/env。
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
    ///
    /// 读写同槽、先读后写：读到的正是 `max_delay` 个样本前写入的值（环形回绕周期
    /// 是 `max_delay`，不是数组长度 96）。`max_abs` 不在这里更新。
    fn write_delay(&mut self, which: usize, value: f32) -> (f32, f32) {
        let max_delay = self.max_delay;
        let state = self.channel(which);
        // 先读后写：这一行与下一行的顺序就是 look-ahead 的全部实现，交换会变成立即压限。
        let read = state.delay[state.write_index];
        state.delay[state.write_index] = value;
        state.write_index += 1;
        if state.write_index >= max_delay {
            state.write_index = 0;
        }
        (read, value.abs())
    }

    /// 包络更新 + 归一化，返回输出样本。
    ///
    /// 两种状态：`ramp_count != 0` 时处于斜坡（每样本加 `delta`，跟踪新峰值并限制
    /// 上升斜率）；否则指数释放（乘 `release_time_beta` 加偏置，遇更高输出峰立即抬起）。
    /// 最后只在 `env > max_output` 时归一化，输出峰值因此不超过 `max_output`。
    fn update_envelope(&mut self, which: usize, delayed: f32, new_abs: f32) -> f32 {
        let max_delay = self.max_delay;
        let release = self.release_time_beta;
        let max_output = self.max_output;
        let state = self.channel(which);
        let abs_out = delayed.abs();

        // 斜坡中：env 跟住输出峰值；若写入样本刷新了 max_abs，就重开斜坡并抬高 delta。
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
            // 自由释放：指数衰减（beta≈0.99778）后加 1e-24 防 denormal；
            // 输出峰更高时 env 立即抬到 abs_out。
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

        // 只有超限才压：`delayed*max_output/env` 把峰值正好落在 max_output 上，
        // 同时每个样本按自身幅度缩放，所以是软拐点而非硬削波。
        if state.env > max_output {
            delayed * max_output / state.env
        } else {
            delayed
        }
    }

    /// 生成两声道抖动（单位是“1 LSB 的比例”，由 `quantize` 乘刻度）。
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
            // 一阶高通整形：noise - noise_old，把量化噪声推向高频（听感上更不明显）。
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
    ///
    /// LCG：`seed = (3141592621*seed + 2718282829) mod 4294967291`。模数 <2^32，
    /// 所以 `as u32` 无损；再按 int32 解释得到 ±2^31 的均匀整数，缩放到 ±peak/2。
    fn uniform_noise(&mut self, peak: f32) -> f32 {
        let seed = (3_141_592_621_u64
            .wrapping_mul(u64::from(self.noise_seed))
            .wrapping_add(2_718_282_829))
            % 4_294_967_291;
        self.noise_seed = seed as u32;
        let signed = self.noise_seed as i32 as f32;
        signed * (peak * (1.0 / 2_147_483_648.0))
    }

    /// 两个独立均匀（各 ±peak/4）相加 → 三角分布（±peak/2），比均匀抖动更“自然”。
    fn triangular_noise(&mut self, peak: f32) -> f32 {
        let first = self.uniform_noise(peak * 0.5);
        let second = self.uniform_noise(peak * 0.5);
        first + second
    }

    /// 量化 + 抖动：`round(value*peak + dither)/peak`。
    ///
    /// Rust 的 float→int `as` 是向零截断，所以正数加 0.5、负数减 0.5 实现
    /// “四舍五入、.5 远离零”，不是银行家舍入——上游就是这份实现。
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
        // 抖动加在“样本×刻度”之后（单位是 LSB），再四舍五入。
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
    // 契约：远低于目标的信号只吃到静态增益 1.99526×0.966051≈1.9276。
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
    // 契约：0.95 幅度的正弦被包络压到峰值 ≤0.967（max_output），但不会被压死（>0.5）。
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
    // 契约：0.3 幅值正弦的均方 0.045，30 s 后 level 逼近它（±0.01）。
    fn level_filter_tracks_input_power() {
        let mut maximizer = Maximizer::new(48_000.0);
        let mut buffer = sine(48_000 * 30, 440.0, 0.3, 48_000.0);
        assert!(maximizer.process(&mut buffer, 48_000 * 30, 2));
        // 输入功率 0.09 / 2 = 0.045，sqrt ≈ 0.212；30 秒后接近稳态。
        let level = maximizer.level();
        assert!((level - 0.045).abs() < 0.01, "level = {level}");
    }

    #[test]
    // 契约：单声道输入不产生右声道；0.1 幅值被抬后峰值落在 0.15–0.25。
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
    // 契约：非法尺寸/声道、NaN 采样率、0 目标、inf wet 都不 panic。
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
    // 契约：固定种子下两个实例对同一输入产生逐位相同的输出。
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
