// SPDX-License-Identifier: AGPL-3.0-or-later
//! 图形均衡器（`GraphicEq` 的 Rust 移植）。
//!
//! 与上游保持同样的数学：对数等间距频段、`Q = sqrt(r)/(r-1) * Q_multiplier`、
//! 参数化二阶滤波器（`filtCalcParametric`）与转置直接 II 型级联
//! （`sosProcessBuffer`，含 `SOS_FLOAT_BIAS` 反下溢偏置）。
//!
//!
//! 信号流（每个样本、每个声道）：逐段串联转置直接 II 型 biquad
//! （`out = s1 + b0*x + 1e-30`，状态更新见 `process`）→ `master_gain * balance[ch]`
//! → buffer 级归一化（仅立体声）→ `VolumeLeveling`。每段状态按
//! `[band][channel]` 存两个 f32；`s1` 是输出反馈，`s2` 是 `b2*x - a2*y` 的上一拍值。
//!
//! 上游对应：`reference/dsp-cpp/ptutil/DspUtil/GraphicEq/`（频段表、
//! `GraphicEqSetBandBoostCut`）、`ptutil/SOS/SosProcess.cpp`（`sosProcessBuffer`）、
//! `ptutil/Filt/FiltCalcBiqd.cpp`（`filtCalcParametric` / `filtBW2ANGLE`）。
//! 对拍口径见 `docs/parity-plan.md`：本模块目前是浮点等价实现，
//! 判据是模块级残差 ≤ −120 dBFS。

use crate::leveling::VolumeLeveling;

/// 上游 `SOS_FLOAT_BIAS`：防止转置直接 II 型的极小值反下溢。
const FLOAT_BIAS: f32 = 1.0e-30;
/// 上游 `SPN`：判定 `A*A - F*F` 是否可忽略。
const SPN: f64 = 1.654_36e-24;
/// 上游 `GRAPHIC_EQ_DEFAULT_MAX_BOOST_OR_CUT`。
pub const MAX_BOOST_CUT_DB: f32 = 20.0;
/// 默认首段频率（Hz）。
pub const DEFAULT_FIRST_BAND_HZ: f32 = 20.0;
/// 默认末段频率（Hz）。
pub const DEFAULT_LAST_BAND_HZ: f32 = 20_000.0;
/// 同时处理的最大声道数。
pub const MAX_CHANNELS: usize = 8;

/// 上游为固定段数准备的频段表（`GraphicEqReSetAllBandFreqs`）。
///
/// 5/10/15/20/31 段用表里的固定频点；10 段是历史遗留网格（62.5 Hz–16 kHz），
/// 不是 ISO 数字，因为既有预设就是按它做的。
const BAND_TABLES: &[(usize, &[f32])] = &[
    (5, &[62.5, 250.0, 1000.0, 4000.0, 16000.0]),
    (
        10,
        &[
            62.5, 115.734, 214.311, 396.85, 734.867, 1360.79, 2519.84, 4666.12, 8640.48, 16000.0,
        ],
    ),
    (
        15,
        &[
            25.0, 40.0, 63.0, 100.0, 160.0, 250.0, 400.0, 630.0, 1000.0, 1600.0, 2500.0, 4000.0,
            6300.0, 10000.0, 16000.0,
        ],
    ),
    (
        20,
        &[
            20.0, 31.5, 40.0, 63.0, 80.0, 125.0, 160.0, 250.0, 315.0, 500.0, 630.0, 1000.0, 1250.0,
            2000.0, 2500.0, 4000.0, 5000.0, 8000.0, 10000.0, 16000.0,
        ],
    ),
    (
        31,
        &[
            20.0, 25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0,
            400.0, 500.0, 630.0, 800.0, 1000.0, 1250.0, 1600.0, 2000.0, 2500.0, 3150.0, 4000.0,
            5000.0, 6300.0, 8000.0, 10000.0, 12500.0, 16000.0, 20000.0,
        ],
    ),
];

/// 简单的两端钳位（`value.max(min).min(max)`）。
fn clamp_f32(value: f32, min_value: f32, max_value: f32) -> f32 {
    value.max(min_value).min(max_value)
}

/// `10^(db/20)`：dB 转线性增益。
///
/// 这里用 `f32::powf`（不是 double 算完再截断；`design_parametric` 里的 amp 才是
/// double `pow`）。不要为了“更精确”改成 f64：master gain/balance 的位模式和
/// golden 用例是对着当前实现标的。非有限输入返回 1.0（直通）。
fn linear_from_db(db: f32) -> f32 {
    if !db.is_finite() {
        return 1.0;
    }
    10.0f32.powf(db / 20.0)
}

