// SPDX-License-Identifier: AGPL-3.0-or-later
//! 控制通道的客户端。
//!
//! UI、CLI、脚本都用这一个客户端：连 `control.sock`、发一行 JSONL、读一行响应。
//! 它没有特权，和外部进程走的是完全相同的协议（ADR-0012、ADR-0021）。
//!
//! 线程模型（ADR-0024）：写半边留在 `ControlClient` 里，读半边交给一个后台线程，
//! 读到的每一行经 `mpsc` 交给调用方。于是「响应」与「广播事件」在同一根 socket 上
//! 交错到达也不会配错：`call()` 只接受 `seq` 等于本次请求的那一行，事件进 `pending`
//! 由 `try_event()`/`next_event()` 消费。
//!
//! 代价：同一时刻一个连接上只能有一个在途请求（UI/CLI 都是串行调用，够用）；而且
//! 每次 `call()` 最多等 5 秒，超时后迟到的响应会被后续调用按 `seq` 丢掉。

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use serde_json::{Value, json};
use thiserror::Error;

/// 客户端错误。
///
/// 调用方按变体分支：`Connect` 表示「实例没在跑」（CLI 打一句提示退出），`Remote`
/// 表示「引擎拒绝了命令」（带稳定 `code`，与协议里的 `ErrorBody.code` 同值），
/// 其余属于通道/协议故障。
#[derive(Debug, Error)]
pub enum ClientError {
    /// 连不上（实例没在跑，或路径不对）。
    #[error("连不上控制通道 {path}: {source}")]
    Connect {
        /// socket 路径。
        path: PathBuf,
        /// 底层错误。
        source: std::io::Error,
    },
    /// socket 读写失败。
    #[error("控制通道 I/O 失败: {0}")]
    Io(#[from] std::io::Error),
    /// 对方回的不是 JSON，或形状不对。
    #[error("控制通道协议错误: {0}")]
    Protocol(String),
    /// 引擎拒绝了这条命令（结构化错误，原样带回）。
    ///
    /// `Display` 只打印 `message`，因为 CLI 直接把它当人话输出；需要分支时读 `code`。
    #[error("{message}")]
    Remote {
        /// 错误码，例如 `rejected`。
        code: String,
        /// 人类可读的消息。
        message: String,
    },
}

/// 收到的事件（服务端在变更类命令成功后广播）。
///
/// 与协议层的 [`crate::Event`] 区别：这里已经丢掉「是不是一行事件」的原始 JSON，
/// 只留事件名与参数；参数原样透传（目前 `state.changed` 的 payload 是
/// `{"command":"<命令 id>"}`）。
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// 事件名，目前只有 `state.changed`。
    pub name: String,
    /// 事件参数原样（`state.changed` 里带 `command`）。
    pub params: Value,
}

/// 控制通道客户端。
///
/// 读的一半交给后台线程：`call()` 只等与本次 `seq` 匹配的那一行，广播事件则排队
/// 等 `try_event()` 取走，不会把事件误当响应（ADR-0021 的 JSONL 是双工的）。
pub struct ControlClient {
    /// 写半边（`connect` 时从同一个 `UnixStream` 克隆，读半边归后台线程）。
    writer: UnixStream,
    /// 后台读线程交出的一行行 JSON（已解析）。
    inbox: Receiver<Value>,
    /// `call()` 期间到达的事件先存这里，避免被当成响应丢掉。
    pending: VecDeque<Value>,
    /// 本条连接已发出的请求数，`call()` 每发一条自增，用于配对响应。
    seq: u64,
}

