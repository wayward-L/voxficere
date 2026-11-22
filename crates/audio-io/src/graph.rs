// SPDX-License-Identifier: AGPL-3.0-or-later
//! PipeWire 音频图：进程内虚拟 sink + 指向真实设备的播放流。
//!
//! 形状（ADR-0010 / ADR-0011）：
//!
//! ```text
//! 应用 → [采集流 media.class=Audio/Sink] → Ring → [播放流 Stream/Output/Audio] → 真实 sink
//! ```
//!
//! 两条流跑在同一个 data-loop 线程里，所以不需要任何跨线程同步（[`Shared`] 用
//! `Rc`/`Cell`/`RefCell` 而不是 `Arc`/`Mutex`）；串联点就是 [`Shared::ring`]，
//! `Ring` 只为「播放侧比采集侧走得更快」留余量，并按帧记账丢弃/欠载。
//!
//! 三个关键路由决策（改动前务必先读 ADR-0018 / ADR-0019 / ADR-0034）：
//!
//! 1. **接管系统默认输出**（[`adopt_default`]）：本机 WirePlumber 0.5 的
//!    `find-defined-target.lua` 只按 `object.serial` 匹配 `target.object`，不认
//!    `pw-cat --target <名字>`，也不认 `pw_stream_connect(Some(id))`；只靠 per-app
//!    选择，流永远到不了虚拟 sink。只能把 `default.audio.sink` 临时写成
//!    `voxficere`，退出时再写回。这是全局状态修改，因此必须有 state.toml 兜底
//!    （ADR-0020，见 `apps/voxficere` 的 `record_running_state`）。
//! 2. **播放流首选 `target.object = <object.serial>` + `node.dont-move`**，交给
//!    WirePlumber 建链：只有它能顺手把空闲（suspended）的真实 sink 唤醒，而节点
//!    suspended 时端口根本不存在，自己建 link 会失败（板载声卡上表现为没声音或
//!    周期性卡顿）。`node.dont-move` 则防止默认设备变化（默认值正是我们的虚拟
//!    sink）时流被搬成自环。
//! 3. **拿不到 serial 时退回 link-factory 手工建链**（[`maybe_wire`]）：不依赖
//!    WirePlumber 行为，代价是唤不醒 suspended 的硬件。2 与 3 互斥：`session_routed`
//!    为真表示已经交给 session manager 路由，`maybe_wire` 直接返回，免得建出两条
//!    并行链路；每次重建播放流都会先清掉 `session_routed`。
//!
//! M1 的简化（见 `docs/decisions.md`）：两端固定协商 48 kHz / 2ch / f32，其它采样率
//! 交给 PipeWire 的 graph 转换器处理。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use voxficere_dsp::{CommandQueue, Processor, SpectrumBands};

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
///
/// 固定 48 kHz，两种流都按这个格式协商；其它采样率的应用由 PipeWire 的 graph
/// 转换器重采样到 48 kHz。M1 不做自适应采样率（ADR-0010）。
pub const GRAPH_RATE: u32 = 48_000;

/// 图的协商声道数（交错 f32）。
///
/// 固定立体声：虚拟 sink 对应用暴露 FL/FR，播放流也只建 FL/FR 两条链路（见
/// [`pick_ports`]）；多声道应用会被 PipeWire 下混。
pub const GRAPH_CHANNELS: usize = 2;

/// 播放流的节点名（不出现在可选设备列表里，只用于调试）。
///
/// [`our_playback_node`] 也靠这个名字在 registry 里反查自己的节点；重建播放流时
/// 必须先清掉旧节点名，否则会拿着已销毁的 node id 去建链路。
pub const OUTPUT_STREAM_NAME: &str = "voxficere-out";

/// 环形缓冲容量（帧）。48 kHz 下约 170 ms，足够吸收调度抖动。
///
/// 同时也是两个回调 `scratch` 缓冲的尺寸上限：回调里不允许分配，所以按最大
/// quantum 预留（见 [`RING_CAPACITY_FRAMES`] 的两处使用）。
const RING_CAPACITY_FRAMES: usize = 8_192;

/// 建图的选项。
#[derive(Debug, Clone, Default)]
pub struct GraphOptions {
    /// 目标真实 sink 的 `node.name`；`None` 表示跟随系统默认（由 WirePlumber 决定）。
    pub target_sink: Option<String>,
    /// 请求的 quantum，`None` 用 [`DEFAULT_QUANTUM`]。
    ///
    /// M1 只做诊断输出，没有写进图：真实 quantum 由硬件 driver 决定。
    pub quantum: Option<u32>,
    /// 上次接管前的系统默认输出（崩溃恢复用）：当前默认值已经指向我们时用它兜底。
    ///
    /// 来自 `state.toml`（`apps/voxficere` 启动时读）。为什么需要兜底：恢复启动时
    /// `default.audio.sink` 可能已经是我们自己（上次崩溃没写回），这时读不到「真正的
    /// 原设备」，只能用状态文件里记的那个。
    pub previous_default: Option<String>,
    /// 引擎往音频线程下达参数的无锁队列；`None` 表示不透传命令（纯直通图）。
    pub commands: Option<Arc<CommandQueue>>,
}

impl GraphOptions {
    /// 取实际使用的 quantum（M1 只做诊断输出，不写进图）。
    ///
    /// 之所以保留这个访问器而不是让调用方自己 `unwrap_or`：默认值将来若接到图上，
    /// 只需要改这一处。
    pub fn quantum(&self) -> u32 {
        self.quantum.unwrap_or(DEFAULT_QUANTUM)
    }
}

/// 采集回调的私有状态（`add_local_listener_with_user_data` 持有的那一份）。
///
/// 一次分配、终身复用：`scratch` 在 [`AudioGraph::new`] 建图时按环容量分配，
/// 回调里只切切片、不做任何分配（RT 规则）。
struct CaptureData {
    shared: Rc<Shared>,
    /// 回调里把 PipeWire 的原始字节解成 f32 的中转缓冲。
    ///
    /// 之所以要中转而不是就地处理：`raw` 是 `&[u8]`，得先转成 `&[f32]` 才能喂给
    /// [`Ring::push`]；预分配 + 拷贝换来的是零分配。
    scratch: Vec<f32>,
}

/// 播放回调的私有状态。
struct PlaybackData {
    shared: Rc<Shared>,
    /// 从环里拉出来、准备送进处理器的交错 f32 缓冲（预分配，回调内零分配）。
    scratch: Vec<f32>,
    /// 音频线程独享的处理流水（EQ + Play）。
    ///
    /// 放在 `PlaybackData` 里而不是 `Shared` 里，是因为它只被播放回调使用；
    /// 参数通过 [`GraphOptions::commands`]（无锁队列）从控制面传进来，每 quantum
    /// 取空一次，绝不跨线程共享处理器本身。
    processor: Processor,
}

