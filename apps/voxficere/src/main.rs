// SPDX-License-Identifier: AGPL-3.0-or-later
//! voxficere 入口：单进程应用（M1 = 音频图常驻，UI 在 M4）。
//!
//! 两种用法：
//! - `--command <JSON>`：执行一条命令后退出（与 CLI 等价，便于脚本与测试）。
//! - 默认：建立 PipeWire 图，注册虚拟输出设备 `voxficere`，常驻直到 Ctrl-C；
//!   `--duration <秒>` 让它自己退出，供 e2e 测试使用。
//!
//! # 线程模型
//!
//! 进程里最多同时跑五类线程，分工是固定的：
//!
//! - **主线程**：GUI 模式下跑 eframe/egui 窗口循环；无窗口模式下（`--headless`、
//!   `--duration`）跑 PipeWire 主循环。`eframe` 依赖 glutin 建 GL 上下文，而
//!   glutin 只允许在主线程建上下文，换到后台线程会直接报 `BadValue`——所以
//!   「谁占主线程」不能反过来，这是 GUI 模式下把音频循环挪去后台线程的原因。
//! - **PipeWire 主循环线程**（GUI 模式下线程名故意叫 `main`）：`pipewire-rs`
//!   的 `assert_main_thread()` 会校验跑主循环的线程名必须是 `main`，因此这个
//!   后台线程借用了这个名字；真正的音频 data-loop / 回调由 PipeWire 每 quantum
//!   驱动，音频线程里不加锁、不分配、不做 IO。
//! - **控制通道线程**：`ControlServer::run()` 的 accept 循环，每条连接再各开一个
//!   线程；CLI、UI、托盘与热键最终都只是这条通道的客户端。
//! - **辅助线程**：`spawn_saver` 定时落盘配置、托盘（`voxficere-tray`）、X11
//!   热键轮询（`voxficere-hotkey`）、托盘动作 → UI 意图的翻译线程。
//!
//! # 两个方向的数据流
//!
//! - **UI/CLI → 音频**：命令（`dsp.set_*`、`device.select` …）经控制通道进引擎，
//!   引擎把它们写进 `voxficere_dsp::CommandQueue`；音频回调每 quantum 取一次，
//!   参数以不可变快照生效。
//! - **音频 → UI**：音频线程每 tick 用 `try_lock` 把设备表与统计写回引擎（抢不到
//!   锁就跳过，绝不阻塞音频）；UI 每帧通过 `app.status` 拉一次状态快照，控制通道
//!   的 `state.changed` 事件只用来触发重绘（见 `voxficere_ui_egui::app`）。
//!
//! # 启动 / 退出顺序
//!
//! 启动：崩溃恢复（读 `state.toml`，pid 已死则把系统默认输出还原）→ 扫描设备并
//! 建图（`AudioGraph::new` 内部同时接管 `default.audio.sink`）→ 落盘运行状态 →
//! 绑定控制通道 → 进主循环；GUI 模式把「建图 + 落盘」放进音频线程，控制通道先绑
//! 好再等音频线程报到。退出：先置 `stop`（或由信号置位）→ 等音频图在
//! `run_until_with` 末尾还原默认输出并 flush 150 ms → 最后保存配置、清掉
//! `state.toml`。顺序反了会把系统留在「默认输出指向已消失节点」的静音状态。

use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::{Arg, ArgAction, Command};
use voxficere_audio_io::{
    AudioGraph, DeviceInfo, GraphOptions, list_devices, restore_default_sink,
};
use voxficere_automation::{ControlServer, Response, handle_line};
use voxficere_desktop::{DesktopAction, hotkey, tray};
use voxficere_dsp::CommandQueue;
use voxficere_engine::Engine;
use voxficere_format::{AudioState, clear_audio_state, load_audio_state, save_audio_state};
use voxficere_ui_egui::APP_NAME;

