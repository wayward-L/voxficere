// SPDX-License-Identifier: AGPL-3.0-or-later
//! 音频 IO 层：PipeWire 图。
//!
//! M1 落地（见 `docs/architecture.md`）：一个 `media.class=Audio/Sink` 的捕获节点
//! 装出虚拟输出设备，配一条 `Stream/Output/Audio` 播放流指向用户选定的真实 sink，
//! 两条流在同一个 data-loop 线程里串联。
//!
//! 中间隔一个 [`Ring`] 吸收调度抖动。

mod graph;
mod restore;
mod ring;
mod scan;

use thiserror::Error;

pub use graph::{AudioGraph, GRAPH_CHANNELS, GRAPH_RATE, GraphOptions, OUTPUT_STREAM_NAME};
pub use restore::restore_default_sink;
pub use ring::Ring;
pub use scan::{list_devices, parse_sink_name};

/// 虚拟输出设备在 PipeWire 里的节点名（应用看到的设备名也是它）。
pub const VIRTUAL_SINK_NAME: &str = "voxficere";

/// 虚拟节点对人类可读的描述。
pub const VIRTUAL_SINK_DESCRIPTION: &str = "voxficere";

/// 默认 quantum（帧数）。48 kHz 下约 5.33 ms，配合两条 link 目标延迟 10–20 ms。
pub const DEFAULT_QUANTUM: u32 = 256;

/// 「低延迟模式」用的 quantum（蓝牙等场景）。
pub const LOW_LATENCY_QUANTUM: u32 = 128;

/// 一个可选的输出设备（真实 sink）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// PipeWire `node.name`，持久化与命令通道都用它。
    pub name: String,
    /// 人类可读描述。
    pub description: String,
    /// 是否是系统默认 sink。
    pub is_default: bool,
}

/// 虚拟 sink 的运行统计，对应命令 `stream.status`。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StreamStats {
    /// 当前有多少条应用流挂在我们的虚拟 sink 上。
    pub active_streams: u32,
    /// 端到端延迟估计（毫秒）。
    pub latency_ms: f32,
    /// 累计 xrun 次数。
    pub xruns: u64,
}

impl StreamStats {
    /// 有没有音频真的经过我们（用户可能直接选了真实 sink）。
    pub const fn is_bypassed(&self) -> bool {
        self.active_streams == 0
    }
}

/// 枚举系统里的真实输出设备。
pub trait SinkEnumerator {
    /// 列出全部 sink。
    fn list(&self) -> Result<Vec<DeviceInfo>, AudioIoError>;

    /// 系统默认 sink 的名字。
    fn default_sink(&self) -> Result<Option<String>, AudioIoError>;
}

/// 基于 PipeWire 的设备枚举器。
#[derive(Debug, Default, Clone, Copy)]
pub struct PipewireSinks;

impl SinkEnumerator for PipewireSinks {
    fn list(&self) -> Result<Vec<DeviceInfo>, AudioIoError> {
        scan::list_devices()
    }

    fn default_sink(&self) -> Result<Option<String>, AudioIoError> {
        Ok(scan::list_devices()?
            .into_iter()
            .find(|device| device.is_default)
            .map(|device| device.name))
    }
}

/// IO 层错误。
#[derive(Debug, Error)]
pub enum AudioIoError {
    /// PipeWire 不可用（未安装、版本过低、会话不存在）。
    #[error("PipeWire 不可用: {0}")]
    Unavailable(String),
    /// 图构建失败。
    #[error("构建音频图失败: {0}")]
    Graph(String),
    /// 选定的设备不见了。
    #[error("输出设备 {0} 不存在")]
    DeviceMissing(String),
    /// 版本不满足（要求 PipeWire ≥ 1.0）。
    #[error("PipeWire 版本过低: {found}（要求 ≥ {required}）")]
    VersionTooOld {
        /// 实际版本。
        found: String,
        /// 要求版本。
        required: &'static str,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_when_no_streams() {
        assert!(StreamStats::default().is_bypassed());
        let stats = StreamStats {
            active_streams: 2,
            ..Default::default()
        };
        assert!(!stats.is_bypassed());
    }

    #[test]
    fn quantum_is_consistent() {
        // 低延迟模式必须真的更低；用 const 块让它在编译期就成立。
        const { assert!(LOW_LATENCY_QUANTUM < DEFAULT_QUANTUM) };
        // 2 的幂，才能被 PipeWire 的 quantum 约束整除。
        assert!(DEFAULT_QUANTUM.is_power_of_two());
        assert!(LOW_LATENCY_QUANTUM.is_power_of_two());
    }
}
