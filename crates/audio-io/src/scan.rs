// SPDX-License-Identifier: AGPL-3.0-or-later
//! 一次性的设备扫描：不建图，只问 PipeWire「现在有哪些真实 sink、默认是哪个」。
//!
//! 为什么不复用 [`crate::AudioGraph`] 里的 registry 状态：扫描要能在**不接管默认
//! 输出、不创建任何节点**的前提下完成（`--restore-default`、CLI 查询设备列表、
//! 启动早期都走这里），而且调用方是同步代码，等不了图的事件循环。
//!
//! 做法照 PipeWire 官方的 roundtrip 教程，顺序不能换：
//!
//! 1. 建临时 main-loop / context / core / registry；
//! 2. **先**调 `core.sync(0)` 拿到本次请求的 `pending` 序号，再挂监听器 —— 这样
//!    即使 global 事件在挂监听前已经开始排队，sync 的 done 回调也一定排在它们
//!    之后；
//! 3. registry 的 `global` 回调收集 sink / 元数据；
//! 4. `while !done { mainloop.run() }`：`done` 回调里比对 `id == PW_ID_CORE &&
//!    seq == pending`，命中才置位并 `quit()`。`MainLoop::run` 在 `quit()` 后返回，
//!    所以循环条件其实是由回调驱动的「跑一轮、检查一次」。
//!
//! 整个扫描是同步阻塞的，只在启动与 CLI 查询时调用；没有额外的超时保护（服务端
//! 不正常时 sync 不会回来），这是有意的取舍：网络/守护进程异常时宁可卡住让用户
//! 看到问题，也不要静默返回一份可能不完整的设备列表。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use pipewire as pw;
use pw::spa;

use crate::{AudioIoError, DeviceInfo, VIRTUAL_SINK_NAME};