/// 命令行定义。
///
/// 参数之间有意互不排斥，因为每条路径只取自己需要的那些：`--command` 处理完就
/// 返回，不会建图，所以它和 `--headless`/`--duration` 同时出现也没关系；
/// `--duration` 与 `--headless` 则共用同一条无窗口路径（见 [`run`]）。语义与
/// 默认值写在各自的 `help` 里（面向用户），下面的行注释补充维护者视角。
fn cli() -> Command {
    Command::new("voxficere")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Linux 系统级音频增强器")
        // 只影响「要不要开窗口」：音频图、控制通道、托盘/热键配置完全一样。
        .arg(
            Arg::new("headless")
                .long("headless")
                .action(ArgAction::SetTrue)
                .help("不启动 UI，仅运行音频图与引擎"),
        )
        // 一次性命令：有实例就转发（走同一控制协议），否则就地执行后退出；
        // 两条路都返回一行 JSON 响应，退出码取自其中的 `ok`。
        .arg(
            Arg::new("command")
                .long("command")
                .value_name("JSON")
                .help("执行一条 JSON 命令后退出，例如 {\"id\":\"app.status\",\"params\":{}}"),
        )
        // 显式输出设备名：不传则跟随系统默认设备。传了就会写进引擎（并因此被
        // 落盘线程持久化），同时覆盖配置里上次保存的选择。
        .arg(
            Arg::new("device")
                .long("device")
                .value_name("NAME")
                .help("播放到哪个真实输出设备（默认跟随系统默认设备）"),
        )
        // 运维入口：只还原 `default.audio.sink`，不建图、也不接管输出。
        .arg(
            Arg::new("restore-default")
                .long("restore-default")
                .action(ArgAction::SetTrue)
                .help("把被我们改过的系统默认输出还原回去，然后退出"),
        )
        // 全局热键：解析（`desktop::hotkey::parse`）或注册失败都只告警，
        // 不影响音频服务；默认值也在 `run` 里兜了一层。
        .arg(
            Arg::new("hotkey")
                .long("hotkey")
                .value_name("SPEC")
                .default_value("Ctrl+Alt+M")
                .help("全局热键（Ctrl/Alt/Shift/Super + 单个字母、数字或 F1–F12）"),
        )
        // e2e 专用：到点走和无窗口模式一样的收尾路径（`run_audio_only`），
        // 因此不会弹窗，也不会干扰测量。
        .arg(
            Arg::new("duration")
                .long("duration")
                .value_name("SECONDS")
                .value_parser(clap::value_parser!(u64))
                .help("运行指定秒数后自行退出（e2e 测试用）"),
        )
}

/// 统一入口：所有错误在这里打印一次并转成 `ExitCode::FAILURE`。
///
/// `{error:#}` 会展开 anyhow 的 cause 链（顶层错误 + 逐层的 `: 原因`），日志里
/// 一眼能看到根因；`run` 内部因此只负责返回 `Result`，不重复打印。
fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{APP_NAME}: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// 把一条请求发给正在运行的实例；没有实例时返回 `None`。
///
/// 「有没有实例」只看两步：控制 socket 路径能否拿到（`$XDG_RUNTIME_DIR`，可被
/// `VOXFICERE_CONTROL_SOCKET` 整条覆盖），以及能否 `connect` 上它。任何一步失败
/// 都返回 `None` → 调用方就地执行，于是 CLI 在「没实例」时照样能用。
///
/// 协议是 JSON Lines：写一行请求、读一行响应。本机 socket 不做超时——卡住通常
/// 意味着对端已异常，读会拿到 EOF 变成 `Some(Err)`。`try_clone` 拆出写半边，
/// 读半边交给 `BufReader`。
fn forward_to_instance(request: &str) -> Option<std::io::Result<String>> {
    use std::io::{BufRead, BufReader, Write};

    // socket 路径来自 runtime 目录；拿不到（例如没有 XDG_RUNTIME_DIR）就当没实例。
    let path = voxficere_format::paths::control_socket().ok()?;
    let stream = std::os::unix::net::UnixStream::connect(path).ok()?;
    Some((|| {
        let mut writer = stream.try_clone()?;
        let mut reader = BufReader::new(stream);
        writeln!(writer, "{request}")?;
        writer.flush()?;
        let mut line = String::new();
        reader.read_line(&mut line)?;
        Ok(line)
    })())
}