/// 一条播放流及其监听器。
///
/// 字段顺序有意义：`listener` 必须先于 `stream` 析构，否则会在已销毁的 proxy 上摘 hook。
/// Rust 按声明顺序析构字段，所以这里不是风格问题——调换顺序会在重建播放流时
/// 触发 use-after-free 的风险（pipewire-rs 的监听器析构会访问 stream proxy）。
struct PlaybackHandle {
    #[allow(dead_code)]
    listener: pw::stream::StreamListener<PlaybackData>,
    stream: pw::stream::StreamRc,
}

/// 默认设备的元数据监听（同样 `listener` 先于 `metadata` 析构）。
///
/// 存进 [`Shared`] 只是为了延长生命周期：监听器一旦被 drop，`default.audio.sink`
/// 的变化我们就收不到了，`follow_default_change` 也就失效。
pub(crate) struct DefaultMetadataWatch {
    #[allow(dead_code)]
    listener: pw::metadata::MetadataListener,
    #[allow(dead_code)]
    metadata: pw::metadata::Metadata,
}

/// 图内共享状态（只在 data-loop 线程里被访问）。
///
/// 用 `Rc` + `Cell`/`RefCell` 而不是 `Arc` + `Mutex`：所有回调都在同一个 data-loop
/// 线程执行，不存在并发访问；而音频回调里加锁违反 RT 规则。跨线程只通过
/// `AtomicU64`（帧计数，给控制面读）与无锁 [`CommandQueue`] 交互。
struct Shared {
    core: pw::core::CoreRc,
    registry: pw::registry::RegistryRc,
    /// 两条流之间的样本缓冲。写者只有采集回调、读者只有播放回调。
    ring: Ring,
    /// 当前播放流句柄；`None` = 还没建好或建失败（见 `last_error`）。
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
    ///
    /// serial 来自节点属性，不是 global id：global id 每次会话重排，serial 至少
    /// 在同一会话内稳定，且是 WirePlumber 期望的匹配键。
    node_serials: RefCell<HashMap<u32, u32>>,
    /// 本次播放流是不是交给 session manager 路由（`target.object` 路径）。
    /// 是的话就不再自己建 link，免得两条链重复。
    ///
    /// 它和 `maybe_wire` 是互斥关系：为真时 `maybe_wire` 直接返回。每次
    /// `rebuild_playback` 都先清零，再根据能否拿到 serial 重新置位。
    session_routed: Cell<bool>,
    metadata: RefCell<Option<DefaultMetadataWatch>>,
    /// 采集到的帧数（单调递增，控制侧用它算「有没有流」）。
    captured_frames: AtomicU64,
    /// 播放出去的帧数（从环里真正拉出的帧，不含欠载补的静音）。
    played_frames: AtomicU64,
    /// 播放流重建次数（诊断用）。
    rebuilds: AtomicU64,
    /// 最近一次建流/重建失败的原因（成功重建后清空）。
    last_error: RefCell<Option<String>>,
    /// 两条流共用的 node.group：让 WirePlumber 把它们当成一个调度组。
    ///
    /// 带 pid 后缀保证同机多实例（测试/沙箱）不会抢同一个组。
    group: String,
    /// 两条流共用的 node.link-group：保证彼此之间建立持久连接。
    ///
    /// 与 `group` 分开：`node.group` 影响调度，`node.link-group` 影响 WirePlumber
    /// 的链路保持策略；pw-loopback 两个都设，我们照做。
    link_group: String,
    /// 播放流的 node id（连上之后才知道）。
    ///
    /// 初值 0、重建时清 0；`u32::MAX` 是 `PW_ID_ANY`，同样按「未知」处理
    /// （见 [`our_playback_node`]）。
    playback_node: Cell<u32>,
    /// registry 里的 port：id → 归属节点/方向/名字。
    ports: RefCell<HashMap<u32, PortEntry>>,
    /// 引擎 → 音频线程的参数队列（无锁；`None` = 纯直通图，不过参数）。
    commands: Option<Arc<CommandQueue>>,
    /// 音频线程 → 控制侧的十段频谱电平（无锁发布槽，和引擎共享同一个 `Arc`）。
    spectrum: Arc<SpectrumBands>,
    /// 我们自己建立的 link，必须持有，否则会被回收。
    ///
    /// pipewire-rs 的 proxy 在 drop 时会销毁对应对象；链路对象被回收后音频就断了。
    /// 重建前统一 `destroy_object` 再清空。
    links: RefCell<Vec<pw::link::Link>>,
    /// 已经连好的 (播放节点, 目标节点) 对，避免重复拆建。
    ///
    /// `maybe_wire` 每次 registry 事件都会被调用；靠这个记录判断「当前连接是否
    /// 已经是想要的那个」，避免每来一个 port 就把链路全拆了重建。
    wired: RefCell<Option<(u32, u32)>>,
    /// 接管前的系统默认输出，退出时还原。
    previous_default: RefCell<Option<String>>,
    /// 崩溃恢复从状态文件带进来的旧默认值。
    ///
    /// 当前 `default.audio.sink` 若已经指向我们自己（上次崩溃没写回），
    /// `default_sink` 读不出「真正的原设备」，只能用这个兜底。
    known_previous: RefCell<Option<String>>,
    /// 是否由我们改过 `default.audio.sink`。
    ///
    /// 退出时只有为真才写回，避免把用户自己改的值覆盖成我们记的旧值；
    /// `run_until_with` 也会在未接管成功时继续重试 `adopt_default`。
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
///
/// 生命周期约定：`new` 返回时虚拟 sink 已注册、默认输出已接管、播放流已连上；
/// 之后必须调用 [`Self::run`]/[`Self::run_until`]/[`Self::run_until_with`] 之一
/// 驱动 data-loop，否则不会有任何音频（`iterate`/`run` 只在 `run_*` 里被驱动）。
///
/// 结构上把「图」与「回调状态」分开：`AudioGraph` 持有所有 proxy 的所有权，
/// `Shared` 用 `Rc` 分发给各个回调。字段名以 `_` 开头的成员只被持有、不被直接
/// 访问，纯粹为延长生命周期（drop 顺序就是注销顺序，不能提前）。
pub struct AudioGraph {
    mainloop: pw::main_loop::MainLoopRc,
    /// PipeWire context。被 drop 会拆掉 mainloop 与所有 proxy，所以必须由图持有。
    _context: pw::context::ContextRc,
    /// 虚拟 sink（采集流）。drop 即注销设备，客户端会收到设备消失。
    _capture: pw::stream::StreamRc,
    _capture_listener: pw::stream::StreamListener<CaptureData>,
    _registry_listener: pw::registry::Listener,
    shared: Rc<Shared>,
    /// 十段频谱电平的控制侧句柄（与 `Shared` 里的是同一个 `Arc`）。
    ///
    /// 单独留一份是因为 `Shared` 只在 data-loop 线程可达，而控制线程（引擎）要
    /// 在任意时刻读最近一帧，不能经过 `Rc`。
    spectrum: Arc<SpectrumBands>,
    /// 上一次 `stats()` 看到的采集帧数，用来算帧增量。
    last_captured: Cell<u64>,
    rate: u32,
    channels: usize,
}

impl std::fmt::Debug for AudioGraph {
    /// 手写实现：`MainLoopRc`/`StreamRc` 等 proxy 虽然实现了 Debug，但输出极长；
    /// 这里只报「有几台设备、什么采样率/声道数」，日志与 panic 信息都可读。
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
    ///
    /// 顺序是有讲究的，`new` 里不能随意重排：
    /// 1. 建 mainloop/context/core/registry，挂 registry 监听；
    /// 2. 建采集流（虚拟 sink）——先让设备上线；
    /// 3. `linger(200ms)`：等现有节点与 `default.audio.sink` 元数据到齐，
    ///    这样接管默认输出时能记住「原设备」，而不是记到空值；
    /// 4. `adopt_default`：把系统默认输出改成我们；
    /// 5. `rebuild_playback`：建播放流（此时才知道要连的目标 serial）；
    /// 6. 播放流没建起来 → 返回错误，而不是继续跑（「没声音」比「静默假成功」好）。
    ///
    /// 错误只覆盖「建图失败」；运行期的播放流重建失败则只记 `last_error`
    /// 并继续重试（见 [`Self::run_until_with`] 与 `rebuild_playback`），
    /// 所以这里返回 `Err` 意味着调用方不该重试，而不是「设备暂时不在」。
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

