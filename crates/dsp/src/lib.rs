// SPDX-License-Identifier: AGPL-3.0-or-later
//! DSP 层：上游 `DfxDsp` 的 Rust 端口。
//!
//! 上游对应关系（本 crate 各文件）：
//!
//! | 本文件 | 上游 C/C++ |
//! | --- | --- |
//! | `processor.rs` | `ptutil/dfxp/dfxpProcessReal.cpp` 的 `dfxpModifyRealtypeSamples`（EQ → Play 段） |
//! | `eq.rs` | `ptutil/DspUtil/GraphicEq/*.cpp` + `ptutil/Filt/FiltCalcBiqd.cpp` 的 `filtCalcParametric` + `ptutil/SOS/SosProcess.cpp` 的 `sosProcessBuffer` |
//! | `leveling.rs` | `ptutil/SOS/SosProcess.cpp` 的 `applyVolumeLeveling` |
//! | `play.rs` | `ptechDsp/Play/Play32/Play32.c` 的 `DSPS_PLAY_PROCESS` |
//! | `aural.rs` | `ptechDsp/Aural/Aural032/Auralp32.c` 的 `DSPS_AURAL_PROCESS` |
//! | `lex.rs` | `ptechDsp/Lex/Lex32/Lex32.c` 的混响网络 |
//! | `wide.rs` | `ptechDsp/wide/Wide32/Wide32.c` 的 `DSPS_WIDE_PROCESS` |
//! | `dly8.rs` | `ptechDsp/Dly32/Dly832/dly8p32.c` |
//! | `maximizer.rs` | `ptechDsp/Maximizer/Maxi32/Maxi32.c` |
//! | `mapping.rs` / `effects.rs` | `ptutil/dfxp/dfxpQnt.cpp`、`ptutil/dfxp/dfxpComm.cpp` 的 `dfxp_Communicate*` |
//! | `spectrum.rs` | `ptutil/DspUtil/spectrum/*.cpp` |
//! | `command.rs` | 无直接对应：上游用共享内存参数区，这里换成无锁队列 |
//!
//! M0 只固定形状（[`AudioBlock`] + [`Stage`]）与一条可验证的链，
//! 具体模块（Peq / Aural / Wide / Lex / Maximizer / Dly / Play）在 M2 按
//! `docs/parity-plan.md` 的顺序移植，并用 `cargo xtask parity` 与 C++ 参考对拍。
//!
//! 硬约束（`AGENTS.md`）：本 crate 不依赖任何 IO；`Stage::process` 里零分配、零锁、
//! 零日志；内部统一 f32 流水（上游 int16 定点只作为对拍参考）。

/// Aural 激励器：二阶高通 + 奇/偶次谐波 + wet/dry（上游 `Auralp32.c`）。
pub mod aural;
/// 控制线程到音频线程的无锁命令队列。
pub mod command;
/// 8 抽头延迟线，耳机交叉馈入路径用（上游 `dly8p32.c`）。
pub mod dly8;
/// 效果参数聚合：UI 值 → 上游量化表 → Play 各子模块。
pub mod effects;
/// 31 段图形均衡 + 平衡/master 增益 + 音量归一化。
pub mod eq;
/// 音量自动增益（AGC/leveling，上游 `SosProcess.cpp`）。
pub mod leveling;
/// Lex 混响（Fidelity 的空间感，上游 `Lex32.c`）。
pub mod lex;
/// UI 0..10 与上游 MIDI/参数表之间的映射。
pub mod mapping;
/// 峰值最大化器：延迟线压限 + 可选量化抖动（上游 `Maxi32.c`）。
pub mod maximizer;
/// DSP 链总装：aural → lex → wide → bass → headphone → maximizer。
pub mod play;
/// 实时处理器：消费命令并驱动 eq/play 链。
pub mod processor;
/// 10 段频谱电平表（上游 `ptutil/DspUtil/spectrum`）。
pub mod spectrum;
/// 立体声展宽（上游 `Wide32.c`）。
pub mod wide;

pub use aural::Aural;
pub use command::{CommandQueue, DspCommand};
pub use dly8::{Dly8, LINE_LEN, MAX_DELAY, NUM_ELEMENTS};
pub use effects::{AppliedEffects, EffectSwitches, EffectValues, Effects, MusicMode};
pub use eq::GraphicEq;
pub use leveling::VolumeLeveling;
pub use lex::Lex;
pub use mapping::{EffectQuantizers, MidiTable, ui_to_midi};
pub use maximizer::Maximizer;
pub use play::{BassCoefficients, Play};
pub use processor::Processor;
pub use spectrum::{MAX_BAND_BUFFER_LEN, NUM_BANDS, Spectrum, SpectrumBands};
pub use wide::Wide;