/// 固定段数对应的 `(min_band_freq, max_band_freq)`（决定 Q）。
///
/// 与上游一致：5/10/15/20 段的上限是 16 kHz，只有 31 段到 20 kHz；
/// 其它段数回落到 20 Hz–20 kHz 的默认区间。
fn band_limits(num_bands: usize) -> (f32, f32) {
    match num_bands {
        5 | 10 => (62.5, 16000.0),
        15 => (25.0, 16000.0),
        20 => (20.0, 16000.0),
        31 => (20.0, 20000.0),
        _ => (DEFAULT_FIRST_BAND_HZ, DEFAULT_LAST_BAND_HZ),
    }
}

/// 单个频段的系数与状态。
#[derive(Debug, Clone, Copy, Default)]
///
/// 一个频段 = 一个二阶 section。`b1` 同时充当 `a1`（上游令 `a1 == b1`），
/// 所以系数只存 4 个；`on` 为 false 时 `process` 直接跳过该段（0 dB 或超 Nyquist
/// 时由 `apply_gain` 置成直通）。`freq` 单位 Hz、`gain_db` 已钳到 ±20。
struct Section {
    freq: f32,
    gain_db: f32,
    on: bool,
    b0: f32,
    /// 上游令 `a1 == b1`，这里照抄以保持逐样本一致。
    b1: f32,
    b2: f32,
    a2: f32,
}

/// 图形均衡器。
#[derive(Debug, Clone)]
///
/// `sections` 与 `state` 按段号一一对应；`state[band][channel]` 是该段在该声道
/// 的两个滤波器状态。`Clone` 会连状态一起复制（用于控制侧快照）。
/// `target_rms == 1.0` 是“归一化关闭”的哨兵；`leveling` 在链尾按 buffer 调音量。
pub struct GraphicEq {
    sections: Vec<Section>,
    /// 每个频段、每个声道的状态 `[s1, s2]`（立体声用 `[s1, s2, s3, s4]` 的同构布局）。
    state: Vec<[[f32; 2]; MAX_CHANNELS]>,
    sample_rate: f32,
    master_gain: f32,
    balance: [f32; 2],
    /// 归一化目标 RMS（上游 `sosSetNormalization` 的 `target_rms`）。1.0 = 关闭。
    target_rms: f32,
    /// 归一化增益的平滑状态（上游 `normalization_gain`，初值 1.0）。
    normalization_gain: f32,
    q_multiplier: f32,
    leveling: VolumeLeveling,
}

impl GraphicEq {
    /// 新建 `num_bands` 段均衡器，频段在 [`DEFAULT_FIRST_BAND_HZ`] 与
    /// [`DEFAULT_LAST_BAND_HZ`] 之间对数等间距。
    ///
    /// `num_bands` 为 0 时按 1 段处理；这不是错误输入，只是退化配置。
    #[must_use]
    ///
    /// `sample_rate <= 0` 或 NaN 回落到 48 kHz（`sample_rate > 0.0` 为假的都算）。
    /// 频段先按固定表/对数间距铺好，增益全 0 → 所有段直通，`process` 等价拷贝。
    pub fn new(num_bands: usize, sample_rate: f32) -> Self {
        let num_bands = num_bands.max(1);
        let mut eq = Self {
            sections: vec![Section::default(); num_bands],
            state: vec![[[0.0; 2]; MAX_CHANNELS]; num_bands],
            sample_rate: if sample_rate > 0.0 {
                sample_rate
            } else {
                48_000.0
            },
            master_gain: 1.0,
            balance: [1.0, 1.0],
            target_rms: 1.0,
            normalization_gain: 1.0,
            q_multiplier: 1.0,
            leveling: VolumeLeveling::new(),
        };
        let (min_hz, max_hz) = band_limits(num_bands);
        eq.reset_frequencies(min_hz, max_hz);
        eq
    }

    /// 段数。
    #[must_use]
    /// 段数（运行时不变；构造时 `max(1)`，所以至少 1）。
    pub fn num_bands(&self) -> usize {
        self.sections.len()
    }

    /// 采样率（Hz）。
    #[must_use]
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 第 `index` 段（0 基）的中心频率。
    #[must_use]
    /// 第 `index` 段（0 基）的中心频率（Hz）。越界返回 `None`。
    ///
    /// 注意可能高于 Nyquist（如 8 kHz 下的 10 段第 10 段）：这种段会被置为直通，
    /// 但频率值仍如实返回，供 UI 显示。
    pub fn band_frequency(&self, index: usize) -> Option<f32> {
        self.sections.get(index).map(|section| section.freq)
    }

    /// 第 `index` 段（0 基）的增益（dB）。
    #[must_use]
    /// 第 `index` 段（0 基）的增益（dB，已钳到 ±20）。越界返回 `None`。
    pub fn band_gain(&self, index: usize) -> Option<f32> {
        self.sections.get(index).map(|section| section.gain_db)
    }

    /// 设置主增益（线性倍数）。
    /// 设置主增益（线性倍数，可 >1；非有限值回落到 1.0）。
    pub fn set_master_gain(&mut self, gain: f32) {
        self.master_gain = if gain.is_finite() { gain } else { 1.0 };
    }

