// SPDX-License-Identifier: AGPL-3.0-or-later
//! PipeWire 音频图：进程内虚拟 sink + 指向真实设备的播放流。
//!
//! 形状（ADR-0010 / ADR-0011）：
//!
//! ```text
//! 应用 → [采集流 media.class=Audio/Sink] → Ring → [播放流 Stream/Output/Audio] → 真实 sink
//! ```
//!
//! 两条流跑在同一个 data-loop 线程里，所以不需要任何跨线程同步；`Ring` 只为
//! 「播放侧比采集侧走得更快」留余量，并按帧记账丢弃/欠载。
//!
//! M1 的简化（见 `docs/decisions.md`）：两端固定协商 48 kHz / 2ch / f32，其它采样率
//! 交给 PipeWire 的 graph 转换器处理。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use voxficere_dsp::{CommandQueue, Processor};

use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use spa::pod::Pod;

use crate::ring::Ring;
use crate::{
    AudioIoError, DEFAULT_QUANTUM, DeviceInfo, StreamStats, VIRTUAL_SINK_DESCRIPTION,
    VIRTUAL_SINK_NAME,
};

/// 图的协商采样率。
pub const GRAPH_RATE: u32 = 48_000;

/// 图的协商声道数。
pub const GRAPH_CHANNELS: usize = 2;

/// 播放流的节点名（不出现在可选设备列表里，只用于调试）。
pub const OUTPUT_STREAM_NAME: &str = "voxficere-out";

/// 环形缓冲容量（帧）。48 kHz 下约 170 ms，足够吸收调度抖动。
const RING_CAPACITY_FRAMES: usize = 8_192;

/// 建图的选项。
#[derive(Debug, Clone, Default)]
pub struct GraphOptions {
    /// 目标真实 sink 的 `node.name`；`None` 表示跟随系统默认（由 WirePlumber 决定）。
    pub target_sink: Option<String>,
    /// 请求的 quantum，`None` 用 [`DEFAULT_QUANTUM`]。
    pub quantum: Option<u32>,
    /// 上次接管前的系统默认输出（崩溃恢复用）：当前默认值已经指向我们时用它兜底。
    pub previous_default: Option<String>,
    /// 引擎往音频线程下达参数的无锁队列；`None` 表示不透传命令（纯直通图）。
    pub commands: Option<Arc<CommandQueue>>,
}

impl GraphOptions {
    /// 取实际使用的 quantum（M1 只做诊断输出，不写进图）。
    pub fn quantum(&self) -> u32 {
        self.quantum.unwrap_or(DEFAULT_QUANTUM)
    }
}

/// 采集回调的私有状态。
struct CaptureData {
    shared: Rc<Shared>,
    scratch: Vec<f32>,
}

/// 播放回调的私有状态。
struct PlaybackData {
    shared: Rc<Shared>,
    scratch: Vec<f32>,
    /// 音频线程独享的处理流水（EQ + Play）。
    processor: Processor,
}

/// 一条播放流及其监听器。
///
/// 字段顺序有意义：`listener` 必须先于 `stream` 析构，否则会在已销毁的 proxy 上摘 hook。
struct PlaybackHandle {
    #[allow(dead_code)]
    listener: pw::stream::StreamListener<PlaybackData>,
    stream: pw::stream::StreamRc,
}

/// 默认设备的元数据监听（同样 `listener` 先于 `metadata` 析构）。
pub(crate) struct DefaultMetadataWatch {
    #[allow(dead_code)]
    listener: pw::metadata::MetadataListener,
    #[allow(dead_code)]
    metadata: pw::metadata::Metadata,
}

/// 图内共享状态（只在 data-loop 线程里被访问）。
struct Shared {
    core: pw::core::CoreRc,
    registry: pw::registry::RegistryRc,
    ring: Ring,
    playback: RefCell<Option<PlaybackHandle>>,
    /// 当前目标 sink 名；`None` 表示跟随系统默认。
    target: RefCell<Option<String>>,
    /// 系统默认 sink 名（来自 metadata，可能为空）。
    default_sink: RefCell<Option<String>>,
    /// 已知的真实 sink，按名字排序。
    devices: RefCell<Vec<DeviceInfo>>,
    /// global id → 节点名，用于判断「消失的是不是我们正在用的那个」。
    node_names: RefCell<HashMap<u32, String>>,
    /// global id → `object.serial`。WirePlumber 的 `target.object` 只认这个数，
    /// 不认节点名（见 ADR-0018/0034）。
    node_serials: RefCell<HashMap<u32, u32>>,
    /// 本次播放流是不是交给 session manager 路由（`target.object` 路径）。
    /// 是的话就不再自己建 link，免得两条链重复。
    session_routed: Cell<bool>,
    metadata: RefCell<Option<DefaultMetadataWatch>>,
    /// 采集到的帧数（单调递增，控制侧用它算「有没有流」）。
    captured_frames: AtomicU64,
    /// 播放出去的帧数。
    played_frames: AtomicU64,
    /// 播放流重建次数（诊断用）。
    rebuilds: AtomicU64,
    /// 最近一次建流/重建失败的原因。
    last_error: RefCell<Option<String>>,
    /// 两条流共用的 node.group：让 WirePlumber 把它们当成一个调度组。
    group: String,
    /// 两条流共用的 node.link-group：保证彼此之间建立持久连接。
    link_group: String,
    /// 播放流的 node id（连上之后才知道）。
    playback_node: Cell<u32>,
    /// registry 里的 port：id → 归属节点/方向/名字。
    ports: RefCell<HashMap<u32, PortEntry>>,
    /// 引擎 → 音频线程的参数队列。
    commands: Option<Arc<CommandQueue>>,
    /// 我们自己建立的 link，必须持有，否则会被回收。
    links: RefCell<Vec<pw::link::Link>>,
    /// 已经连好的 (播放节点, 目标节点) 对，避免重复拆建。
    wired: RefCell<Option<(u32, u32)>>,
    /// 接管前的系统默认输出，退出时还原。
    previous_default: RefCell<Option<String>>,
    /// 崩溃恢复从状态文件带进来的旧默认值。
    known_previous: RefCell<Option<String>>,
    /// 是否由我们改过 `default.audio.sink`。
    owns_default: Cell<bool>,
}