/// planar（声道优先）音频块视图。
///
/// `data` 布局为 `[ch0 的 frames 个样本][ch1 的 frames 个样本]...`。
/// 这是本 crate 的“视图边界”：`Stage` 只能通过它拿声道切片，因此不关心上层
/// 缓冲是交错还是平面（`Processor::process` 走的是交错缓冲，`Chain` 走 planar）。
///
/// 不变量：`data.len() == channels * frames`，只在 `new` 里检查一次；之后
/// 尺寸不会再变。`data` 是 `&mut [f32]`，视图本身不可克隆。
#[derive(Debug)]
pub struct AudioBlock<'a> {
    data: &'a mut [f32],
    channels: usize,
    frames: usize,
}

impl<'a> AudioBlock<'a> {
    /// 构造视图；长度与声道/帧数不匹配时返回 `None`（不做部分处理）。
    /// `channels == 0` / `frames == 0` 同样返回 `None`；用 `checked_mul` 而不是
    /// 直接相乘，是为了在 debug 构建下也不因 usize 溢出 panic（AGENTS.md 禁止 panic）。
    /// 失败时调用方拿不到任何部分视图，必须自己决定如何处理（通常是直通）。
    pub fn new(data: &'a mut [f32], channels: usize, frames: usize) -> Option<Self> {
        let expected = channels.checked_mul(frames)?;
        if channels == 0 || frames == 0 || data.len() != expected {
            return None;
        }
        Some(Self {
            data,
            channels,
            frames,
        })
    }

    /// 声道数。
    pub const fn channels(&self) -> usize {
        self.channels
    }

    /// 每声道帧数。
    pub const fn frames(&self) -> usize {
        self.frames
    }

    /// 取某个声道的可变视图；越界返回 `None`。
    /// 实现是 `chunks_mut(frames).nth(index)`，所以是 O(index) 次切片跳转；
    /// 热循环里不要每样本调用（`Gain::process` 是每声道一次，可以接受）。
    /// 返回的切片长度恰好是 `frames`，不会包含相邻声道的数据。
    pub fn channel_mut(&mut self, index: usize) -> Option<&mut [f32]> {
        if index >= self.channels {
            return None;
        }
        self.data.chunks_mut(self.frames).nth(index)
    }
}

/// 一个处理级。所有状态必须在 [`Stage::prepare`] 里分配完毕。
///
/// 生命周期约定：
/// - `prepare` 由控制线程调用（可能多次），实现必须幂等并重置内部状态；
/// - `process` 在音频线程逐 quantum 调用，**禁止**分配、加锁、日志、系统调用；
/// - `name` 只用于日志与对拍定位，允许返回 `&'static str`。
///
/// trait 要求 `Send` 是因为 `Chain`/`Processor` 会被移动到音频线程，
/// 不要求 `Sync`：同一时刻只有一个线程在处理。
pub trait Stage: Send {
    /// 按声道数准备状态（可能被多次调用，会重置内部状态）。
    ///
    /// `channels` 是上层声明值，不保证在 1..=8 内；实现需要自己拒绝或钳位，
    /// 不能假设它等于当前缓冲的声道数（`Processor::process` 每次传入实际值）。
    fn prepare(&mut self, channels: usize);

    /// 就地处理一个块。
    ///
    /// 允许原地读写同一块内存；实现必须处理 `block` 里任意声道数/帧数，
    /// 且不得改变 `AudioBlock` 的尺寸。
    fn process(&mut self, block: &mut AudioBlock<'_>);

    /// 上游模块名，用于日志与对拍定位。
    fn name(&self) -> &'static str;
}

/// 直通（上游语义：`power=off`）。
#[derive(Debug, Default)]
/// 上游 bypass 是干拷贝；这里连拷贝都不做，因为 `AudioBlock` 本来就是原地视图，
/// 不写就是直通。`Bypass` 没有状态，也没有需要 `prepare` 的东西。
pub struct Bypass;

impl Stage for Bypass {
    fn prepare(&mut self, _channels: usize) {}

    fn process(&mut self, _block: &mut AudioBlock<'_>) {}

    fn name(&self) -> &'static str {
        "bypass"
    }
}

/// 线性增益（用于 master gain；真实实现会带平滑，M2 补齐）。
#[derive(Debug, Clone, Copy)]
pub struct Gain {
    gain: f32,
}

impl Gain {
    /// 构造；增益会被钳到 `[0, 4]` 以避免非有限值与极端放大。
    /// 语义细节：`NaN`/`±inf` 回落到 1.0（而不是钳到边界）；负增益被钳成 0
    /// （不是反相）。上游 master gain 的合法范围由控制层保证，这里只是防御。
    pub fn new(gain: f32) -> Self {
        let gain = if gain.is_finite() {
            gain.clamp(0.0, 4.0)
        } else {
            1.0
        };
        Self { gain }
    }