impl std::fmt::Debug for ControlClient {
    /// 手写 `Debug`：`UnixStream`/`Receiver` 没有有意义的表示，只暴露足以排障的状态。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlClient")
            .field("seq", &self.seq)
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

impl ControlClient {
    /// 连到指定的 socket。
    ///
    /// 做四件事：
    /// 1. `UnixStream::connect`（失败就是 [`ClientError::Connect`]，路径一起带上；
    ///    不用 `?` 转 `Io`，因为「实例没在跑」是最常见的错误，要能一眼区分）；
    /// 2. 设 5 秒写超时，防止对端不读导致 `write_all` 永久阻塞；
    /// 3. 克隆出写半边；
    /// 4. 起后台读线程，把每行解析成 `Value` 送进 `mpsc`。
    ///
    /// 读线程遇到 I/O 错误、坏 JSON 或 receiver 被丢弃就退出（`break`），此后
    /// `call()` 会收到 `Disconnected` 并报「服务端关闭了连接」。空行直接跳过。
    pub fn connect(path: impl AsRef<Path>) -> Result<Self, ClientError> {
        let path = path.as_ref();
        let stream = UnixStream::connect(path).map_err(|source| ClientError::Connect {
            path: path.to_path_buf(),
            source,
        })?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let writer = stream.try_clone()?;
        let (sender, inbox) = mpsc::channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stream);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                // 协议只承诺「一行一个 JSON」：解析失败说明对端坏了，关掉连接比猜下去安全。
                let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                    break;
                };
                if sender.send(value).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            writer,
            inbox,
            pending: VecDeque::new(),
            seq: 0,
        })
    }

    /// 连到默认位置（`$VOXFICERE_CONTROL_SOCKET` 优先，其次 XDG 运行目录）。
    ///
    /// 路径解析统一交给 `voxficere_format::paths::control_socket`，保证客户端与服务端
    /// 用的是同一条规则（沙箱/多实例联调时用环境变量整条覆盖）。
    pub fn connect_default() -> Result<Self, ClientError> {
        let path = voxficere_format::paths::control_socket()
            .map_err(|error| ClientError::Protocol(format!("找不到控制通道路径: {error}")))?;
        Self::connect(path)
    }

    /// 发一条命令，拿到 `result`。
    ///
    /// 引擎返回结构化错误时转成 [`ClientError::Remote`]，调用方按 `code` 判断。
    ///
    /// 流程：`seq += 1` → 写一行请求 → 循环读 inbox，最多等 5 秒：
    /// - 带 `event` 字段的行入 `pending`（广播不能当响应）；
    /// - `seq` 不匹配的行直接丢（超时那次的迟到响应，或别人的）；
    /// - `ok == true` 取 `result`（缺省 `null`）；
    /// - `ok == false` 取 `error.code`/`error.message`，缺字段时兜底为
    ///   `"unknown"`/「引擎拒绝了这条命令」，保证不会因为对方少写字段而 panic。
    pub fn call(&mut self, id: &str, params: Value) -> Result<Value, ClientError> {
        self.seq = self.seq.saturating_add(1);
        let request = json!({ "id": id, "params": params, "seq": self.seq });
        let mut line = serde_json::to_string(&request)
            .map_err(|error| ClientError::Protocol(error.to_string()))?;
        line.push('\n');
        self.writer.write_all(line.as_bytes())?;
        self.writer.flush()?;

        loop {
            let value = match self.inbox.recv_timeout(Duration::from_secs(5)) {
                Ok(value) => value,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(ClientError::Protocol("等待响应超时".to_owned()));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(ClientError::Protocol("服务端关闭了连接".to_owned()));
                }
            };
            if value.get("event").is_some() {
                self.pending.push_back(value);
                continue;
            }
            // 只认本次请求的 seq；迟到响应丢弃，不影响后续调用重新配对。
            if value.get("seq").and_then(Value::as_u64) != Some(self.seq) {
                continue;
            }
            if value.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
            let error = value.get("error").cloned().unwrap_or(Value::Null);
            return Err(ClientError::Remote {
                code: error
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("引擎拒绝了这条命令")
                    .to_owned(),
            });
        }
    }

    /// 取一个已到达的事件（不阻塞）；没有就返回 `None`。
    ///
    /// 先清 `pending`（`call()` 期间攒下的），再从 inbox 里找事件；inbox 里拿到响应行
    /// 就先塞回 `pending`（它可能是别的调用迟到的响应），继续找下一个，保证「取事件」
    /// 永远不会把响应行吞掉。
    pub fn try_event(&mut self) -> Option<Event> {
        if let Some(value) = self.pending.pop_front() {
            return Some(to_event(value));
        }
        loop {
            match self.inbox.try_recv() {
                Ok(value) if value.get("event").is_some() => return Some(to_event(value)),
                Ok(value) => self.pending.push_back(value),
                Err(_) => return None,
            }
        }
    }

    /// 等一个事件，超时返回 `None`。
    ///
    /// 与 [`ControlClient::try_event`] 的区别是「等」：先取现成的，没有就阻塞最多
    /// `timeout`。注意一次 `recv_timeout` 只检查一行——如果先到的是非事件行（迟到
    /// 的响应），它会被塞回 `pending` 并返回 `None`，即使事件紧随其后；调用方在下一轮
    /// 再取即可（UI 每帧轮询，不会漏）。
    pub fn next_event(&mut self, timeout: Duration) -> Option<Event> {
        if let Some(event) = self.try_event() {
            return Some(event);
        }
        match self.inbox.recv_timeout(timeout) {
            Ok(value) if value.get("event").is_some() => Some(to_event(value)),
            Ok(value) => {
                self.pending.push_back(value);
                None
            }
            Err(_) => None,
        }
    }

    /// 连上就跑一条命令（一次性脚本用）。
    ///
    /// 等价于 `connect_default()?.call(id, params)`，省掉持有客户端的样板代码。
    pub fn call_once(id: &str, params: Value) -> Result<Value, ClientError> {
        Self::connect_default()?.call(id, params)
    }
}

