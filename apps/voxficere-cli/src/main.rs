// SPDX-License-Identifier: AGPL-3.0-or-later
//! `voxficere-cli`：与 GUI 走同一套命令的终端入口。
//!
//! 连 `$XDG_RUNTIME_DIR/voxficere/control.sock`，发一行 JSON、读一行响应。
//! 命令 id 与参数与引擎注册表完全一致。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Arg, Command};

fn cli() -> Command {
    Command::new("voxficere-cli")
        .version(env!("CARGO_PKG_VERSION"))
        .about("voxficere 控制通道客户端")
        .arg(
            Arg::new("json")
                .value_name("JSON")
                .help("原样发送一条 JSON 请求；省略时发送 app.status")
                .num_args(0..=1),
        )
        .arg(
            Arg::new("socket")
                .long("socket")
                .value_name("PATH")
                .value_parser(clap::value_parser!(PathBuf))
                .help("覆盖控制 socket 路径"),
        )
}

fn main() -> ExitCode {
    let matches = cli().get_matches();
    let request = matches
        .get_one::<String>("json")
        .cloned()
        .unwrap_or_else(|| r#"{"id":"app.status","seq":1}"#.to_owned());

    let path = match matches.get_one::<PathBuf>("socket") {
        Some(path) => path.clone(),
        None => match voxficere_format::paths::control_socket() {
            Ok(path) => path,
            Err(error) => {
                eprintln!("voxficere-cli: {error}");
                return ExitCode::FAILURE;
            }
        },
    };

    let Ok(stream) = UnixStream::connect(&path) else {
        eprintln!(
            "voxficere-cli: 连不上控制 socket（{}），voxficere 在运行吗？",
            path.display()
        );
        return ExitCode::FAILURE;
    };

    let Ok(mut writer) = stream.try_clone() else {
        eprintln!("voxficere-cli: 复制 socket 句柄失败");
        return ExitCode::FAILURE;
    };
    let mut reader = BufReader::new(stream);

    if writeln!(writer, "{request}").is_err() || writer.flush().is_err() {
        eprintln!("voxficere-cli: 发送请求失败");
        return ExitCode::FAILURE;
    }

    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => {
            eprintln!("voxficere-cli: 连接被对端关闭");
            ExitCode::FAILURE
        }
        Ok(_) => {
            print!("{line}");
            let ok = serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .and_then(|value| value.get("ok").and_then(serde_json::Value::as_bool))
                .unwrap_or(false);
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("voxficere-cli: 读取响应失败：{error}");
            ExitCode::FAILURE
        }
    }
}
