// SPDX-License-Identifier: AGPL-3.0-or-later
//! 把被接管过的系统默认输出还原回真实设备。
//!
//! 正常运行退出的路径走 `AudioGraph::release_default`；这里是给崩溃兜底的：
//! `voxficere --restore-default` 与下次启动时的自动恢复都调它。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use pipewire as pw;

use crate::AudioIoError;

/// 把 `default.audio.sink` 改回 `name`。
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
                let Ok(meta) = binder.bind::<pw::metadata::Metadata, _>(global) else {
                    return;
                };
                meta.set_property(
                    0,
                    "default.audio.sink",
                    Some("Spa:String:JSON"),
                    Some(&value),
                );
                metadata.replace(Some(meta));
                done.store(true, Ordering::Relaxed);
            })
            .register()
    };

    let deadline = Instant::now() + Duration::from_secs(2);
    while !done.load(Ordering::Relaxed) && Instant::now() < deadline {
        mainloop.loop_().iterate(Duration::from_millis(50));
    }

    // 让 set_property 真正发出去再拆连接。
    let flush = Instant::now() + Duration::from_millis(150);
    while Instant::now() < flush {
        mainloop.loop_().iterate(Duration::from_millis(20));
    }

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