    /// 设置主增益（dB，上游 `GraphicEqSetMasterGain`）。
    /// 设置主增益（dB，上游 `GraphicEqSetMasterGain`）。走 [`linear_from_db`]：
    /// NaN/inf 会变成 1.0。
    pub fn set_master_gain_db(&mut self, gain_db: f32) {
        self.set_master_gain(linear_from_db(gain_db));
    }

    /// 设置左右平衡（dB，上游 `GraphicEqSetBalance`）：正值压左声道，负值压右声道。
    /// 设置左右平衡（dB，上游 `GraphicEqSetBalance`）：正值压左声道，负值压右声道。
    ///
    /// 只压不抬：对侧保持 1.0。NaN 两个比较都为假 → 两侧都是 1.0（不变）；
    /// 非有限 ±inf 经 `linear_from_db` 也变 1.0，所以不会静音。
    pub fn set_balance_db(&mut self, balance_db: f32) {
        let mut left = 1.0;
        let mut right = 1.0;
        if balance_db > 0.0 {
            left = linear_from_db(-balance_db);
        } else if balance_db < 0.0 {
            right = linear_from_db(balance_db);
        }
        self.set_balance(left, right);
    }

    /// 设置归一化目标（dB，上游 `GraphicEqSetNormalization`）：按 buffer RMS 把电平拉向目标。
    /// 设置归一化目标（dB，上游 `GraphicEqSetNormalization`）：按 buffer RMS 把
    /// 电平拉向目标。
    ///
    /// 目标被存成线性 `target_rms = 10^(db/20)`；因此 **0 dB 等于关闭**
    /// （`target_rms == 1.0` 是哨兵），正 dB 目标也不会放大（见 `apply_normalization`）。
    pub fn set_normalization_db(&mut self, gain_db: f32) {
        self.target_rms = linear_from_db(gain_db);
    }

    /// 设置音量均衡（0–4 的控制量，上游 `GraphicEqSetVolumeLeveling`）。0 = 关闭。
    /// 设置音量均衡（0–4 的控制量，上游 `GraphicEqSetVolumeLeveling`）。0 = 关闭。
    ///
    /// 映射：`control/4 * 0.5` 得到目标 RMS（0–0.5）；非有限值被 `clamp_f32`
    /// 钳到端点（NaN 在 `max/min` 下会变成端点值，不会传进 leveling）。
    pub fn set_volume_leveling(&mut self, control_value: f32) {
        const MAX_CONTROL: f32 = 4.0;
        const MAX_TARGET_RMS: f32 = 0.5;
        let control = clamp_f32(control_value, 0.0, MAX_CONTROL);
        self.leveling
            .set_target_rms((control / MAX_CONTROL) * MAX_TARGET_RMS);
    }

    /// 设置左右平衡（线性倍数）。
    /// 设置左右平衡（线性倍数，只作用于前两个声道）。
    ///
    /// 不做范围限制：>1 会放大；单侧非有限值回落到 1.0（对侧不受影响）。
    pub fn set_balance(&mut self, left: f32, right: f32) {
        self.balance = [
            if left.is_finite() { left } else { 1.0 },
            if right.is_finite() { right } else { 1.0 },
        ];
    }

    /// 设置 Q 倍数（上游 `GraphicEqSetFilterQ`），会重算所有频段的 Q 与系数。
    /// 设置 Q 倍数（上游 `GraphicEqSetFilterQ`），会重算所有频段的 Q 与系数。
    ///
    /// 非有限或 ≤0 回落到 1.0；重算不会清滤波器状态（可能有一次瞬态）。
    pub fn set_q_multiplier(&mut self, multiplier: f32) {
        self.q_multiplier = if multiplier.is_finite() && multiplier > 0.0 {
            multiplier
        } else {
            1.0
        };
        self.recalc_all();
    }

