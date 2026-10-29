// SPDX-License-Identifier: AGPL-3.0-or-later
//! 控制线程 → 音频线程的参数通道。
//!
//! 在整条 DSP 链里的位置：控制线程（`engine`）把 [`DspCommand`] 压进来，
//! 音频线程（`audio-io` 的 `graph`）在每个 quantum 开头用 [`CommandQueue::pop`]
//! 取走并交给 `Processor::apply`。上游用共享内存参数区（`dfxpComm` 直接写数字），
//! 这里换成了 Rust 侧的无锁 SPSC 队列，没有对应的 C 文件。
//!
//! 音频线程里不允许加锁、分配、系统调用（见 `AGENTS.md`），所以这里是一条//! 音频线程里不允许加锁、分配、系统调用（见 `AGENTS.md`），所以这里是一条
//! 固定容量的单生产者/单消费者队列：每个槽是三个 `AtomicU32`（命令码 + 两个
//! 参数），生产侧写槽再发布下标，消费侧按发布的下标取。**不用 `Cell`/`Mutex`**，
//! 因此 `Arc<CommandQueue>` 可以安全地跨线程共享。
//!
//! 内存序是这套实现的关键（改错不会崩，只会偶发读到半条命令）：
//!
//! - 生产侧先 Relaxed 写 4 个字（kind + 3 个参数），最后 Release 写 `tail`；
//! - 消费侧先 Acquire 读 `tail`，确认有新命令后再 Relaxed 读槽位；
//! - 消费侧 Release 写 `head`，生产侧 Acquire 读 `head` 判断槽位可以复用。
//!
//! 两者构成 release/acquire 对：槽位内容一定先于下标可见。若把 `tail` 的写
//! 改成 Relaxed，消费侧可能看到新下标但读到旧参数（x86 上几乎不复现，ARM 上会）。
//!
//! 容量固定为 [`QUEUE_CAPACITY`]；生产侧满了直接丢弃并返回 `false`，不阻塞、
//! 不覆盖旧命令（宁可丢最新的旋钮事件，也不破坏参数更新的先后顺序）。//! 因此 `Arc<CommandQueue>` 可以安全地跨线程共享。

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// 参数命令。所有载荷都已压平成整数位（f32 用 `to_bits`）。
///
/// 枚举按值拷贝，适合走队列；`PartialEq` 只为测试与断言（f32 载荷走位比较，
/// 所以 `MasterGain(NaN) == MasterGain(NaN)` 成立，别把它当数值相等用）。
///
/// `u8` 字段的合法范围由上层 `model` 保证（效果 0..=4、段数 1..=8）；本层
/// 只做编码/解码，不做校验——校验失败会由 `Processor::apply` 返回 `false`。/// 参数命令。所有载荷都已压平成整数位（f32 用 `to_bits`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DspCommand {
    /// 总开关（对应上游 `power_on`）。关掉时 `Processor::process` 直接直通。    /// 总开关（对应上游 `power_on`）。
    Power(bool),
    /// 主增益，单位 dB（上游 `GraphicEqSetMasterGain`，内部转线性）。
    /// 非有限值不会被队列丢弃，交由 `GraphicEq::set_master_gain_db` 回落 1.0。    /// 主增益，单位 dB。
    MasterGain(f32),
    /// 平衡，单位 dB（正压左、负压右）。范围由 UI 层限制，通常 −12..=12。    /// 平衡，单位 dB（正压左、负压右）。
    Balance(f32),
    /// 音量均衡，0–4（0 = 关闭）。会驱动 `VolumeLeveling` 的自适应 AGC。    /// 音量均衡，0–4。
    Leveling(f32),
    /// EQ 开关。关闭时整段 `GraphicEq` 被跳过（Play 仍执行）。    /// EQ 开关。
    EqOn(bool),
    /// EQ 段数（重建滤波器组）。0 会被 `Processor::apply` 拒绝；
    /// 合法段数见 `eq::BAND_TABLES`（5/10/15/20/31），其它值按对数等间距铺开。    /// EQ 段数（重建滤波器组）。
    NumBands(u8),
    /// 单段 EQ：段号（0 基）+ 频率（Hz）+ 增益（dB）。
    /// 频率合法区间 10..=21000（见 `GraphicEq::set_band_frequency`），
    /// 增益会被钳到 ±20 dB。    /// 单段 EQ：段号 + 频率 + 增益。
    EqBand {
        index: u8,
        frequency: f32,
        gain_db: f32,
    },
    /// 效果旋钮值：`effect` 是 `model::Effect` 的序号，`value` 是 0–10。
    /// 序号映射见 `processor::effect_slot`（Fidelity/Ambience/Surround/
    /// DynamicBoost/Bass 依次为 0..=4），未知序号返回 `false`。    /// 效果旋钮值：`effect` 是 `model::Effect` 的序号，`value` 是 0–10。
    EffectValue { effect: u8, value: f32 },
    /// 效果开关（与旋钮值分开，开关关掉时即使旋钮非 0 也不处理）。    /// 效果开关。
    EffectOn { effect: u8, on: bool },
    /// 音乐模式（0 = music1，1 = music2，2 = speech）。
    /// 注意与 `MusicMode::code()` 的 1/2/3 不同：这里是 0 基编码，
    /// 转换在 `processor::mode_from_code`，多一层是因为控制层的历史协议。    /// 音乐模式（0 = music1，1 = music2，2 = speech）。
    Mode(u8),
    /// 全局 bypass（所有效果模块的开关都被它覆盖）。    /// 全局 bypass。
    Bypass(bool),
}