/// registry 里一个 port 的要点。
#[derive(Debug, Clone)]
struct PortEntry {
    node: u32,
    /// `true` = 输入端（sink 的 playback_*），`false` = 输出端。
    is_input: bool,
    name: String,
}

/// 建好的音频图。持有它并调用 [`AudioGraph::run`]。
pub struct AudioGraph {
    mainloop: pw::main_loop::MainLoopRc,
    _context: pw::context::ContextRc,
    _capture: pw::stream::StreamRc,
    _capture_listener: pw::stream::StreamListener<CaptureData>,
    _registry_listener: pw::registry::Listener,
    shared: Rc<Shared>,
    last_captured: Cell<u64>,
    rate: u32,
    channels: usize,
}

impl std::fmt::Debug for AudioGraph {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AudioGraph")
            .field("devices", &self.shared.devices.borrow().len())
            .field("rate", &self.rate)
            .field("channels", &self.channels)
            .finish_non_exhaustive()
    }
}

impl AudioGraph {
    /// 建立音频图。返回后虚拟 sink 已可被应用选用，调用 [`Self::run`] 开始跑。
    pub fn new(options: GraphOptions) -> Result<Self, AudioIoError> {
        pw::init();

        let mainloop = pw::main_loop::MainLoopRc::new(None)
            .map_err(|error| AudioIoError::Graph(error.to_string()))?;
        let context = pw::context::ContextRc::new(&mainloop, None)
            .map_err(|error| AudioIoError::Graph(error.to_string()))?;
        let core = context
            .connect_rc(None)
            .map_err(|error| AudioIoError::Unavailable(error.to_string()))?;
        let registry = core
            .get_registry_rc()
            .map_err(|error| AudioIoError::Graph(error.to_string()))?;

        let shared = Rc::new(Shared {
            core: core.clone(),
            registry: registry.clone(),
            ring: Ring::new(RING_CAPACITY_FRAMES, GRAPH_CHANNELS),
            playback: RefCell::new(None),
            target: RefCell::new(options.target_sink.clone()),
            default_sink: RefCell::new(None),
            devices: RefCell::new(Vec::new()),
            node_names: RefCell::new(HashMap::new()),
            node_serials: RefCell::new(HashMap::new()),
            session_routed: Cell::new(false),
            metadata: RefCell::new(None),
            captured_frames: AtomicU64::new(0),
            played_frames: AtomicU64::new(0),
            rebuilds: AtomicU64::new(0),
            last_error: RefCell::new(None),
            group: format!("voxficere-{}", std::process::id()),
            link_group: format!("voxficere-link-{}", std::process::id()),
            playback_node: Cell::new(0),
            ports: RefCell::new(HashMap::new()),
            links: RefCell::new(Vec::new()),
            wired: RefCell::new(None),
            previous_default: RefCell::new(None),
            known_previous: RefCell::new(options.previous_default.clone()),
            owns_default: Cell::new(false),
            commands: options.commands.clone(),
        });

        let registry_listener = {
            let shared_global = shared.clone();
            let shared_remove = shared.clone();
            registry
                .add_listener_local()
                .global(move |global| on_global(&shared_global, global))
                .global_remove(move |id| on_global_remove(&shared_remove, id))
                .register()
        };

        // 采集流：对应用来说就是一个输出设备。
        let (capture, capture_listener) = build_capture(&core, &shared)?;

        let graph = Self {
            mainloop,
            _context: context,
            _capture: capture,
            _capture_listener: capture_listener,
            _registry_listener: registry_listener,
            shared,
            last_captured: Cell::new(0),
            rate: GRAPH_RATE,
            channels: GRAPH_CHANNELS,
        };

        // 等一小会儿让 registry 把现有节点报上来，这样指定设备时能按 node id 直连，
        // 同时也等 `default.audio.sink` 元数据到达（接管默认输出要用它记住原设备）。
        graph.linger(std::time::Duration::from_millis(200));
        // 接管系统默认输出，否则客户端不会把流送进虚拟 sink。
        adopt_default(&graph.shared);
        // 播放流：真正出声的那一条。
        rebuild_playback(&graph.shared);
        if graph.shared.playback.borrow().is_none() {
            if let Some(error) = graph.shared.last_error.borrow().clone() {
                return Err(AudioIoError::Graph(format!("建立播放流失败: {error}")));
            }
            return Err(AudioIoError::Graph("建立播放流失败".to_owned()));
        }
        Ok(graph)
    }

