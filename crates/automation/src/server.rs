// SPDX-License-Identifier: AGPL-3.0-or-later
//! 控制通道的服务端：`$XDG_RUNTIME_DIR/voxficere/control.sock`（JSONL 双工、0600）。
//!
//! 每个连接一个线程，进程内只有 engine 一把互斥锁；音频线程从不碰这里。
//! 变更类命令成功后会向所有连接广播 `state.changed` 事件。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use voxficere_engine::Engine;

use crate::handle_line;

/// 只读命令：成功时不必广播事件。
const READ_ONLY: [&str; 3] = ["app.status", "stream.status", "device.list"];

type SharedEngine = Arc<Mutex<Engine>>;
type ClientHandle = Arc<Mutex<UnixStream>>;
type SharedClients = Arc<Mutex<Vec<ClientHandle>>>;

/// 监听控制 socket，直到停止标志被置位。
pub struct ControlServer {
    listener: UnixListener,
    path: PathBuf,
    engine: SharedEngine,
    clients: SharedClients,
    stop: Arc<AtomicBool>,
}

impl ControlServer {
    /// 绑定 socket；父目录不存在时创建，权限收紧到 0600。
    pub fn bind(path: impl AsRef<Path>, engine: Engine) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // 上一次异常退出可能留下陈旧 socket。
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            listener,
            path,
            engine: Arc::new(Mutex::new(engine)),
            clients: Arc::new(Mutex::new(Vec::new())),
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    /// 停止标志：主循环收到 `app.quit` 后据此退出。
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }

    /// 共享的 engine 句柄：主循环用它刷新设备列表与统计。
    pub fn engine(&self) -> SharedEngine {
        self.engine.clone()
    }

    /// 阻塞运行，直到被要求停止；退出时删除 socket 文件。
    pub fn run(self) -> std::io::Result<()> {
        self.listener.set_nonblocking(true)?;
        while !self.stop.load(Ordering::Relaxed) {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    // 广播要能写同一个 socket，所以注册的是写半边的共享句柄。
                    let Ok(write_half) = stream.try_clone() else {
                        continue;
                    };
                    let handle: ClientHandle = Arc::new(Mutex::new(write_half));
                    if let Ok(mut clients) = self.clients.lock() {
                        clients.push(handle.clone());
                    }
                    let engine = self.engine.clone();
                    let clients = self.clients.clone();
                    let stop = self.stop.clone();
                    std::thread::spawn(move || {
                        serve_client(engine, clients.clone(), stop, stream, handle.clone());
                        unregister(&clients, &handle);
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => return Err(error),
            }
        }
        let _ = std::fs::remove_file(&self.path);
        Ok(())
    }
}

fn unregister(clients: &SharedClients, handle: &ClientHandle) {
    if let Ok(mut clients) = clients.lock() {
        clients.retain(|client| !Arc::ptr_eq(client, handle));
    }
}

fn serve_client(
    engine: SharedEngine,
    clients: SharedClients,
    stop: Arc<AtomicBool>,
    stream: UnixStream,
    handle: ClientHandle,
) {
    let mut reader = BufReader::new(stream);

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return,
            Ok(_) => {}
            Err(_) => return,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let id = serde_json::from_str::<Value>(trimmed)
            .ok()
            .and_then(|value| value.get("id").and_then(Value::as_str).map(str::to_owned));

        let response = {
            let Ok(mut engine) = engine.lock() else {
                return;
            };
            handle_line(&mut engine, trimmed)
        };

        let is_ok = serde_json::from_str::<Value>(&response)
            .ok()
            .and_then(|value| value.get("ok").and_then(Value::as_bool))
            .unwrap_or(false);

        let written = match handle.lock() {
            Ok(mut writer) => {
                writer.write_all(response.as_bytes()).is_ok() && writer.flush().is_ok()
            }
            Err(_) => false,
        };
        if !written {
            return;
        }

        if let Some(id) = id {
            if is_ok && !READ_ONLY.contains(&id.as_str()) {
                broadcast(&clients, &id);
            }
            if id == "app.quit" {
                stop.store(true, Ordering::Relaxed);
                return;
            }
        }
    }
}

fn broadcast(clients: &SharedClients, command: &str) {
    let event = serde_json::json!({
        "event": "state.changed",
        "params": { "command": command },
    });
    let mut line = event.to_string();
    line.push('\n');

    let Ok(mut guard) = clients.lock() else {
        return;
    };
    guard.retain_mut(|client| match client.lock() {
        Ok(mut stream) => stream.write_all(line.as_bytes()).is_ok() && stream.flush().is_ok(),
        Err(_) => false,
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::Ordering;

    use super::*;

    fn socket_path(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("voxficere-ctl-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        base.join("control.sock")
    }

    fn start(path: &Path) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let server = ControlServer::bind(path, Engine::new()).expect("绑定 socket 应当成功");
        let stop = server.stop_flag();
        let handle = std::thread::spawn(move || server.run().expect("服务端应当正常退出"));
        (stop, handle)
    }

    fn exchange(path: &Path, request: &str) -> String {
        let stream = UnixStream::connect(path).expect("应当连上服务端");
        let mut writer = stream.try_clone().expect("复制句柄应当成功");
        let mut reader = BufReader::new(stream);
        writeln!(writer, "{request}").expect("写请求应当成功");
        writer.flush().expect("flush 应当成功");
        let mut line = String::new();
        reader.read_line(&mut line).expect("读响应应当成功");
        line
    }

    #[test]
    fn control_channel_round_trips_and_restricts_permissions() {
        let path = socket_path("roundtrip");
        let (stop, handle) = start(&path);

        let mode = std::fs::metadata(&path)
            .expect("socket 存在")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "socket 必须只有本人可读写");

        let response = exchange(&path, r#"{"id":"app.status","seq":1}"#);
        assert!(response.contains(r#""ok":true"#), "响应：{response}");
        assert!(response.contains(r#""revision":0"#), "响应：{response}");

        let changed = exchange(
            &path,
            r#"{"id":"dsp.set_effect","params":{"effect":"bass","value":6},"seq":2}"#,
        );
        assert!(changed.contains(r#""ok":true"#), "响应：{changed}");
        assert!(changed.contains(r#""revision":1"#), "响应：{changed}");

        stop.store(true, Ordering::Relaxed);
        handle.join().expect("服务端线程应当结束");
        assert!(!path.exists(), "退出后 socket 文件应当被删除");
    }

    #[test]
    fn malformed_request_gets_structured_error() {
        let path = socket_path("malformed");
        let (stop, handle) = start(&path);

        let response = exchange(&path, "not json");
        assert!(response.contains(r#""ok":false"#), "响应：{response}");
        assert!(response.contains("bad_request"), "响应：{response}");

        stop.store(true, Ordering::Relaxed);
        handle.join().expect("服务端线程应当结束");
    }

    #[test]
    fn app_quit_marks_the_server_for_shutdown() {
        let path = socket_path("quit");
        let (stop, handle) = start(&path);

        let response = exchange(&path, r#"{"id":"app.quit","seq":1}"#);
        assert!(response.contains(r#""ok":true"#), "响应：{response}");

        for _ in 0..100 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(stop.load(Ordering::Relaxed), "app.quit 应当请求停止");
        handle.join().expect("服务端线程应当结束");
    }
}