    /// 采样率变化时重算系数（上游 `GraphicEqReCalcAllBandCoeffs`）。
    /// 采样率变化时重算系数（上游 `GraphicEqReCalcAllBandCoeffs`）。
    ///
    /// NaN/≤0 被忽略（`sample_rate > 0.0` 为假）；与原值相同则什么都不做，
    /// 避免每个命令都重算。改率后重新按 Q 设计系数，但**不清** `state`，
    /// 所以切换瞬间可能有轻微爆音（上游同样不清）。
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        if sample_rate > 0.0 && sample_rate != self.sample_rate {
            self.sample_rate = sample_rate;
            self.recalc_all();
        }
    }

    /// 按首末频率重新铺开全部频段（上游 `GraphicEqReSetAllBandFreqs`）。
    ///
    /// 段数命中固定表（5/10/15/20/31）时用上游频点，`first_hz`/`last_hz` 被忽略；
    /// 否则按对数等间距从 `max(first_hz,1)` 到 `max(last_hz,first)` 铺开
    /// （1 段时取 `first`）。只改频率，保留各段已有增益。
    pub fn reset_frequencies(&mut self, first_hz: f32, last_hz: f32) {
        let count = self.sections.len();
        if let Some((_, table)) = BAND_TABLES.iter().find(|(bands, _)| *bands == count) {
            for (section, hz) in self.sections.iter_mut().zip(table.iter()) {
                section.freq = *hz;
            }
            self.recalc_all();
            return;
        }
        let first = first_hz.max(1.0);
        let last = last_hz.max(first);
        if count == 1 {
            self.sections[0].freq = first;
        } else {
            let ratio = f64::from(last) / f64::from(first);
            for (index, section) in self.sections.iter_mut().enumerate() {
                let power = index as f64 / (count - 1) as f64;
                section.freq = (f64::from(first) * ratio.powf(power)) as f32;
            }
        }
        self.recalc_all();
    }

    /// 设置单段频率（上游 `GraphicEqSetBandFreq`）。
    ///
    /// 合法范围 10–21 kHz 且必须有限；越界/NaN 或索引越界返回 false。
    /// 成功时用该段现有增益重算系数。
    pub fn set_band_frequency(&mut self, index: usize, hz: f32) -> bool {
        if hz < 10.0 || hz > 21_000.0 || !hz.is_finite() {
            return false;
        }
        let Some(section) = self.sections.get_mut(index) else {
            return false;
        };
        section.freq = hz;
        let gain = section.gain_db;
        self.apply_gain(index, gain);
        true
    }

    /// 设置单段增益（上游 `GraphicEqSetBandBoostCut`，段号为 0 基）。
    ///
    /// 非有限值或索引越界返回 false；范围内会被 `apply_gain` 钳到 ±20 dB。
    /// 设为 0 dB 不是“误差 0”，而是把该段置成直通（`on = false`）。
    pub fn set_band_gain(&mut self, index: usize, gain_db: f32) -> bool {
        if !gain_db.is_finite() || self.sections.get(index).is_none() {
            return false;
        }
        self.apply_gain(index, gain_db);
        true
    }

    /// 清空所有滤波器状态（换设备、重建图时调用）。
    /// 清空所有滤波器状态（换设备、重建图时调用）。
    ///
    /// 只清 `state`；系数、增益、`normalization_gain` 与 leveling 内部状态都保留。
    pub fn reset_state(&mut self) {
        for band in &mut self.state {
            band.fill([0.0; 2]);
        }
    }

    /// 就地处理交错采样（`channels` 为 1..=[`MAX_CHANNELS`]）。
    ///
    /// 返回 `false` 表示声道数不受支持——此时缓冲保持不变。
    ///
    /// `channels` 必须 1..=[`MAX_CHANNELS`] 且 `buffer.len()` 能被它整除；
    /// 否则返回 false 且缓冲保持不变。
    ///
    /// 处理顺序：逐段串联滤波 → master×balance → （立体声时）归一化 → leveling。
    /// 空缓冲（len=0）会走完函数：归一化分支的 `0/0` 会写出 NaN 状态，
    /// 调用方应跳过零帧（`Processor::process` 已经先挡掉 `frames == 0`）。
    pub fn process(&mut self, buffer: &mut [f32], channels: usize) -> bool {
        if channels == 0 || channels > MAX_CHANNELS || !buffer.len().is_multiple_of(channels) {
            return false;
        }
        let frames = buffer.len() / channels;
        let mut sum_squares = 0.0f32;
        // 逐样本、逐段串联：段必须按顺序执行，状态按 [band][channel] 隔离。
        for frame in 0..frames {
            let base = frame * channels;
            for channel in 0..channels {
                let mut sample = buffer[base + channel];
                for index in 0..self.sections.len() {
                    if !self.sections[index].on {
                        continue;
                    }
                    let section = self.sections[index];
                    let state = &mut self.state[index][channel];
                    // 转置直接 II 型：先算输出，再更新两个状态（与上游 SOS 逐行对应）。
                    // `FLOAT_BIAS` 加在输出侧，防止状态衰减到 denormal 后 CPU 变慢。
                    let out = state[0] + section.b0 * sample + FLOAT_BIAS;
                    state[0] = (sample - out) * section.b1 + state[1];
                    state[1] = section.b2 * sample - section.a2 * out;
                    sample = out;
                }
                let balance = if channel == 0 {
                    self.balance[0]
                } else if channel == 1 {
                    self.balance[1]
                } else {
                    1.0
                };
                // balance 只作用于前两个声道；3–8 声道按 1.0（上游只给立体声做平衡）。
                let value = sample * self.master_gain * balance;
                buffer[base + channel] = value;
                // 1.0 是“归一化关闭”哨兵；关闭时连平方和都不统计，省一遍乘法。
                if self.target_rms != 1.0 {
                    sum_squares += value * value;
                }
            }
        }
        self.apply_normalization(buffer, frames, channels, sum_squares);
        self.leveling
            .process(buffer, frames, channels, self.sample_rate);
        true
    }

    /// 上游 `sosProcessBuffer` 尾部的 NEW normalization 段（逐 buffer、带平滑）。
    ///
    /// 只对立体声生效（上游 normalization 只挂在 stereo 分支）。`target_gain`
    /// 上限 1.0：只衰减不放大，所以正 dB 目标实际无效。向上平滑很慢
    /// （`0.0005 + diff*0.001`）、向下立即；整体再钳 0.5，避免一块内突变。
    fn apply_normalization(
        &mut self,
        buffer: &mut [f32],
        frames: usize,
        channels: usize,
        sum_squares: f32,
    ) {
        if self.target_rms == 1.0 || channels != 2 {
            return;
        }
        // 分母按“双声道”算：sum_squares 已含两个声道，所以是 frames*2。
        let mut current_rms = (sum_squares / (frames as f32 * 2.0)).sqrt();
        if current_rms < 1e-6 {
            current_rms = 1e-6;
        }
        // 上限 1.0 是上游行为：normalization 只负责把过响的拉回来，不做提升。
        let mut target_gain = self.target_rms / current_rms;
        target_gain = target_gain.clamp(0.01, 1.0);
        let gain_diff = (target_gain - self.normalization_gain).abs();
        // 变响时慢慢爬（最慢约 0.05%/块），变轻时一步到位，再统一钳到 0.5。
        let mut smoothing = if target_gain > self.normalization_gain {
            0.0005 + gain_diff * 0.001
        } else {
            1.0
        };
        smoothing = smoothing.min(0.5);
        self.normalization_gain += (target_gain - self.normalization_gain) * smoothing;
        for sample in buffer.iter_mut() {
            *sample *= self.normalization_gain;
        }
    }

    // 先收集下标再逐个 `apply_gain`：`apply_gain` 需要 `&mut self`，不能直接在
    // `sections.iter_mut()` 里调用。`Vec` 只在控制线程分配。
    fn recalc_all(&mut self) {
        let indices: Vec<usize> = (0..self.sections.len()).collect();
        for index in indices {
            let gain = self.sections[index].gain_db;
            self.apply_gain(index, gain);
        }
    }

    /// 上游 `GraphicEqSetBandBoostCut` 的核心：0 dB 或超过 Nyquist 的段直接置为直通。
    ///
    /// 先把增益钳到 ±20 dB 并写回（即使随后被判为直通）。0 dB 或
    /// `freq*2 >= sample_rate`（高于 Nyquist）时置直通：系数写成单位冲激、
    /// `on = false`，`process` 会跳过该段。
    ///
    /// 注意直通/启用切换不会清 `state`：重新启用时带着旧状态，可能有轻微爆音。
    fn apply_gain(&mut self, index: usize, gain_db: f32) {
        let sample_rate = self.sample_rate;
        let q = self.band_q();
        let Some(section) = self.sections.get_mut(index) else {
            return;
        };
        let clamped = gain_db.clamp(-MAX_BOOST_CUT_DB, MAX_BOOST_CUT_DB);
        section.gain_db = clamped;
        if clamped == 0.0 || section.freq * 2.0 >= sample_rate {
            apply_unity(section);
            return;
        }
        let design = design_parametric(sample_rate, section.freq, clamped, q);
        section.on = true;
        section.b0 = design.b0;
        section.b1 = design.b1;
        section.b2 = design.b2;
        section.a2 = design.a2;
    }

    /// 上游 `GraphicEqReSetAllBandFreqs` 里的 Q：`sqrt(r)/(r-1) * Q_multiplier`，下限 1.0。
    ///
    /// `r = (max/min)^(1/(n-1))` 是相邻段的频率比；`sqrt(r)/(r-1)` 是二阶带通的
    /// 经典 Q（n=1 时 r=1、直接取 1）。上游在 double 里算完立刻落成 float，
    /// 再乘 float 的 `q_multiplier`，最后下限 1.0——精度顺序不能改。
    fn band_q(&self) -> f32 {
        let count = self.sections.len();
        let (min_hz, max_hz) = band_limits(count);
        let r = if count <= 1 {
            1.0_f64
        } else {
            (f64::from(max_hz) / f64::from(min_hz)).powf(1.0 / (count - 1) as f64)
        };
        // 上游：double 里算完立刻落到 float，再乘 float 的 Q_multiplier。
        let base = if (r - 1.0).abs() < f64::EPSILON {
            1.0
        } else {
            r.sqrt() / (r - 1.0)
        };
        let mut q = base as f32;
        q *= self.q_multiplier;
        if q < 1.0 { 1.0 } else { q }
    }
}

