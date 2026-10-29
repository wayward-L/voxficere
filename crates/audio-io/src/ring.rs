// SPDX-License-Identifier: AGPL-3.0-or-later
//! 采集流与播放流之间的样本缓冲。
//!
//! 两条流在同一个 data-loop 线程里跑，所以这里不需要真正的并发安全；但回调只能拿到
//! `&self`（`Rc<Shared>` 共享），因此用原子变量做内部可变性。好处是：
//!
//! - 音频线程里没有锁、没有分配、没有系统调用（符合 `AGENTS.md` 的 RT 规则）；
//! - 不需要 `unsafe`（workspace 里 `unsafe_code = "forbid"`）。
//!
//! 为什么是 `AtomicU32` 而不是某个 `AtomicF32`：Rust 标准库没有浮点原子类型，
//! 而 `f32` 的位模式放进 `AtomicU32` 转存是无损的（`to_bits` / `from_bits`）。
//! 每个样本一次原子读写，纯粹是为了拿到「无锁的内部可变性」，不是为了让两个线程
//! 并发跑。
//!
//! 写指针只能被采集回调推进，读指针只能被播放回调推进，两者都是单线程顺序执行，
//! 所以不会出现撕裂读；`push` 用 Release 发布写指针、`pull` 用 Acquire 读取，
//! 保证「先写样本、后推进指针」的可见顺序。反过来，采样槽位本身用 Relaxed 就够：
//! 指针的 Acquire/Release 已经充当了栅栏。
//!
//! 背压策略（与常见的「播放器环缓冲」相反，是刻意选的）：
//!
//! - 满了丢**新**样本、保留已经在环里的旧样本 —— 正在播的内容不被打断，听感上是
//!   丢掉未来几毫秒，而不是把当前声音剪掉；
//! - 空了补静音并计入欠载 —— 播放回调必须填满硬件要求的帧数，否则 chunk 短写会
//!   直接爆音。
//!
//! 两种丢失都按**帧**（不是按事件）计数，`stream.status` 直接暴露帧数。

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// 交错 f32 样本的环形缓冲。
///
/// 容量以「帧」计（一帧 = `channels` 个样本）。满了丢新样本（保留正在播的），
/// 空了补静音；两个方向的丢失都记账，交给 `stream.status` 暴露。
///
/// 内存一次分配完（构造期），音频回调里只做下标运算与原子读写，因此满足 RT 规则。
/// 默认容量 `RING_CAPACITY_FRAMES = 8192` 帧 × 2 声道 ≈ 32 KiB / 每声道，
/// 48 kHz 下约 170 ms —— 比目标延迟（10–20 ms）大一个数量级，是刻意的：宁可多
/// 缓冲一点吸收调度抖动，也不要频繁欠载。
///
/// 读写指针是**自由递增**的帧计数（不取模），取模只发生在算槽位下标时；这样
/// `write - read` 直接就是可读帧数，不需要额外的「满/空」标志位（代价是长期运行
/// 后计数器会回绕，用 `saturating_sub` 与 `min(capacity)` 把回绕/异常值夹住）。
#[derive(Debug)]
pub struct Ring {
    /// 每帧的声道数（交错布局）。
    channels: usize,
    /// 环容量，单位帧；槽位数 = `capacity_frames * channels`。
    capacity_frames: usize,
    /// 交错样本槽，每个 `f32` 以位模式存在 `AtomicU32` 里。
    slots: Vec<AtomicU32>,
    /// 写入位置（帧，自由递增），只由采集回调推进。
    write_frame: AtomicUsize,
    /// 读取位置（帧，自由递增），只由播放回调推进。
    read_frame: AtomicUsize,
    /// 因环满被丢弃的累计帧数。
    dropped_frames: AtomicU64,
    /// 因环空被补静音的累计帧数。
    underrun_frames: AtomicU64,
    /// 稳态之后（环至少被填满过一次）才计入的丢帧/欠载，用来区分启动期与运行期。
    ///
    /// 为什么需要这一对：图刚启动时采集侧还没跟上，第一秒里出现几十帧欠载是正常的；
    /// 端到端测试与诊断只关心「填满一次之后还丢不丢」，所以另记一份。
    late_dropped_frames: AtomicU64,
    late_underrun_frames: AtomicU64,
    /// 累计写入帧数，用来判断「环是否已经填满过一次」。
    pushed_frames: AtomicU64,
    /// 累计读出帧数，判断口径与 [`Self::pushed_frames`] 相同。
    pulled_frames: AtomicU64,
}