        // 频谱发布槽在控制线程建好，再分别交给 `Shared`（音频线程写）与
        // `AudioGraph`（引擎读）。
        let spectrum = SpectrumBands::new();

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
            spectrum: spectrum.clone(),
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
            spectrum,
            last_captured: Cell::new(0),
            rate: GRAPH_RATE,
            channels: GRAPH_CHANNELS,
        };

        // 等一小会儿让 registry 把现有节点报上来，这样指定设备时能按 node id 直连，
        // 同时也等 `default.audio.sink` 元数据到达（接管默认输出要用它记住原设备）。
        // 200ms 是经验值：本地 PipeWire + WirePlumber 冷启动通常 50–100ms 报完；
        // 等不到也不会错，只是 `previous_default` 可能为空（有 state.toml 兜底）。
        graph.linger(std::time::Duration::from_millis(200));
        // 接管系统默认输出，否则客户端不会把流送进虚拟 sink。
        adopt_default(&graph.shared);
        // 播放流：真正出声的那一条。
        rebuild_playback(&graph.shared);
        if graph.shared.playback.borrow().is_none() {
            // 建流失败时 `last_error` 里有底层原因（PipeWire 错误文本），
            // 尽量把它带出去，比只报「失败」好排查。
            if let Some(error) = graph.shared.last_error.borrow().clone() {
                return Err(AudioIoError::Graph(format!("建立播放流失败: {error}")));
            }
            return Err(AudioIoError::Graph("建立播放流失败".to_owned()));
        }
        Ok(graph)
    }

    /// 空转主循环一段时间，让 registry / metadata 事件到齐。
    ///
    /// 用 `Loop::iterate(20ms)` 而不是 `run()`：`run()` 会阻塞到有人 `quit()`，
    /// 而这里只需要「把当前积压的事件处理掉再返回」。20ms 是主循环的单次等待
    /// 上限——事件来了会提前返回，所以实际耗时不一定是 20ms 的整数倍。
    fn linger(&self, duration: std::time::Duration) {
        let loop_ = self.mainloop.loop_();
        let deadline = std::time::Instant::now() + duration;
        while std::time::Instant::now() < deadline {
            loop_.iterate(std::time::Duration::from_millis(20));
        }
    }

    /// 跑主循环，阻塞到 [`Self::quit`] 或进程结束。
    ///
    /// 这是「最省事」的驱动方式：不处理 SIGINT/SIGTERM、不设截止时间。带控制面
    /// （`apps/voxficere`）的调用方应改用 [`Self::run_until_with`]，否则收到
    /// Ctrl-C 时不会走「还原默认输出」的清理路径。
    pub fn run(&self) {
        self.mainloop.run();
    }

    /// 跑主循环直到 `deadline`（`None` 表示一直跑），或收到 SIGINT / SIGTERM。
    ///
    /// 用 `Loop::iterate` 而不是 `MainLoop::run`，是为了每隔一小段时间能自己看一眼
    /// 截止时间并在信号到达时及时返回；信号源在函数内创建、返回前析构，因此不必
    /// 把它存进 `AudioGraph`（把 `Rc` 回调存进持有它的对象会构成自引用环）。
    ///
    /// 无论因何退出，都会 `release_default` 还原默认输出——这是运行时约定
    /// （见 AGENTS.md「运行时会接管系统默认输出」），退出路径不能漏。
    pub fn run_until(&self, deadline: Option<std::time::Instant>) {
        self.run_until_with(deadline, || true);
    }

    /// 同 [`Self::run_until`]，但每个 tick 调一次 `on_tick`；
    /// 返回 `false` 时提前退出（控制面收到 `app.quit` 用）。
    ///
    /// tick 的职责划分：`on_tick` 跑在 data-loop 线程上但不在音频回调里，
    /// 允许做「每 50ms 一次」的控制面同步（`apps/voxficere` 在这里刷新设备列表、
    /// 统计，并比对 `target_sink()` 后调 `set_output_target`）。
    ///
    /// 退出流程：先跳出循环 → `release_default` 写回默认输出 → 再 `iterate` 150ms
    /// 把 metadata 请求真正发出去。最后这段不能省：`release_default` 只是改了本地
    /// 元数据对象，PipeWire 需要一次 roundtrip 才会把变更发到服务端；进程先退出
    /// 的话，下次启动看到的默认输出可能仍是我们自己（正是 state.toml 要兜底的场景）。
    pub fn run_until_with(
        &self,
        deadline: Option<std::time::Instant>,
        mut on_tick: impl FnMut() -> bool,
    ) {
        let loop_ = self.mainloop.loop_();
        let stopped = Rc::new(Cell::new(false));

        // 信号处理器只置标志位，真正的退出在下一次循环判断时发生：PipeWire 的
        // 信号回调在 data-loop 里执行，不能在里面做重活（尤其不能碰 proxy）。
        let on_interrupt = stopped.clone();
        let _sigint = loop_.add_signal_local(pw::loop_::Signal::SIGINT, move || {
            on_interrupt.set(true);
        });
        let on_terminate = stopped.clone();
        let _sigterm = loop_.add_signal_local(pw::loop_::Signal::SIGTERM, move || {
            on_terminate.set(true);
        });

        // 50ms 是控制面刷新周期的折中：再短会空转烧 CPU，再长则设备热插拔/退出
        // 响应变钝。`iterate` 会在事件到来时提前返回，所以这是上限而不是固定延迟。
        let tick = std::time::Duration::from_millis(50);
        while !stopped.get() {
            if !on_tick() {
                break;
            }
            // 元数据可能比 registry 晚到（也不保证第一次就成功），没接管成功就继续重试。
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

    /// 退出主循环（可从别的线程/控制面调用）。
    ///
    /// 先还原默认输出再退：`quit` 可能是「最后一句」——例如 UI 直接调 pipewire 的
    /// quit 路径时不会再经过 `run_until_with` 的收尾。多次调用 `release_default`
    /// 是安全的（内部只在真正拥有默认输出时写回）。
    pub fn quit(&self) {
        release_default(&self.shared);
        self.mainloop.quit();
    }

    /// 当前真实 sink 列表（`is_default` 已标记）。
    ///
    /// 返回拷贝而不是引用：控制面在自己的线程上调用，不能把 `RefCell` 借到
    /// data-loop 线程之外。列表本身很小（几台设备），拷贝成本可忽略。
    pub fn devices(&self) -> Vec<DeviceInfo> {
        self.shared.devices.borrow().clone()
    }

    /// 系统默认 sink 名（来自 `default.audio.sink` 元数据）。
    ///
    /// `None` 有三种含义：元数据还没到、系统没有默认输出、或值解析失败
    /// （[`crate::scan::parse_sink_name`] 只认 `{"name":"..."}` 形态）。
    pub fn default_sink(&self) -> Option<String> {
        self.shared.default_sink.borrow().clone()
    }

    /// 接管前的系统默认输出（供崩溃恢复写进状态文件）。
    ///
    /// 只在 `adopt_default` 成功时写入；`known_previous` 是它「上次崩溃没写回」
    /// 时的兜底来源，不在这里暴露——调用方只需要「该还原到哪」。
    pub fn previous_default(&self) -> Option<String> {
        self.shared.previous_default.borrow().clone()
    }

    /// 运行中把渲染目标换到另一台设备（`None` = 跟随系统默认）。
    ///
    /// 换目标要重建播放流：`target.object` 只在建流时生效，且新设备可能需要
    /// session manager 把它从 suspended 唤醒（真实 sink 空闲时是挂起的，
    /// 端口甚至不存在——这正是不能预先建 link 的原因，见 ADR-0019）。
    ///
    /// 幂等：与当前 `target` 相同就直接返回，避免控制面每 50ms 比对一次时
    /// 反复拆建播放流（拆建本身会丢几十毫秒音频）。
    pub fn set_output_target(&self, target: Option<String>) {
        if self.shared.target.borrow().as_deref() == target.as_deref() {
            return;
        }
        self.shared.target.replace(target);
        rebuild_playback(&self.shared);
        // 重建失败不抛出：控制面调用点没有错误通道，保留旧流/空流继续跑，
        // 失败原因留给 `last_error()` 与日志。这里用 eprintln! 而不是日志库：
        // audio-io 不依赖日志设施，且这是低频诊断输出（不在音频线程里）。
        if self.shared.playback.borrow().is_none()
            && let Some(error) = self.shared.last_error.borrow().clone()
        {
            eprintln!("voxficere: 切换输出设备失败：{error}");
        }
    }

    /// 当前目标 sink 名（`None` = 跟随系统默认）。
    ///
    /// 这是「期望值」而不是「已连上的目标」：目标设备可能暂时不存在
    /// （此时播放流会退回默认设备），实际链路以 PipeWire 图里为准。
    pub fn target_sink(&self) -> Option<String> {
        self.shared.target.borrow().clone()
    }

    /// 运行统计（控制面周期性调用，例如 UI 的 4Hz 刷新）。
    ///
    /// 三个字段都不是「绝对值」，用之前先读 [`StreamStats`] 的字段文档：
    /// - `active_streams` 由「距上次调用的采集帧增量」推导，只可能是 0 或 1；
    /// - `latency_ms` 是环形缓冲当前占用换算的时间，是端到端延迟的**下界**
    ///   （不含 PipeWire 图里各节点的 quantum 缓冲）；
    /// - `xruns` 是累计值（帧），不是比率。
    ///
    /// `last_captured` 是 `Cell`：统计差值需要可变状态，但统计调用不改变图本身。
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

    /// 采到的总帧数（诊断用，单调递增，从建图起算）。
    pub fn captured_frames(&self) -> u64 {
        self.shared.captured_frames.load(Ordering::Relaxed)
    }

    /// 十段频谱电平的控制侧句柄（`engine.set_spectrum` 用它，`spectrum.get` 读）。
    ///
    /// 返回 `Arc` 的克隆而不是快照：调用方通常只在建图后取一次，之后由引擎
    /// 在命令里按需读。播放流重建会换掉 `Processor`，但发布槽还是同一个，
    /// 所以早期拿到的句柄不会失效（重建时槽位会被清零一次）。
    pub fn spectrum(&self) -> Arc<SpectrumBands> {
        self.spectrum.clone()
    }

    /// 因环形缓冲满而被丢弃的帧数（诊断用，累计）。
    pub fn dropped_frames(&self) -> u64 {
        self.shared.ring.dropped_frames()
    }

    /// 因环形缓冲空而补静音的帧数（诊断用，累计）。
    pub fn underruns(&self) -> u64 {
        self.shared.ring.underrun_frames()
    }

    /// 稳态期的丢帧帧数（诊断用）。
    ///
    /// 注意现状：`Ring` 的 `pushed_frames` 计数器目前从未自增，所以
    /// `late_dropped_frames` 条件恒假、这里永远返回 0。接口先留着，
    /// 等计数器补上后才是真正的「稳态丢帧」指标。
    pub fn late_dropped_frames(&self) -> u64 {
        self.shared.ring.late_dropped_frames()
    }

    /// 稳态期的欠载帧数（诊断用）。
    ///
    /// 同 [`Self::late_dropped_frames`]：`pulled_frames` 未自增，当前恒为 0。
    pub fn late_underruns(&self) -> u64 {
        self.shared.ring.late_underrun_frames()
    }

    /// 播出的总帧数（诊断用）。
    ///
    /// 只统计从环里真正拉出的帧，不含欠载时补的静音，因此它和
    /// `captured_frames` 的差值能反映「采集与播放的长期漂移」。
    pub fn played_frames(&self) -> u64 {
        self.shared.played_frames.load(Ordering::Relaxed)
    }

    /// 播放流重建次数（诊断用，只统计成功重建）。
    pub fn rebuilds(&self) -> u64 {
        self.shared.rebuilds.load(Ordering::Relaxed)
    }

    /// 最近一次失败原因（诊断用）。
    ///
    /// 成功重建后会被清空，所以 `Some` 表示「最后一次尝试失败了」而不是
    /// 「曾经失败过」。值来自 PipeWire 的错误文本，用于日志/UI 提示，不要
    /// 依赖其格式做判断。
    pub fn last_error(&self) -> Option<String> {
        self.shared.last_error.borrow().clone()
    }

    /// 图的采样率。
    ///
    /// 这是固定值（[`GRAPH_RATE`]）而不是运行时协商结果：建流时直接请求
    /// 48 kHz，PipeWire 连不上就建流失败，不做重采样协商。
    pub const fn rate(&self) -> u32 {
        self.rate
    }

    /// 图的声道数。
    ///
    /// 同样固定（[`GRAPH_CHANNELS`] = 2）；环、EQ 与 `DeviceInfo` 都按这个
    /// 声道数配置。
    pub const fn channels(&self) -> usize {
        self.channels
    }
}

/// 处理注册表里的新 global：记录真实 sink，并挂上默认设备元数据监听。
///
/// registry 事件是唯一的「世界状态」来源：设备列表、serial 映射、端口表全靠它
/// 增量维护。这里按 `type_`/`media.class` 分派，四类对象各有用途：
///
/// - `Metadata` → 绑 `default.audio.sink`（默认输出）；
/// - `Port` → 记录端口归属与方向，给 [`maybe_wire`] 判「能不能连」；
/// - `Stream/Output/Audio` 且 node.name 是我们 → 播放流上线，尝试建链；
/// - `Audio/Sink` 且不是虚拟 sink → 一台可选的真实输出设备。
///
/// 其余对象（source、client、device、link……）一律忽略。
fn on_global(shared: &Rc<Shared>, global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>) {
    if global.type_.to_str().ends_with("Metadata") {
        attach_default_metadata(shared, global);
        return;
    }

    // port 的 global 会先于/后于 node 到达，两边都调 `maybe_wire`：
    // 谁后到就由谁触发建链，避免依赖事件顺序。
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
        // 只认 `node.name == OUTPUT_STREAM_NAME`，别的客户端的播放流不碰。
        if let Some(name) = global
            .props
            .and_then(|properties| properties.get("node.name"))
        {
            shared
                .node_names
                .borrow_mut()
                .insert(global.id, name.to_owned());
        }
        // 这条流是否由 session manager 路由（`session_routed`）决定 maybe_wire
        // 是直接返回还是真的建链——两者互斥，见 `build_playback`。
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
    // `object.serial` 是 `target.object` 唯一认的键（ADR-0018）。缺失或解析
    // 失败就先不记，`build_playback` 会退回 link-factory 路径。
    if let Some(serial) = global
        .props
        .and_then(|properties| properties.get("object.serial"))
        .and_then(|value| value.parse::<u32>().ok())
    {
        shared.node_serials.borrow_mut().insert(global.id, serial);
    }

    // 设备可能被重复上报（属性变化/重连）：按 name 去重并就地更新，
    // 而不是 push 出两份。`is_default` 用当前元数据现算，避免依赖事件顺序。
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
        // 按名字排序：UI 的设备列表顺序必须稳定，不能随 registry 上报顺序抖动。
        devices.sort_by(|left, right| left.name.cmp(&right.name));
    }
}

