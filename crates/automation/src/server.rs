// SPDX-License-Identifier: AGPL-3.0-or-later
//! 控制通道的服务端：`$XDG_RUNTIME_DIR/voxficere/control.sock`（JSONL 双工、0600）。
//!
//! 每个连接一个线程，进程内只有 engine 一把互斥锁；音频线程从不碰这里。
//! 变更类命令成功后会向所有连接广播 `state.changed` 事件。
//!
//! 锁的边界（ADR-0021、ADR-0022）：连接线程只在处理一行时短暂持有
//! `Mutex<Engine>`，拿不到就返回（锁中毒说明别的线程 panic 了，继续服务没有意义）；
//! 音频线程只从无锁 `CommandQueue` 取参数，永远不会因为控制通道而阻塞。
//!
//! 生命周期：`bind` 时清理陈旧 socket 并把权限收紧到 0600；`run` 把 listener 设成
//! 非阻塞、20 ms 轮询一次；`app.quit` 只置停止标志，主循环的下一个 tick 退出，
//! 退出前删除 socket 文件。socket 文件不跨进程继承，所以「残留」只可能来自崩溃。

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
///
/// 白名单只收这三个。其余命令（包括语义上只读的 `preset.list`）成功后都会广播
/// `state.changed`：广播只带命令 id、不携带状态，客户端自己决定要不要重拉
/// `app.status`，多一条事件不影响正确性；反过来漏广播才会让 UI 停留在旧快照。
const READ_ONLY: [&str; 4] = [
    "app.status",
    "stream.status",
    "device.list",
    // 频谱读数由 UI 以 ~30 Hz 轮询：每次成功都广播一条事件会把通道灌满，
    // 而且它本来就不改变任何状态。
    "spectrum.get",
];

/// 进程内唯一的引擎，被所有连接线程与主循环共享。
type SharedEngine = Arc<Mutex<Engine>>;
/// 单个连接的写半边。广播与响应回写都要在它上面串行，否则一行 JSON 会被切两半。
type ClientHandle = Arc<Mutex<UnixStream>>;
/// 当前所有连接。连接线程结束时把自己摘掉（`unregister`），写失败时广播顺手清掉。
type SharedClients = Arc<Mutex<Vec<ClientHandle>>>;

/// 监听控制 socket，直到停止标志被置位。
pub struct ControlServer {
    /// 已绑定的 Unix 监听器（`run` 里会改成非阻塞）。
    listener: UnixListener,
    /// socket 路径；退出时删它，避免留下连不上的残骸。
    path: PathBuf,
    /// 共享引擎；主循环也会拿它刷新设备列表/统计。
    engine: SharedEngine,
    /// 所有连接（广播列表）。注册在 `run` 的 accept 分支，注销在连接线程收尾。
    clients: SharedClients,
    /// 停止标志：`app.quit` 或主循环收到信号时置位。
    stop: Arc<AtomicBool>,
}

impl ControlServer {
    /// 绑定 socket；父目录不存在时创建，权限收紧到 0600。
    ///
    /// 先 `create_dir_all`（`$XDG_RUNTIME_DIR/voxficere` 通常还不存在），再删除同名
    /// 旧文件——上一次异常退出可能留下陈旧 socket，`UnixListener::bind` 遇到它会
    /// 直接 `AddrInUse`。删除是无条件的，所以调用方要保证同一路径只有一个实例：
    /// 这是「单进程接管系统默认输出」模型的一部分（ADR-0004）。
    ///
    /// 权限在 bind 之后收紧（bind 受 umask 影响，默认可能是 0755）；0600 表示只有
    /// 同用户能连，别的本机用户既连不上也看不到流。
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
    ///
    /// 返回的是 `Arc` 的克隆，调用方（`apps/voxficere` 的主循环、桌面信号处理）
    /// 可以随时置位；`run` 每 20 ms 检查一次。
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }

    /// 共享的 engine 句柄：主循环用它刷新设备列表与统计。
    ///
    /// 主循环只在 `try_lock` 成功时写，绝不等锁——控制通道是「用户偶尔敲一条命令」，
    /// 音频主循环是「每 tick 都要跑」，优先级不同（ADR-0021 的锁边界）。
    pub fn engine(&self) -> SharedEngine {
        self.engine.clone()
    }

    /// 阻塞运行，直到被要求停止；退出时删除 socket 文件。
    ///
    /// `listener` 设为非阻塞 + 20 ms 睡眠轮询：这样没有连接时也能及时看到停止标志
    /// （阻塞 `accept` 在退出时会卡住一整个连接周期）。每个连接：
    /// 1. 克隆写半边 → 包成 `Arc<Mutex<UnixStream>>` 登记进广播列表；
    /// 2. 起一个线程跑 [`serve_client`]，结束后 [`unregister`] 摘掉自己；
    /// 3. accept 出错时：`WouldBlock` 属正常（继续轮询），其它错误直接上抛。
    ///
    /// 退出时删除 socket 文件（失败不报错——文件可能已经被别人删了）。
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

