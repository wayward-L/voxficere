// SPDX-License-Identifier: AGPL-3.0-or-later
//! voxficere 入口：单进程 GUI 应用（M0 只有命令与状态打印）。
//!
//! `--headless` 在 M1 起是真正的无 UI 常驻模式；M0 尚未接音频图，因此它和 GUI 模式
//! 目前行为一致：构造引擎、执行一条命令、退出。

use std::process::ExitCode;

use clap::{Arg, ArgAction, Command};
use serde_json::json;

use voxficere_automation::{Request, Response, handle_line};
use voxficere_engine::Engine;
use voxficere_ui_egui::APP_NAME;

fn cli() -> Command {
    Command::new("voxficere")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Linux 系统级音频增强器")
        .arg(
            Arg::new("headless")
                .long("headless")
                .action(ArgAction::SetTrue)
                .help("不启动 UI，仅运行引擎（M1 起接音频图）"),
        )
        .arg(
            Arg::new("command")
                .long("command")
                .value_name("JSON")
                .help("执行一条 JSON 命令后退出，例如 {\"id\":\"app.status\",\"params\":{}}"),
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

fn run() -> anyhow::Result<ExitCode> {
    let matches = cli().get_matches();
    let headless = matches.get_flag("headless");
    let command = matches.get_one::<String>("command").cloned();
    let mut engine = Engine::new();

    let line = match command {
        Some(raw) => raw,
        None => serde_json::to_string(&Request::new("app.status", json!({})))?,
    };

    let output = handle_line(&mut engine, &line);
    print!("{output}");

    let response: Response = serde_json::from_str(output.trim_end())?;
    if !response.ok {
        return Ok(ExitCode::FAILURE);
    }
    if !headless {
        // M4 才起 egui；M0 明确告知，而不是假装有界面。
        eprintln!("{APP_NAME}: UI 尚未实现（M4），当前仅引擎模式");
    }
    Ok(ExitCode::SUCCESS)
}
