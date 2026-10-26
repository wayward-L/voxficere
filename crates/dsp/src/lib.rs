// SPDX-License-Identifier: AGPL-3.0-or-later
//! DSP 层：上游 `DfxDsp` 的 Rust 端口。
//!
//! M0 只固定形状（[`AudioBlock`] + [`Stage`]）与一条可验证的链，
//! 具体模块（Peq / Aural / Wide / Lex / Maximizer / Dly / Play）在 M2 按
//! `docs/parity-plan.md` 的顺序移植，并用 `cargo xtask parity` 与 C++ 参考对拍。
//!
//! 硬约束（`AGENTS.md`）：本 crate 不依赖任何 IO；`Stage::process` 里零分配、零锁、
//! 零日志；内部统一 f32 流水（上游 int16 定点只作为对拍参考）。

pub mod aural;
pub mod command;
pub mod dly8;
pub mod effects;
pub mod eq;
pub mod leveling;
pub mod lex;
pub mod mapping;
pub mod maximizer;
pub mod play;
pub mod processor;
pub mod spectrum;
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
pub use spectrum::{MAX_BAND_BUFFER_LEN, NUM_BANDS, Spectrum};
pub use wide::Wide;

/// planar（声道优先）音频块视图。
///
/// `data` 布局为 `[ch0 的 frames 个样本][ch1 的 frames 个样本]...`。
#[derive(Debug)]
pub struct AudioBlock<'a> {
    data: &'a mut [f32],
    channels: usize,
    frames: usize,
}

impl<'a> AudioBlock<'a> {
    /// 构造视图；长度与声道/帧数不匹配时返回 `None`（不做部分处理）。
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
    pub fn channel_mut(&mut self, index: usize) -> Option<&mut [f32]> {
        if index >= self.channels {
            return None;
        }
        self.data.chunks_mut(self.frames).nth(index)
    }
}

/// 一个处理级。所有状态必须在 [`Stage::prepare`] 里分配完毕。
pub trait Stage: Send {
    /// 按声道数准备状态（可能被多次调用，会重置内部状态）。
    fn prepare(&mut self, channels: usize);

    /// 就地处理一个块。
    fn process(&mut self, block: &mut AudioBlock<'_>);

    /// 上游模块名，用于日志与对拍定位。
    fn name(&self) -> &'static str;
}

/// 直通（上游语义：`power=off`）。
#[derive(Debug, Default)]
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
    pub fn new(gain: f32) -> Self {
        let gain = if gain.is_finite() {
            gain.clamp(0.0, 4.0)
        } else {
            1.0
        };
        Self { gain }
    }

    /// 当前增益。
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
    pub fn push(&mut self, stage: Box<dyn Stage>) {
        self.stages.push(stage);
    }

    /// 按声道数准备全部级；结构变更（push/换模块）后必须重新调用。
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
    fn block_rejects_mismatched_length() {
        let mut data = [0.0f32; 7];
        assert!(AudioBlock::new(&mut data, 2, 3).is_none());
        assert!(AudioBlock::new(&mut data, 0, 3).is_none());
    }

    #[test]
    fn gain_is_applied_per_channel() {
        let mut data = [0.5f32, -0.5, 1.0, -1.0];
        let mut block = AudioBlock::new(&mut data, 2, 2).unwrap();
        let mut gain = Gain::new(0.5);
        gain.process(&mut block);
        assert_eq!(block.channel_mut(0).unwrap(), &[0.25, -0.25]);
        assert_eq!(block.channel_mut(1).unwrap(), &[0.5, -0.5]);
    }

    #[test]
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
    fn non_finite_gain_falls_back_to_unity() {
        assert_eq!(Gain::new(f32::NAN).gain(), 1.0);
        assert_eq!(Gain::new(100.0).gain(), 4.0);
    }
}