/// 从广播列表里摘掉一个连接。
///
/// 按 `Arc` 指针身份比较（`ptr_eq`），不能用 `UnixStream` 的 fd 或 path 比较——
/// 多个连接可能共享同一个 fd 编号空间语义，而 `Arc` 身份是唯一的。
fn unregister(clients: &SharedClients, handle: &ClientHandle) {
    if let Ok(mut clients) = clients.lock() {
        clients.retain(|client| !Arc::ptr_eq(client, handle));
    }
}

/// 服务一个连接：读一行请求、写一行响应、必要时广播，直到对端关闭或要求退出。
///
/// 顺序细节：
/// - 先读一行（`Ok(0)` = EOF，`Err` = 连接坏了，都直接返回）；
/// - 空白行跳过，不算请求；
/// - **先尝试从原始 JSON 里取 `id`**，因为 `handle_line` 只回字符串、不告诉我们
///   命令是什么；取不到（坏 JSON）就只回错误、不广播；
/// - 锁 engine 处理这一行，释放锁后再写响应（写 socket 可能阻塞，不能占着 engine）；
/// - 写响应与广播都走 `handle.lock()`，保证同一连接上的行不会互相穿插；
/// - 响应写失败说明对端走了，立刻返回（线程收尾时会 `unregister`）；
/// - `ok && !READ_ONLY` 才广播；`app.quit` 在回完响应后置停止标志并退出线程
///   （先响应再停，客户端才拿得到 `{"ok":true}`）。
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
        // 只为广播取命令 id；解析失败时 `id` 为 None，照样让 handle_line 回 bad_request。
        let id = serde_json::from_str::<Value>(trimmed)
            .ok()
            .and_then(|value| value.get("id").and_then(Value::as_str).map(str::to_owned));

        let response = {
            let Ok(mut engine) = engine.lock() else {
                return;
            };
            handle_line(&mut engine, trimmed)
        };

        // `ok` 是广播判据；重新解析一遍响应比给 handle_line 加返回值更省事
        // （协议字符串本来就只在这里消费一次）。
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

/// 向所有连接广播一条 `state.changed` 事件。
///
/// 事件只带命令 id（`{"event":"state.changed","params":{"command": ...}}`），不带状态
/// 快照：客户端想刷新就自己发 `app.status`。这样广播逻辑永远不需要锁 engine，
/// 也就不会和控制通道的请求处理互相等待（ADR-0024 的「跨连接不保证顺序」）。
///
/// 写失败的连接用 `retain_mut` 顺手清掉（对端已断开）；`clients` 锁与每个连接的写锁
/// 都要拿，但都是短临界区、不嵌套等待，不会死锁。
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

    /// 每个测试一个独立路径（带 pid 与 tag），先清目录避免上次残留。
    fn socket_path(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("voxficere-ctl-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        base.join("control.sock")
    }

    /// 起服务端并返回停止标志与线程句柄；测试结束必须置位并 join。
    fn start(path: &Path) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let server = ControlServer::bind(path, Engine::new()).expect("绑定 socket 应当成功");
        let stop = server.stop_flag();
        let handle = std::thread::spawn(move || server.run().expect("服务端应当正常退出"));
        (stop, handle)
    }

    /// 一个崭新的连接上做一次「写一行、读一行」，返回原始响应行（不裁剪，便于断言）。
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

    /// 守三件事：socket 权限必须是 0600；`app.status` 能往返且 `revision` 初值 0；
    /// 改状态后 `revision` 递增到 1；停机后 socket 文件被删除。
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

    /// `spectrum.get` 的线上形状：只读、无参数，没有音频图时回十段零 + `available:false`。
    /// 它同时是「只读命令不进 READ_ONLY 就会灌事件」的那条白名单的回归点。
    #[test]
    fn spectrum_get_round_trips_without_an_audio_graph() {
        let path = socket_path("spectrum");
        let (stop, handle) = start(&path);

        let response = exchange(&path, r#"{"id":"spectrum.get","seq":7}"#);
        assert!(response.contains(r#""ok":true"#), "响应：{response}");
        assert!(
            response.contains(r#""available":false"#),
            "响应：{response}"
        );
        assert!(response.contains(r#""bands""#), "响应：{response}");
        // 响应里没有 revision——命令回执不带状态版本，版本只在 app.status 与广播里。
        assert!(!response.contains(r#""revision""#), "响应：{response}");

        stop.store(true, Ordering::Relaxed);
        handle.join().expect("服务端线程应当结束");
    }

    /// 坏输入必须得到结构化 `bad_request` 响应、连接不崩；服务端继续可用。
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

    /// `app.quit` 的契约：先回 `ok:true`，再置停止标志；`run` 因此退出。
    /// 这里轮询最多 1 秒等标志，避免依赖调度时序。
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
