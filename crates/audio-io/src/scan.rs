// SPDX-License-Identifier: AGPL-3.0-or-later
//! 一次性的设备扫描：不建图，只问 PipeWire「现在有哪些真实 sink、默认是哪个」。
//!
//! 做法照 PipeWire 官方的 roundtrip 教程：起一个临时 main-loop，注册 registry
//! 监听器收集 global，再发一次 `core.sync()` 作为「事件都到齐了」的栅栏，
//! 收到 sync 回复就退出循环。整个扫描是同步阻塞的，只在启动与 CLI 查询时调用。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use pipewire as pw;
use pw::spa;

use crate::{AudioIoError, DeviceInfo, VIRTUAL_SINK_NAME};

/// 从 `default.audio.sink` 元数据里抠出设备名。
///
/// 值形如 `{"name":"alsa_output.pci-0000_00_1f.3.analog-stereo"}`。这里故意不用
/// JSON 解析器：audio-io 不需要为此多背一个依赖，而格式是 WirePlumber 固定的。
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

#[derive(Default)]
struct ScanState {
    /// node.name → node.description
    sinks: RefCell<HashMap<String, String>>,
    /// global id → node.name（用于 global_remove）
    ids: RefCell<HashMap<u32, String>>,
    default_sink: RefCell<Option<String>>,
    metadata: RefCell<Option<MetadataWatch>>,
    /// 扫描期的 registry（bind 元数据要用），活着的时间与扫描相同。
    registry: RefCell<Option<pw::registry::RegistryRc>>,
}

/// 扫描期间必须活着的元数据代理与监听器（`listener` 先析构）。
struct MetadataWatch {
    #[allow(dead_code)]
    listener: pw::metadata::MetadataListener,
    #[allow(dead_code)]
    metadata: pw::metadata::Metadata,
}

/// 列出系统里全部真实输出设备（已排除我们的虚拟 sink）。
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

    let pending = core
        .sync(0)
        .map_err(|error| AudioIoError::Graph(error.to_string()))?;

    {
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
                if let Some(name) = state_remove.ids.borrow_mut().remove(&id) {
                    state_remove.sinks.borrow_mut().remove(&name);
                }
            })
            .register();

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
    if global.type_.to_str().ends_with("Metadata") {
        attach_metadata(state, global);
        return;
    }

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
    if name == VIRTUAL_SINK_NAME {
        return;
    }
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
    if global
        .props
        .and_then(|properties| properties.get("metadata.name"))
        != Some("default")
    {
        return;
    }
    if state.metadata.borrow().is_some() {
        return;
    }

    let Some(registry) = state.registry.borrow().clone() else {
        return;
    };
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
            0
        })
        .register();

    state
        .metadata
        .replace(Some(MetadataWatch { listener, metadata }));
}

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