/// 把 section 写成单位冲激（直通），并关掉 `on`。
fn apply_unity(section: &mut Section) {
    section.on = false;
    section.b0 = 1.0;
    section.b1 = 0.0;
    section.b2 = 0.0;
    section.a2 = 0.0;
}

#[derive(Debug, Clone, Copy)]
/// 归一化后的 biquad 系数（`a0` 已除掉）；`a1` 恒等于 `b1`，所以不单独存。
pub(crate) struct Design {
    pub(crate) b0: f32,
    pub(crate) b1: f32,
    pub(crate) b2: f32,
    pub(crate) a2: f32,
}

/// 上游 `filtCalcParametric()`：Q 限幅 → 双线性变换 → 归一化。
///
/// 上游的 `realtype` 与 `biqdRealtype` 都是 **float**，只有 `tan/sqrt/pow/atan2/asin`
/// 走 double 再截断回 float。这里逐句照抄这个精度顺序，否则残差压在 −100 dBFS 左右。
///
/// 参数：`sample_rate`/`center_hz` 单位 Hz，`boost_db` 单位 dB，`q_in` 是线性 Q。
/// 返回已归一化的 `b0/b1/b2/a2`（`b1` 同时作为 `a1`）。本函数不校验 NaN：
/// 调用方（`set_band_frequency`/`reset_frequencies`）保证输入有限、频率 >0。
pub(crate) fn design_parametric(
    sample_rate: f32,
    center_hz: f32,
    boost_db: f32,
    q_in: f32,
) -> Design {
    const Q_UPPER_LIMIT_FREQ: f32 = 60.0;
    const Q_LOWER_LIMIT_FREQ: f32 = 20.0;
    const Q_UPPER_LIMIT: f32 = 20.0;
    const Q_LOWER_LIMIT: f32 = 1.0;
    const BOOST_WARP_LEVEL: f32 = 6.0;
    const BOOST_MAX_Q: f32 = 20.0;
    const BOOST_MIN_Q: f32 = 0.2;
    const TWO_PI: f32 = std::f64::consts::TAU as f32;
    const PI_F: f32 = std::f64::consts::PI as f32;

    // 低频段收紧 Q：60 Hz 以下从 Q=20 线性降到 Q=1，避免极窄低频段振铃。
    let mut q = q_in;
    if center_hz < Q_UPPER_LIMIT_FREQ {
        let scale = (Q_UPPER_LIMIT - Q_LOWER_LIMIT) / (Q_UPPER_LIMIT_FREQ - Q_LOWER_LIMIT_FREQ);
        let max_q = (center_hz - Q_LOWER_LIMIT_FREQ) * scale + Q_LOWER_LIMIT;
        if q > max_q {
            q = max_q;
        }
    }
    // 小增益不配高 Q：|boost|<6 dB 时把 Q 限在 0.2–20 的线性段内，否则峰太尖。
    let abs_boost = boost_db.abs();
    if abs_boost < BOOST_WARP_LEVEL {
        let scale = (BOOST_MAX_Q - BOOST_MIN_Q) / BOOST_WARP_LEVEL;
        let max_q = abs_boost * scale + BOOST_MIN_Q;
        if q > max_q {
            q = max_q;
        }
    }
    // 上游同样把非正 Q 钉到 1e-6；Q=0 会让下面的 bandwidth 除零。
    if q <= 0.0 {
        q = 0.000_001;
    }

    let center_freq = center_hz / sample_rate;
    let bandwidth = center_freq / q;

    // 上游：`tan( (float)PI * (center_freq - 0.25f) )`，乘积先落成 float 再进 double 的 tan。
    let a = f64::from(PI_F * (center_freq - 0.25)).tan() as f32;
    let asq = a * a;
    // 上游：`pow(10.0f, boost / 20.0f)`，两个 float 实参提升成 double。
    let amp = 10.0_f64.powf(f64::from(boost_db / 20.0)) as f32;
    // `sqrt(2.0)` 先落成 float 再参与 float 乘除，与上游 `(biqdRealtype)sqrt(2.0)` 一致。
    let sqrt2 = std::f64::consts::SQRT_2 as f32;
    // 三种幅度-频率映射（上游原样）：|boost|<6 dB 用 sqrt(amp)；否则 >1 除 sqrt2、
    // <1 乘 sqrt2。不要合并成一个公式，浮点结果不同。
    let f = if boost_db < 6.0 && boost_db > -6.0 {
        f64::from(amp).sqrt() as f32
    } else if amp > 1.0 {
        amp / sqrt2
    } else {
        amp * sqrt2
    };

    let xfmbw = bandwidth_to_angle(a, bandwidth);
    let c = (1.0 / f64::from(TWO_PI * xfmbw).tan()) as f32;

    let f2 = f * f;
    // 用 SPN 判定 A²-F² 是否可忽略：可忽略时 alphad 直接取 c，
    // 避免 sqrt 一个接近 0/负数的量。
    let tmp = amp * amp - f2;
    let alphad = if f64::from(tmp.abs()) <= SPN {
        c
    } else {
        (f64::from(c * c * (f2 - 1.0) / tmp)).sqrt() as f32
    };
    let alphan = amp * alphad;

    let a2plus1 = 1.0 + asq;
    let ma2plus1 = 1.0 - asq;
    let b0 = a2plus1 + alphan * ma2plus1;
    // b1 没有 alphan 项（上游 parametric 结构如此），它同时充当分母的 a1。
    let b1 = 4.0 * a;
    let b2 = a2plus1 - alphan * ma2plus1;
    let a0 = a2plus1 + alphad * ma2plus1;
    let a2 = a2plus1 - alphad * ma2plus1;

    // 上游：`recipa0 = 1.0f / (biqdRealtype)a0`，除法在 double 里做再落回 float。
    // 上游先算 1/a0 再逐项乘，而不是逐项除——浮点结果不同，别合并成除法。
    let recip_a0 = 1.0_f32 / a0;

    Design {
        b0: b0 * recip_a0,
        b1: b1 * recip_a0,
        b2: b2 * recip_a0,
        a2: a2 * recip_a0,
    }
}