/// 主流程：解析参数 → 初始化引擎与配置 → 分派到命令 / 还原默认输出 / 常驻运行。
///
/// 顺序有讲究，别随意调整：
/// 1. 引擎与配置最先就位：后面所有路径（包括一次性 `--command`）都依赖它；
/// 2. `--command`、`--restore-default` 都在建图之前返回——它们不应该接管系统
///    默认输出；
/// 3. 崩溃恢复在读配置之后、建图之前：上一轮留下的默认输出若还指着已经消失的
///    虚拟设备，要先还原，否则新图接管时会把「坏的」当成当前默认；
/// 4. 命令行参数在挂上命令队列之后才写进引擎，保证音频第一个 tick 看到的就是
///    最终选择，不会被持久化的旧值覆盖。
fn run() -> anyhow::Result<ExitCode> {
    let matches = cli().get_matches();
    let headless = matches.get_flag("headless");
    // 引擎是唯一的事实来源：配置、设备选择、参数快照都在这里；音频线程与控制
    // 通道共享同一个 `Arc<Mutex<Engine>>`（见下面两条路径）。
    let mut engine = Engine::new();
    // 配置路径拿不到（例如没有 HOME）不算错误：此时设置只活在内存里。
    match voxficere_format::paths::config_file() {
        Ok(path) => engine.set_config_path(Some(path)),
        Err(error) => eprintln!("{APP_NAME}: 定位配置目录失败（设置不会持久化）：{error}"),
    }
    let config_source = engine.load_config();
    // `describe()` 说明这次配置从哪来（文件 / 默认值 / 解析失败回落），出问题时
    // 这是最先要核对的一行日志。
    eprintln!("{APP_NAME}: {}", config_source.describe());
    // 首次启动（或配置损坏回落）要立刻把默认值落盘，否则每次启动都被当成「首次」。
    if config_source.is_default()
        && let Err(error) = engine.save_config_if_dirty()
    {
        eprintln!("{APP_NAME}: 写默认配置失败（设置不会持久化）：{error}");
    }

    if let Some(raw) = matches.get_one::<String>("command") {
        // 有实例在跑就转发过去；没有才就地执行（M0 起的老行为）。两条路径走的是
        // 同一个 `handle_line`，所以 CLI 与 UI 行为严格一致（AGENTS.md「一切都是
        // 命令」）。
        let output = match forward_to_instance(raw) {
            Some(Ok(output)) => output,
            Some(Err(error)) => anyhow::bail!("转发给运行中的实例失败：{error}"),
            None => handle_line(&mut engine, raw),
        };
        // 响应行自带换行，直接输出即可。
        print!("{output}");

        // 退出码取自响应体的 `ok`：脚本可以据此 `&&` 串联（失败时响应里还会带
        // `error.code` / `error.message`，原样打印在上一行）。
        let response: Response = serde_json::from_str(output.trim_end())?;
        return Ok(if response.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    if matches.get_flag("restore-default") {
        // 只还原、不启动。必须放在读运行状态之前：`restore_previous_default`
        // 自己会读并清掉状态文件，后面不会再有别的分支消费它。
        return restore_previous_default();
    }

    let pending_state = load_audio_state();
    // 把状态文件里的 `previous_default` 作为建图时的「已知旧默认」：
    // 这样即使本次接管读到的 default 已经被我们改过，图里也还有用户原本的设备名
    // 可以还原。
    let fallback_previous = pending_state
        .as_ref()
        .and_then(|state| state.previous_default.clone());
    recover_after_crash(pending_state.as_ref());

    // 引擎 → 音频线程的参数通道：无锁队列，音频回调每 quantum 取一次。
    let commands = Arc::new(CommandQueue::new());
    engine.set_command_queue(commands.clone());
    // `--device` 是命令行显式指定的，必须压过配置里持久化的选择：两者都表示
    // 「想要的输出设备」，音频主循环每 tick 会把图对齐到引擎里的值；不同步写进
    // 引擎的话，持久化的旧设备会在第一个 tick 就把 `--device` 覆盖掉。
    // 注意这次写入会标脏配置，2 秒后落盘线程会把它存成新的默认选择。
    let cli_device = matches.get_one::<String>("device").cloned();
    if cli_device.is_some() {
        engine.set_output_device(cli_device.clone());
    }
    let options = GraphOptions {
        // 只有 CLI 显式给了才写死；否则跟随系统默认（含运行时默认设备变化）。
        target_sink: cli_device,
        // `None`：由 audio-io 选默认 quantum（256 帧，见 `DEFAULT_QUANTUM`）。
        quantum: None,
        previous_default: fallback_previous,
        commands: Some(commands),
    };
    // `Instant` 是单调时钟，不受改系统时间影响；`--duration 0` 表示立刻到点。
    let deadline = matches
        .get_one::<u64>("duration")
        .map(|seconds| Instant::now() + Duration::from_secs(*seconds));
    // clap 有 `default_value`，正常不会走到 `unwrap_or_else`；这里兜底只为消除
    // `Option`（也方便 `run_desktop` 接受 `&str`）。
    let hotkey_spec = matches
        .get_one::<String>("hotkey")
        .cloned()
        .unwrap_or_else(|| "Ctrl+Alt+M".to_owned());

    // 有 deadline 也走无窗口路径：e2e 不需要 GL，窗口的创建/销毁反而干扰计时。
    if headless || deadline.is_some() {
        return run_audio_only(engine, options, deadline);
    }
    run_desktop(engine, options, &hotkey_spec)
}

/// 无窗口模式：PipeWire 主循环占着主线程，省掉线程切换。
///
/// 用在两处：`--headless`（常驻的服务形态）与 `--duration`（e2e）。这条路径没有
/// egui/窗口，除控制通道外没有别的消费者，所以主循环直接跑在主线程上，不需要像
/// `run_desktop` 那样再搭一套「音频线程 → 主线程」的握手。
fn run_audio_only(
    mut engine: Engine,
    options: GraphOptions,
    deadline: Option<Instant>,
) -> anyhow::Result<ExitCode> {
    // `new` 返回时已经完成：扫描设备、建虚拟 sink、接管系统默认输出（记录
    // previous_default）、建播放流。失败在这里直接上抛，由 `main` 打印。
    let graph = AudioGraph::new(options)?;
    // 之后的每 tick 会持续刷新设备表；这里先填一次，保证控制通道刚起来、UI/CLI
    // 刚开始查询时就能看到设备。
    engine.set_devices(graph.devices());
    // 频谱读数走同一个无锁槽位：命令通道不必每帧搬运十个 float，UI 按需读。
    engine.set_spectrum(graph.spectrum());
    // 必须放在接管默认输出之后：状态文件记录的是「被我们覆盖前的默认设备」，
    // 只有接管完成后 `previous_default()` 才有意义。
    record_running_state(&graph);
    announce_ready(&graph);
    report_devices(&mut engine);

    // 控制通道先于主循环启动：`--command` 转发、UI、`app.quit` 都可能在任何时刻
    // 连上来。socket 路径来自 paths（`VOXFICERE_CONTROL_SOCKET` 可整条覆盖，
    // 沙箱/多实例联调用）。
    let socket = voxficere_format::paths::control_socket()?;
    let server = ControlServer::bind(&socket, engine)?;
    // `run()` 会把 server move 进新线程，engine/stop 只能提前取出（都是 Arc 共享）。
    let engine_handle = server.engine();
    let stop = server.stop_flag();
    eprintln!("{APP_NAME}: 控制通道 {}", socket.display());
    std::thread::spawn(move || {
        if let Err(error) = server.run() {
            eprintln!("{APP_NAME}: 控制通道退出：{error}");
        }
    });

    let saver = spawn_saver(&engine_handle, &stop);
    // tick 回调跑在 PipeWire 主循环线程上（约 50 ms 一次），职责只有三件：检查
    // 退出标志、把音频侧最新的设备/统计抄进引擎、把引擎里选定的输出设备对齐到
    // 图上。所有锁都是 `try_lock`：抢不到就跳过，宁可晚一 tick 也不阻塞主循环。
    graph.run_until_with(deadline, || {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        if let Ok(mut engine) = engine_handle.try_lock() {
            engine.set_devices(graph.devices());
            engine.set_stats(graph.stats());
        }
        sync_output_target(&graph, &engine_handle);
        true
    });
    // `run_until_with` 返回前已在内部还原系统默认输出、并 iterate 了 150 ms 把
    // 元数据请求真正发出去；这里只剩收尾。
    // `--duration` 到时 `run_until_with` 只是返回，落盘线程还在等，得显式停。
    stop.store(true, Ordering::Relaxed);
    shutdown(&engine_handle, saver);
    report_stop(&graph);
    // 注意：这条路径没有 `clear_audio_state()`（GUI 路径有）。状态文件留给下次
    // 启动的 `recover_after_crash` 处理：pid 已死 → 再还原一次，幂等。
    Ok(ExitCode::SUCCESS)
}

/// 有窗口模式：**主线程跑 UI**，PipeWire 图放后台线程。
///
/// 窗口系统要求主线程（glutin 在别的线程建 GL 上下文会 `BadValue`），
/// 所以这里把方向反过来：音频循环进一个后台线程（线程名借用 `main`，见下）。
///
/// 启动顺序：控制通道 → 音频图（等它上报就绪）→ 信号处理 → 配置落盘线程 →
/// 托盘/热键 → 窗口。先起音频再开窗口，是为了让「窗口打不开」时进程仍是一个
/// 可用的音频服务；反过来则窗口一失败就什么都没了。
fn run_desktop(
    engine: Engine,
    options: GraphOptions,
    hotkey_spec: &str,
) -> anyhow::Result<ExitCode> {
    let socket = voxficere_format::paths::control_socket()?;
    let server = ControlServer::bind(&socket, engine)?;
    let engine_handle = server.engine();
    let stop = server.stop_flag();
    eprintln!("{APP_NAME}: 控制通道 {}", socket.display());
    std::thread::spawn(move || {
        if let Err(error) = server.run() {
            eprintln!("{APP_NAME}: 控制通道退出：{error}");
        }
    });

    let (info_tx, info_rx) = std::sync::mpsc::channel::<Result<GraphInfo, String>>();
    // 音频线程的启动结果要同步回来：设备扫描、接管默认输出都发生在 `AudioGraph::new`
    // 里，失败必须让整个进程判为启动失败——不能开一个没有声音的窗口。
    // pipewire-rs 的 `assert_main_thread()` 要求跑主循环的线程叫 `main`；
    // 窗口系统又要求主线程，所以这个后台线程必须借这个名字。
    let audio = std::thread::Builder::new().name("main".to_owned()).spawn({
        let engine = Arc::clone(&engine_handle);
        let stop = Arc::clone(&stop);
        move || run_audio_thread(options, engine, stop, info_tx)
    })?;

    match info_rx.recv() {
        Ok(Ok(info)) => {
            // 音频线程之后也会每 tick 刷新设备表；这里先把「启动时」那份塞进引擎，
            // 保证 UI 第一帧就能显示输出设备（不用等第一个 tick）。
            if let Ok(mut engine) = engine_handle.lock() {
                engine.set_devices(info.devices.clone());
            }
            eprintln!(
                "{APP_NAME}: 虚拟输出设备 `{}` 已就绪（{} Hz / {} 声道），播放到 {}",
                voxficere_audio_io::VIRTUAL_SINK_NAME,
                info.rate,
                info.channels,
                info.target
                    .clone()
                    .unwrap_or_else(|| "系统默认设备".to_owned())
            );
            report_devices_list(&info.devices);
        }
        Ok(Err(error)) => return Err(anyhow::anyhow!("{error}")),
        Err(_) => return Err(anyhow::anyhow!("音频线程提前退出")),
    }

    // 主线程必须自己接信号：PipeWire 的信号源只保证跑主循环的那个线程收得到，
    // 否则 Ctrl-C / SIGTERM 会按默认动作直接杀掉进程，默认输出就还原不回去。
    // `flag::register` 只做原子写，异步信号安全；真正的收尾在下面的 join 之后。
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        if let Err(error) = signal_hook::flag::register(signal, Arc::clone(&stop)) {
            eprintln!("{APP_NAME}: 注册信号处理失败：{error}");
        }
    }

    let saver = spawn_saver(&engine_handle, &stop);

    let (action_tx, action_rx) = std::sync::mpsc::channel::<DesktopAction>();
    // 托盘菜单的勾选状态是 ksni 菜单模型的一部分，只能在托盘服务线程里改；这里
    // 用一个原子量把引擎的 power 传过去，由下面的 `power_watch` 定时同步。
    let power_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let tray_handle = tray::spawn(action_tx.clone(), Arc::clone(&power_flag));
    // 托盘的勾选状态跟着引擎走：每 500 ms `try_lock` 取一次 power（抢不到就下轮），
    // 由 `TrayHandle::set_power` 触发菜单重建。`stop` 置位后退出的线程自己结束。
    let power_watch = std::thread::spawn({
        let tray = tray_handle.clone();
        let engine = Arc::clone(&engine_handle);
        let stop = Arc::clone(&stop);
        move || {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                if let Ok(engine) = engine.try_lock() {
                    tray.set_power(engine.power());
                }
            }
        }
    });

    let mut hotkey_handle = None;
    // 解析失败（写错）与注册失败（被别的程序占用／没有 X11）都只告警：热键是
    // 锦上添花的功能，不该拦住音频服务。注意「占用」是在热键线程里才发现的，
    // `spawn` 此时已经返回 `Ok`，所以只能表现为「热键没反应」，日志里看不出来。
    match hotkey::parse(hotkey_spec) {
        Ok(combo) => {
            let described = combo.describe();
            match hotkey::spawn(combo, action_tx.clone()) {
                Ok(handle) => {
                    eprintln!("{APP_NAME}: 全局热键 {described}（切换处理开关）");
                    hotkey_handle = Some(handle);
                }
                Err(error) => eprintln!("{APP_NAME}: 热键不可用：{error}"),
            }
        }
        Err(error) => eprintln!("{APP_NAME}: 热键写法无效（{hotkey_spec}）：{error}"),
    }
    // 关掉托盘/热键的发送端：它们的克隆可能比 UI 活得久，留着会让 `action_rx`
    // 永远不结束、下面的翻译线程泄漏。
    drop(action_tx);

    // 桌面动作 → UI 意图：同进程走通道，UI 仍然只是控制通道的客户端。
    // `ui-egui` 不依赖 `desktop`（分层只允许 apps 同时看到两边），所以两边各有
    // 一套意图枚举，在这里做一次翻译。
    let (intent_tx, intent_rx) = std::sync::mpsc::channel::<voxficere_ui_egui::Intent>();
    std::thread::spawn(move || {
        for action in action_rx {
            let intent = match action {
                DesktopAction::ShowWindow => voxficere_ui_egui::Intent::ShowWindow,
                DesktopAction::TogglePower => voxficere_ui_egui::Intent::TogglePower,
                DesktopAction::Quit => voxficere_ui_egui::Intent::Quit,
            };
            if intent_tx.send(intent).is_err() {
                return;
            }
        }
    });

    eprintln!("{APP_NAME}: 打开主窗口（关闭窗口即退出）");
    // `run_with_intents` 内部调 eframe：没有显示/GL 时它会返回 Err，winit 的某些
    // 路径还可能 panic。两种都当「窗口不可用」处理——用 `catch_unwind` 兜住，
    // 避免一个 UI 环境问题把整个音频服务带走。
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        voxficere_ui_egui::run_with_intents(Some(intent_rx))
    }));
    let window_ok = match outcome {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            eprintln!("{APP_NAME}: 主窗口不可用：{error}");
            eprintln!(
                "{APP_NAME}: 检查图形环境：`glxinfo -B` 应能列出 GLX 渲染器；\
                 远程或没有 GPU 的会话可试 `LIBGL_ALWAYS_SOFTWARE=1`"
            );
            false
        }
        Err(_) => {
            eprintln!("{APP_NAME}: 主窗口异常退出");
            false
        }
    };
    if !window_ok {
        eprintln!(
            "{APP_NAME}: 继续无窗口运行（音频、托盘、热键、控制通道都可用；\
             退出用 Ctrl-C 或 `voxficere-cli app.quit`）"
        );
        if !tray_handle.is_alive() {
            eprintln!("{APP_NAME}: 托盘服务不可用（当前会话没有 SNI 支持）");
        }
    }

    // 窗口正常关闭就等于退出；窗口打不开时等信号 / `app.quit` 来停。
    if window_ok {
        stop.store(true, Ordering::Relaxed);
    }
    // 收尾顺序：等音频线程退出（它在 `run_until_with` 末尾已经还原默认输出并
    // flush 过）→ 放掉热键/托盘/看门线程 → 最后保存配置、删状态文件。
    let _ = audio.join();
    // 取出后立即 drop：`HotkeyHandle` 没有 `Drop`，热键线程靠 `stop` 自己退出，
    // 这里不会 join（最多残留 20 ms 的轮询周期）。
    let _ = hotkey_handle.take();
    let _ = power_watch.join();
    drop(tray_handle);
    // 最后一次保存配置并停掉落盘线程；随后删掉 state.toml，宣告本次是正常退出，
    // 下次启动就不会再走崩溃恢复分支。
    shutdown(&engine_handle, saver);
    if let Err(error) = clear_audio_state() {
        eprintln!("{APP_NAME}: 清理运行状态失败：{error}");
    }
    Ok(ExitCode::SUCCESS)
}

