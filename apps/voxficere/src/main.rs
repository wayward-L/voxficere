// SPDX-License-Identifier: AGPL-3.0-or-later
//! voxficere 入口：单进程应用（M1 = 音频图常驻，UI 在 M4）。
//!
//! 两种用法：
//! - `--command <JSON>`：执行一条命令后退出（与 CLI 等价，便于脚本与测试）。
//! - 默认：建立 PipeWire 图，注册虚拟输出设备 `voxficere`，常驻直到 Ctrl-C；
//!   `--duration <秒>` 让它自己退出，供 e2e 测试使用。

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

fn cli() -> Command {
    Command::new("voxficere")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Linux 系统级音频增强器")
        .arg(
            Arg::new("headless")
                .long("headless")
                .action(ArgAction::SetTrue)
                .help("不启动 UI，仅运行音频图与引擎"),
        )
        .arg(
            Arg::new("command")
                .long("command")
                .value_name("JSON")
                .help("执行一条 JSON 命令后退出，例如 {\"id\":\"app.status\",\"params\":{}}"),
        )
        .arg(
            Arg::new("device")
                .long("device")
                .value_name("NAME")
                .help("播放到哪个真实输出设备（默认跟随系统默认设备）"),
        )
        .arg(
            Arg::new("restore-default")
                .long("restore-default")
                .action(ArgAction::SetTrue)
                .help("把被我们改过的系统默认输出还原回去，然后退出"),
        )
        .arg(
            Arg::new("hotkey")
                .long("hotkey")
                .value_name("SPEC")
                .default_value("Ctrl+Alt+M")
                .help("全局热键（Ctrl/Alt/Shift/Super + 单个字母、数字或 F1–F12）"),
        )
        .arg(
            Arg::new("duration")
                .long("duration")
                .value_name("SECONDS")
                .value_parser(clap::value_parser!(u64))
                .help("运行指定秒数后自行退出（e2e 测试用）"),
        )
}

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
fn forward_to_instance(request: &str) -> Option<std::io::Result<String>> {
    use std::io::{BufRead, BufReader, Write};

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

fn run() -> anyhow::Result<ExitCode> {
    let matches = cli().get_matches();
    let headless = matches.get_flag("headless");
    let mut engine = Engine::new();
    // 配置路径拿不到（例如没有 HOME）不算错误：此时设置只活在内存里。
    match voxficere_format::paths::config_file() {
        Ok(path) => engine.set_config_path(Some(path)),
        Err(error) => eprintln!("{APP_NAME}: 定位配置目录失败（设置不会持久化）：{error}"),
    }
    let config_source = engine.load_config();
    eprintln!("{APP_NAME}: {}", config_source.describe());
    // 首次启动（或配置损坏回落）要立刻把默认值落盘，否则每次启动都被当成「首次」。
    if config_source.is_default()
        && let Err(error) = engine.save_config_if_dirty()
    {
        eprintln!("{APP_NAME}: 写默认配置失败（设置不会持久化）：{error}");
    }

    if let Some(raw) = matches.get_one::<String>("command") {
        // 有实例在跑就转发过去；没有才就地执行（M0 起的老行为）。
        let output = match forward_to_instance(raw) {
            Some(Ok(output)) => output,
            Some(Err(error)) => anyhow::bail!("转发给运行中的实例失败：{error}"),
            None => handle_line(&mut engine, raw),
        };
        print!("{output}");

        let response: Response = serde_json::from_str(output.trim_end())?;
        return Ok(if response.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    if matches.get_flag("restore-default") {
        return restore_previous_default();
    }

    let pending_state = load_audio_state();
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
    let cli_device = matches.get_one::<String>("device").cloned();
    if cli_device.is_some() {
        engine.set_output_device(cli_device.clone());
    }
    let options = GraphOptions {
        target_sink: cli_device,
        quantum: None,
        previous_default: fallback_previous,
        commands: Some(commands),
    };
    // `Instant` 是单调时钟，不受改系统时间影响。
    let deadline = matches
        .get_one::<u64>("duration")
        .map(|seconds| Instant::now() + Duration::from_secs(*seconds));
    let hotkey_spec = matches
        .get_one::<String>("hotkey")
        .cloned()
        .unwrap_or_else(|| "Ctrl+Alt+M".to_owned());

    if headless || deadline.is_some() {
        return run_audio_only(engine, options, deadline);
    }
    run_desktop(engine, options, &hotkey_spec)
}

/// 无窗口模式：PipeWire 主循环占着主线程，省掉线程切换。
fn run_audio_only(
    mut engine: Engine,
    options: GraphOptions,
    deadline: Option<Instant>,
) -> anyhow::Result<ExitCode> {
    let graph = AudioGraph::new(options)?;
    engine.set_devices(graph.devices());
    record_running_state(&graph);
    announce_ready(&graph);
    report_devices(&mut engine);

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

    let saver = spawn_saver(&engine_handle, &stop);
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
    // `--duration` 到时 `run_until_with` 只是返回，落盘线程还在等，得显式停。
    stop.store(true, Ordering::Relaxed);
    shutdown(&engine_handle, saver);
    report_stop(&graph);
    Ok(ExitCode::SUCCESS)
}

/// 有窗口模式：**主线程跑 UI**，PipeWire 图放后台线程。
///
/// 窗口系统要求主线程（glutin 在别的线程建 GL 上下文会 `BadValue`），
/// 所以这里把方向反过来：音频循环进 `voxficere-audio` 线程。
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
    // pipewire-rs 的 `assert_main_thread()` 要求跑主循环的线程叫 `main`；
    // 窗口系统又要求主线程，所以这个后台线程必须借这个名字。
    let audio = std::thread::Builder::new().name("main".to_owned()).spawn({
        let engine = Arc::clone(&engine_handle);
        let stop = Arc::clone(&stop);
        move || run_audio_thread(options, engine, stop, info_tx)
    })?;

    match info_rx.recv() {
        Ok(Ok(info)) => {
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
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        if let Err(error) = signal_hook::flag::register(signal, Arc::clone(&stop)) {
            eprintln!("{APP_NAME}: 注册信号处理失败：{error}");
        }
    }

    let saver = spawn_saver(&engine_handle, &stop);

    let (action_tx, action_rx) = std::sync::mpsc::channel::<DesktopAction>();
    let power_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let tray_handle = tray::spawn(action_tx.clone(), Arc::clone(&power_flag));
    // 托盘的勾选状态跟着引擎走。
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
    drop(action_tx);

    // 桌面动作 → UI 意图：同进程走通道，UI 仍然只是控制通道的客户端。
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
    let _ = audio.join();
    let _ = hotkey_handle.take();
    let _ = power_watch.join();
    drop(tray_handle);
    shutdown(&engine_handle, saver);
    if let Err(error) = clear_audio_state() {
        eprintln!("{APP_NAME}: 清理运行状态失败：{error}");
    }
    Ok(ExitCode::SUCCESS)
}

/// 音频线程交回主线程的启动信息。
struct GraphInfo {
    devices: Vec<DeviceInfo>,
    rate: u32,
    channels: usize,
    target: Option<String>,
}

/// 后台音频线程：建图 → 上报设备 → 跑到 `stop`。
fn run_audio_thread(
    options: GraphOptions,
    engine: Arc<Mutex<Engine>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    info: std::sync::mpsc::Sender<Result<GraphInfo, String>>,
) {
    let graph = match AudioGraph::new(options) {
        Ok(graph) => graph,
        Err(error) => {
            let _ = info.send(Err(format!("音频图启动失败：{error}")));
            return;
        }
    };
    record_running_state(&graph);
    let payload = GraphInfo {
        devices: graph.devices().to_vec(),
        rate: graph.rate(),
        channels: graph.channels(),
        target: graph.target_sink(),
    };
    if info.send(Ok(payload)).is_err() {
        return;
    }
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
    report_stop(&graph);
}

/// 记录「正在运行」：崩溃后靠它把系统默认输出还原回去。
/// 让音频图跟着引擎里选定的输出设备走。
///
/// `device.select` 只改设置（控制面），真正切流要在这里做：每 tick 比对一次，
/// 变了就重建播放流并重新建链路。
///
/// 顺带纠正「选中的设备已经消失」：设备拔掉/改名后配置里还留着旧名字，不纠正
/// 就会每 tick 都发现「想要的 ≠ 当前的」而反复重建 → 持续卡顿并最终断掉。
fn sync_output_target(graph: &AudioGraph, engine: &Arc<Mutex<Engine>>) {
    let Ok(mut engine) = engine.try_lock() else {
        return;
    };
    if engine.reconcile_output_device() {
        eprintln!(
            "{APP_NAME}: 选中的输出设备已不在，改为跟随系统默认（可以先跑 `--restore-default`）"
        );
    }
    let desired = engine.output_device().map(str::to_owned);
    drop(engine);
    if desired.as_deref() != graph.target_sink().as_deref() {
        graph.set_output_target(desired);
    }
}

fn record_running_state(graph: &AudioGraph) {
    let state = AudioState::new(std::process::id(), graph.previous_default());
    if let Err(error) = save_audio_state(&state) {
        eprintln!("{APP_NAME}: 记录运行状态失败：{error}");
    }
}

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

fn report_devices_list(devices: &[DeviceInfo]) {
    if devices.is_empty() {
        eprintln!("{APP_NAME}: 未发现真实输出设备，将跟随系统默认");
    }
    for device in devices {
        let marker = if device.is_default { "*" } else { " " };
        eprintln!("{marker} {:<40} {}", device.name, device.description);
    }
}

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

fn spawn_saver(
    engine: &Arc<Mutex<Engine>>,
    stop: &Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let engine = Arc::clone(engine);
    let stop = Arc::clone(stop);
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(2000));
            let Ok(mut engine) = engine.try_lock() else {
                continue;
            };
            if let Err(error) = engine.save_config_if_dirty() {
                eprintln!("{APP_NAME}: 保存设置失败：{error}");
            }
        }
    })
}