    /// 空转主循环一段时间，让 registry / metadata 事件到齐。
    fn linger(&self, duration: std::time::Duration) {
        let loop_ = self.mainloop.loop_();
        let deadline = std::time::Instant::now() + duration;
        while std::time::Instant::now() < deadline {
            loop_.iterate(std::time::Duration::from_millis(20));
        }
    }

    /// 跑主循环，阻塞到 [`Self::quit`] 或进程结束。
    pub fn run(&self) {
        self.mainloop.run();
    }

    /// 跑主循环直到 `deadline`（`None` 表示一直跑），或收到 SIGINT / SIGTERM。
    ///
    /// 用 `Loop::iterate` 而不是 `MainLoop::run`，是为了每隔一小段时间能自己看一眼
    /// 截止时间；信号源在函数内创建，返回前析构，因此不必把它存进 `AudioGraph`
    /// （那会变成自引用）。
    pub fn run_until(&self, deadline: Option<std::time::Instant>) {
        self.run_until_with(deadline, || true);
    }

    /// 同 [`Self::run_until`]，但每个 tick 调一次 `on_tick`；
    /// 返回 `false` 时提前退出（控制面收到 `app.quit` 用）。
    pub fn run_until_with(
        &self,
        deadline: Option<std::time::Instant>,
        mut on_tick: impl FnMut() -> bool,
    ) {
        let loop_ = self.mainloop.loop_();
        let stopped = Rc::new(Cell::new(false));

        let on_interrupt = stopped.clone();
        let _sigint = loop_.add_signal_local(pw::loop_::Signal::SIGINT, move || {
            on_interrupt.set(true);
        });
        let on_terminate = stopped.clone();
        let _sigterm = loop_.add_signal_local(pw::loop_::Signal::SIGTERM, move || {
            on_terminate.set(true);
        });

        let tick = std::time::Duration::from_millis(50);
        while !stopped.get() {
            if !on_tick() {
                break;
            }
            // 元数据可能比 registry 晚到，没接管成功就继续重试。
            if !self.shared.owns_default.get() {
                adopt_default(&self.shared);
            }
            if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                break;
            }
            loop_.iterate(tick);
        }
        release_default(&self.shared);
        // 把还原元数据的请求真正发出去再退出，否则进程先没了。
        let flush_until = std::time::Instant::now() + std::time::Duration::from_millis(150);
        while std::time::Instant::now() < flush_until {
            loop_.iterate(std::time::Duration::from_millis(20));
        }
    }

    /// 退出主循环。
    pub fn quit(&self) {
        release_default(&self.shared);
        self.mainloop.quit();
    }

    /// 当前真实 sink 列表（`is_default` 已标记）。
    pub fn devices(&self) -> Vec<DeviceInfo> {
        self.shared.devices.borrow().clone()
    }

    /// 系统默认 sink 名。
    pub fn default_sink(&self) -> Option<String> {
        self.shared.default_sink.borrow().clone()
    }

    /// 接管前的系统默认输出（供崩溃恢复写进状态文件）。
    pub fn previous_default(&self) -> Option<String> {
        self.shared.previous_default.borrow().clone()
    }

    /// 运行中把渲染目标换到另一台设备（`None` = 跟随系统默认）。
    ///
    /// 换目标要重建播放流：`target.object` 只在建流时生效，且新设备可能需要
    /// session manager 把它从 suspended 唤醒。
    pub fn set_output_target(&self, target: Option<String>) {
        if self.shared.target.borrow().as_deref() == target.as_deref() {
            return;
        }
        self.shared.target.replace(target);
        rebuild_playback(&self.shared);
        if self.shared.playback.borrow().is_none()
            && let Some(error) = self.shared.last_error.borrow().clone()
        {
            eprintln!("voxficere: 切换输出设备失败：{error}");
        }
    }

    /// 当前目标 sink 名（`None` = 跟随系统默认）。
    pub fn target_sink(&self) -> Option<String> {
        self.shared.target.borrow().clone()
    }

    /// 运行统计。
    pub fn stats(&self) -> StreamStats {
        let captured = self.shared.captured_frames.load(Ordering::Relaxed);
        let previous = self.last_captured.replace(captured);
        let active_streams = u32::from(captured > previous);
        let latency_ms = self.shared.ring.available_frames() as f32 / self.rate as f32 * 1_000.0;
        let xruns = self.shared.ring.dropped_frames() + self.shared.ring.underrun_frames();
        StreamStats {
            active_streams,
            latency_ms,
            xruns,
        }
    }

    /// 采到的总帧数（诊断用）。
    pub fn captured_frames(&self) -> u64 {
        self.shared.captured_frames.load(Ordering::Relaxed)
    }

    /// 因环形缓冲满而被丢弃的帧数（诊断用）。
    pub fn dropped_frames(&self) -> u64 {
        self.shared.ring.dropped_frames()
    }

    /// 因环形缓冲空而补静音的次数（诊断用）。
    pub fn underruns(&self) -> u64 {
        self.shared.ring.underrun_frames()
    }

    /// 稳态期的丢帧数（诊断用）。
    pub fn late_dropped_frames(&self) -> u64 {
        self.shared.ring.late_dropped_frames()
    }

    /// 稳态期的欠载帧数（诊断用）。
    pub fn late_underruns(&self) -> u64 {
        self.shared.ring.late_underrun_frames()
    }

    /// 播出的总帧数（诊断用）。
    pub fn played_frames(&self) -> u64 {
        self.shared.played_frames.load(Ordering::Relaxed)
    }

    /// 播放流重建次数（诊断用）。
    /// 运行中把渲染目标换到另一台设备（`None` = 跟随系统默认）。
    pub fn rebuilds(&self) -> u64 {
        self.shared.rebuilds.load(Ordering::Relaxed)
    }

    /// 最近一次失败原因（诊断用）。
    pub fn last_error(&self) -> Option<String> {
        self.shared.last_error.borrow().clone()
    }

    /// 协商采样率。
    pub const fn rate(&self) -> u32 {
        self.rate
    }

    /// 协商声道数。
    pub const fn channels(&self) -> usize {
        self.channels
    }
}

