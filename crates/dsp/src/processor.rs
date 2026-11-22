// SPDX-License-Identifier: AGPL-3.0-or-later
//! `Processor`：把 EQ 与 Play 链按上游顺序串起来，并吃 [`DspCommand`] 更新参数。
//!
//! 它是 `voxficere-dsp` 的对外主入口：`audio-io` 每个 quantum 调一次
//! [`Processor::process`]，`engine` 把用户设置翻译成 [`DspCommand`] 后经
//! `CommandQueue` 送进来。
//!
//! 上游 `dfxpModifyRealtypeSamples` 的顺序是「EQ → 双耳 → 环绕重排 → `ply0`」，
//! 本仓 v1 没有双耳与声道重排，因此就是「EQ → Play」。`power` 关掉即直通
//! （上游 bypass 也是干拷贝）。
//!
//! 两条容易踩的行为：
//!
//! - [`Processor::process`] 收的是**交错** f32（`[L,R,L,R,...]`），而
//!   `GraphicEq::process` 同样吃交错；`Play` 的各级也按交错处理。只有
//!   `AudioBlock`/`Chain` 那条测试用路径是 planar，两者不要混用。
//! - `DspCommand::NumBands` 会整体重建 `GraphicEq`，把此前设置的所有频段
//!   频率/增益丢掉，并清空滤波器状态；控制层只在换段数时发它。//! （上游 bypass 也是干拷贝）。

use std::sync::Arc;

use crate::command::DspCommand;
use crate::effects::{EffectSwitches, EffectValues, Effects, MusicMode};
use crate::eq::GraphicEq;
use crate::play::Play;
use crate::spectrum::{Spectrum, SpectrumBands};

/// 一条完整的处理流水（EQ + Play + 频谱表）。
///
/// 字段分成两类：
/// - 真正的处理状态：`eq`、`play`；`spectrum` 只读输入、不写缓冲（给 UI 用）；
/// - 控制侧镜像：`effects`（量化表）、`values`/`switches`（UI 旋钮与开关）、
///   `mode`、`power`、`eq_on`。镜像保证换采样率或重发参数时能整体重算，
///   而不是把状态留在各个子模块里。
///
/// `bands` 是给控制线程看的无锁发布槽：音频线程每个量子覆盖一次，`engine` 的
/// `spectrum.get` 直接读，不需要经过主循环搬运。
pub struct Processor {
    sample_rate: f32,
    eq: GraphicEq,
    play: Play,
    spectrum: Spectrum,
    bands: Arc<SpectrumBands>,
    effects: Effects,
    values: EffectValues,
    switches: EffectSwitches,
    mode: MusicMode,
    power: bool,
    eq_on: bool,
}

impl Processor {
    /// 按采样率建一条默认流水（EQ 10 段、效果全开、power 开、频谱表 40 ms 刷新）。
    ///
    /// 非法采样率回落到 48 kHz（表达式 `DEFAULT_LAST_BAND_HZ.max(48_000.0)`
    /// 的值就是 48000，这里的写法是沿用上游的默认常量组合，不必按字面理解）。
    /// 构造会分配 EQ 的段向量、Play 的延迟线（1 MiB）、量化表与频谱延迟环，
    /// 必须在控制线程做。
    pub fn new(sample_rate: f32) -> Self {
        Self::with_bands(sample_rate, SpectrumBands::new())
    }

