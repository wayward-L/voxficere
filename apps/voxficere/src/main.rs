// SPDX-License-Identifier: AGPL-3.0-or-later
//! voxficere 入口：单进程应用（M1 = 音频图常驻，UI 在 M4）。
//!
//! 两种用法：
//! - `--command <JSON>`：执行一条命令后退出（与 CLI 等价，便于脚本与测试）。
//! - 默认：建立 PipeWire 图，注册虚拟输出设备 `voxficere`，常驻直到 Ctrl-C；
//!   `--duration <秒>` 让它自己退出，供 e2e 测试使用。

use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Arg, ArgAction, Command};
use voxficere_audio_io::{AudioGraph, GraphOptions, list_devices, restore_default_sink};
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

    let target = matches.get_one::<String>("device").cloned();
    // 引擎 → 音频线程的参数通道：无锁队列，音频回调每 quantum 取一次。
    let commands = Arc::new(CommandQueue::new());
    engine.set_command_queue(commands.clone());
    let options = GraphOptions {
        target_sink: target,
        quantum: None,
        previous_default: fallback_previous,
        commands: Some(commands),
    };
    let graph = AudioGraph::new(options)?;
    engine.set_devices(graph.devices());

    // 记下「接管前的系统默认输出」：进程要是被 kill -9，下次启动靠它还原。
    if let Err(error) = save_audio_state(&AudioState::new(
        std::process::id(),
        graph.previous_default(),
    )) {
        eprintln!("{APP_NAME}: 写入运行状态失败（崩溃恢复将不可用）：{error}");
    }

    // 没有 `--duration` 就是常驻模式；`Instant` 是单调时钟，不受改系统时间影响。
    let deadline = matches
        .get_one::<u64>("duration")
        .map(|seconds| Instant::now() + Duration::from_secs(*seconds));

    eprintln!(
        "{APP_NAME}: 虚拟输出设备 `{}` 已就绪（{} Hz / {} 声道），播放到 {}",
        voxficere_audio_io::VIRTUAL_SINK_NAME,
        graph.rate(),
        graph.channels(),
        graph
            .target_sink()
            .unwrap_or_else(|| "系统默认设备".to_owned())
    );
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

    // 托盘与热键只在真正的桌面模式（非 headless、非常驻退出）里挂。
    let mut tray_handle = None;
    let mut _hotkey = None;
    let power_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let ui_thread = if !headless && deadline.is_none() {
        let (action_tx, action_rx) = std::sync::mpsc::channel::<DesktopAction>();
        tray_handle = Some(tray::spawn(action_tx.clone(), Arc::clone(&power_flag)));

        let spec = matches
            .get_one::<String>("hotkey")
            .map(String::as_str)
            .unwrap_or("Ctrl+Alt+M");
        match hotkey::parse(spec).map_err(|error| error.to_string()) {
            Ok(combo) => {
                let described = combo.describe();
                match hotkey::spawn(combo, action_tx.clone()) {
                    Ok(handle) => {
                        eprintln!("{APP_NAME}: 全局热键 {described}（切换处理开关）");
                        _hotkey = Some(handle);
                    }
                    Err(error) => eprintln!("{APP_NAME}: 热键不可用：{error}"),
                }
            }
            Err(error) => eprintln!("{APP_NAME}: 热键写法无效（{spec}）：{error}"),
        }
        drop(action_tx);

        // 桌面动作 → UI 意图：同进程内用通道，UI 仍然只是控制通道的客户端。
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
        let stop_for_ui = Arc::clone(&stop);
        Some(std::thread::spawn(move || {
            if let Err(error) = voxficere_ui_egui::run_with_intents(Some(intent_rx)) {
                eprintln!("{APP_NAME}: 主窗口不可用：{error}");
            }
            stop_for_ui.store(true, std::sync::atomic::Ordering::Relaxed);
        }))
    } else {
        None
    };
    let tray_for_loop = tray_handle.clone();

    // 设置落盘：控制通道写一次、这里隔 2 秒存一次，避免每条命令都碰磁盘。
    let saver = {
        let engine_for_saver = Arc::clone(&engine_handle);
        let stop_for_saver = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop_for_saver.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(2000));
                let Ok(mut engine) = engine_for_saver.try_lock() else {
                    continue;
                };
                if let Err(error) = engine.save_config_if_dirty() {
                    eprintln!("{APP_NAME}: 保存设置失败：{error}");
                }
            }
        })
    };

    graph.run_until_with(deadline, || {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        if let Ok(mut engine) = engine_handle.try_lock() {
            engine.set_devices(graph.devices());
            engine.set_stats(graph.stats());
            if let Some(tray) = tray_for_loop.as_ref() {
                tray.set_power(engine.power());
            }
        }
        true
    });

    // 落盘线程靠这个 flag 退出：`--duration` 到时 `run_until_with` 只是返回，
    // 不会替我们置位，所以这里必须显式停一下，否则 join 会一直等。
    stop.store(true, std::sync::atomic::Ordering::Relaxed);

    if let Some(handle) = ui_thread {
        let _ = handle.join();
    }

    // 退出前把最后一次改动落盘（常驻模式尤其重要）。
    if let Ok(mut engine) = engine_handle.try_lock()
        && let Err(error) = engine.save_config_if_dirty()
    {
        eprintln!("{APP_NAME}: 退出时保存设置失败：{error}");
    }
    let _ = saver.join();

    if let Err(error) = clear_audio_state() {
        eprintln!("{APP_NAME}: 清理运行状态失败：{error}");
    }

    eprintln!(
        "{APP_NAME}: 停止（采集 {} 帧，播放 {} 帧，重建 {} 次{}）",
        graph.captured_frames(),
        graph.played_frames(),
        graph.rebuilds(),
        graph
            .last_error()
            .map(|error| format!("，最近错误：{error}"))
            .unwrap_or_default()
    );
    Ok(ExitCode::SUCCESS)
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
            if devices.is_empty() {
                eprintln!("{APP_NAME}: 未发现真实输出设备，将跟随系统默认");
            }
            for device in &devices {
                let marker = if device.is_default { "*" } else { " " };
                eprintln!("{marker} {:<40} {}", device.name, device.description);
            }
            engine.set_devices(devices);
        }
        Err(error) => eprintln!("{APP_NAME}: 设备枚举失败：{error}"),
    }
}