/// 处理注册表里的新 global：记录真实 sink，并挂上默认设备元数据监听。
fn on_global(shared: &Rc<Shared>, global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>) {
    if global.type_.to_str().ends_with("Metadata") {
        attach_default_metadata(shared, global);
        return;
    }

    if global.type_.to_str() == "PipeWire:Interface:Port" {
        record_port(shared, global);
        return;
    }

    let Some(class) = global
        .props
        .and_then(|properties| properties.get("media.class"))
    else {
        return;
    };
    if class == "Stream/Output/Audio" {
        // 我们自己的播放流：记下 node id，后面要按端口建链路。
        if let Some(name) = global
            .props
            .and_then(|properties| properties.get("node.name"))
        {
            shared
                .node_names
                .borrow_mut()
                .insert(global.id, name.to_owned());
        }
        maybe_wire(shared);
        return;
    }
    if class != "Audio/Sink" {
        return;
    }

    let Some(name) = global
        .props
        .and_then(|properties| properties.get("node.name"))
    else {
        return;
    };
    // 我们的虚拟 sink 不是「可选的真实设备」。
    if name == VIRTUAL_SINK_NAME {
        return;
    }
    let description = global
        .props
        .and_then(|properties| properties.get("node.description"))
        .unwrap_or(name)
        .to_owned();
    let name = name.to_owned();

    shared
        .node_names
        .borrow_mut()
        .insert(global.id, name.clone());
    if let Some(serial) = global
        .props
        .and_then(|properties| properties.get("object.serial"))
        .and_then(|value| value.parse::<u32>().ok())
    {
        shared.node_serials.borrow_mut().insert(global.id, serial);
    }

    let is_default = shared.default_sink.borrow().as_deref() == Some(name.as_str());
    let mut devices = shared.devices.borrow_mut();
    if let Some(existing) = devices.iter_mut().find(|device| device.name == name) {
        existing.description = description;
        existing.is_default = is_default;
    } else {
        devices.push(DeviceInfo {
            name,
            description,
            is_default,
        });
        devices.sort_by(|left, right| left.name.cmp(&right.name));
    }
}

/// 处理消失的 global：如果消失的是当前目标 sink，就回落到系统默认并重建播放流。
fn record_port(
    shared: &Rc<Shared>,
    global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>,
) {
    let props = global.props;
    let Some(node) = props
        .and_then(|properties| properties.get("node.id"))
        .and_then(|value| value.parse::<u32>().ok())
    else {
        return;
    };
    let is_input = props.and_then(|properties| properties.get("port.direction")) == Some("in");
    let name = props
        .and_then(|properties| properties.get("port.name"))
        .unwrap_or_default()
        .to_owned();

    shared.ports.borrow_mut().insert(
        global.id,
        PortEntry {
            node,
            is_input,
            name,
        },
    );
    maybe_wire(shared);
}

fn on_global_remove(shared: &Rc<Shared>, id: u32) {
    let Some(name) = shared.node_names.borrow_mut().remove(&id) else {
        return;
    };
    shared
        .devices
        .borrow_mut()
        .retain(|device| device.name != name);

    if shared.target.borrow().as_deref() == Some(name.as_str()) {
        // 设备没了：清掉显式选择，让 WirePlumber 把我们接到新的默认设备上。
        shared.target.replace(None);
        rebuild_playback(shared);
    }
}

/// 绑定 `default.audio.sink` 元数据，跟踪系统默认设备。
fn attach_default_metadata(
    shared: &Rc<Shared>,
    global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>,
) {
    if global
        .props
        .and_then(|properties| properties.get("metadata.name"))
        != Some("default")
    {
        return;
    }
    if shared.metadata.borrow().is_some() {
        return;
    }
    let Ok(metadata) = shared.registry.bind::<pw::metadata::Metadata, _>(global) else {
        return;
    };

    let shared_property = shared.clone();
    let listener = metadata
        .add_listener_local()
        .property(move |_subject, key, _type, value| {
            if key == Some("default.audio.sink") {
                let parsed = value.and_then(crate::scan::parse_sink_name);
                shared_property.default_sink.replace(parsed.clone());
                for device in shared_property.devices.borrow_mut().iter_mut() {
                    device.is_default = parsed.as_deref() == Some(device.name.as_str());
                }
                // 用户在系统里换了默认设备：新流会被直接送到那个设备，绕过我们。
                // 所以记下它当新的渲染目标，再把默认输出抢回来。
                follow_default_change(&shared_property, parsed);
            }
            0
        })
        .register();

    shared
        .metadata
        .replace(Some(DefaultMetadataWatch { listener, metadata }));
}