    /// 当前增益。
    /// 已钳位、保证有限。
    pub const fn gain(&self) -> f32 {
        self.gain
    }
}

impl Stage for Gain {
    fn prepare(&mut self, _channels: usize) {}

    fn process(&mut self, block: &mut AudioBlock<'_>) {
        let gain = self.gain;
        for index in 0..block.channels() {
            if let Some(channel) = block.channel_mut(index) {
                for sample in channel.iter_mut() {
                    *sample *= gain;
                }
            }
        }
    }

    fn name(&self) -> &'static str {
        "gain"
    }
}

/// 顺序执行的链。
#[derive(Default)]
///
/// `stages` 是 `Vec<Box<dyn Stage>>`，只在控制线程 `push`；音频线程只读它。
/// 顺序就是处理顺序，`process` 从前往后依次调用，每级看到的都是上一级的输出。
/// 注意 `Chain` 不做声道数校验：`set_channels` 只是通知各级，实际缓冲声道数
/// 由调用方保证一致。
pub struct Chain {
    stages: Vec<Box<dyn Stage>>,
    channels: usize,
}

impl Chain {
    /// 空链。
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一级。
    /// 会分配 `Vec` 并把 `Box` 移进来，属于控制线程操作；push 之后必须重新
    /// 调用 [`Chain::set_channels`]，否则新级拿不到 `prepare`（旧级的状态也
    /// 不会按新声道数重建）。
    pub fn push(&mut self, stage: Box<dyn Stage>) {
        self.stages.push(stage);
    }

    /// 按声道数准备全部级；结构变更（push/换模块）后必须重新调用。
    /// 会重置各级内部状态（滤波历史、延迟线等），因此不要在音频线程里调用，
    /// 也不要在每个 quantum 调用。
    pub fn set_channels(&mut self, channels: usize) {
        self.channels = channels;
        for stage in &mut self.stages {
            stage.prepare(channels);
        }
    }

    /// 当前声明的声道数。
    pub const fn channels(&self) -> usize {
        self.channels
    }

    /// 当前级数。
    pub fn len(&self) -> usize {
        self.stages.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.stages.is_empty()
    }

    /// 依次处理。
    /// 严格的串行顺序：第 i 级的输出就是第 i+1 级的输入。级数为 0 时是空操作
    /// （缓冲原样返回）。`Stage::process` 没有失败返回值，所以这里也不短路。
    pub fn process(&mut self, block: &mut AudioBlock<'_>) {
        for stage in &mut self.stages {
            stage.process(block);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    // 契约：长度不匹配、0 声道都必须被拒绝；不能只处理一部分数据。
    fn block_rejects_mismatched_length() {
        let mut data = [0.0f32; 7];
        assert!(AudioBlock::new(&mut data, 2, 3).is_none());
        assert!(AudioBlock::new(&mut data, 0, 3).is_none());
    }

    #[test]
    // 契约：Gain 是逐声道独立缩放，planar 布局下各声道互不影响。
    fn gain_is_applied_per_channel() {
        let mut data = [0.5f32, -0.5, 1.0, -1.0];
        let mut block = AudioBlock::new(&mut data, 2, 2).unwrap();
        let mut gain = Gain::new(0.5);
        gain.process(&mut block);
        assert_eq!(block.channel_mut(0).unwrap(), &[0.25, -0.25]);
        assert_eq!(block.channel_mut(1).unwrap(), &[0.5, -0.5]);
    }

    #[test]
    // 契约：Chain 严格按 push 顺序执行（2.0 再 0.25 = 0.5 倍），且 set_channels 可查。
    fn chain_runs_in_order() {
        let mut chain = Chain::new();
        chain.push(Box::new(Gain::new(2.0)));
        chain.push(Box::new(Gain::new(0.25)));
        chain.set_channels(1);
        assert_eq!(chain.len(), 2);
        assert_eq!(chain.channels(), 1);

        let mut data = [1.0f32, 1.0];
        let mut block = AudioBlock::new(&mut data, 1, 2).unwrap();
        chain.process(&mut block);
        assert_eq!(block.channel_mut(0).unwrap(), &[0.5, 0.5]);
    }

    #[test]
    // 契约：非有限增益回落 1.0，过大增益钳到 4.0——上游靠控制层钳位，
    // 这里把防御下沉到构造函数，保证 `Gain::process` 永远不会把 NaN 写进缓冲。
    fn non_finite_gain_falls_back_to_unity() {
        assert_eq!(Gain::new(f32::NAN).gain(), 1.0);
        assert_eq!(Gain::new(100.0).gain(), 4.0);
    }
}