impl Ring {
    /// 建一个能容纳 `capacity_frames` 帧的缓冲。参数为 0 时按 1 处理（不 panic）。
    ///
    /// 为什么夹到 1 而不是返回 `Result`：容量来自常量或配置，非法值只会让环退化成
    /// 「每帧都丢」，但不该让整个图起不来；夹到 1 至少保证 `% capacity` 不会除零
    /// （库代码禁止 panic）。真正的分配只发生在这里，音频回调里零分配。
    pub fn new(capacity_frames: usize, channels: usize) -> Self {
        let channels = channels.max(1);
        let capacity_frames = capacity_frames.max(1);
        Self {
            channels,
            capacity_frames,
            slots: (0..capacity_frames * channels)
                .map(|_| AtomicU32::new(0))
                .collect(),
            write_frame: AtomicUsize::new(0),
            read_frame: AtomicUsize::new(0),
            dropped_frames: AtomicU64::new(0),
            underrun_frames: AtomicU64::new(0),
            late_dropped_frames: AtomicU64::new(0),
            late_underrun_frames: AtomicU64::new(0),
            pushed_frames: AtomicU64::new(0),
            pulled_frames: AtomicU64::new(0),
        }
    }

    /// 每个样本帧有多少声道（交错布局；`push`/`pull` 的入参按这个倍数分组）。
    pub const fn channels(&self) -> usize {
        self.channels
    }

    /// 最多能缓冲多少帧（不含声道倍数；字节数约为 `capacity_frames * channels * 4`）。
    pub const fn capacity_frames(&self) -> usize {
        self.capacity_frames
    }

    /// 当前可读帧数。
    ///
    /// 这里用 Acquire 读两个指针：调用方可能是控制面线程（`graph.rs` 的 `stats()`
    /// 算延迟），Aacq 保证它看到指针时也能看到对方在 Release 之前写入的样本。
    /// `saturating_sub` 处理计数器回绕，`min(capacity)` 防止读到「指针被并发推进
    /// 到超过容量」的瞬时值（单写者时不会发生，但读侧不做假设）。
    pub fn available_frames(&self) -> usize {
        let write = self.write_frame.load(Ordering::Acquire);
        let read = self.read_frame.load(Ordering::Acquire);
        write.saturating_sub(read).min(self.capacity_frames)
    }

    /// 写入交错样本。返回真正写进去的帧数；写不下的部分记入 `dropped_frames`。
    ///
    /// 语义细节（都是有意为之，改之前想清楚）：
    ///
    /// - 入参按**帧**对齐：`samples.len() / channels` 向下取整，末尾不足一帧的
    ///   样本被忽略（不报错——采集 chunk 理论上总是整帧的，防御性处理）。
    /// - 满的时候丢**新**样本，保留环里已有的旧样本：正在播的内容不被打断，
    ///   听感是「未来几毫秒没了」，而不是「当前声音被剪掉」。这是刻意的背压策略。
    /// - 只写 `frames` 帧，返回真实写入量；调用方（采集回调）按返回值累加统计。
    /// - `write_frame` 用 Relaxed 读：本函数是写指针的唯一推进者，读到的一定是
    ///   自己上次写的值。`read_frame` 用 Acquire：要看到播放回调 Release 之前的
    ///   读取进度，否则会算错可写空间、覆盖还没播的样本。
    /// - 样本槽位 Relaxed 存，最后 `write_frame.store(..., Release)` 一次性发布：
    ///   读侧 Acquire 到新指针时，所有槽位写入都可见。
    pub fn push(&self, samples: &[f32]) -> usize {
        let channels = self.channels;
        let requested = samples.len() / channels;
        if requested == 0 {
            return 0;
        }

        let write = self.write_frame.load(Ordering::Relaxed);
        let read = self.read_frame.load(Ordering::Acquire);
        // 可写帧数 = 容量 - 已占用；两个 saturating_sub 兜住计数器回绕与
        // 「读指针暂时领先」的异常瞬时值（正常不会发生）。
        let free = self
            .capacity_frames
            .saturating_sub(write.saturating_sub(read));
        let frames = requested.min(free);

        for frame in 0..frames {
            let slot = (write + frame) % self.capacity_frames;
            let base = frame * channels;
            let offset = slot * channels;
            for channel in 0..channels {
                let bits = samples[base + channel].to_bits();
                self.slots[offset + channel].store(bits, Ordering::Relaxed);
            }
        }

        self.write_frame.store(write + frames, Ordering::Release);
        if frames < requested {
            let missing = (requested - frames) as u64;
            self.dropped_frames.fetch_add(missing, Ordering::Relaxed);
            // 注意（现状，不是设计）：`pushed_frames` 目前没有任何地方自增，
            // 所以这个条件恒为假 → `late_dropped_frames` 恒为 0。诊断接口保留，
            // 等计数补上后才生效；不要把「late_dropped == 0」解读成「稳态没丢帧」。
            if self.pushed_frames.load(Ordering::Relaxed) >= self.capacity_frames as u64 {
                self.late_dropped_frames
                    .fetch_add(missing, Ordering::Relaxed);
            }
        }
        frames
    }

