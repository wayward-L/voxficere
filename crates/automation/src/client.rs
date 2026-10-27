// SPDX-License-Identifier: AGPL-3.0-or-later
//! 控制通道的客户端。
//!
//! UI、CLI、脚本都用这一个客户端：连 `control.sock`、发一行 JSONL、读一行响应。
//! 它没有特权，和外部进程走的是完全相同的协议（ADR-0012、ADR-0021）。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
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

/// 控制通道客户端（同步、按行）。
#[derive(Debug)]
pub struct ControlClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    seq: u64,
}

impl ControlClient {
    /// 连到指定的 socket。
    pub fn connect(path: impl AsRef<Path>) -> Result<Self, ClientError> {
        let path = path.as_ref();
        let stream = UnixStream::connect(path).map_err(|source| ClientError::Connect {
            path: path.to_path_buf(),
            source,
        })?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let writer = stream.try_clone()?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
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

        let mut response = String::new();
        let read = self.reader.read_line(&mut response)?;
        if read == 0 {
            return Err(ClientError::Protocol("服务端关闭了连接".to_owned()));
        }
        let value: Value = serde_json::from_str(&response)
            .map_err(|error| ClientError::Protocol(format!("{error}: {}", response.trim())))?;

        if value.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
        let error = value.get("error").cloned().unwrap_or(Value::Null);
        Err(ClientError::Remote {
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
        })
    }

    /// 连上就跑一条命令（一次性脚本用）。
    pub fn call_once(id: &str, params: Value) -> Result<Value, ClientError> {
        Self::connect_default()?.call(id, params)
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
}
