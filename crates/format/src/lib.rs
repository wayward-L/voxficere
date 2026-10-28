// SPDX-License-Identifier: AGPL-3.0-or-later
//! 文件与路径层：XDG 路径、原生预设 `.vxf`、原子写入。
//!
//! `.fac` 是上游的定长文本交换格式（6 个 Main 值 + 7 个整数 + 每段 EQ 的 CF/Boost-Cut），
//! 只做导入/导出，导入解析在 M5 落地（见 `docs/parity-plan.md` 与 `ROADMAP.md`）。
//! 本 crate 在 M0 提供的是：路径规则、`.vxf` 往返、以及所有写入都走原子替换。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use voxficere_model::Settings;

/// `.vxf` 与配置文件共用的 schema 版本。
pub const SCHEMA: u32 = 1;

/// 原生预设文件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    /// schema 版本，必须等于 [`SCHEMA`]。
    pub schema: u32,
    /// 预设名（同时是默认文件名）。
    pub name: String,
    /// 设置。
    pub settings: Settings,
}

impl Preset {
    /// 用当前设置造一个预设。
    pub fn new(name: impl Into<String>, settings: Settings) -> Self {
        Self {
            schema: SCHEMA,
            name: name.into(),
            settings,
        }
    }
}

/// 序列化并原子写入 `.vxf`。
pub fn save_preset(path: &Path, preset: &Preset) -> Result<(), FormatError> {
    let text = toml::to_string_pretty(preset).map_err(FormatError::Serialize)?;
    atomic_write(path, text.as_bytes())
}

/// 读取 `.vxf`。
pub fn load_preset(path: &Path) -> Result<Preset, FormatError> {
    let text = fs::read_to_string(path).map_err(|source| FormatError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let preset: Preset = toml::from_str(&text).map_err(FormatError::Parse)?;
    if preset.schema != SCHEMA {
        return Err(FormatError::UnsupportedSchema {
            found: preset.schema,
            supported: SCHEMA,
        });
    }
    preset
        .settings
        .validate()
        .map_err(|error| FormatError::InvalidPreset(error.to_string()))?;
    Ok(preset)
}

/// 原子写入：先写同目录临时文件，再 `rename` 覆盖。
///
/// 崩溃点最多留下一个临时文件，永远不会留下半截的目标文件。
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), FormatError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| FormatError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let tmp = tmp_path(path);
    fs::write(&tmp, bytes).map_err(|source| FormatError::Io {
        path: tmp.clone(),
        source,
    })?;
    fs::rename(&tmp, path).map_err(|source| FormatError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// 运行期状态：目前只记「接管前的系统默认输出」，用于崩溃后还原。
///
/// 我们会在运行时把 `default.audio.sink` 临时指向 `voxficere`（见 ADR-0018）。
/// 如果进程被 `kill -9`，指针会留在已经不存在的节点上，系统就静音了 —— 所以
/// 接管前先落盘这个文件，正常退出时删除；下次启动发现 pid 已死就先还原。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioState {
    /// schema 版本。
    pub schema: u32,
    /// 写入这份状态的进程号。
    pub pid: u32,
    /// 接管前的系统默认输出节点名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_default: Option<String>,
}

impl AudioState {
    /// 造一份状态。
    pub fn new(pid: u32, previous_default: Option<String>) -> Self {
        Self {
            schema: SCHEMA,
            pid,
            previous_default,
        }
    }

    /// 记录这个状态的进程还活着吗？
    pub fn owner_is_alive(&self) -> bool {
        Path::new(&format!("/proc/{}", self.pid)).exists()
    }
}

/// 读运行期状态；文件不存在或损坏都当没有。
pub fn load_audio_state() -> Option<AudioState> {
    let path = paths::state_file().ok()?;
    let text = fs::read_to_string(path).ok()?;
    let state: AudioState = toml::from_str(&text).ok()?;
    (state.schema == SCHEMA).then_some(state)
}

/// 原子写入运行期状态。
pub fn save_audio_state(state: &AudioState) -> Result<(), FormatError> {
    let text = toml::to_string_pretty(state).map_err(FormatError::Serialize)?;
    atomic_write(&paths::state_file()?, text.as_bytes())
}

/// 删除运行期状态（正常退出时调用）。
pub fn clear_audio_state() -> Result<(), FormatError> {
    let path = paths::state_file()?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(FormatError::Io { path, source }),
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp.{}", std::process::id()));
    path.with_file_name(name)
}

/// XDG 路径规则。
pub mod paths {
    use std::env;
    use std::path::PathBuf;

    use super::FormatError;

    fn home() -> Result<PathBuf, FormatError> {
        env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or(FormatError::MissingHome)
    }

    fn xdg(var: &str, fallback: &str) -> Result<PathBuf, FormatError> {
        match env::var_os(var) {
            Some(value) if !value.is_empty() => Ok(PathBuf::from(value)),
            _ => Ok(home()?.join(fallback)),
        }
    }

    /// 配置目录：`$XDG_CONFIG_HOME/voxficere`。
    pub fn config_dir() -> Result<PathBuf, FormatError> {
        Ok(xdg("XDG_CONFIG_HOME", ".config")?.join("voxficere"))
    }