/// 从 `default.audio.sink` 元数据里抠出设备名。
///
/// 值形如 `{"name":"alsa_output.pci-0000_00_1f.3.analog-stereo"}`，也见过带空格的
/// `{ "name": "bluez_output.AA_BB_55.1" }`。
///
/// 这里故意不用 JSON 解析器：audio-io 不需要为此多背一个依赖（`serde_json` 在
/// workspace 里是给控制通道用的），而这是 WirePlumber 自己写死的单字段格式。
/// 解析过程就是四次「找分隔符」：
///
/// 1. 找键 `"name"`；
/// 2. 找它后面的 `:`；
/// 3. 找冒号后的第一个 `"`（值的左引号）与下一个 `"`（右引号）；
/// 4. `trim` 掉两侧空白，空字符串返回 `None`。
///
/// 已知局限（可接受）：不处理 JSON 转义，节点名里若真有 `\"` 会截断。PipeWire 的
/// `node.name` 只允许字母数字与 `.`/`-`/`_` 一类字符，不会出现引号。
///
/// 返回 `None` 表示「值存在但不是合法设备名」；调用方（[`list_devices`] 与
/// graph.rs 的元数据监听）据此区分「默认设备未知」与「没有默认设备」。
pub fn parse_sink_name(value: &str) -> Option<String> {
    let key = "\"name\"";
    let after_key = value.find(key)? + key.len();
    let rest = &value[after_key..];
    let after_colon = rest.find(':')?;
    let rest = &rest[after_colon + 1..];
    let after_quote = rest.find('"')?;
    let rest = &rest[after_quote + 1..];
    let end = rest.find('"')?;
    let name = rest[..end].trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

/// 扫描期的收集状态（只在本次扫描的 data-loop 线程里访问）。
#[derive(Default)]
struct ScanState {
    /// node.name → node.description。
    ///
    /// 用 `HashMap` 而不是 `Vec`：同一个节点可能在扫描期间经历「移除又出现」，
    /// 按名字去重比按 id 更稳（id 会复用）。
    sinks: RefCell<HashMap<String, String>>,
    /// global id → node.name（用于 `global_remove` 反查该删哪个名字）。
    ids: RefCell<HashMap<u32, String>>,
    /// 当前的 `default.audio.sink` 名字（可能一直为空：元数据没到/没有默认设备）。
    default_sink: RefCell<Option<String>>,
    /// 绑定的 metadata 代理；必须活到扫描结束，否则监听器跟着失效。
    metadata: RefCell<Option<MetadataWatch>>,
    /// 扫描期的 registry（bind 元数据要用），活着的时间与扫描相同。
    ///
    /// 单独存一份 `RegistryRc` 是因为 `global` 回调只拿到 `GlobalObject`，而 `bind`
    /// 方法在 registry 上；把它放进 `ScanState` 才能让闭包拿到。
    registry: RefCell<Option<pw::registry::RegistryRc>>,
}

/// 扫描期间必须活着的元数据代理与监听器（`listener` 先析构）。
///
/// 字段顺序即析构顺序：监听器必须先于它监听的 proxy 销毁，否则会在已释放的
/// `pw_metadata` 上摘 hook（Rust 的 drop 顺序在这里是安全性的一部分，不是风格）。
struct MetadataWatch {
    #[allow(dead_code)]
    listener: pw::metadata::MetadataListener,
    #[allow(dead_code)]
    metadata: pw::metadata::Metadata,
}

/// 列出系统里全部真实输出设备（已排除我们的虚拟 sink）。
///
/// 调用一次 = 一次完整的 PipeWire roundtrip，阻塞当前线程。返回的设备按
/// `node.name` 排序，`is_default` 来自扫描期间收到的 `default.audio.sink`。
///
/// 错误映射：连不上 core 是 [`AudioIoError::Unavailable`]（会话问题），其余建
/// context/registry/sync 失败是 [`AudioIoError::Graph`]（本层内部问题）。
pub fn list_devices() -> Result<Vec<DeviceInfo>, AudioIoError> {
    pw::init();

    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|error| AudioIoError::Graph(error.to_string()))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|error| AudioIoError::Graph(error.to_string()))?;
    let core = context
        .connect_rc(None)
        .map_err(|error| AudioIoError::Unavailable(error.to_string()))?;
    let registry = core
        .get_registry_rc()
        .map_err(|error| AudioIoError::Graph(error.to_string()))?;

    let state = Rc::new(ScanState::default());
    state.registry.replace(Some(registry.clone()));
    let done = Rc::new(Cell::new(false));

    // 先 sync 再挂监听器（见模块文档第 2 步）：`pending` 是本次 sync 的序号，
    // done 回调靠它区分「自己的 sync 回复」与其它 core 事件。
    let pending = core
        .sync(0)
        .map_err(|error| AudioIoError::Graph(error.to_string()))?;

    {
        // 监听器必须活到循环结束：所以放在这个块里，块结束时才 drop，
        // 避免在扫描没完成时就被回收。
        let done_callback = done.clone();
        let mainloop_callback = mainloop.clone();
        let _core_listener = core
            .add_listener_local()
            .done(move |id, seq| {
                if id == pw::core::PW_ID_CORE && seq == pending {
                    done_callback.set(true);
                    mainloop_callback.quit();
                }
            })
            .register();

        let state_global = state.clone();
        let state_remove = state.clone();
        let _registry_listener = registry
            .add_listener_local()
            .global(move |global| scan_global(&state_global, global))
            .global_remove(move |id| {
                // 扫描窗口内节点消失：按 id 反查名字再删，避免留下一条指向空气的
                // 设备（例如扫描期间拔掉 USB 声卡）。
                if let Some(name) = state_remove.ids.borrow_mut().remove(&id) {
                    state_remove.sinks.borrow_mut().remove(&name);
                }
            })
            .register();

        // `mainloop.run()` 在 `quit()` 后返回；循环条件由 done 回调驱动。
        while !done.get() {
            mainloop.run();
        }
    }

    let default_sink = state.default_sink.borrow().clone();
    let sinks = state.sinks.borrow();
    let mut devices: Vec<DeviceInfo> = sinks
        .iter()
        .map(|(name, description)| DeviceInfo {
            name: name.clone(),
            description: description.clone(),
            is_default: default_sink.as_deref() == Some(name.as_str()),
        })
        .collect();
    devices.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(devices)
}