/// 记录一个 port（id → 归属节点/方向/名字），并尝试建链。
///
/// 只存「能连的两端」需要的信息：`node.id` 是建 link 时用的，`port.direction`
/// 用来区分 sink 的 `playback_*`（in）与 `monitor_*`（out），`port.name`
/// 用来在 [`pick_ports`] 里按 FL/FR 匹配。多余的属性一概不记，省内存也省歧义。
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
    // `port.direction` 的取值是 "in"/"out"（SPA 枚举的字符串形式），不是布尔。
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

/// 处理消失的 global：如果消失的是当前目标 sink，就回落到系统默认并重建播放流。
///
/// 只处理「我们记录过的节点名」（`node_names` 里有）的消失；port 的消失不清表，
/// 因为链路拆掉后端口引用自然会失效，而且 `rebuild_playback` 会按 stale 节点
/// 名统一清理。`node_serials` 同样不在单点移除——它按 global id 存，id 不会复用，
/// 留着无害。
fn on_global_remove(shared: &Rc<Shared>, id: u32) {
    let Some(name) = shared.node_names.borrow_mut().remove(&id) else {
        return;
    };
    shared
        .devices
        .borrow_mut()
        .retain(|device| device.name != name);

    // 消失的是用户显式选中的目标设备：清掉选择（回到「跟随默认」）并重建。
    // 此时 session manager 通常会把新默认设备告诉我们，重建后自然接上。
    if shared.target.borrow().as_deref() == Some(name.as_str()) {
        // 设备没了：清掉显式选择，让 WirePlumber 把我们接到新的默认设备上。
        shared.target.replace(None);
        rebuild_playback(shared);
    }
}