/// 系统默认设备被换掉时，跟着换渲染目标并重新接管默认输出。
fn follow_default_change(shared: &Rc<Shared>, parsed: Option<String>) {
    if !shared.owns_default.get() {
        return;
    }
    let Some(name) = parsed else {
        return;
    };
    if name == VIRTUAL_SINK_NAME {
        // 我们自己写进去的回显，忽略。
        return;
    }
    shared.known_previous.replace(Some(name.clone()));
    shared.previous_default.replace(Some(name));
    shared.target.replace(None);
    shared.wired.replace(None);
    rebuild_playback(shared);
    adopt_default(shared);
}

/// 把系统默认输出临时指向虚拟 sink。
///
/// 不接管默认输出的话，客户端会直接把流接到真实设备上（本机 WirePlumber 连
/// `target.object` 都不看，见 docs/decisions.md 的 ADR-0018），虚拟 sink 就永远收不到流。
fn adopt_default(shared: &Rc<Shared>) {
    let previous = shared
        .default_sink
        .borrow()
        .clone()
        .filter(|name| name != VIRTUAL_SINK_NAME)
        .or_else(|| shared.known_previous.borrow().clone());
    // 还没拿到当前默认设备（元数据比 registry 晚到），下一个 tick 再试。
    let Some(previous) = previous else {
        return;
    };
    {
        let slot = shared.metadata.borrow();
        let Some(watch) = slot.as_ref() else {
            return;
        };
        watch.metadata.set_property(
            0,
            "default.audio.sink",
            Some("Spa:String:JSON"),
            Some(&format!(r#"{{"name":"{VIRTUAL_SINK_NAME}"}}"#)),
        );
    }
    shared.previous_default.replace(Some(previous));
    shared.owns_default.set(true);
}

/// 把系统默认输出还原成接管前的设备。
fn release_default(shared: &Rc<Shared>) {
    if !shared.owns_default.get() {
        return;
    }
    let previous = shared.previous_default.borrow().clone();
    if let Some(previous) = previous {
        let slot = shared.metadata.borrow();
        if let Some(watch) = slot.as_ref() {
            watch.metadata.set_property(
                0,
                "default.audio.sink",
                Some("Spa:String:JSON"),
                Some(&format!(r#"{{"name":"{previous}"}}"#)),
            );
        }
    }
    shared.owns_default.set(false);
}

/// 重建播放流（设备消失时回落到默认设备）。
fn rebuild_playback(shared: &Rc<Shared>) {
    let target = shared.target.borrow().clone();
    for link in std::mem::take(&mut *shared.links.borrow_mut()) {
        let _ = shared.core.destroy_object(link);
    }
    shared.wired.replace(None);
    shared.session_routed.set(false);
    shared.playback_node.set(0);

    // 旧播放流的 global_remove 可能还没到，先清掉它的节点名与端口，
    // 否则会拿着已销毁的 node id 去建链路（链路建出来立刻 Unlinked）。
    let stale: Vec<u32> = shared
        .node_names
        .borrow()
        .iter()
        .filter(|(_, name)| *name == OUTPUT_STREAM_NAME)
        .map(|(id, _)| *id)
        .collect();
    {
        let mut names = shared.node_names.borrow_mut();
        for id in &stale {
            names.remove(id);
        }
    }
    if !stale.is_empty() {
        shared
            .ports
            .borrow_mut()
            .retain(|_, port| !stale.contains(&port.node));
    }

    match build_playback(&shared.core, shared, target) {
        Ok(handle) => {
            shared.ring.clear();
            shared.playback.replace(Some(handle));
            shared.rebuilds.fetch_add(1, Ordering::Relaxed);
            shared.last_error.replace(None);
        }
        Err(error) => {
            shared.last_error.replace(Some(error.to_string()));
        }
    }
}

/// 构造格式参数：固定 48 kHz / 2ch / f32 交错。
fn format_params() -> Result<Vec<u8>, AudioIoError> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(GRAPH_RATE);
    info.set_channels(GRAPH_CHANNELS as u32);
    let mut position = [0_u32; 64];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);

    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .map_err(|error| AudioIoError::Graph(format!("序列化格式参数失败: {error}")))?
    .0
    .into_inner();
    Ok(bytes)
}

/// 建采集流（虚拟 sink）。
fn build_capture(
    core: &pw::core::CoreRc,
    shared: &Rc<Shared>,
) -> Result<
    (
        pw::stream::StreamRc,
        pw::stream::StreamListener<CaptureData>,
    ),
    AudioIoError,
> {
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Music",
        *pw::keys::MEDIA_CLASS => "Audio/Sink",
        *pw::keys::NODE_NAME => VIRTUAL_SINK_NAME,
        *pw::keys::NODE_DESCRIPTION => VIRTUAL_SINK_DESCRIPTION,
        *pw::keys::NODE_VIRTUAL => "true",
    };
    // 这几条是 pw-loopback 的做法：没有它们，节点不会被分配 driver，端口也不会出现，
    // 其它客户端就无法把流接到这个虚拟 sink 上。
    props.insert(*pw::keys::NODE_GROUP, shared.group.clone());
    props.insert(*pw::keys::NODE_LINK_GROUP, shared.link_group.clone());
    props.insert(*pw::keys::NODE_WANT_DRIVER, "true");
    // 没有客户端往虚拟 sink 写数据时，PipeWire 会把这条采集流挂起（Paused），
    // 于是它不再触发播放流 → 硬件那边欠载，一停一启就是「咔」一声（板载模拟
    // 输出尤其明显，USB 音频接口往往无所谓）。让采集流常驻处理，静音时也照样
    // 产出零样本，播放流就一直有节拍，硬件链路不会反复中断。
    props.insert("node.always-process", "true");
    props.insert("node.pause-on-idle", "false");
    let stream = pw::stream::StreamRc::new(core.clone(), VIRTUAL_SINK_NAME, props)
        .map_err(|error| AudioIoError::Graph(error.to_string()))?;

    let data = CaptureData {
        shared: shared.clone(),
        scratch: vec![0.0; RING_CAPACITY_FRAMES * GRAPH_CHANNELS],
    };
    let listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(|_, _, old, new| log_state("capture", old, new))
        .process(|stream, data| data.process(stream))
        .register()
        .map_err(|error| AudioIoError::Graph(error.to_string()))?;

    let bytes = format_params()?;
    let mut params = [
        Pod::from_bytes(&bytes).ok_or_else(|| AudioIoError::Graph("格式参数无效".to_owned()))?
    ];
    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )
        .map_err(|error| AudioIoError::Graph(format!("连接采集流失败: {error}")))?;

    Ok((stream, listener))
}