    /// 用户级自启文件：`$XDG_CONFIG_HOME/autostart/voxficere.desktop`。
    pub fn autostart_file() -> Result<PathBuf, FormatError> {
        Ok(xdg("XDG_CONFIG_HOME", ".config")?
            .join("autostart")
            .join("voxficere.desktop"))
    }

    /// 配置文件。
    pub fn config_file() -> Result<PathBuf, FormatError> {
        Ok(config_dir()?.join("config.toml"))
    }

    /// 状态目录：`$XDG_STATE_HOME/voxficere`。
    pub fn state_dir() -> Result<PathBuf, FormatError> {
        Ok(xdg("XDG_STATE_HOME", ".local/state")?.join("voxficere"))
    }

    /// 易变状态文件。
    pub fn state_file() -> Result<PathBuf, FormatError> {
        Ok(state_dir()?.join("state.toml"))
    }

    /// 用户预设目录：`$XDG_DATA_HOME/voxficere/presets`。
    pub fn presets_dir() -> Result<PathBuf, FormatError> {
        Ok(xdg("XDG_DATA_HOME", ".local/share")?
            .join("voxficere")
            .join("presets"))
    }

    /// 运行目录：`$XDG_RUNTIME_DIR/voxficere`（控制 socket 所在）。
    pub fn runtime_dir() -> Result<PathBuf, FormatError> {
        match env::var_os("XDG_RUNTIME_DIR") {
            Some(value) if !value.is_empty() => Ok(PathBuf::from(value).join("voxficere")),
            // 没有 XDG_RUNTIME_DIR 时退回临时目录：M3 的控制 socket 会在这里，
            // 权限仍然是 0600，且不会污染磁盘。
            _ => Ok(std::env::temp_dir().join("voxficere")),
        }
    }

    /// 控制 socket 路径。
    /// 控制 socket 路径。
    ///
    /// `VOXFICERE_CONTROL_SOCKET` 可以整条覆盖（沙箱/测试/多实例联调时用），
    /// 否则落在 `$XDG_RUNTIME_DIR/voxficere/control.sock`。
    pub fn control_socket() -> Result<PathBuf, FormatError> {
        if let Some(path) = std::env::var_os("VOXFICERE_CONTROL_SOCKET") {
            return Ok(PathBuf::from(path));
        }
        Ok(runtime_dir()?.join("control.sock"))
    }
}

/// 文件层错误。
#[derive(Debug, Error)]
pub enum FormatError {
    /// IO 失败。
    #[error("读写 {path} 失败: {source}")]
    Io {
        /// 路径。
        path: PathBuf,
        /// 底层错误。
        #[source]
        source: io::Error,
    },
    /// TOML 解析失败。
    #[error("TOML 解析失败: {0}")]
    Parse(#[from] toml::de::Error),
    /// TOML 序列化失败。
    #[error("TOML 序列化失败: {0}")]
    Serialize(#[from] toml::ser::Error),
    /// schema 版本不认识。
    #[error("预设 schema 版本 {found} 不受支持（本版本只认 {supported}）")]
    UnsupportedSchema {
        /// 文件里的版本。
        found: u32,
        /// 支持的版本。
        supported: u32,
    },
    /// 预设内容不合法。
    #[error("预设内容不合法: {0}")]
    InvalidPreset(String),
    /// 找不到 HOME，无法定位 XDG 目录。
    #[error("环境变量 HOME 未设置，无法定位用户目录")]
    MissingHome,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use voxficere_model::Effect;

    #[test]
    fn preset_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep bass.vxf");

        let mut settings = Settings::default();
        settings.effects.set(Effect::Bass, 6.5);
        settings.power = false;
        let preset = Preset::new("Deep Bass", settings.clone());

        save_preset(&path, &preset).unwrap();
        let loaded = load_preset(&path).unwrap();
        assert_eq!(loaded.name, "Deep Bass");
        assert_eq!(loaded.settings, settings);
    }

    #[test]
    fn corrupt_preset_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.vxf");
        std::fs::write(&path, "schema = ").unwrap();
        assert!(load_preset(&path).is_err());
    }

    #[test]
    fn unknown_schema_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("future.vxf");
        let mut preset = Preset::new("future", Settings::default());
        preset.schema = SCHEMA + 1;
        std::fs::write(&path, toml::to_string_pretty(&preset).unwrap()).unwrap();
        assert!(matches!(
            load_preset(&path),
            Err(FormatError::UnsupportedSchema { .. })
        ));
    }

    #[test]
    fn atomic_write_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        atomic_write(&path, b"first").unwrap();
        atomic_write(&path, b"second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1, "只应留下目标文件本身");
    }
}

pub mod autostart;
pub mod builtin;
pub mod config;
pub mod fac;
pub use builtin::{
    BUILTIN_PRESETS, BuiltinPreset, DEFAULT_PRESET_NAME, builtin, builtin_names,
    default_preset_settings, is_default_preset,
};
pub use config::{
    Config, ConfigSource, UiConfig, load_config, load_or_default, load_or_default_with_ui,
    save_config,
};
pub use fac::{FacBand, FacPreset, parse_fac, to_fac};
