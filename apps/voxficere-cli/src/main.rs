// SPDX-License-Identifier: AGPL-3.0-or-later
//! `voxficere-cli`：与 GUI 走同一套命令的终端入口。
//!
//! 连 `$XDG_RUNTIME_DIR/voxficere/control.sock`，发一行 JSON、读一行响应。
//! 命令 id 与参数与引擎注册表完全一致。
//!
//! 一次调用只做一件事：发一条请求、打印一行响应、按成败给退出码。
//! - 不带参数时发送 `{"id":"app.status","seq":1}`（最常用的查看状态）；
//! - 带一个位置参数时原样发送（例如 `'{"id":"dsp.set_effect","params":{...}}'`）；
//! - `--socket <PATH>` 覆盖路径（沙箱/多实例联调，与 `VOXFICERE_CONTROL_SOCKET`
//!   的用途相同，但只作用于这一次调用）。
//!
//! 输出约定：stdout 只有服务端返回的那一行 JSON（可直接接 `jq`），诊断信息一律走
//! stderr；退出码 `SUCCESS` 当且仅当响应里 `ok == true`，其余情况（连不上、写失败、
//! 读失败、坏 JSON、引擎拒绝）都是 `FAILURE`（1）。它刻意不复用 `ControlClient`：
//! 没有事件要收、没有并发请求要配对，一次读写就够，省掉一个后台线程。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Arg, Command};

/// 命令行定义。
///
/// `json` 是可选的位置参数（`num_args(0..=1)`）：这样 `voxficere-cli` 与
/// `voxficere-cli '<json>'` 都合法；帮助文本里强调「原样发送」，CLI 不做任何校验，
/// 参数形状由引擎/协议层判定，错误会结构化回到 stdout 的响应里。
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

/// 入口：发一条请求，按响应退出。
///
/// 所有失败路径都先往 stderr 写一句能直接读懂的诊断（谁、哪一步、为什么），
/// 再返回 `ExitCode::FAILURE`；不会 panic，也不留半行 stdout 输出。
fn main() -> ExitCode {
    let matches = cli().get_matches();
    let request = matches
        .get_one::<String>("json")
        .cloned()
        .unwrap_or_else(|| r#"{"id":"app.status","seq":1}"#.to_owned());

    // 路径解析顺序：显式 `--socket` > `voxficere_format::paths::control_socket()`
    // （后者内部会先看 `VOXFICERE_CONTROL_SOCKET`，再看 XDG 运行目录）。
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

    // 连不上通常意味着「voxficere 没在运行」，提示语要直说，别只回一个 errno。
    let Ok(stream) = UnixStream::connect(&path) else {
        eprintln!(
            "voxficere-cli: 连不上控制 socket（{}），voxficere 在运行吗？",
            path.display()
        );
        return ExitCode::FAILURE;
    };

    // 写半边用克隆；读半边交给 BufReader。两个句柄共享同一个连接的收发方向。
    let Ok(mut writer) = stream.try_clone() else {
        eprintln!("voxficere-cli: 复制 socket 句柄失败");
        return ExitCode::FAILURE;
    };
    let mut reader = BufReader::new(stream);

    // 请求必须单独成行（服务端按行分帧）；`flush` 不能省，否则可能一直留在用户态缓冲里。
    if writeln!(writer, "{request}").is_err() || writer.flush().is_err() {
        eprintln!("voxficere-cli: 发送请求失败");
        return ExitCode::FAILURE;
    }

    let mut line = String::new();
    match reader.read_line(&mut line) {
        // Ok(0) = 对端在读完请求前就关了连接（服务端崩溃/被 kill）。
        Ok(0) => {
            eprintln!("voxficere-cli: 连接被对端关闭");
            ExitCode::FAILURE
        }
        Ok(_) => {
            // 原样打印服务端那一行（它已经以换行结尾），不重新序列化：脚本看到的就是
            // 协议原文，字段顺序、浮点表示都不会被 CLI 改变。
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
