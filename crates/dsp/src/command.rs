// SPDX-License-Identifier: AGPL-3.0-or-later
//! 控制线程 → 音频线程的参数通道。
//!
//! 音频线程里不允许加锁、分配、系统调用（见 `AGENTS.md`），所以这里是一条
//! 固定容量的单生产者/单消费者队列：每个槽是三个 `AtomicU32`（命令码 + 两个
//! 参数），生产侧写槽再发布下标，消费侧按发布的下标取。**不用 `Cell`/`Mutex`**，
//! 因此 `Arc<CommandQueue>` 可以安全地跨线程共享。

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// 参数命令。所有载荷都已压平成整数位（f32 用 `to_bits`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DspCommand {
    /// 总开关（对应上游 `power_on`）。
    Power(bool),
    /// 主增益，单位 dB。
    MasterGain(f32),
    /// 平衡，单位 dB（正压左、负压右）。
    Balance(f32),
    /// 音量均衡，0–4。
    Leveling(f32),
    /// EQ 开关。
    EqOn(bool),
    /// EQ 段数（重建滤波器组）。
    NumBands(u8),
    /// 单段 EQ：段号 + 频率 + 增益。
    EqBand {
        index: u8,
        frequency: f32,
        gain_db: f32,
    },
    /// 效果旋钮值：`effect` 是 `model::Effect` 的序号，`value` 是 0–10。
    EffectValue { effect: u8, value: f32 },
    /// 效果开关。
    EffectOn { effect: u8, on: bool },
    /// 音乐模式（0 = music1，1 = music2，2 = speech）。
    Mode(u8),
    /// 全局 bypass。
    Bypass(bool),
}

impl DspCommand {
    fn encode(self) -> (u32, u32, u32, u32) {
        match self {
            DspCommand::Power(on) => (1, u32::from(on), 0, 0),
            DspCommand::MasterGain(db) => (2, db.to_bits(), 0, 0),
            DspCommand::Balance(db) => (3, db.to_bits(), 0, 0),
            DspCommand::Leveling(value) => (4, value.to_bits(), 0, 0),
            DspCommand::EqOn(on) => (5, u32::from(on), 0, 0),
            DspCommand::NumBands(bands) => (6, u32::from(bands), 0, 0),
            DspCommand::EqBand {
                index,
                frequency,
                gain_db,
            } => (7, u32::from(index), frequency.to_bits(), gain_db.to_bits()),
            DspCommand::EffectValue { effect, value } => (8, u32::from(effect), value.to_bits(), 0),
            DspCommand::EffectOn { effect, on } => (9, u32::from(effect), u32::from(on), 0),
            DspCommand::Mode(mode) => (10, u32::from(mode), 0, 0),
            DspCommand::Bypass(on) => (11, u32::from(on), 0, 0),
        }
    }

    fn decode(kind: u32, a: u32, b: u32, c: u32) -> Option<DspCommand> {
        Some(match kind {
            1 => DspCommand::Power(a != 0),
            2 => DspCommand::MasterGain(f32::from_bits(a)),
            3 => DspCommand::Balance(f32::from_bits(a)),
            4 => DspCommand::Leveling(f32::from_bits(a)),
            5 => DspCommand::EqOn(a != 0),
            6 => DspCommand::NumBands(a as u8),
            7 => DspCommand::EqBand {
                index: a as u8,
                frequency: f32::from_bits(b),
                gain_db: f32::from_bits(c),
            },
            8 => DspCommand::EffectValue {
                effect: a as u8,
                value: f32::from_bits(b),
            },
            9 => DspCommand::EffectOn {
                effect: a as u8,
                on: b != 0,
            },
            10 => DspCommand::Mode(a as u8),
            11 => DspCommand::Bypass(a != 0),
            _ => return None,
        })
    }
}

/// 队列容量（必须是 2 的幂，方便取模）。
pub const QUEUE_CAPACITY: usize = 256;

/// 固定容量的无锁命令队列。
#[derive(Debug)]
pub struct CommandQueue {
    slots: Box<[AtomicU32]>,
    head: AtomicUsize,
    tail: AtomicUsize,
}

impl Default for CommandQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandQueue {
    pub fn new() -> Self {
        Self {
            slots: (0..QUEUE_CAPACITY * 4).map(|_| AtomicU32::new(0)).collect(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    fn slot(&self, index: usize) -> &[AtomicU32] {
        let base = (index % QUEUE_CAPACITY) * 4;
        &self.slots[base..base + 4]
    }

    /// 生产侧：入队一条命令。队列满时丢弃并返回 `false`。
    pub fn push(&self, command: DspCommand) -> bool {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= QUEUE_CAPACITY {
            return false;
        }
        let (kind, a, b, c) = command.encode();
        let slot = self.slot(tail);
        slot[0].store(kind, Ordering::Relaxed);
        slot[1].store(a, Ordering::Relaxed);
        slot[2].store(b, Ordering::Relaxed);
        slot[3].store(c, Ordering::Relaxed);
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        true
    }

    /// 消费侧：取一条命令（音频线程调用，不分配、不加锁）。
    pub fn pop(&self) -> Option<DspCommand> {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let slot = self.slot(head);
        let kind = slot[0].load(Ordering::Relaxed);
        let a = slot[1].load(Ordering::Relaxed);
        let b = slot[2].load(Ordering::Relaxed);
        let c = slot[3].load(Ordering::Relaxed);
        self.head.store(head.wrapping_add(1), Ordering::Release);
        DspCommand::decode(kind, a, b, c)
    }
}