/// 绑定 `default.audio.sink` 元数据，跟踪系统默认设备。
///
/// 会话里通常有多个 Metadata 对象（`default`、`settings`、客户端私有元数据），
/// 只有 `metadata.name == "default"` 那个承载 `default.audio.sink`。只绑一次
/// （`shared.metadata.is_some()` 判断），避免 registry 重复上报导致监听器叠加。
///
/// 回调里做三件事：更新 `default_sink`、重算设备列表的 `is_default`、把「用户
/// 在系统里换了默认设备」交给 [`follow_default_change`] 处理。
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
    // bind 失败就放弃默认设备跟踪（设备列表仍可用，只是 `is_default` 全 false）。
    // 不需要重试：metadata global 只会出现一次。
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
                // 只在 metadata 变化时重算 `is_default`，避免每个 registry 事件都
                // 全表扫一遍（设备列表很小，但没必要）。
                for device in shared_property.devices.borrow_mut().iter_mut() {
                    device.is_default = parsed.as_deref() == Some(device.name.as_str());
                }
                // 用户在系统里换了默认设备：新流会被直接送到那个设备，绕过我们。
                // 所以记下它当新的渲染目标，再把默认输出抢回来。
                follow_default_change(&shared_property, parsed);
            }
            // 返回 `0 = accepted`：所有 subject 都接受（subject 0 表示全局元数据）。
            0
        })
        .register();

    // 存起来维持生命周期；listener 先于 metadata 析构（字段顺序）。
    shared
        .metadata
        .replace(Some(DefaultMetadataWatch { listener, metadata }));
}

/// 系统默认设备被换掉时，跟着换渲染目标并重新接管默认输出。
///
/// 这是 [`adopt_default`] 的回声处理：我们自己写 `default.audio.sink` 也会触发
/// 这个回调（值等于虚拟 sink 名），那种情况直接忽略，否则会无限循环。
///
/// 真正「用户换了设备」时：新设备作为新的 `previous_default`（退出时要还原到它，
/// 而不是最初始的设备），清掉显式 target 与已建链路，重建播放流后再把默认输出
/// 抢回来——顺序不能反，`adopt_default` 依赖 `default_sink` 已经更新。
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
    // 两个字段一起更新：`known_previous` 供下次崩溃恢复兜底，`previous_default`
    // 供本次退出还原。
    shared.known_previous.replace(Some(name.clone()));
    shared.previous_default.replace(Some(name));
    // 清掉显式选择：新默认设备就是用户想要的输出，跟随它即可。
    shared.target.replace(None);
    shared.wired.replace(None);
    rebuild_playback(shared);
    adopt_default(shared);
}