impl DspCommand {
    // 编码是「kind + 3 个 u32」，正好填满一个 16 字节槽。
    // kind 是内部 ABI：只在同一进程内 encode/decode，不参与持久化，
    // 但改编号要同步改 decode，否则命令会静默变成另一条（decode 返回
    // None 时 `pop` 会把它当成空队列，表现为丢命令）。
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

    // 未知 kind 返回 None（防御损坏/未来版本数据）。注意 `pop` 里 None
    // 与“队列为空”共用返回值，所以未知 kind 等价于丢一条命令，不会 panic。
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

/// 队列容量（必须是 2 的幂，方便编译器把 `%` 优化成位与）。
///
/// 容量单位是“命令条数”，实际槽位是 `QUEUE_CAPACITY * 4` 个 `AtomicU32`。
/// 256 条 ≈ 控制线程一帧内可能产生的事件量，远大于实际需要；满了宁可丢。/// 队列容量（必须是 2 的幂，方便取模）。
pub const QUEUE_CAPACITY: usize = 256;

/// 固定容量的无锁命令队列（SPSC：单生产者、单消费者）。
///
/// **不要**多个线程同时 `push`，也不要多个音频线程同时 `pop`；实现依赖
/// “只有一个写者写 `tail`、只有一个写者写 `head`”来避免 ABA/CAS。
/// 构造时一次性分配 `256 * 4` 个原子字，之后 `push`/`pop` 零分配。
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
    /// 分配全部槽位（控制侧构造；不要在音频线程调用）。
    pub fn new() -> Self {
        Self {
            slots: (0..QUEUE_CAPACITY * 4).map(|_| AtomicU32::new(0)).collect(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    // 把逻辑下标映射到 4 字槽；`index` 是单调递增的 u64 语义（用 usize 回绕），
    // 回绕由 `% QUEUE_CAPACITY` 处理，不依赖 `wrapping_add` 的具体宽度。
    fn slot(&self, index: usize) -> &[AtomicU32] {
        let base = (index % QUEUE_CAPACITY) * 4;
        &self.slots[base..base + 4]
    }

    /// 生产侧：入队一条命令。队列满时丢弃并返回 `false`。
    /// `&self` 而不是 `&mut self`：多个线程可以同时持有 `Arc<CommandQueue>`，
    /// 靠内部原子变量保证安全。返回 `false` 只表示队列满，命令已被丢弃。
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
    /// 返回 `None` 有两种情况：真的没有命令，或槽位里的 kind 未知（见 `decode`）。
    /// 无论哪种，调用方都不应重试或阻塞。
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