/// 按节点名找 global id（设备列表来自 registry 回调）。
fn lookup_node_id(shared: &Shared, name: &str) -> Option<u32> {
    shared
        .node_names
        .borrow()
        .iter()
        .find_map(|(id, node_name)| (node_name == name).then_some(*id))
}

/// 播放流应该渲染到哪个真实 sink。
///
/// 显式选择优先；否则用接管前的系统默认；再不然就是当前默认（还没接管时）。
fn render_target(shared: &Shared) -> Option<String> {
    if let Some(target) = shared.target.borrow().clone() {
        return Some(target);
    }
    if let Some(previous) = shared.previous_default.borrow().clone() {
        return Some(previous);
    }
    shared
        .default_sink
        .borrow()
        .clone()
        .filter(|name| name != VIRTUAL_SINK_NAME)
}

/// 我们自己的播放流节点 id。
///
/// `stream.node_id()` 在 connect 之后可能还是 `PW_ID_ANY`（服务端还没分配），所以
/// 拿不到时从 registry 里按 `node.name` 反查。
fn our_playback_node(shared: &Shared) -> u32 {
    // 播放流自己报上来的 node id 最可靠（重建时已被清 0，旧流回调也随句柄一起释放）。
    let cached = shared.playback_node.get();
    if cached != 0 && cached != u32::MAX {
        let known = shared
            .node_names
            .borrow()
            .get(&cached)
            .is_some_and(|name| name == OUTPUT_STREAM_NAME);
        if known {
            return cached;
        }
    }
    // 服务端还没把 id 回填时，从 registry 按 node.name 反查，优先取已经有端口的那个。
    let candidates: Vec<u32> = shared
        .node_names
        .borrow()
        .iter()
        .filter(|(_, name)| *name == OUTPUT_STREAM_NAME)
        .map(|(id, _)| *id)
        .collect();
    let has_ports = |id: u32| shared.ports.borrow().values().any(|port| port.node == id);
    let chosen = candidates
        .iter()
        .copied()
        .filter(|id| has_ports(*id))
        .max()
        .or_else(|| candidates.iter().copied().max())
        .unwrap_or(0);
    if chosen != 0 {
        shared.playback_node.set(chosen);
    }
    chosen
}

/// 取某个节点在指定方向上的端口 id，按 FL/FR 排好（找不到就按名字取前两个）。
fn pick_ports(shared: &Shared, node: u32, is_input: bool) -> Option<Vec<u32>> {
    let ports = shared.ports.borrow();
    let mut found: Vec<(String, u32)> = ports
        .iter()
        .filter(|(_, entry)| entry.node == node && entry.is_input == is_input)
        .map(|(id, entry)| (entry.name.clone(), *id))
        .collect();
    if found.is_empty() {
        return None;
    }
    found.sort_by(|left, right| left.0.cmp(&right.0));

    let mut ordered = Vec::with_capacity(GRAPH_CHANNELS);
    for suffix in ["FL", "FR"] {
        if let Some((_, id)) = found.iter().find(|(name, _)| name.ends_with(suffix)) {
            ordered.push(*id);
        }
    }
    if ordered.is_empty() {
        ordered.extend(found.iter().take(GRAPH_CHANNELS).map(|(_, id)| *id));
    }
    ordered.truncate(GRAPH_CHANNELS);
    Some(ordered)
}

