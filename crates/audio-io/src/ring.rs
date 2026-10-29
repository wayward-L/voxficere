// SPDX-License-Identifier: AGPL-3.0-or-later
//! 采集流与播放流之间的样本缓冲。
//!
//! 两条流在同一个 data-loop 线程里跑，所以这里不需要真正的并发安全；但回调只能拿到
//! `&self`（`Rc<Shared>` 共享），因此用原子变量做内部可变性。好处是：
//!
//! - 音频线程里没有锁、没有分配、没有系统调用（符合 `AGENTS.md` 的 RT 规则）；
//! - 不需要 `unsafe`（workspace 里 `unsafe_code = "forbid"`）。
//!
//! 写指针只能被采集回调推进，读指针只能被播放回调推进，两者都是单线程顺序执行，
//! 所以不会出现撕裂读。

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// 交错 f32 样本的环形缓冲。
///
/// 容量以「帧」计（一帧 = `channels` 个样本）。满了丢新样本（保留正在播的），
/// 空了补静音；两个方向的丢失都记账，交给 `stream.status` 暴露。
#[derive(Debug)]
pub struct Ring {
    channels: usize,
    capacity_frames: usize,
    slots: Vec<AtomicU32>,
    write_frame: AtomicUsize,
    read_frame: AtomicUsize,
    dropped_frames: AtomicU64,
    underrun_frames: AtomicU64,
    /// 稳态之后（环至少被填满过一次）才计入的丢帧/欠载，用来区分启动期与运行期。
    late_dropped_frames: AtomicU64,
    late_underrun_frames: AtomicU64,
    pushed_frames: AtomicU64,
    pulled_frames: AtomicU64,
}

impl Ring {
    /// 建一个能容纳 `capacity_frames` 帧的缓冲。参数为 0 时按 1 处理（不 panic）。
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

    /// 每个样本帧有多少声道。
    pub const fn channels(&self) -> usize {
        self.channels
    }

    /// 最多能缓冲多少帧。
    pub const fn capacity_frames(&self) -> usize {
        self.capacity_frames
    }

    /// 当前可读帧数。
    pub fn available_frames(&self) -> usize {
        let write = self.write_frame.load(Ordering::Acquire);
        let read = self.read_frame.load(Ordering::Acquire);
        write.saturating_sub(read).min(self.capacity_frames)
    }

    /// 写入交错样本。返回真正写进去的帧数；写不下的部分记入 `dropped_frames`。
    pub fn push(&self, samples: &[f32]) -> usize {
        let channels = self.channels;
        let requested = samples.len() / channels;
        if requested == 0 {
            return 0;
        }

        let write = self.write_frame.load(Ordering::Relaxed);
        let read = self.read_frame.load(Ordering::Acquire);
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
            if self.pushed_frames.load(Ordering::Relaxed) >= self.capacity_frames as u64 {
                self.late_dropped_frames
                    .fetch_add(missing, Ordering::Relaxed);
            }
        }
        frames
    }

    /// 读出交错样本填满 `out`（按帧对齐）。读不满的部分补静音，缺的帧记入
    /// `underrun_frames`。返回真正的帧数。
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
        for sample in out.iter_mut().skip(frames * channels) {
            *sample = 0.0;
        }

        self.read_frame.store(read + frames, Ordering::Release);
        if frames < requested {
            let missing = (requested - frames) as u64;
            self.underrun_frames.fetch_add(missing, Ordering::Relaxed);
            if self.pulled_frames.load(Ordering::Relaxed) >= self.capacity_frames as u64 {
                self.late_underrun_frames
                    .fetch_add(missing, Ordering::Relaxed);
            }
        }
        frames
    }

    /// 累计丢弃帧数（缓冲写满）。
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// 累计欠载帧数（缓冲读空）。
    pub fn underrun_frames(&self) -> u64 {
        self.underrun_frames.load(Ordering::Relaxed)
    }

    /// 稳态运行期（环被填满过之后）的丢帧数。
    pub fn late_dropped_frames(&self) -> u64 {
        self.late_dropped_frames.load(Ordering::Relaxed)
    }

    /// 稳态运行期的欠载帧数。
    pub fn late_underrun_frames(&self) -> u64 {
        self.late_underrun_frames.load(Ordering::Relaxed)
    }

    /// 清空缓冲（重建播放流时用，避免放出旧内容）。
    pub fn clear(&self) {
        let write = self.write_frame.load(Ordering::Acquire);
        self.read_frame.store(write, Ordering::Release);
    }
}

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
