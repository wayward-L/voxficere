// SPDX-License-Identifier: AGPL-3.0-or-later
//! 音频 IO 层：PipeWire 图。
//!
//! 职责边界：这一层把「系统里有哪些输出设备」「声音怎么从虚拟设备流到硬件」两件事
//! 包成 [`AudioGraph`]（长驻的图）与 [`SinkEnumerator`]（一次性枚举）；上层
//! （`crates/engine`、`apps/voxficere`）只跟这两个入口打交道，不直接依赖 `pipewire`
//! crate，也就不必关心 PipeWire 的 `Rc` 类型只能留在 data-loop 线程这件事。
//!
//! M1 落地（见 `docs/architecture.md`）：一个 `media.class=Audio/Sink` 的捕获节点
//! 装出虚拟输出设备，配一条 `Stream/Output/Audio` 播放流指向用户选定的真实 sink，
//! 两条流在同一个 data-loop 线程里串联。
//!
//! 中间隔一个 [`Ring`] 吸收调度抖动。注意 Ring 不是「跨线程队列」——两条流同线程，
//! 不存在数据竞争；它真正的作用是解耦「采集侧被应用写入的节奏」与「播放侧硬件
//! quantum 的节奏」，并在两侧速率不匹配时按帧记账丢弃/欠载。
//!
//! 模块分工：
//!
//! - [`graph`]：长驻的 PipeWire 图（虚拟 sink、播放流、默认输出接管）；
//! - [`ring`]：RT 安全的环形缓冲，音频回调里零锁、零分配；
//! - [`scan`]：一次性同步设备扫描，只在启动与 CLI 查询时调用；
//! - [`restore`]：崩溃后把 `default.audio.sink` 还原回真实设备。
//!
//! 线程模型：[`AudioGraph`] 内含 `Rc`，是 `!Send` 的；`apps/voxficere` 因此把整个图
//! 放在一个专用线程里创建并运行，跨线程只传 [`DeviceInfo`] / [`StreamStats`] 这类
//! 纯数据快照。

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
///
/// 它同时出现在三个地方，改名等于改对外协议：
///
/// - 采集流的 `node.name`（应用设备列表里显示的就是这个名字）；
/// - 写进 `default.audio.sink` 的 JSON 值（[`graph`] 的 `adopt_default`）；
/// - 设备枚举的过滤条件（`graph.rs` / `scan.rs` 都用它排除我们自己）。
pub const VIRTUAL_SINK_NAME: &str = "voxficere";

/// 虚拟节点对人类可读的描述（`node.description`，设备选择器里的标题）。
pub const VIRTUAL_SINK_DESCRIPTION: &str = "voxficere";

/// 默认 quantum（帧数）。48 kHz 下约 5.33 ms，配合两条 link 目标延迟 10–20 ms。
///
/// 注意：M1 里这个值目前只用于诊断（[`GraphOptions::quantum`] 的默认值），**没有**
/// 写进 PipeWire 的图——实际 quantum 由真实设备的 driver 决定，我们只是 follower。
pub const DEFAULT_QUANTUM: u32 = 256;

/// 「低延迟模式」用的 quantum（蓝牙等场景）。
///
/// 目前只被单元测试 `quantum_is_consistent` 引用，尚未接到图上；保留它是为了让
/// 「低延迟模式」有一个单一数值来源，避免 UI/配置各写一份 128。
pub const LOW_LATENCY_QUANTUM: u32 = 128;

/// 一个可选的输出设备（真实 sink）。
///
/// 这是跨线程传递的「纯数据快照」：由 `pipewire` 回调在 data-loop 线程里构造，
/// 经 `engine.set_devices` 交给控制面。`Clone + Eq` 是为了让 UI/CLI 能方便地比较
/// 前后两份列表是否变化。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// PipeWire `node.name`，持久化与命令通道都用它。
    ///
    /// 例如 `alsa_output.pci-0000_00_1f.3.analog-stereo`。它是跨重启稳定的标识
    /// （`object.serial` 每次会话都可能变），因此配置里的 `output_device`、
    /// `device.select` 命令、`state.toml` 里的 `previous_default` 全部存这个名字。
    pub name: String,
    /// 人类可读描述（`node.description`），仅用于 UI 展示，不参与匹配。
    pub description: String,
    /// 是否是系统默认 sink。
    ///
    /// 由 registry 回调按最新的 `default.audio.sink` 元数据打标；元数据可能比设备
    /// 列表晚到，所以新设备刚出现时这里可能短暂为 `false`。
    pub is_default: bool,
}