/// 按当前目标把播放流接到目标 sink 上。
///
/// 不走 session manager 的 `target.object`：本机（Deepin 25 / WirePlumber 0.5）会忽略它，
/// 把流一律接到默认设备（`pw-cat --target` 也一样）。改用 `link-factory` 直接建链路，
/// 结果确定，也不依赖用户的 WirePlumber 配置。
fn maybe_wire(shared: &Rc<Shared>) {
    if shared.session_routed.get() {
        // 交给 session manager 了：它会建链，也会把目标节点唤醒。
        return;
    }
    let target = render_target(shared);
    let target_id = target
        .as_deref()
        .and_then(|name| lookup_node_id(shared, name));
    let our_node = our_playback_node(shared);

    let desired = match (target_id, our_node) {
        (Some(target_id), our_node) if our_node != 0 => Some((our_node, target_id)),
        _ => None,
    };

    if *shared.wired.borrow() == desired {
        return;
    }
    let Some((our_node, target_id)) = desired else {
        return;
    };

    let (Some(outputs), Some(inputs)) = (
        pick_ports(shared, our_node, false),
        pick_ports(shared, target_id, true),
    ) else {
        // 端口还没到齐，等下一次 registry 事件再试。
        return;
    };
    if outputs.len() < GRAPH_CHANNELS || inputs.len() < GRAPH_CHANNELS {
        // 只到了一条端口就先不接：一次性接齐两个声道，避免单声道。
        return;
    }

    for link in std::mem::take(&mut *shared.links.borrow_mut()) {
        let _ = shared.core.destroy_object(link);
    }

    let mut created = Vec::with_capacity(outputs.len().min(inputs.len()));
    for (output, input) in outputs.into_iter().zip(inputs) {
        let mut props = properties! {
            "link.passive" => "false",
            "object.linger" => "true",
        };
        props.insert("link.output.port", output.to_string());
        props.insert("link.input.port", input.to_string());
        match shared
            .core
            .create_object::<pw::link::Link>("link-factory", &props)
        {
            Ok(link) => created.push(link),
            Err(error) => {
                shared
                    .last_error
                    .replace(Some(format!("建立链路失败: {error}")));
            }
        }
    }
    shared.links.replace(created);
    shared.wired.replace(Some((our_node, target_id)));
}

/// 建播放流（真正出声的那一条）。
fn build_playback(
    core: &pw::core::CoreRc,
    shared: &Rc<Shared>,
    target: Option<String>,
) -> Result<PlaybackHandle, AudioIoError> {
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => "Music",
        *pw::keys::MEDIA_CLASS => "Stream/Output/Audio",
        *pw::keys::NODE_NAME => OUTPUT_STREAM_NAME,
    };
    // 路由方式一（首选）：把 `target.object` 设成目标节点的 `object.serial`，
    // 让 WirePlumber 建链。它能顺手把空闲的硬件 sink 唤醒——自己建 link 时
    // 节点仍 suspended、端口还不存在，链路就建不起来（板载声卡上听不到声、
    // 或者接上后周期性卡顿，就是这个原因）。
    let target_id = target
        .as_ref()
        .and_then(|name| lookup_node_id(shared, name));
    let target_serial = target_id.and_then(|id| shared.node_serials.borrow().get(&id).copied());
    if std::env::var_os("VOXFICERE_ROUTE_DEBUG").is_some() {
        eprintln!(
            "DBG route target={:?} id={:?} serial={:?} default={:?}",
            target,
            target_id,
            target_serial,
            shared.default_sink.borrow()
        );
    }
    if let Some(serial) = target_serial {
        props.insert(*pw::keys::TARGET_OBJECT, serial.to_string());
        // 没有这一条，WirePlumber 的 allow-moving-streams 会在默认设备变化时
        // 把这个流搬到新的默认设备上（默认设备正是我们自己的虚拟 sink →
        // 自环、实际不出声）。实测 `target.object` + `node.dont-move` 的流会
        // 一直停在目标设备上，即使系统默认输出被反复改。
        props.insert("node.dont-move", "true");
        shared.session_routed.set(true);
    }

    props.insert(*pw::keys::NODE_TRIGGER, "true");
    let stream = pw::stream::StreamRc::new(core.clone(), OUTPUT_STREAM_NAME, props)
        .map_err(|error| AudioIoError::Graph(error.to_string()))?;

    // 路由方式二（兜底）：目标序列号拿不到时按 node id 连接，再由 `maybe_wire`
    // 自己建链路。代价是拿不到 session manager 的节点唤醒逻辑。
    let connect_id = if shared.session_routed.get() {
        None
    } else {
        target_id
    };

    let data = PlaybackData {
        shared: shared.clone(),
        scratch: vec![0.0; RING_CAPACITY_FRAMES * GRAPH_CHANNELS],
        processor: Processor::new(GRAPH_RATE as f32),
    };
    let listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(|stream, data, old, new| {
            // 连上之后 node_id 才是真的，这里拿到的是权威值。
            let node_id = stream.node_id();
            if node_id != 0 && node_id != u32::MAX {
                data.shared.playback_node.set(node_id);
                maybe_wire(&data.shared);
            }
            log_state("playback", old, new);
        })
        .process(|stream, data| data.process(stream))
        .register()
        .map_err(|error| AudioIoError::Graph(error.to_string()))?;

    let bytes = format_params()?;
    let mut params = [
        Pod::from_bytes(&bytes).ok_or_else(|| AudioIoError::Graph("格式参数无效".to_owned()))?
    ];
    stream
        .connect(
            spa::utils::Direction::Output,
            connect_id,
            playback_flags(shared.session_routed.get()),
            &mut params,
        )
        .map_err(|error| AudioIoError::Graph(format!("连接播放流失败: {error}")))?;

    let node_id = stream.node_id();
    if node_id != 0 && node_id != u32::MAX {
        shared.playback_node.set(node_id);
    }
    maybe_wire(shared);

    Ok(PlaybackHandle { listener, stream })
}