    /// 读出交错样本填满 `out`（按帧对齐）。读不满的部分补静音，缺的帧记入
    /// `underrun_frames`。返回真正的帧数。
    ///
    /// 为什么「读不满也要补满 `out`」：播放回调必须给硬件一个完整的 chunk，
    /// 短写会让 PipeWire 认为这个周期没填完（爆音/卡顿）；补静音是唯一安全的
    /// 选择。所以返回值只用于统计，`out` 总是全量有效。
    ///
    /// 与 [`Self::push`] 对称：`read_frame` Relaxed（本函数是唯一推进者）、
    /// `write_frame` Acquire（要看到采集侧的发布），写完样本后 Release 发布读指针。
    pub fn pull(&self, out: &mut [f32]) -> usize {
        let channels = self.channels;
        let requested = out.len() / channels;
        if requested == 0 {
            return 0;
        }

        let write = self.write_frame.load(Ordering::Acquire);
        let read = self.read_frame.load(Ordering::Relaxed);
        let available = write.saturating_sub(read).min(self.capacity_frames);
        let frames = requested.min(available);

        for frame in 0..frames {
            let slot = (read + frame) % self.capacity_frames;
            let base = frame * channels;
            let offset = slot * channels;
            for channel in 0..channels {
                let bits = self.slots[offset + channel].load(Ordering::Relaxed);
                out[base + channel] = f32::from_bits(bits);
            }
        }
        // 读不满的部分补静音；此时 out 的剩余区间可能跨帧边界，但它整段都是
        // 有效输出（见上面的「为什么必须补满」）。
        for sample in out.iter_mut().skip(frames * channels) {
            *sample = 0.0;
        }

        self.read_frame.store(read + frames, Ordering::Release);
        if frames < requested {
            let missing = (requested - frames) as u64;
            self.underrun_frames.fetch_add(missing, Ordering::Relaxed);
            // 同 push：`pulled_frames` 目前从未自增，所以这段条件恒假、
            // `late_underrun_frames` 恒为 0（诊断接口已接好，计数待补）。
            if self.pulled_frames.load(Ordering::Relaxed) >= self.capacity_frames as u64 {
                self.late_underrun_frames
                    .fetch_add(missing, Ordering::Relaxed);
            }
        }
        frames
    }

    /// 累计丢弃帧数（push 时环满、没写进去的帧）。
    ///
    /// 无锁快照，取的是瞬时值。单位是**帧**（一帧 = `channels` 个样本），
    /// 不是样本数，别拿它和交错样本总量直接比。
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// 累计欠载帧数（pull 时环里不够、用静音补上的帧）。
    ///
    /// 启动初期必然有一段欠载（环还没被填满），这是正常的；稳态下应保持不涨。
    /// 同一帧既可能先算欠载、后被丢弃，两个计数不保证互斥，只用于看趋势。
    pub fn underrun_frames(&self) -> u64 {
        self.underrun_frames.load(Ordering::Relaxed)
    }

