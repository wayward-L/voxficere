// SPDX-License-Identifier: AGPL-3.0-or-later
//! MCP server 的进程入口：把 stdin/stdout 接到 [`voxficere_automation::mcp`]。
//!
//! 只做三件事：
//!
//! 1. 用 [`LazyClient`] 当后端——实例没起来也能回答 `initialize` / `tools/list`，
//!    真正调用工具时才连 `control.sock`；
//! 2. 把协议循环跑在 stdin/stdout 上；
//! 3. 诊断写 stderr。**stdout 是协议流**，混进任何一个字节都会让客户端解析失败
//!    （这是 MCP server 最常见的翻车点，ADR-0037 里专门记了）。
//!
//! 用法（在 MCP 客户端里配置）：
//!
//! ```jsonc
//! { "mcpServers": { "voxficere": { "command": "voxficere-mcp" } } }
//! ```
//!
//! 退出码：stdin 关闭（客户端关掉会话）或写协议失败时正常退出；退出不会动
//! voxficere 本身——那是另一个进程。

use std::io::{self, Write};

use voxficere_automation::mcp::{LazyClient, serve};

fn main() -> std::process::ExitCode {
    // 后端懒连接：这里不碰 socket，即使 voxficere 没跑也能完成 MCP 握手。
    let client = LazyClient::new();
    let stdin = io::stdin();
    let stdout = io::stdout();

    match serve(client, stdin.lock(), stdout.lock()) {
        Ok(()) => {
            let _ = writeln!(io::stderr(), "voxficere-mcp: stdin 已关闭，退出");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            // 写不出去（客户端提前关管道）是正常收尾，不该当成崩溃刷一屏错误。
            let _ = writeln!(io::stderr(), "voxficere-mcp: 协议通道中断：{error}");
            std::process::ExitCode::from(1)
        }
    }
}