/// 有明确目标时不要 `AUTOCONNECT`：否则 session manager 会把流重新接到默认设备，
/// 把我们刚指定的路由覆盖掉。没有目标时才交给 session manager 挑默认设备。
fn playback_flags(session_routed: bool) -> pw::stream::StreamFlags {
    // TRIGGER：播放流只在采集流推进后由我们显式驱动，保证两端的节拍一致；
    // 去掉它播放流会自己跑在硬件时钟上，环缓冲长期见底（实测 19 万样本欠载）。
    let base = pw::stream::StreamFlags::MAP_BUFFERS
        | pw::stream::StreamFlags::RT_PROCESS
        | pw::stream::StreamFlags::TRIGGER;
    if session_routed {
        // 有了 `target.object`，让 session manager 连到那台设备；这不会成环，
        // 因为目标是真实 sink，不是我们自己的虚拟 sink。
        base | pw::stream::StreamFlags::AUTOCONNECT
    } else {
        // 兜底路径不自动连：系统默认输出此刻是虚拟 sink，自动连过去就成环了。
        base
    }
}

/// 只记异常状态变化，避免刷屏（这不是 RT 路径，但保持无副作用）。
fn log_state(which: &str, old: pw::stream::StreamState, new: pw::stream::StreamState) {
    if old == new {
        return;
    }
    if matches!(
        new,
        pw::stream::StreamState::Error(_) | pw::stream::StreamState::Paused
    ) {
        eprintln!("voxficere: {which} 流状态 {old:?} -> {new:?}");
    }
}

impl CaptureData {
    fn process(&mut self, stream: &pw::stream::Stream) {
        let Some(mut buffer) = stream.dequeue_buffer() else {
            return;
        };
        let channels = self.shared.ring.channels();
        let frame_bytes = channels * std::mem::size_of::<f32>();

        let datas = buffer.datas_mut();
        let Some(data) = datas.first_mut() else {
            return;
        };
        let frames = data.chunk().size() as usize / frame_bytes;
        if frames == 0 || frames * channels > self.scratch.len() {
            return;
        }
        let Some(raw) = data.data() else {
            return;
        };

        let samples = &mut self.scratch[..frames * channels];
        for (index, sample) in samples.iter_mut().enumerate() {
            let start = index * 4;
            let Ok(bytes) = raw[start..start + 4].try_into() else {
                return;
            };
            *sample = f32::from_le_bytes(bytes);
        }

        let pushed = self.shared.ring.push(samples);
        self.shared
            .captured_frames
            .fetch_add(pushed as u64, Ordering::Relaxed);

        // 立刻驱动播放侧，把图的两端扣在同一个周期里。
        if let Some(playback) = self.shared.playback.borrow().as_ref() {
            let _ = playback.stream.trigger_process();
        }
    }
}

impl PlaybackData {
    fn process(&mut self, stream: &pw::stream::Stream) {
        let Some(mut buffer) = stream.dequeue_buffer() else {
            return;
        };
        let channels = self.shared.ring.channels();
        let frame_bytes = channels * std::mem::size_of::<f32>();

        let datas = buffer.datas_mut();
        let Some(data) = datas.first_mut() else {
            return;
        };

        // 播放侧的 `size` 是图这一周期**要**的字节数，`data()` 给的是缓冲区上限。
        // 两者在硬件周期小于缓冲区时并不相等（HDA 常是 8192 的缓冲、1024 的周期），
        // 按上限填会让一个周期多送出几倍样本，表现为爆音。
        let requested = data.chunk().size() as usize;
        let frames = {
            let Some(raw) = data.data() else {
                return;
            };
            let frames = if requested >= frame_bytes {
                requested / frame_bytes
            } else {
                raw.len() / frame_bytes
            }
            .min(raw.len() / frame_bytes)
            .min(self.scratch.len() / channels);
            let samples = &mut self.scratch[..frames * channels];
            let played = self.shared.ring.pull(samples);

            // 先把控制侧攒下的命令全部吃掉，再把音频送进流水。
            if let Some(commands) = self.shared.commands.as_ref() {
                while let Some(command) = commands.pop() {
                    let _ = self.processor.apply(command);
                }
            }
            let _ = self.processor.process(samples, frames, channels);

            for (index, sample) in samples.iter().enumerate() {
                let start = index * 4;
                raw[start..start + 4].copy_from_slice(&sample.to_le_bytes());
            }
            self.shared
                .played_frames
                .fetch_add(played as u64, Ordering::Relaxed);
            frames
        };

        let chunk = data.chunk_mut();
        *chunk.offset_mut() = 0;
        *chunk.stride_mut() = frame_bytes as i32;
        *chunk.size_mut() = (frames * frame_bytes) as u32;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn default_options_use_default_quantum() {
        let options = GraphOptions::default();
        assert_eq!(options.quantum(), DEFAULT_QUANTUM);
        assert!(options.target_sink.is_none());
        let options = GraphOptions {
            target_sink: Some("alsa_output.x".to_owned()),
            quantum: Some(128),
            ..GraphOptions::default()
        };
        assert_eq!(options.quantum(), 128);
    }

    #[test]
    fn format_params_serialize_to_a_format_pod() {
        let bytes = format_params().unwrap();
        assert!(!bytes.is_empty());
        let pod = Pod::from_bytes(&bytes).unwrap();
        assert_eq!(pod.type_(), spa::utils::SpaTypes::Object);
    }
}