/// 上游 `filtBW2ANGLE()`：把带宽映射回原型滤波器的带边角频率。
fn bandwidth_to_angle(a: f32, bandwidth: f32) -> f32 {
    const TWO_PI: f32 = std::f64::consts::TAU as f32;
    const PI_F: f32 = std::f64::consts::PI as f32;

    let t = (f64::from(TWO_PI * bandwidth)).tan() as f32;
    let a2 = a * a;
    let a4 = a2 * a2;
    let mut d = 2.0 * a2 * t;
    let sn = (1.0 + a4) * t;
    let cs = 1.0 - a4;
    let mag = f64::from(sn * sn + cs * cs).sqrt() as f32;
    if mag != 0.0 {
        d /= mag;
    }
    let delta = f64::from(sn).atan2(f64::from(cs)) as f32;
    let asnd = f64::from(d).asin() as f32;

    // 原型带边角频率：正解与“另一侧”解取更小的合法值，带宽 ≥0.5 时钉 0.005。
    let mut theta = 0.5 * (PI_F - asnd - delta);
    let tmp = 0.5 * (asnd - delta);
    if tmp > 0.0 && tmp < theta {
        theta = tmp;
    }
    if bandwidth >= 0.5 {
        theta = 0.005;
    }
    if !theta.is_finite() || theta <= 0.0 {
        return 0.005 / TWO_PI;
    }
    theta / TWO_PI
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    // 契约：全 0 dB 时所有段 on=false，级联必须是逐样本直通（容差 1e-6）。
    fn flat_eq_is_transparent() {
        let mut eq = GraphicEq::new(10, 48_000.0);
        let mut buffer: Vec<f32> = (0..2048).map(|i| (i as f32 * 0.01).sin()).collect();
        let original = buffer.clone();
        assert!(eq.process(&mut buffer, 2));
        for (a, b) in buffer.iter().zip(original.iter()) {
            assert!((a - b).abs() < 1.0e-6, "平坦 EQ 不应该改变信号：{a} != {b}");
        }
    }

    #[test]
    // 契约：10 段是历史网格 62.5–16k；31 段首尾 20/20k 且相邻比值近似恒定。
    fn band_frequencies_follow_upstream_tables() {
        // 10 段是上游的历史遗留网格（62.5 Hz–16 kHz），不是 20–20k 指数间距。
        let eq = GraphicEq::new(10, 48_000.0);
        assert!((eq.band_frequency(0).unwrap() - 62.5).abs() < 1.0e-3);
        assert!((eq.band_frequency(5).unwrap() - 1360.79).abs() < 0.01);
        assert!((eq.band_frequency(9).unwrap() - 16_000.0).abs() < 0.5);

        // 31 段走 ISO 表，首尾 20 Hz / 20 kHz，相邻比值近似恒定。
        let wide = GraphicEq::new(31, 48_000.0);
        assert!((wide.band_frequency(0).unwrap() - 20.0).abs() < 1.0e-3);
        assert!((wide.band_frequency(30).unwrap() - 20_000.0).abs() < 0.5);
        let first = wide.band_frequency(1).unwrap() / wide.band_frequency(0).unwrap();
        let last = wide.band_frequency(30).unwrap() / wide.band_frequency(29).unwrap();
        assert!((first - last).abs() < 0.1, "{first} vs {last}");
    }

    #[test]
    // 契约：+12 dB 在中心频率把正弦抬到约 4 倍（3.5–4.5，含滤波器边缘效应）。
    fn boost_raises_level_at_center_frequency() {
        let mut eq = GraphicEq::new(10, 48_000.0);
        let center = eq.band_frequency(5).unwrap();
        assert!(eq.set_band_gain(5, 12.0));

        // 输入为中心频率的正弦，输出应显著变大。
        let frames = 24_000;
        let mut buffer = Vec::with_capacity(frames * 2);
        for frame in 0..frames {
            let t = frame as f32 / 48_000.0;
            let value = (std::f32::consts::TAU * center * t).sin() * 0.1;
            buffer.push(value);
            buffer.push(value);
        }
        assert!(eq.process(&mut buffer, 2));
        let tail: f32 = buffer[frames..].iter().map(|v| v * v).sum::<f32>() / (frames as f32);
        let rms = tail.sqrt();
        // 输入 RMS = 0.1/√2 ≈ 0.0707；+12 dB 约 4 倍 → ≈0.281。
        let ratio = f64::from(rms) / 0.070_710_68;
        assert!(
            (3.5..=4.5).contains(&ratio),
            "+12 dB 应该抬到 4 倍左右，实测 {ratio:.3}"
        );
    }

    #[test]
    // 契约：0 dB 段 on=false；频率超 Nyquist 的段也直通，不算发散系数。
    fn unity_sections_are_not_processed() {
        let mut eq = GraphicEq::new(10, 48_000.0);
        assert!(eq.set_band_gain(5, 0.0));
        assert!(!eq.sections[5].on);
        // 超出 Nyquist 的频段同样直接置直通，不会算出发散系数。
        let mut eq = GraphicEq::new(10, 8_000.0);
        assert!(eq.set_band_gain(9, 6.0));
        assert!(!eq.sections[9].on);
    }

    #[test]
    // 契约：+6 dB 走 f32 powf 路径得到 1.9952624，逐样本容差 1e-7。
    fn master_gain_db_scales_linearly() {
        let mut eq = GraphicEq::new(1, 48_000.0);
        eq.set_master_gain_db(6.0);
        let mut buffer = vec![0.1_f32; 4];
        assert!(eq.process(&mut buffer, 2));
        // +6 dB = 1.9952624；逐样本必须与参考用同一条 powf 路径。
        for sample in buffer {
            assert!((sample - 0.1 * 1.995_262_4).abs() < 1e-7);
        }
    }

    #[test]
    // 契约：+6 dB 只压左声道（0.5011872），右声道保持 1.0。
    fn balance_db_attenuates_one_channel() {
        let mut eq = GraphicEq::new(1, 48_000.0);
        eq.set_balance_db(6.0);
        let mut buffer = vec![0.5_f32; 4];
        assert!(eq.process(&mut buffer, 2));
        // 正值得压左声道：10^(-6/20) ≈ 0.5011872，右声道保持 1.0。
        assert!((buffer[0] - 0.5 * 0.501_187_2).abs() < 1e-7);
        assert!((buffer[1] - 0.5).abs() < 1e-7);
    }

    #[test]
    // 契约：平滑因子被钳 0.5，首块 RMS 0.3755943；40 块内收敛到 -12 dB 目标。
    fn normalization_pulls_level_toward_target() {
        let mut eq = GraphicEq::new(1, 48_000.0);
        eq.set_normalization_db(-12.0);
        // 上游的平滑因子被钳在 0.5，所以第一个 buffer 只走一半；
        // 反复喂同样的 buffer 才收玫到目标。
        let mut buffer = vec![0.5_f32; 4800];
        assert!(eq.process(&mut buffer, 2));
        let first = (buffer.iter().map(|v| v * v).sum::<f32>() / 4800.0).sqrt();
        assert!((first - 0.375_594_3).abs() < 1e-3, "首块 rms = {first}");

        for _ in 0..40 {
            let mut buffer = vec![0.5_f32; 4800];
            assert!(eq.process(&mut buffer, 2));
            let rms = (buffer.iter().map(|v| v * v).sum::<f32>() / 4800.0).sqrt();
            if (rms - 0.251_188_6).abs() < 1e-3 {
                return;
            }
        }
        panic!("归一化没有收玫到 -12 dB 目标");
    }

    #[test]
    // 契约：索引越界、NaN/inf、0 Hz、声道 0/4、Q NaN 全部拒绝且不 panic。
    fn invalid_arguments_do_not_panic() {
        let mut eq = GraphicEq::new(1, 48_000.0);
        assert!(!eq.set_band_gain(3, 6.0));
        assert!(!eq.set_band_frequency(0, f32::NAN));
        assert!(!eq.set_band_frequency(0, 0.0));
        assert!(!eq.process(&mut [0.0, 1.0, 0.0], 0));
        assert!(!eq.process(&mut [0.0, 1.0, 0.0], 4));
        eq.set_q_multiplier(f32::NAN);
        eq.set_master_gain(f32::INFINITY);
        eq.set_balance(f32::NAN, f32::NAN);
    }
}