/// 把系统默认输出临时指向虚拟 sink。
///
/// 不接管默认输出的话，客户端会直接把流接到真实设备上（本机 WirePlumber 连
/// `target.object` 都不看，见 docs/decisions.md 的 ADR-0018），虚拟 sink 就永远收不到流。
///
/// 选择「还原到哪个设备」的顺序：当前 `default_sink`（若它不是我们自己）→
/// `known_previous`（崩溃恢复从 state.toml 带进来）。两个都没有就说明元数据
/// 还没到，直接返回，由 `run_until_with` 的下一个 tick 再试——这是幂等操作，
/// 重试不会产生副作用。
///
/// 副作用：写 metadata 只是把请求排进 PipeWire 的队列，真正发到服务端需要主循环
/// 再跑几轮（`run_until_with` 退出时因此要额外 flush 150ms）。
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
        // `0` = 全局 subject；类型串必须是 `Spa:String:JSON`，值就是 SPA
        // json 对象。别用 `Spa:String`——WirePlumber 会解析失败并忽略。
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
///
/// 只在 `owns_default` 为真时动作：用户自己改过默认设备后我们就不再拥有它，
/// 退出时不能把用户的设置覆盖回旧值。写回请求同样是异步的，调用方（
/// `run_until_with`/`quit`）需要让主循环再跑一会儿才能保证送达。
///
/// 不在这里清 `previous_default`：崩溃恢复路径可能还要读它，且保留旧值对
/// 下次接管无害（`adopt_default` 会覆盖）。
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

/// 重建播放流（设备消失/切换目标/默认设备变化时都会走这里）。
///
/// 执行顺序不能变：
/// 1. 销毁旧链路（`destroy_object`）——不先拆，旧 link 会继续把播放流接到旧设备；
/// 2. 清 `wired`/`session_routed`/`playback_node` 与旧播放流的节点名/端口条目。
///    旧流的 `global_remove` 可能还没到，不清就会拿着已销毁的 node id 建链
///    （链路建出来立刻 Unlinked）；
/// 3. 建新播放流；
/// 4. 成功后清环形缓冲（丢弃旧目标下残留的样本，避免切设备瞬间放出旧内容）
///    并替换句柄；失败则只记 `last_error`，旧句柄保持不动（但已断链）。
///
/// 注意：必须在 data-loop 线程调用。所有 `RefCell` 借用都假定单线程；从音频
/// 回调里直接调它会造成重入借用 panic（调用点只有 registry 回调/run 循环）。
fn rebuild_playback(shared: &Rc<Shared>) {
    let target = shared.target.borrow().clone();
    // 先拆链：旧的 `Link` proxy 在 drop 时一般也会销毁对象，但显式 destroy
    // 更稳妥（drop 时机受 `links` 是否被清空影响）。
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
            // 清环不只是为「别放旧样本」：`rebuilds` 计数与 `session_routed`
            // 都属于新流，旧流残留的数据/标志不能带过去。
            shared.ring.clear();
            shared.playback.replace(Some(handle));
            // 只统计成功的重建，失败由 `last_error` 体现。
            shared.rebuilds.fetch_add(1, Ordering::Relaxed);
            shared.last_error.replace(None);
        }
        Err(error) => {
            shared.last_error.replace(Some(error.to_string()));
        }
    }
}

/// 构造格式参数：固定 48 kHz / 2ch / f32 交错。
///
/// 这是 PipeWire 建流时要的 `SPA_PARAM_EnumFormat` pod。三个要点：
///
/// - 用 `AudioInfoRaw`（SPA 的 `spa_audio_info_raw`）而不是自定义结构：这是
///   PipeWire 自己能识别的格式描述，省得手写 pod 字段顺序；
/// - `position` 数组长度固定 64（`SPA_AUDIO_MAX_CHANNELS`），前两个元素写
///   FL/FR：声道位置决定交错顺序，写反了左右声道就会颠倒；
/// - 必须序列化成字节再 `Pod::from_bytes`：`connect` 只接受序列化后的 pod，
///   不能直接传结构体。
///
/// 格式固定为 F32LE 是刻意的：采集回调按 little-endian f32 解析（见
/// [`CaptureData::process`]），与 EQ 内部精度一致；不支持其它采样格式的重采样。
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
///
/// 这条流是整个图的关键：它同时是「对其它客户端的输出设备」和「我们内部的
/// 输入源」。属性里每一组都有明确目的，改之前先看注释：
///
/// - `media.class = Audio/Sink`：在 session manager/客户端眼里就是一台声卡。
///   `Command`/`Stream/Input/Audio` 都不会被当成可选输出设备；
/// - `node.virtual = true`：告诉 WirePlumber 这是虚拟设备（没有硬件），
///   不要按硬件设备的方式给它做设备级管理（例如 `device.*` 属性、suspend 策略）；
/// - `node.group` / `node.link-group`：让虚拟 sink 与播放流被看成同一组，
///   WirePlumber 才会在两者之间建立/保持连接（pw-loopback 也这么做）；
/// - `node.want-driver = true`：申请一个 driver。没有 driver 的节点在
///   session manager 眼里是「未激活」的，端口不会出现，别人连不上来；
/// - `node.always-process = true` + `node.pause-on-idle = false`：没有客户端
///   写数据时也持续跑回调、产出零样本，这样播放流有稳定节拍（详见下方内联
///   注释里「咔」一声的成因）；
/// - 连接方向是 `Input`（我们接收别人的播放流），`AUTOCONNECT` 让 session
///   manager 把它接到默认 driver 上；不指定 target（`None`）。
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

    // scratch 按整环容量预分配：采集回调里 `frames * channels` 最多就是环容量
    // （再多也塞不进去），因此回调路径永远不会 realloc（RT 规则）。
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
    // 采集流用 AUTOCONNECT：它是「设备」，必须由 session manager 挂到某个
    // driver 上才会被调度。MAP_BUFFERS 让回调能直接拿到 buffer 内存指针；
    // RT_PROCESS 保证回调在实时线程上下文里被调用（这是我们对回调的假设）。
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
///
/// 线性扫 `node_names`（几十个节点量级）：不值得为此维护反向索引，而且反向
/// 索引在节点增删时更容易漏更新。找不到 = 设备还没上报或已消失。
fn lookup_node_id(shared: &Shared, name: &str) -> Option<u32> {
    shared
        .node_names
        .borrow()
        .iter()
        .find_map(|(id, node_name)| (node_name == name).then_some(*id))
}