    /// 同上，但复用调用方给的频谱发布槽。
    ///
    /// `audio-io` 用它：图在控制线程先建好 `Arc<SpectrumBands>` 交给引擎，再让每个
    /// 播放回调里的 `Processor` 写同一块槽位。这样重建播放流（`rebuild_playback`）
    /// 换掉 `Processor` 时，控制侧持有的句柄不会失效。
    pub fn with_bands(sample_rate: f32, bands: Arc<SpectrumBands>) -> Self {
        let value = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            crate::eq::DEFAULT_LAST_BAND_HZ.max(48_000.0)
        };
        let mut processor = Self {
            sample_rate: value,
            eq: GraphicEq::new(10, value),
            play: Play::new(value),
            spectrum: Spectrum::new(crate::spectrum::DEFAULT_REFRESH_SECS, 0.0),
            bands,
            effects: Effects::new(value),
            values: EffectValues::default(),
            switches: EffectSwitches::default(),
            mode: MusicMode::Music1,
            power: true,
            eq_on: true,
        };
        processor.reapply_effects();
        processor
    }

    /// 当前采样率。
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// 换采样率（EQ 与 Play 一起重建，避免带旧系数的状态）。
    /// 换采样率（EQ 与 Play 一起重建，避免带旧系数的状态）。
    ///
    /// 非法值（NaN/≤0）被忽略并保留旧采样率。重建后 `values`/`switches`/
    /// `power`/`eq_on` 保留，`reapply_effects` 会按新采样率重算 bass 表并
    /// 重新写进 Play；但 EQ 的频段增益会被重置成默认（`GraphicEq::new` 的
    /// 行为），控制层需要重发 EQ 段参数。
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return;
        }
        self.sample_rate = sample_rate;
        self.eq.set_sample_rate(sample_rate);
        self.play.set_sample_rate(sample_rate);
        self.effects.set_sample_rate(sample_rate);
        // 频谱表也要跟着换：`set_sample_rate` 会重算内部抽取比与平滑系数并清空显示。
        self.spectrum.set_sample_rate(sample_rate);
        self.reapply_effects();
    }

    /// 总开关：关闭即直通。
    pub fn power(&self) -> bool {
        self.power
    }

    /// 设置总开关。
    /// 设置总开关。关闭后 `process` 直接返回 `true`、不碰缓冲（等价上游 bypass）；
    /// 重新打开时各模块的旧状态还在（不会自动 reset），若需要干净起点请显式 reset。
    pub fn set_power(&mut self, power: bool) {
        self.power = power;
    }

    /// EQ 视图。
    pub fn eq(&self) -> &GraphicEq {
        &self.eq
    }

    /// EQ 可变视图。
    pub fn eq_mut(&mut self) -> &mut GraphicEq {
        &mut self.eq
    }

    /// Play 链视图。
    pub fn play(&self) -> &Play {
        &self.play
    }

    /// Play 链可变视图。
    pub fn play_mut(&mut self) -> &mut Play {
        &mut self.play
    }

    /// 频谱表视图（10 段 0..1 电平）。
    pub fn spectrum(&self) -> &Spectrum {
        &self.spectrum
    }

    /// 控制线程侧的频谱发布槽（与 `audio-io` 共享同一个 `Arc`）。
    pub fn bands(&self) -> &Arc<SpectrumBands> {
        &self.bands
    }

    /// 效果映射层视图。
    /// 效果映射层视图（量化表与 music mode）。
    pub fn effects(&self) -> &Effects {
        &self.effects
    }

    /// 应用一条命令；返回是否真的改变了状态（未知效果索引返回 `false`）。
    /// 应用一条命令；返回是否真的改变了状态（未知效果索引返回 `false`）。
    ///
    /// 所有载荷都来自控制线程，可能非法（NaN、越界索引）。原则是：非法输入
    /// 不 panic、不污染状态，只返回 `false`；部分命令即使返回 `false` 也可能
    /// 已经改了一半（`EqBand` 先试频率再试增益），调用方不应依赖原子性。
    pub fn apply(&mut self, command: DspCommand) -> bool {
        match command {
            DspCommand::Power(on) => {
                self.power = on;
                true
            }
            DspCommand::MasterGain(db) => {
                self.eq.set_master_gain_db(db);
                true
            }
            DspCommand::Balance(db) => {
                self.eq.set_balance_db(db);
                true
            }
            // 0..=4 的控制量，0 = 关闭；`VolumeLeveling` 在自己的 `process`
            // 里按 `target_rms` 决定是否处理。
            DspCommand::Leveling(value) => {
                self.eq.set_volume_leveling(value);
                true
            }
            // 只切开关，不重建 EQ：重新打开时沿用旧系数与旧状态。
            DspCommand::EqOn(on) => {
                self.eq_on = on;
                true
            }
            // 重建整组滤波器：频段频率回到默认网格、增益清零、状态清零。
            // 这是控制层「换段数」的语义，不是增量修改。
            DspCommand::NumBands(bands) => {
                let bands = usize::from(bands);
                if bands == 0 {
                    return false;
                }
                self.eq = GraphicEq::new(bands, self.sample_rate);
                true
            }
            // 两个 setter 各自做范围校验；只要有一个生效就返回 true。
            // 频率非法但增益合法时，增益仍会应用（上游同样逐项写）。
            DspCommand::EqBand {
                index,
                frequency,
                gain_db,
            } => {
                let index = usize::from(index);
                let mut changed = self.eq.set_band_frequency(index, frequency);
                changed |= self.eq.set_band_gain(index, gain_db);
                changed
            }
            // 效果参数不直接落到 DSP：先记进 `values`，再整体重算量化表，
            // 这样 music mode / 开关变化时能得到一致的组合结果。
            DspCommand::EffectValue { effect, value } => {
                let Some(slot) = effect_slot(effect) else {
                    return false;
                };
                set_value(&mut self.values, slot, value);
                self.reapply_effects();
                true
            }
            DspCommand::EffectOn { effect, on } => {
                let Some(slot) = effect_slot(effect) else {
                    return false;
                };
                set_switch(&mut self.switches, slot, on);
                self.reapply_effects();
                true
            }
            DspCommand::Mode(mode) => {
                let Some(mode) = mode_from_code(mode) else {
                    return false;
                };
                self.mode = mode;
                self.effects.set_mode(mode);
                self.reapply_effects();
                true
            }
            // 全局 bypass 通过效果层实现（各子模块的 on 会被算成 false），
            // 它和 `power` 不同：`power` 连 EQ 都跳过，bypass 只关效果。
            DspCommand::Bypass(on) => {
                self.switches.bypass = on;
                self.reapply_effects();
                true
            }
        }
    }

    /// 处理一块交错 f32；`power` 关闭时缓冲逐位直通。
    ///
    /// - `buffer` 是交错布局，长度必须至少 `frames * channels`；
    /// - 多出来的尾部样本不处理（只切前 `expected` 个）；
    /// - `channels == 0` 或 `frames == 0` 视为无事可做，返回 `true`（不是错误）；
    /// - `buffer` 太短返回 `false` 且不处理任何样本（避免半块输出）。
    ///
    /// 这段在音频线程里跑，除了子模块内部（构造时就分配好的延迟线）之外没有
    /// 分配；`eq.process`/`play.process` 的 `bool` 失败会向上传播。
    ///
    /// 频谱表**不在 `power` 的短路里**：它只读输入、不写缓冲，所以旁路时仍然跑。
    /// 否则关一次电源，UI 上十根柱子会停在最后一帧，看起来像卡死。旁路时把
    /// `processing_on = false` 传下去，电平按上游语义缓慢归零（输入算 0）。
    pub fn process(&mut self, buffer: &mut [f32], frames: usize, channels: usize) -> bool {
        if channels == 0 || frames == 0 {
            return true;
        }
        let expected = frames.saturating_mul(channels);
        if buffer.len() < expected {
            return false;
        }
        if self.power {
            let block = &mut buffer[..expected];
            if self.eq_on && !self.eq.process(block, channels) {
                return false;
            }
            if !self.play.process(block, frames, channels) {
                return false;
            }
        }
        // 处理之后的信号才是用户听到的，频谱量的是它（与上游 dfxpProcessReal 的
        // 顺序一致：处理 → 频谱 → 输出）。
        let block = &buffer[..expected];
        if self
            .spectrum
            .process(block, frames, channels, self.sample_rate, self.power)
        {
            self.bands.store(self.spectrum.band_values());
        }
        true
    }

    // 把当前镜像（values/switches/mode）重新算一遍并写进 Play。
    // 换采样率、切 music mode、动旋钮、切开关都会走这里；量化表本身不算昂贵，
    // 但每 quantum 调用没有意义，只在参数变化时调用。
    fn reapply_effects(&mut self) {
        self.effects.set_mode(self.mode);
        let _ = self
            .effects
            .apply(&mut self.play, &self.values, &self.switches);
    }
}

