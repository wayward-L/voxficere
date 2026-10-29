// SPDX-License-Identifier: AGPL-3.0-or-later
//! 把被接管过的系统默认输出还原回真实设备。
//!
//! 为什么要单独一条路径：正常运行退出由 `AudioGraph::run_until_with` 末尾的
//! `release_default` 负责写回默认值；但 `kill -9`、崩溃、断电都不会走到那里，
//! `default.audio.sink` 会停在 `voxficere` 上，而节点已随进程消失 —— 之后所有新
//! 音频流都被送到不存在的节点，用户表现为「整机静音」（ADR-0020）。
//!
//! 调用方（`apps/voxficere/src/main.rs`）：
//!
//! - `voxficere --restore-default`：手动还原，不需要启动音频图；
//! - 启动时的 `recover_after_crash`：发现 `state.toml` 里的 pid 已死，先还原再接管。
//!
//! 与图的 `adopt_default` 不同，这里只做一次 Metadata 写操作，不建流、不碰默认值
//! 以外的任何状态，因此可以用临时 main-loop 同步跑完就退出。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use pipewire as pw;

use crate::AudioIoError;

/// 把 `default.audio.sink` 改回 `name`。
///
/// 流程与超时语义（数字不是随手拍的，改之前先看 ADR-0020）：
///
/// 1. 起临时 main-loop 并连上 PipeWire。连不上返回 [`AudioIoError::Unavailable`]，
///    调用方据此判断「现在没会话」而不是「还原失败」。
/// 2. 监听 registry，直到出现 `metadata.name == "default"` 的 Metadata global；
///    绑定它、`set_property(0, "default.audio.sink", {"name": <name>})`。
///    **最多等 2 秒**：元数据通常几十毫秒内就到，2 秒是给慢会话/刚启动的
///    WirePlumber 留的余量；超时说明环境异常，返回错误而不是假装成功。
/// 3. 写完之后**再 iterate 150 ms** 才断开：`set_property` 只是把请求塞进本地
///    event loop 的发送队列，立刻 drop 连接会把请求一起丢掉（崩溃恢复就失效了）。
/// 4. 监听器、metadata 代理都先于 main-loop 析构，避免在已销毁的 proxy 上摘 hook。
///
/// 返回 `Ok(())` 只表示「请求已经发出」，不等待服务端确认（协议层没有回执）。
pub fn restore_default_sink(name: &str) -> Result<(), AudioIoError> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|error| AudioIoError::Unavailable(error.to_string()))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|error| AudioIoError::Unavailable(error.to_string()))?;
    let core = context
        .connect_rc(None)
        .map_err(|error| AudioIoError::Unavailable(error.to_string()))?;
    let registry = core
        .get_registry_rc()
        .map_err(|error| AudioIoError::Unavailable(error.to_string()))?;

    let done = Rc::new(AtomicBool::new(false));
    let metadata = Rc::new(RefCell::new(None::<pw::metadata::Metadata>));

    let listener = {
        let binder = registry.clone();
        let done = done.clone();
        let metadata = metadata.clone();
        // Metadata 的值是 `Spa:String:JSON`，所以这里手工拼一个合法 JSON 对象；
        // 设备名来自用户配置/元数据，PipeWire 节点名不含引号，直接插值安全。
        let value = format!("{{\"name\":\"{name}\"}}");
        registry
            .add_listener_local()
            .global(move |global| {
                if !global.type_.to_str().ends_with("Metadata") {
                    return;
                }
                if global.props.and_then(|props| props.get("metadata.name")) != Some("default") {
                    return;
                }
                // 注册表里可能同时有多个 Metadata（如 `settings`），只有名为
                // `default` 的那个承载默认设备指针。
                let Ok(meta) = binder.bind::<pw::metadata::Metadata, _>(global) else {
                    return;
                };
                meta.set_property(
                    0,
                    "default.audio.sink",
                    Some("Spa:String:JSON"),
                    Some(&value),
                );
                // 必须把 proxy 存起来：绑定的 metadata 一旦 drop，请求就没人持有，
                // 后面的 flush 循环也 iterate 不到它。`done` 在这里置位，主循环随后
                // 退出等待。
                metadata.replace(Some(meta));
                done.store(true, Ordering::Relaxed);
            })
            .register()
    };

    // 等 default 元数据出现并完成写入；2 秒上限见函数文档。
    let deadline = Instant::now() + Duration::from_secs(2);
    while !done.load(Ordering::Relaxed) && Instant::now() < deadline {
        mainloop.loop_().iterate(Duration::from_millis(50));
    }

    // 让 set_property 真正发出去再拆连接（150 ms 是 ADR-0020 里定下的经验值：
    // 本地 socket 一个来回通常 < 1 ms，留两个数量级的余量防止慢机器上丢包）。
    let flush = Instant::now() + Duration::from_millis(150);
    while Instant::now() < flush {
        mainloop.loop_().iterate(Duration::from_millis(20));
    }

    // 析构顺序有讲究：先摘监听器，再放掉 metadata proxy（会发 destroy），最后
    // 才 quit 主循环；反过来会在已销毁的对象上摘 hook。
    drop(listener);
    metadata.replace(None);
    mainloop.quit();

    if done.load(Ordering::Relaxed) {
        Ok(())
    } else {
        Err(AudioIoError::Graph(
            "找不到 default 元数据，无法还原系统默认输出".to_owned(),
        ))
    }
}