/// 音频线程交回主线程的启动信息。
///
/// 窗口开起来之前主线程拿不到 `AudioGraph`（它被 move 进音频线程了），所以启动
/// 期需要的这几项必须单独拷一份回来。
struct GraphInfo {
    /// 启动时扫描到的真实输出设备；之后每 tick 由音频线程刷新进引擎。
    devices: Vec<DeviceInfo>,
    /// 图内部采样率（当前固定 48 kHz，见 `voxficere_audio_io::GRAPH_RATE`）。
    rate: u32,
    /// 声道数（当前为立体声）。
    channels: usize,
    /// 实际播放到的设备；`None` = 跟随系统默认。
    target: Option<String>,
}

/// 后台音频线程：建图 → 上报设备 → 跑到 `stop`。
///
/// 这个线程实际扮演「无窗口模式里的主线程」：`AudioGraph::new` 与
/// `run_until_with` 都要求在同一线程跑 PipeWire 主循环（`pipewire-rs` 的
/// `assert_main_thread()` 会校验线程名），所以外层把它命名为 `main`。
fn run_audio_thread(
    options: GraphOptions,
    engine: Arc<Mutex<Engine>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    info: std::sync::mpsc::Sender<Result<GraphInfo, String>>,
) {
    // 建图失败必须回传：主线程要据此把进程判为启动失败，而不是开一个没声音的窗口。
    let graph = match AudioGraph::new(options) {
        Ok(graph) => graph,
        Err(error) => {
            let _ = info.send(Err(format!("音频图启动失败：{error}")));
            return;
        }
    };
    // 引擎在最外层（主线程）持有：这里只把频谱发布槽接进去，之后命令侧就能读。
    if let Ok(mut engine) = engine.lock() {
        engine.set_spectrum(graph.spectrum());
    }
    record_running_state(&graph);
    let payload = GraphInfo {
        devices: graph.devices().to_vec(),
        rate: graph.rate(),
        channels: graph.channels(),
        target: graph.target_sink(),
    };
    // 先上报再进主循环：主线程要等这份信息才会继续往下走（窗口、托盘）。
    if info.send(Ok(payload)).is_err() {
        // 接收端已经不在（主线程提前退出）：不必再进主循环。
        return;
    }
    // tick 回调与 `run_audio_only` 完全一样：检查 stop、try_lock 抄设备/统计、
    // 对齐输出设备；这里没有 deadline，靠 `stop`（信号 / 窗口关闭 / app.quit）退出。
    graph.run_until_with(None, || {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        if let Ok(mut engine) = engine.try_lock() {
            engine.set_devices(graph.devices());
            engine.set_stats(graph.stats());
        }
        sync_output_target(&graph, &engine);
        true
    });
    // 默认输出已在 `run_until_with` 内部还原；这里只报统计，收尾交给主线程。
    report_stop(&graph);
}