/// 效果索引 → `EffectValues` 的槽位（与 `voxficere_model::Effect` 的顺序一致）。
/// 0 = Fidelity、1 = Ambience、2 = Surround、3 = DynamicBoost、4 = Bass。
/// 越界返回 `None`，`apply` 据此拒绝命令。
fn effect_slot(effect: u8) -> Option<usize> {
    match effect {
        0..=4 => Some(usize::from(effect)),
        _ => None,
    }
}

// 槽位 → 字段的展开。`slot` 已经过 `effect_slot` 校验，这里的 `_ => {}`
// 只是防御（Rust 不能按下标索引结构体字段，只能显式 match）。
fn set_value(values: &mut EffectValues, slot: usize, value: f32) {
    match slot {
        0 => values.fidelity = value,
        1 => values.ambience = value,
        2 => values.surround = value,
        3 => values.dynamic_boost = value,
        4 => values.bass = value,
        _ => {}
    }
}

// 与 `set_value` 同构，作用在开关位上。
fn set_switch(switches: &mut EffectSwitches, slot: usize, on: bool) {
    match slot {
        0 => switches.fidelity = on,
        1 => switches.ambience = on,
        2 => switches.surround = on,
        3 => switches.dynamic_boost = on,
        4 => switches.bass = on,
        _ => {}
    }
}