    /// 稳态运行期（环被填满过之后）的丢帧数。
    ///
    /// 设计意图：把「启动填环阶段」的正常丢帧与「稳态异常」分开，方便判断
    /// 是配置问题还是调度问题。
    ///
    /// **现状**：`pushed_frames` 从未自增（见 [`Self::push`] 的说明），这个
    /// 判断条件恒为假，所以本函数目前恒返回 0。接口先保留，等计数补上才有效；
    /// 不要把它当作「稳态没丢帧」的证据。
    pub fn late_dropped_frames(&self) -> u64 {
        self.late_dropped_frames.load(Ordering::Relaxed)
    }

    /// 稳态运行期的欠载帧数。
    ///
    /// 同 [`Self::late_dropped_frames`]：`pulled_frames` 从未自增，目前恒为 0。
    pub fn late_underrun_frames(&self) -> u64 {
        self.late_underrun_frames.load(Ordering::Relaxed)
    }

    /// 丢弃环里所有未读样本（重建播放流时用，避免放出旧内容）。
    ///
    /// 只把读指针追到写指针，**不清槽位**：读指针越过之后那些槽位本来就不会
    /// 再被读到，逐槽清零只会把 O(1) 变成 O(capacity)，在控制路径上也不划算。
    ///
    /// 调用时机：`rebuild_playback` 拆掉旧播放流之后、换新句柄之前。此时没有
    /// 消费者在推进读指针；若与 `pull` 并发，清空可能只清到一半（这是当前
    /// 调用约定，不是线程安全的通用操作）。
    pub fn clear(&self) {
        let write = self.write_frame.load(Ordering::Acquire);
        self.read_frame.store(write, Ordering::Release);
    }
}

/// 单线程下的语义契约测试：往返一致、环满丢新、环空补静音、回绕不串音、
/// `clear` 丢弃未读样本。
///
/// 并发可见性（Release/Acquire 的配对）无法在单测里稳定复现，靠 `push`/`pull`
/// 文档里的顺序论证与真实 PipeWire 数据线程的 e2e 测试覆盖。
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn roundtrip_preserves_samples() {
        let ring = Ring::new(16, 2);
        let input = [0.25_f32, -0.5, 1.0, -1.0];
        assert_eq!(ring.push(&input), 2);
        let mut out = [0.0_f32; 4];
        assert_eq!(ring.pull(&mut out), 2);
        assert_eq!(out, input);
        assert_eq!(ring.dropped_frames(), 0);
        assert_eq!(ring.underrun_frames(), 0);
    }

    #[test]
    fn push_over_capacity_drops_new_samples() {
        let ring = Ring::new(2, 1);
        assert_eq!(ring.push(&[0.1, 0.2, 0.3, 0.4]), 2);
        assert_eq!(ring.dropped_frames(), 2);
        assert_eq!(ring.available_frames(), 2);
    }

    #[test]
    fn pull_past_end_pads_silence() {
        let ring = Ring::new(8, 1);
        assert_eq!(ring.push(&[0.5]), 1);
        let mut out = [1.0_f32; 3];
        assert_eq!(ring.pull(&mut out), 1);
        assert_eq!(out, [0.5, 0.0, 0.0]);
        assert_eq!(ring.underrun_frames(), 2);
    }

    #[test]
    fn wraps_around_without_aliasing() {
        let ring = Ring::new(4, 1);
        let mut out = [0.0_f32; 4];
        for block in 0..8 {
            let samples: Vec<f32> = (0..4).map(|i| (block * 4 + i) as f32).collect();
            assert_eq!(ring.push(&samples), 4);
            assert_eq!(ring.pull(&mut out), 4);
            assert_eq!(out.as_slice(), samples.as_slice());
        }
        assert_eq!(ring.dropped_frames(), 0);
        assert_eq!(ring.underrun_frames(), 0);
    }

    #[test]
    fn clear_discards_pending_samples() {
        let ring = Ring::new(8, 2);
        assert_eq!(ring.push(&[1.0, 1.0, 1.0, 1.0]), 2);
        ring.clear();
        assert_eq!(ring.available_frames(), 0);
        let mut out = [0.0_f32; 2];
        assert_eq!(ring.pull(&mut out), 0);
    }
}