/// 让音频图跟着引擎里选定的输出设备走。
///
/// `device.select` 只改设置（控制面），真正切流要在这里做：每 tick 比对一次，
/// 变了就重建播放流并重新建链路（`set_output_target` 内部也只在目标变化时才重建，
/// 所以这里的比较是双保险，避免无谓调用）。
///
/// 必须每 tick 比对、而不是只在命令到达时处理，原因有三：
/// - CLI/UI 都只是控制通道的客户端，音频线程没法在命令到达的瞬间被唤醒；
/// - 设备被拔掉/改名时没人发命令，只能靠轮询发现；
/// - `--device` 与从 `state.toml` 恢复的 `previous_default` 都可能让启动初期的
///   「想要的」与「当前的」不一致。
///
/// 顺带纠正「选中的设备已经消失」：设备拔掉/改名后配置里还留着旧名字，不纠正
/// 就会每 tick 都发现「想要的 ≠ 当前的」而反复重建 → 持续卡顿并最终断掉。
///
/// 这条路径跑在音频主循环线程上，所以锁一律 `try_lock`：控制通道/UI 正在用引擎
/// 时抢不到就跳过，下一 tick（约 50 ms 后）再来，绝不阻塞音频。
fn sync_output_target(graph: &AudioGraph, engine: &Arc<Mutex<Engine>>) {
    let Ok(mut engine) = engine.try_lock() else {
        return;
    };
    if engine.reconcile_output_device() {
        // 回落是一次性的：引擎把选择改成 `None` 并标脏，之后这个分支不会再有。
        eprintln!(
            "{APP_NAME}: 选中的输出设备已不在，改为跟随系统默认（可以先跑 `--restore-default`）"
        );
    }
    // 先取出目标再释放锁：`set_output_target` 会做 PipeWire 操作，不能持锁做。
    let desired = engine.output_device().map(str::to_owned);
    drop(engine);
    if desired.as_deref() != graph.target_sink().as_deref() {
        graph.set_output_target(desired);
    }
}