// 控制层的 0 基编码 → 枚举。1..=3 是 `MusicMode::code()` 的值，这里从 1 开始
// 映射；0 与 >3 一律拒绝（上游按钮值从 1 开始，0 是未初始化）。
fn mode_from_code(code: u8) -> Option<MusicMode> {
    match code {
        1 => Some(MusicMode::Music1),
        2 => Some(MusicMode::Music2),
        3 => Some(MusicMode::Speech),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::spectrum::NUM_BANDS;

    fn sine(frames: usize, channels: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|frame| {
                let value = (frame as f32 * 0.05).sin() * 0.2;
                std::iter::repeat_n(value, channels)
            })
            .collect()
    }

    #[test]
    // 契约：power 关闭时逐位直通，连复制都不做（上游 bypass 也是干拷贝）。
    fn bypass_is_transparent_copy() {
        let mut processor = Processor::new(48_000.0);
        processor.set_power(false);
        let mut buffer = sine(64, 2);
        let original = buffer.clone();
        assert!(processor.process(&mut buffer, 64, 2));
        assert_eq!(buffer, original);
    }

    #[test]
    // 契约：EffectValue 命令必须真正传到 Play（bass=10 让输出变大），
    // 而不是只更新控制侧镜像。
    fn command_changes_are_applied_and_audible() {
        let mut processor = Processor::new(48_000.0);
        let mut quiet = sine(1024, 2);
        assert!(processor.process(&mut quiet, 1024, 2));

        processor.apply(DspCommand::EffectValue {
            effect: 4,
            value: 10.0,
        });
        let mut loud = sine(1024, 2);
        assert!(processor.process(&mut loud, 1024, 2));
        assert!(loud.iter().any(|value| *value > 0.2));
    }

    #[test]
    // 契约：未知效果序号与未知 mode 都必须返回 false，且不能改状态。
    fn invalid_effect_index_is_rejected() {
        let mut processor = Processor::new(48_000.0);
        assert!(!processor.apply(DspCommand::EffectValue {
            effect: 9,
            value: 1.0,
        }));
        assert!(!processor.apply(DspCommand::Mode(7)));
    }

    #[test]
    // 契约：EqBand 命令要同时写频率与增益，并能从 eq() 读回（±1e-4 是
    // 量化/钳位的容差，不是浮点误差）。
    fn eq_band_commands_reach_the_eq() {
        let mut processor = Processor::new(48_000.0);
        assert!(processor.apply(DspCommand::EqBand {
            index: 3,
            frequency: 1_000.0,
            gain_db: 6.0,
        }));
        let gain = processor.eq().band_gain(3).unwrap();
        assert!((gain - 6.0).abs() < 1e-4);
    }

    #[test]
    // 契约：处理过的声音要在发布槽里出现，且发布值与 `spectrum().band_values()`
    // 逐位一致（发布只是搬运，不做二次加工）。
    fn spectrum_bands_publish_processed_audio() {
        let mut processor = Processor::new(48_000.0);
        let mut buffer = sine(4_800, 2);
        // 刷新周期 40 ms，多喂几个周期才跨过第一次刷新点。
        for _ in 0..6 {
            assert!(processor.process(&mut buffer, 4_800, 2));
        }
        let published = processor.bands().load();
        assert_eq!(published, *processor.spectrum().band_values());
        let peak = published.iter().copied().fold(0.0f32, f32::max);
        assert!(peak > 0.01, "十段电平都没起来：{published:?}");
        assert!(published.iter().all(|value| value.is_finite()));
    }

    #[test]
    // 契约：电源关闭时缓冲逐位直通，但频谱仍在发布（否则 UI 会停在最后一帧）。
    // 同时守住 `processing_on = power` 的语义：旁路时输入算 0，电平贴近底噪。
    fn spectrum_keeps_publishing_while_bypassed() {
        let mut processor = Processor::new(48_000.0);
        processor.set_power(false);
        let mut buffer = sine(4_800, 2);
        let original = buffer.clone();
        for _ in 0..6 {
            assert!(processor.process(&mut buffer, 4_800, 2));
        }
        assert_eq!(buffer, original, "旁路必须逐位直通");
        let published = processor.bands().load();
        assert_eq!(published, *processor.spectrum().band_values());
        let peak = published.iter().copied().fold(0.0f32, f32::max);
        assert!(peak < 0.01, "旁路时电平不该跟着信号走：{published:?}");
        assert!(published.iter().all(|value| value.is_finite()));
    }

    #[test]
    // 契约：`with_bands` 必须复用调用方给的槽位（重建播放流时引擎持有的句柄不能失效）。
    fn with_bands_shares_the_publisher() {
        let bands = SpectrumBands::new();
        let processor = Processor::with_bands(48_000.0, bands.clone());
        assert!(Arc::ptr_eq(processor.bands(), &bands));
        // 新构造的槽位是静音。
        assert_eq!(bands.load(), [0.0; NUM_BANDS]);
    }
}