/// 播放流应该渲染到哪个真实 sink。
///
/// 优先级：用户显式选择（`target`）→ 接管前的系统默认（`previous_default`）→
/// 当前默认（还没接管成功时的回退）。
///
/// 第二级是关键：一旦 [`adopt_default`] 把系统默认改成虚拟 sink，`default_sink`
/// 就指回我们自己了，不能再当渲染目标；`previous_default` 才是「用户真正想听
/// 的那台设备」。没有它，播放流要么接回自己（自环），要么无目标。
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
///
/// 缓存值先做一次「还在 registry 里且名字对得上」的校验：重建后 `playback_node`
/// 会被清 0，但旧流句柄可能在替换瞬间还活着，直接信缓存会把链路接错节点。
/// 兜底扫描取 `max`：node id 单调递增，最大值通常是最近一次重建的那条流。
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
        // 写回缓存，后续 registry 事件就不用再扫一遍。
        shared.playback_node.set(chosen);
    }
    chosen
}

/// 取某个节点在指定方向上的端口 id，按 FL/FR 排好（找不到就按名字取前两个）。
///
/// 返回 `Vec<u32>` 而不是固定数组，是因为端口数在「端口还没到齐」阶段不可知；
/// 调用方负责判数量（见 [`maybe_wire`]）。排序只为确定性：同名端口不同会话
/// 上报顺序可能不同，按名字排后同一份图每次得到的顺序一致。
///
/// 匹配 `ends_with("FL"/"FR")` 而不是全等：真实 sink 的端口叫
/// `playback_FL`/`playback_FR`，虚拟 sink 叫 `playback_FL`...，而 monitor 侧是
/// `monitor_FL`。只要后缀对得上就能配对；没有声道后缀（专业声卡自定义端口名）
/// 时退回「按名字取前两个」。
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
///
/// 与 `target.object` 路径互斥：`session_routed` 为真时直接返回，否则同一条
/// 播放流会有两条链（一条 session manager 建的、一条我们建的）。
///
/// 幂等/重入保护：
/// - `wired` 记录「已连好的 (播放节点, 目标节点)」；相同就不动，避免每个 registry
///   事件（端口陆续上报）都把链路拆了重建；
/// - 端口不齐（少于声道数）就等下一个事件：真实 sink 空闲时是 suspended，
///   端口可能还没暴露，此时建链会立刻 Unlinked。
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

    // 已经是想要的连接：不重复拆建（拆建会丢几十毫秒音频）。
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

    // 重建前必须销毁旧 link：留着旧链会和新链同时生效（声音叠加/路由不确定）。
    for link in std::mem::take(&mut *shared.links.borrow_mut()) {
        let _ = shared.core.destroy_object(link);
    }

    // 一个声道一条 link，而不是一条 link 带多端口：link-factory 的对象模型是
    // 单端口对单端口，多声道要建多条。
    let mut created = Vec::with_capacity(outputs.len().min(inputs.len()));
    for (output, input) in outputs.into_iter().zip(inputs) {
        let mut props = properties! {
            "link.passive" => "false",
            "object.linger" => "true",
        };
        props.insert("link.output.port", output.to_string());
        props.insert("link.input.port", input.to_string());
        // `link.passive=false`：主动链路，参与调度；passive 链路只在有数据流过
        // 时才推进，不适合「必须持续出声」的播放链。
        // `object.linger=true`：创建者（我们）即使暂时释放 proxy，对象也不被
        // 自动销毁——重建播放流与建链可能跨事件循环轮次，linger 能避免时序竞争
        // 把链路提前回收。真正的销毁由 `rebuild_playback` 的 destroy_object 负责。
        match shared
            .core
            .create_object::<pw::link::Link>("link-factory", &props)
        {
            Ok(link) => created.push(link),
            // 单条失败不中断：另一声道可能成功；失败原因记下来供诊断，
            // 但不要把 `wired` 置成成功（下次事件会重试整对）。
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
///
/// 两种路由方式（互斥，由 `session_routed` 标记）：
///
/// 1. 首选：`target.object = <object.serial>` + `node.dont-move`，让 WirePlumber
///    建链并负责唤醒目标设备；
/// 2. 兜底：拿不到 serial（或目标设备属性里没有）时，按 node id 连接、由
///    [`maybe_wire`] 自己用 link-factory 建链。代价是拿不到 session manager 的
///    「把 sink 从 suspended 唤醒」逻辑，空闲硬件可能接不上。
///
/// 无论哪种方式都设 `node.trigger=true`：播放流不自己按硬件时钟跑，而是由采集流
/// 的 process 回调驱动（见 [`playback_flags`] 的 TRIGGER 说明）。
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
    // 路由问题的现场诊断开关：只影响 stderr，不改行为。生产环境不要依赖它。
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
        // 标记走 session manager 路由，maybe_wire 看到它就不再自己建链。
        shared.session_routed.set(true);
    }

    // TRIGGER：本流不自己跑时钟，等采集流的 process 显式触发。这样两条流
    // 按同一节拍推进，环缓冲不会一边猛灌一边慢放。
    props.insert(*pw::keys::NODE_TRIGGER, "true");
    let stream = pw::stream::StreamRc::new(core.clone(), OUTPUT_STREAM_NAME, props)
        .map_err(|error| AudioIoError::Graph(error.to_string()))?;

    // 路由方式二（兜底）：目标序列号拿不到时按 node id 连接，再由 `maybe_wire`
    // 自己建链路。代价是拿不到 session manager 的节点唤醒逻辑。
    // `None` = 交给 session manager 自己选（AUTOCONNECT 时）。
    let connect_id = if shared.session_routed.get() {
        None
    } else {
        target_id
    };

    // scratch 按环容量预分配，处理器在同一条流的生命周期内复用：回调内零分配。
    // 重建播放流时新的 `Processor` 从零累积，旧柱子不该留在屏幕上。
    shared.spectrum.clear();
    let data = PlaybackData {
        shared: shared.clone(),
        scratch: vec![0.0; RING_CAPACITY_FRAMES * GRAPH_CHANNELS],
        processor: Processor::with_bands(GRAPH_RATE as f32, shared.spectrum.clone()),
    };
    let listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(|stream, data, old, new| {
            // 连上之后 node_id 才是真的，这里拿到的是权威值。
            // 拿到后立刻尝试建链：registry 事件可能先于 node_id 就绪。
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

    // connect 是异步的：服务端可能已经分配了 node id（同步返回），也可能没有。
    // 有就先用，没有就等 state_changed 回填。
    let node_id = stream.node_id();
    if node_id != 0 && node_id != u32::MAX {
        shared.playback_node.set(node_id);
    }
    maybe_wire(shared);

    Ok(PlaybackHandle { listener, stream })
}

/// 有明确目标时不要 `AUTOCONNECT`：否则 session manager 会把流重新接到默认设备，
/// 把我们刚指定的路由覆盖掉。没有目标时才交给 session manager 挑默认设备。
///
/// TRIGGER 是两种路径都带的：它让播放流只在采集流推进后由我们显式驱动，
/// 保证两端的节拍一致。去掉它播放流会自己跑在硬件时钟上，环缓冲长期见底
/// （实测 19 万样本欠载）。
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
///
/// 状态机里正常运行会经历 `Connecting → Paused → Streaming`，全都打出来会把
/// 日志淹没；只有 `Error` 与回到 `Paused`（例如设备被拔掉/挂起）值得提示。
/// 用 `eprintln!` 而不是日志库：audio-io 不引入日志依赖，且这是低频诊断。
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
    /// 采集流（虚拟 sink 的输入端口）的 process 回调。
    ///
    /// 跑在 PipeWire 的实时数据线程上：**不做堆分配、不加锁、不打印**。
    /// `scratch` 在流创建时已按环容量×声道数预分配，环缓冲内部只用原子操作，
    /// 所以这里的开销只是两次内存拷贝。
    ///
    /// 步骤：dequeue（拿不到就跳过本周期）→ 把 SPA 缓冲里的 f32 小端样本搬进
    /// `scratch` → push 进环形缓冲 → `trigger_process` 驱动播放流。
    ///
    /// 最后一步是两流同步的关键：播放流带 `TRIGGER` 标志不会自己跑，只有这里
    /// 显式触发才处理一个周期，于是两端永远在同一个图周期里一进一出。
    fn process(&mut self, stream: &pw::stream::Stream) {
        let Some(mut buffer) = stream.dequeue_buffer() else {
            // 本周期没有可用缓冲（图还没给数据）：直接返回，dequeue 出来的缓冲
            // 会被 Drop，按 size=0 交还给图，等价于本周期输出静音。
            return;
        };
        let channels = self.shared.ring.channels();
        let frame_bytes = channels * std::mem::size_of::<f32>();

        let datas = buffer.datas_mut();
        let Some(data) = datas.first_mut() else {
            // 理论上音频流只有一个 data plane；没有就当本周期无数据。
            return;
        };
        // `chunk.size()` 是**有效**字节数（不含填充），用它而不是 `data().len()`
        // 的缓冲上限算帧数：后者可能比本周期实际数据大。
        let frames = data.chunk().size() as usize / frame_bytes;
        if frames == 0 || frames * channels > self.scratch.len() {
            // 0 帧或超出预分配上限（格式/声道数异常）：丢弃本周期，不写越界。
            return;
        }
        let Some(raw) = data.data() else {
            return;
        };

        // f32 小端、交错布局，逐样本转换即可；不做声道分离（环形缓冲按帧存交错样本，
        // 播放侧同样按交错取用）。
        let samples = &mut self.scratch[..frames * channels];
        for (index, sample) in samples.iter_mut().enumerate() {
            let start = index * 4;
            let Ok(bytes) = raw[start..start + 4].try_into() else {
                // raw 比声明的 size 短：保守放弃本周期，避免读到脏数据。
                return;
            };
            *sample = f32::from_le_bytes(bytes);
        }

        // 环满时 push 返回实际写入帧数（新样本被丢弃），计数用于诊断。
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
    /// 播放流的 process 回调：从环里取音频 → 跑 DSP → 写回 SPA 缓冲。
    ///
    /// 同样跑在实时数据线程，无分配、无锁、无日志。这是唯一消费环缓冲的地方，
    /// 采集侧 push 多少、这里 pull 多少，背压（环满丢新样本 / 环空补静音）就
    /// 体现在两边的计数差上。
    ///
    /// 一个易错点：播放侧 `chunk().size()` 是「本周期图**要**多少字节」，而
    /// `data()` 给的是缓冲区上限，两者通常不等（例如 8192 字节缓冲、1024 字节
    /// 周期）。按上限填会多送样本，听感上是爆音；按请求量填才对。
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
            // 请求量不足一帧时退回缓冲上限；再与缓冲/预分配上限取 min，保证不越界。
            let frames = if requested >= frame_bytes {
                requested / frame_bytes
            } else {
                raw.len() / frame_bytes
            }
            .min(raw.len() / frame_bytes)
            .min(self.scratch.len() / channels);
            let samples = &mut self.scratch[..frames * channels];
            // 环里样本不够时 pull 会补静音（欠载），返回实际取到的帧数。
            let played = self.shared.ring.pull(samples);

            // 先把控制侧攒下的命令全部吃掉，再把音频送进流水。
            // 控制线程只 push 不等待；这里一次取空，命令在下一次 DSP 处理时生效。
            if let Some(commands) = self.shared.commands.as_ref() {
                while let Some(command) = commands.pop() {
                    // 命令在实时线程应用失败也不能回滚/报错：音频线程不能阻塞，
                    // 也不该因为一条坏命令停掉整条流。
                    let _ = self.processor.apply(command);
                }
            }
            // 就地处理（in-place），避免额外缓冲区与拷贝。
            let _ = self.processor.process(samples, frames, channels);

            // 写回时再转成 f32 小端字节；`raw` 的可写长度由上一步的 min 保证。
            for (index, sample) in samples.iter().enumerate() {
                let start = index * 4;
                raw[start..start + 4].copy_from_slice(&sample.to_le_bytes());
            }
            self.shared
                .played_frames
                .fetch_add(played as u64, Ordering::Relaxed);
            frames
        };

        // 必须回填 chunk 三元组：图按下发时的 size 判断本次消费多少字节。
        // 欠载时 frames 可能小于请求量，把 size 设小，图会把剩余部分当静音，
        // 而不是把上一周期的旧数据又播一遍。offset 归零、stride=一帧字节数。
        let chunk = data.chunk_mut();
        *chunk.offset_mut() = 0;
        *chunk.stride_mut() = frame_bytes as i32;
        *chunk.size_mut() = (frames * frame_bytes) as u32;
    }
}

/// 不需要 PipeWire 的纯函数测试。
///
/// `AudioGraph` 本身要连真实 daemon，集成测试在 `cargo xtask e2e` 的私有
/// PipeWire 实例里做；这里只覆盖选项解析与格式参数序列化这些确定性逻辑。
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// `quantum()` 的默认值与显式覆盖（真正的采样数在 e2e 里才验证）。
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

    /// 序列化结果必须是 SPA 的 Object pod：`connect` 只接受 Pod 形式的格式参数，
    /// 裸 `AudioInfoRaw` 结构体塞不进去（需要先 `Pod::from_bytes` 解析）。
    #[test]
    fn format_params_serialize_to_a_format_pod() {
        let bytes = format_params().unwrap();
        assert!(!bytes.is_empty());
        let pod = Pod::from_bytes(&bytes).unwrap();
        assert_eq!(pod.type_(), spa::utils::SpaTypes::Object);
    }
}