/// 记录「正在运行」：崩溃后靠它把系统默认输出还原回去。
///
/// 写 `$XDG_STATE_HOME/voxficere/state.toml`：pid（判断上次是否正常退出）+
/// `previous_default`（接管前的系统默认输出设备名）。必须在 `AudioGraph::new`
/// 之后调用——只有接管完成，`previous_default()` 才是真正的旧值。
///
/// 正常退出时由 `clear_audio_state()` 删除；进程被 kill -9 / 断电时文件留下，
/// 下次启动 `recover_after_crash` 看到 pid 已死就会还原默认输出。
fn record_running_state(graph: &AudioGraph) {
    let state = AudioState::new(std::process::id(), graph.previous_default());
    // 写失败只告警：没有这个文件最多是崩溃后要用户手动 `--restore-default`，
    // 不该拦住本次启动。
    if let Err(error) = save_audio_state(&state) {
        eprintln!("{APP_NAME}: 记录运行状态失败：{error}");
    }
}

/// 打印「虚拟输出设备已就绪」的启动日志。
///
/// 格式与 `run_desktop` 里那条保持一致（两边共享 `VIRTUAL_SINK_NAME` 与
/// rate/channels/target），便于日志与脚本统一解析。
fn announce_ready(graph: &AudioGraph) {
    eprintln!(
        "{APP_NAME}: 虚拟输出设备 `{}` 已就绪（{} Hz / {} 声道），播放到 {}",
        voxficere_audio_io::VIRTUAL_SINK_NAME,
        graph.rate(),
        graph.channels(),
        graph
            .target_sink()
            .unwrap_or_else(|| "系统默认设备".to_owned())
    );
}