fn scan_global(
    state: &Rc<ScanState>,
    global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>,
) {
    // Metadata 的 type 是 `PipeWire:Interface:Metadata`；用后缀匹配而不是全等，
    // 是因为不同 PipeWire 版本的前缀可能不同。
    if global.type_.to_str().ends_with("Metadata") {
        attach_metadata(state, global);
        return;
    }

    // 只收 `Audio/Sink`：`Audio/Source`、`Stream/*`、`Audio/Duplex` 都不算输出设备。
    if global
        .props
        .and_then(|properties| properties.get("media.class"))
        != Some("Audio/Sink")
    {
        return;
    }
    let Some(name) = global
        .props
        .and_then(|properties| properties.get("node.name"))
    else {
        return;
    };
    // 虚拟 sink 是「我们自己」，不能出现在可选真实设备列表里（否则用户能选到自己，
    // 形成自环）。
    if name == VIRTUAL_SINK_NAME {
        return;
    }
    // 描述缺失时退回节点名：设备列表至少要有东西可显示。
    let description = global
        .props
        .and_then(|properties| properties.get("node.description"))
        .unwrap_or(name)
        .to_owned();

    state.ids.borrow_mut().insert(global.id, name.to_owned());
    state
        .sinks
        .borrow_mut()
        .insert(name.to_owned(), description);
}

fn attach_metadata(
    state: &Rc<ScanState>,
    global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>,
) {
    // 会话里通常有多个 Metadata（`default`、`settings`、各客户端的私有元数据），
    // 只有 `metadata.name == "default"` 那个承载 `default.audio.sink`。
    if global
        .props
        .and_then(|properties| properties.get("metadata.name"))
        != Some("default")
    {
        return;
    }
    // 只绑一次：registry 重发/重复事件不能让监听器叠加。
    if state.metadata.borrow().is_some() {
        return;
    }

    let Some(registry) = state.registry.borrow().clone() else {
        return;
    };
    // bind 失败就放弃默认设备信息（设备列表仍可用，只是 `is_default` 全为 false）；
    // 扫描是一次性的，没必要为这一项重试。
    let Ok(metadata) = registry.bind::<pw::metadata::Metadata, _>(global) else {
        return;
    };

    let state_property = state.clone();
    let listener = metadata
        .add_listener_local()
        .property(move |_subject, key, _type, value| {
            if key == Some("default.audio.sink") {
                state_property
                    .default_sink
                    .replace(value.and_then(parse_sink_name));
            }
            // 返回 `0` 表示「已处理」：所有 subject 都接受（元数据 subject 0 表示
            // 全局），忽略这个返回值在 pipewire-rs 里是常见写法。
            0
        })
        .register();

    // 存起来维持生命周期；`MetadataWatch` 的字段顺序保证 listener 先析构。
    state
        .metadata
        .replace(Some(MetadataWatch { listener, metadata }));
}

/// `parse_sink_name` 的单元测试：只覆盖 JSON 抠取本身（真实枚举要连 PipeWire，
/// 属于 e2e）。用 WirePlumber 实际写出的几种格式当输入，避免测试和现实脱节。
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn parses_wireplumber_sink_metadata() {
        assert_eq!(
            parse_sink_name(r#"{"name":"alsa_output.pci-0000_00_1f.3.analog-stereo"}"#),
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo".to_owned())
        );
    }

    #[test]
    fn parses_with_spaces_around_value() {
        assert_eq!(
            parse_sink_name(r#"{ "name": "bluez_output.AA_BB_55.1" }"#),
            Some("bluez_output.AA_BB_55.1".to_owned())
        );
    }

    #[test]
    fn rejects_malformed_values() {
        assert_eq!(parse_sink_name(""), None);
        assert_eq!(parse_sink_name("{}"), None);
        assert_eq!(parse_sink_name(r#"{"name":"""#), None);
        assert_eq!(parse_sink_name(r#"{"name":""}"#), None);
        assert_eq!(parse_sink_name(r#"{"node.description":"x"}"#), None);
    }
}