/// 把协议层的一行 JSON 转成事件。
///
/// `event` 缺省时回落为 `state.changed`（历史容错：极老的实现只写 params），
/// `params` 缺省为 `null`。正常协议下这两个字段一定存在，回落分支只为不 panic。
fn to_event(value: Value) -> Event {
    Event {
        name: value
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or("state.changed")
            .to_owned(),
        params: value.get("params").cloned().unwrap_or(Value::Null),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::ControlServer;
    use voxficere_engine::Engine;

    /// 每个测试一个临时目录，socket 路径互不冲突，测试可以并行跑。
    fn socket_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("临时目录")
    }

    /// 端到端最小路径：起服务 → 连客户端 → 调 `dsp.set_effect` → 断言 result。
    /// 守住「客户端与真实 socket 服务端的协议形状一致」。
    #[test]
    fn calls_a_command_over_the_socket() {
        let dir = socket_dir();
        let path = dir.path().join("control.sock");
        let server = ControlServer::bind(&path, Engine::new()).expect("bind");
        let stop = server.stop_flag();
        let handle = std::thread::spawn(move || server.run());

        let mut client = ControlClient::connect(&path).expect("connect");
        let result = client
            .call("dsp.set_effect", json!({"effect": "bass", "value": 7.5}))
            .expect("call");
        assert_eq!(result["effect"], json!("bass"));
        assert_eq!(result["value"], json!(7.5));

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
    }

    /// 引擎拒绝时，错误码必须穿过 socket 原样送到调用方（`Remote.code`），
    /// 不能退化成笼统的 I/O 或协议错误。
    #[test]
    fn remote_errors_keep_their_code() {
        let dir = socket_dir();
        let path = dir.path().join("control.sock");
        let server = ControlServer::bind(&path, Engine::new()).expect("bind");
        let stop = server.stop_flag();
        let handle = std::thread::spawn(move || server.run());

        let mut client = ControlClient::connect(&path).expect("connect");
        let error = client
            .call("dsp.set_effect", json!({"effect": "bass", "value": 99.0}))
            .expect_err("应该被拒绝");
        match error {
            ClientError::Remote { code, .. } => assert_eq!(code, "rejected"),
            other => panic!("期望 Remote，拿到 {other:?}"),
        }

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
    }

    /// 广播契约：A 客户端改状态，B 客户端必须收到 `state.changed`，payload 里带
    /// 触发它的命令 id。先各自跑一次 `app.status` 是同步手段：服务端 accept 是 20 ms
    /// 轮询驱动的，不先往返一次就无法确定两条连接都已被 accept 并登记进广播列表，
    /// 立刻发变更命令可能让广播漏掉尚未登记的那条。
    #[test]
    fn state_changes_are_pushed_to_other_clients() {
        let dir = socket_dir();
        let path = dir.path().join("control.sock");
        let server = ControlServer::bind(&path, Engine::new()).expect("bind");
        let stop = server.stop_flag();
        let handle = std::thread::spawn(move || server.run());

        let mut writer = ControlClient::connect(&path).expect("connect writer");
        let mut listener = ControlClient::connect(&path).expect("connect listener");
        // 先各自跑一次只读命令，确保服务端已经把两条连接注册进广播列表。
        writer.call("app.status", json!({})).expect("status writer");
        listener
            .call("app.status", json!({}))
            .expect("status listener");

        writer
            .call("dsp.set_effect", json!({"effect": "bass", "value": 4.0}))
            .expect("set effect");

        let event = listener
            .next_event(Duration::from_secs(2))
            .expect("应该收到 state.changed");
        assert_eq!(event.name, "state.changed");
        assert_eq!(event.params["command"], json!("dsp.set_effect"));

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
    }

    /// 只读命令不广播：`app.status` 成功三次，监听端在 300 ms 内不应收到任何事件。
    /// 守的是服务端 `READ_ONLY` 白名单（改状态才广播），顺带证明客户端不会把
    /// 响应误判成事件。
    #[test]
    fn read_only_commands_do_not_broadcast() {
        let dir = socket_dir();
        let path = dir.path().join("control.sock");
        let server = ControlServer::bind(&path, Engine::new()).expect("bind");
        let stop = server.stop_flag();
        let handle = std::thread::spawn(move || server.run());

        let mut writer = ControlClient::connect(&path).expect("connect writer");
        let mut listener = ControlClient::connect(&path).expect("connect listener");
        writer.call("app.status", json!({})).expect("status writer");
        listener
            .call("app.status", json!({}))
            .expect("status listener");
        writer.call("app.status", json!({})).expect("status again");

        assert!(
            listener.next_event(Duration::from_millis(300)).is_none(),
            "只读命令不该广播"
        );

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
    }
}