/// 虚拟 sink 的运行统计，对应命令 `stream.status`。
///
/// 这些值由音频线程用原子变量更新、控制面按需读取，都是「自上次读取以来」或
/// 「累计」的近似快照，不保证跨字段严格同一时刻。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StreamStats {
    /// 当前有多少条应用流挂在我们的虚拟 sink 上。
    ///
    /// 实现上只可能是 **0 或 1**（`graph.rs` 的 `stats()`）：它比较的是两次调用间
    /// `captured_frames` 有没有增长，也就是「上一统计周期内有没有音频真的经过我们」。
    /// 不做精确的流计数是因为那要跟踪每条 link 的生命周期，而产品只需要知道
    /// 「有没有被绕过」（见 [`Self::is_bypassed`]）。
    pub active_streams: u32,
    /// 端到端延迟估计（毫秒）。
    ///
    /// 实现上等于环形缓冲里积压的音频时长（`available_frames / rate`），也就是
    /// 端到端延迟的**下界**：不含 PipeWire graph 与硬件的缓冲。用来判断「延迟是不是
    /// 已经涨到不正常」，不是精确测量值。
    pub latency_ms: f32,
    /// 累计 xrun 次数。
    ///
    /// 注意单位：实际是**帧数**（`dropped_frames + underrun_frames`），不是事件数。
    /// 一次欠载事件可能一次补几百帧，所以这个数字会比「卡了几次」大得多。
    pub xruns: u64,
}

impl StreamStats {
    /// 有没有音频真的经过我们（用户可能直接选了真实 sink）。
    ///
    /// 这是 ADR-0010 的语义：不阻止用户绕过，但 UI 要明确提示。注意默认构造值
    /// （`active_streams == 0`）也算「绕过」，所以刚启动、还没有应用播放时是正常的。
    pub const fn is_bypassed(&self) -> bool {
        self.active_streams == 0
    }
}

/// 枚举系统里的真实输出设备。
///
/// 为什么单独抽一层 trait：设备枚举是**一次性的同步 roundtrip**（见 [`scan`]），
/// 生命周期与长驻的 [`AudioGraph`] 完全不同。上层只需要「给我一份列表」这一行为，
/// 不应该被迫持有整张图；把这层抽象出来，设备列表查询（启动早期、CLI）就不必
/// 建图，也不必接管系统默认输出。
///
/// 当前唯一实现是 [`PipewireSinks`]；trait 同时把「怎么枚举」与「枚举出什么」分开，
/// 将来加测试替身或别的后端不用改调用方。
pub trait SinkEnumerator {
    /// 列出全部 sink（已排除我们的虚拟 sink，按 `name` 排序）。
    fn list(&self) -> Result<Vec<DeviceInfo>, AudioIoError>;

    /// 系统默认 sink 的名字。
    fn default_sink(&self) -> Result<Option<String>, AudioIoError>;
}

/// 基于 PipeWire 的设备枚举器。
///
/// 无状态、`Copy`：每次调用都新起一次临时 main-loop 做 roundtrip，用完即弃。
/// 调用频率低（启动、CLI、设备切换后的刷新），不值得为它维护长驻监听。
#[derive(Debug, Default, Clone, Copy)]
pub struct PipewireSinks;

impl SinkEnumerator for PipewireSinks {
    fn list(&self) -> Result<Vec<DeviceInfo>, AudioIoError> {
        scan::list_devices()
    }

    /// 默认 sink 从列表里挑：`scan` 已经把 `default.audio.sink` 元数据合并进
    /// `is_default` 标记，这里再查一次默认值只会多一轮同步扫描。
    fn default_sink(&self) -> Result<Option<String>, AudioIoError> {
        Ok(scan::list_devices()?
            .into_iter()
            .find(|device| device.is_default)
            .map(|device| device.name))
    }
}

/// IO 层错误。
///
/// 边界处（`apps/voxficere`）用 `anyhow` 包装；库内部只用这个枚举，避免把
/// PipeWire 的错误类型泄漏到上层。`String` 载荷是 libpipewire 的错误文本，
/// 不是结构化错误——这一层没有能力把它细分，保留原文更利于排障。
#[derive(Debug, Error)]
pub enum AudioIoError {
    /// PipeWire 不可用（未安装、版本过低、会话不存在）。
    ///
    /// 主要来自 `context.connect_rc`：没有会话总线/守护进程，或 `XDG_RUNTIME_DIR`
    /// 不对。启动路径据此提示用户先检查 PipeWire。
    #[error("PipeWire 不可用: {0}")]
    Unavailable(String),
    /// 图构建失败（创建流、连接流、序列化格式参数等）。
    #[error("构建音频图失败: {0}")]
    Graph(String),
    /// 选定的设备不见了。
    ///
    /// 预留给「用 `target_sink` 指定了一个已不存在的设备」的场景；当前实现更常见
    /// 的做法是回落到系统默认（`graph.rs` 的 `on_global_remove`），而不是报这个错。
    #[error("输出设备 {0} 不存在")]
    DeviceMissing(String),
    /// 版本不满足（要求 PipeWire ≥ 1.0）。
    ///
    /// 与 `DeviceMissing` 一样是**预留**的语义化错误：ADR-0016 要求 PipeWire < 1.0
    /// 拒绝启动，将来在 `AudioGraph::new` 里加版本探测时用它报告，而不是塞进
    /// `Unavailable` 的字符串里。
    #[error("PipeWire 版本过低: {found}（要求 ≥ {required}）")]
    VersionTooOld {
        /// 实际版本。
        found: String,
        /// 要求版本。
        required: &'static str,
    },
}

/// `StreamStats` / quantum 常量的纯逻辑测试：不连 PipeWire，验证「无流即旁路」
/// 与低延迟 quantum 的约束（小于默认值、2 的幂——后者用编译期断言锁死）。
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
