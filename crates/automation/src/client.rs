// SPDX-License-Identifier: AGPL-3.0-or-later
//! 控制通道的客户端。
//!
//! UI、CLI、脚本都用这一个客户端：连 `control.sock`、发一行 JSONL、读一行响应。
//! 它没有特权，和外部进程走的是完全相同的协议（ADR-0012、ADR-0021）。

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use serde_json::{Value, json};
use thiserror::Error;

/// 客户端错误。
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
    #[error("{message}")]
    Remote {
        /// 错误码，例如 `rejected`。
        code: String,
        /// 人类可读的消息。
        message: String,
    },
}

/// 收到的事件（服务端在变更类命令成功后广播）。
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
    writer: UnixStream,
    inbox: Receiver<Value>,
    pending: VecDeque<Value>,
    seq: u64,
}

impl std::fmt::Debug for ControlClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlClient")
            .field("seq", &self.seq)
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

impl ControlClient {
    /// 连到指定的 socket。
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
    pub fn connect_default() -> Result<Self, ClientError> {
        let path = voxficere_format::paths::control_socket()
            .map_err(|error| ClientError::Protocol(format!("找不到控制通道路径: {error}")))?;
        Self::connect(path)
    }

    /// 发一条命令，拿到 `result`。
    ///
    /// 引擎返回结构化错误时转成 [`ClientError::Remote`]，调用方按 `code` 判断。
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
    pub fn call_once(id: &str, params: Value) -> Result<Value, ClientError> {
        Self::connect_default()?.call(id, params)
    }
}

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

    fn socket_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("临时目录")
    }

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