/// 打印设备表：`*` 标记系统默认设备，名字左对齐 40 列，后面跟描述。
fn report_devices_list(devices: &[DeviceInfo]) {
    if devices.is_empty() {
        // 空表是正常情况：PipeWire 里可能一个真实输出都还没出现，此时图会跟随
        // 系统默认（等设备出现后由 registry 回调补上）。
        eprintln!("{APP_NAME}: 未发现真实输出设备，将跟随系统默认");
    }
    for device in devices {
        // 补空格是为了终端里两列对齐；`*` 列宽固定 1，方便肉眼扫。
        let marker = if device.is_default { "*" } else { " " };
        eprintln!("{marker} {:<40} {}", device.name, device.description);
    }
}

/// 退出时打一行统计：采集/播放帧数、重建次数、丢帧与欠载（含稳态版本），
/// 末尾附上最近一次错误。
///
/// `late_*` 是稳态阶段的计数（排除启动/重建时的抖动），判断「有没有真实丢音」
/// 主要看这两个值；其余计数用于定位链路问题。
fn report_stop(graph: &AudioGraph) {
    eprintln!(
        "{APP_NAME}: 停止（采集 {} 帧，播放 {} 帧，重建 {} 次，丢帧 {}，欠载 {} 次采样，稳态丢帧 {} / 稳态欠载 {}{}）",
        graph.captured_frames(),
        graph.played_frames(),
        graph.rebuilds(),
        graph.dropped_frames(),
        graph.underruns(),
        graph.late_dropped_frames(),
        graph.late_underruns(),
        graph
            .last_error()
            .map(|error| format!("，最近错误：{error}"))
            .unwrap_or_default()
    );
}