fn shutdown(engine: &Arc<Mutex<Engine>>, saver: std::thread::JoinHandle<()>) {
    if let Ok(mut engine) = engine.try_lock()
        && let Err(error) = engine.save_config_if_dirty()
    {
        eprintln!("{APP_NAME}: 退出时保存设置失败：{error}");
    }
    let _ = saver.join();
}

/// 上次异常退出留下的默认输出，先还原再启动。
fn recover_after_crash(state: Option<&AudioState>) {
    let Some(state) = state else {
        return;
    };
    if state.owner_is_alive() {
        return;
    }
    let Some(previous) = state.previous_default.clone() else {
        let _ = clear_audio_state();
        return;
    };
    eprintln!("{APP_NAME}: 检测到上次异常退出，先把系统默认输出还原为 {previous}");
    match restore_default_sink(&previous) {
        Ok(()) => {
            let _ = clear_audio_state();
        }
        Err(error) => eprintln!("{APP_NAME}: 还原失败（继续启动）：{error}"),
    }
}

/// `--restore-default`：手动还原。
fn restore_previous_default() -> anyhow::Result<ExitCode> {
    let Some(state) = load_audio_state() else {
        eprintln!("{APP_NAME}: 没有找到需要还原的默认输出记录");
        return Ok(ExitCode::SUCCESS);
    };
    let Some(previous) = state.previous_default.clone() else {
        clear_audio_state()?;
        eprintln!("{APP_NAME}: 记录里没有可还原的默认输出");
        return Ok(ExitCode::SUCCESS);
    };
    restore_default_sink(&previous)?;
    clear_audio_state()?;
    eprintln!("{APP_NAME}: 已把系统默认输出还原为 {previous}");
    Ok(ExitCode::SUCCESS)
}

/// 扫一遍真实设备并喂给引擎（M3 起由 registry 回调持续更新）。
fn report_devices(engine: &mut Engine) {
    match list_devices() {
        Ok(devices) => {
            report_devices_list(&devices);
            engine.set_devices(devices);
        }
        Err(error) => eprintln!("{APP_NAME}: 设备枚举失败：{error}"),
    }
}