/// 配置落盘线程：每 2 s 把引擎里标脏的配置合并写一次，`stop` 置位后退出。
///
/// 为什么不是每条命令都写：参数滑块会连续产生命令，逐条写盘既慢又费闪存；
/// 合并写把「写得少」与「最多丢 2 s 的操作」折中。写盘发生在控制侧线程，
/// 不在音频线程（音频线程里禁止 IO）。
fn spawn_saver(
    engine: &Arc<Mutex<Engine>>,
    stop: &Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let engine = Arc::clone(engine);
    let stop = Arc::clone(stop);
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(2000));
            // 抢不到锁就跳过这一轮：控制通道随时可能持有引擎锁，等下一轮即可。
            let Ok(mut engine) = engine.try_lock() else {
                continue;
            };
            if let Err(error) = engine.save_config_if_dirty() {
                eprintln!("{APP_NAME}: 保存设置失败：{error}");
            }
        }
    })
}

/// 收尾：最后保存一次配置，然后等落盘线程退出。
///
/// 调用前必须先置 `stop`，否则 `join` 会一直等；`try_lock` 失败说明别的线程
/// 正在用引擎，这次保存就放弃（落盘线程/退出前的最后一次写入通常已经覆盖）。
fn shutdown(engine: &Arc<Mutex<Engine>>, saver: std::thread::JoinHandle<()>) {
    if let Ok(mut engine) = engine.try_lock()
        && let Err(error) = engine.save_config_if_dirty()
    {
        eprintln!("{APP_NAME}: 退出时保存设置失败：{error}");
    }
    let _ = saver.join();
}

/// 上次异常退出留下的默认输出，先还原再启动。
///
/// 三个条件同时成立才动手：有状态文件、记录的进程已经不在（`/proc/<pid>` 消失）、
/// 且记录了接管前的默认输出。成功或「没有可还原的值」都会清掉状态文件；还原
/// 失败则保留文件，用户还能用 `--restore-default` 再试，同时继续启动（不能因为
/// 还原失败就让整个应用起不来）。
fn recover_after_crash(state: Option<&AudioState>) {
    let Some(state) = state else {
        return;
    };
    if state.owner_is_alive() {
        // 记录里的进程还活着（另一个实例？）：默认输出可能正被它用着，别乱动。
        return;
    }
    let Some(previous) = state.previous_default.clone() else {
        // 没有可还原的值（旧版本状态文件）：清掉即可，不用碰默认输出。
        let _ = clear_audio_state();
        return;
    };
    eprintln!("{APP_NAME}: 检测到上次异常退出，先把系统默认输出还原为 {previous}");
    match restore_default_sink(&previous) {
        Ok(()) => {
            // 还原成功：删文件，避免下次启动重复还原。
            let _ = clear_audio_state();
        }
        // 还原失败保留文件：用户可稍后跑 `--restore-default` 重试。
        Err(error) => eprintln!("{APP_NAME}: 还原失败（继续启动）：{error}"),
    }
}

/// `--restore-default`：手动还原。
///
/// 幂等：没有记录、记录里没有 `previous_default` 都算成功（`ExitCode::SUCCESS`），
/// 方便文档/脚本里无条件调用（AGENTS.md 排查「没声音」的第一步）。只有真正还原
/// 失败才返回错误，由 `main` 打日志并给 FAILURE。
fn restore_previous_default() -> anyhow::Result<ExitCode> {
    let Some(state) = load_audio_state() else {
        eprintln!("{APP_NAME}: 没有找到需要还原的默认输出记录");
        return Ok(ExitCode::SUCCESS);
    };
    let Some(previous) = state.previous_default.clone() else {
        // 有文件但没记录值（旧格式）：清掉文件，同样返回成功。
        clear_audio_state()?;
        eprintln!("{APP_NAME}: 记录里没有可还原的默认输出");
        return Ok(ExitCode::SUCCESS);
    };
    // 先还原、再清状态：还原失败时 `?` 直接返回，文件保留以便重试。
    restore_default_sink(&previous)?;
    clear_audio_state()?;
    eprintln!("{APP_NAME}: 已把系统默认输出还原为 {previous}");
    Ok(ExitCode::SUCCESS)
}

/// 扫一遍真实设备并喂给引擎（M3 起由 registry 回调持续更新）。
///
/// 枚举失败不致命：音频图仍会跟随系统默认，且之后每 tick 还会用图里的设备表
/// 刷新引擎，所以这里只告警。
fn report_devices(engine: &mut Engine) {
    match list_devices() {
        Ok(devices) => {
            report_devices_list(&devices);
            engine.set_devices(devices);
        }
        Err(error) => eprintln!("{APP_NAME}: 设备枚举失败：{error}"),
    }
}
