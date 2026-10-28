// SPDX-License-Identifier: AGPL-3.0-or-later
//! 配置文件（`$XDG_CONFIG_HOME/voxficere/config.toml`）。
//!
//! 只有「用户意图」进配置：效果档位、EQ、主增益/平衡/音量均衡、EQ 开关、段数。
//! 运行时状态（上一台输出设备、上次接管过的默认 sink）属于 `state.toml`，
//! 由 M1 的崩溃恢复逻辑管理，两者不混。
//!
//! 读取永远不失败：文件不存在算「首次启动」，解析失败或字段越界则回落到默认值，
//! 并把原因回报给调用方（`ROADMAP.md` M5 的验收项：损坏配置不崩且回落默认）。

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use voxficere_model::Settings;

use crate::{FormatError, SCHEMA, atomic_write};

/// `config.toml` 的内容。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// schema 版本，必须等于 [`SCHEMA`]。
    pub schema: u32,
    /// 用户意图。
    pub settings: Settings,
    /// 界面偏好（不影响声音，但同样属于用户意图）。
    #[serde(default)]
    pub ui: UiConfig,
}

/// 界面偏好。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiConfig {
    /// 界面语言标签（`zh_CN` / `en_US`）；`None` = 跟随系统。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

impl Config {
    /// 用当前设置造一份配置（界面偏好留空）。
    pub fn new(settings: Settings) -> Self {
        Self::with_ui(settings, UiConfig::default())
    }

    /// 用当前设置与界面偏好造一份配置。
    pub fn with_ui(settings: Settings, ui: UiConfig) -> Self {
        Self {
            schema: SCHEMA,
            settings,
            ui,
        }
    }
}

/// 配置的来源，供启动日志与自检使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    /// 文件不存在（或没有可用的配置目录），用的是默认值。
    Fresh,
    /// 从文件读出来的。
    Loaded,
    /// 文件存在但读不出来，已回落默认值；附原因。
    Recovered(String),
}

impl ConfigSource {
    /// 是否用了默认值（首次启动或已回落）。
    pub fn is_default(&self) -> bool {
        !matches!(self, Self::Loaded)
    }

    /// 给日志用的说明。
    pub fn describe(&self) -> String {
        match self {
            Self::Fresh => "首次启动：套用默认预设（Fidelity 5.0，其余效果关闭）".to_owned(),
            Self::Loaded => "已读取配置文件".to_owned(),
            Self::Recovered(reason) => format!("配置文件不可用（{reason}），已回落默认设置"),
        }
    }
}

/// 原子写入 `config.toml`。
pub fn save_config(path: &Path, config: &Config) -> Result<(), FormatError> {
    let text = toml::to_string_pretty(config).map_err(FormatError::Serialize)?;
    atomic_write(path, text.as_bytes())
}

/// 读取 `config.toml`；文件不存在返回 `Ok(None)`。
pub fn load_config(path: &Path) -> Result<Option<Config>, FormatError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(FormatError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let config: Config = toml::from_str(&text).map_err(FormatError::Parse)?;
    if config.schema != SCHEMA {
        return Err(FormatError::UnsupportedSchema {
            found: config.schema,
            supported: SCHEMA,
        });
    }
    Ok(Some(config))
}

/// 读配置，出任何问题都回落默认值。
///
/// 返回值里的 [`ConfigSource`] 只是为了告诉调用方「这是不是默认值」，
/// 调用方不需要（也不应该）因此中断启动。
pub fn load_or_default(path: &Path) -> (Settings, ConfigSource) {
    let (settings, _, source) = load_or_default_with_ui(path);
    (settings, source)
}

/// 同 [`load_or_default`]，但连界面偏好一起返回。
pub fn load_or_default_with_ui(path: &Path) -> (Settings, UiConfig, ConfigSource) {
    match load_config(path) {
        Ok(Some(config)) => (config.settings, config.ui, ConfigSource::Loaded),
        Ok(None) => (
            Settings::default(),
            UiConfig::default(),
            ConfigSource::Fresh,
        ),
        Err(error) => (
            Settings::default(),
            UiConfig::default(),
            ConfigSource::Recovered(error.to_string()),
        ),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;
    use voxficere_model::{Effect, EqBand};

    fn settings_with_some_values() -> Settings {
        let mut settings = Settings::default();
        settings.effects.set(Effect::Bass, 7.5);
        settings.effects.set(Effect::Fidelity, 3.0);
        settings.master_gain_db = 2.5;
        settings.balance_db = -1.0;
        settings.eq.on = true;
        settings.eq.bands = vec![EqBand {
            frequency_hz: 62.5,
            gain_db: 4.0,
        }];
        settings
    }

    #[test]
    fn config_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let settings = settings_with_some_values();
        save_config(&path, &Config::new(settings.clone())).unwrap();

        let (loaded, source) = load_or_default(&path);
        assert_eq!(source, ConfigSource::Loaded);
        assert_eq!(loaded, settings);
    }

    #[test]
    fn missing_file_is_fresh_with_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nope.toml");
        let (settings, source) = load_or_default(&path);
        assert_eq!(source, ConfigSource::Fresh);
        assert_eq!(settings, Settings::default());
        assert!(source.is_default());
    }

    #[test]
    fn broken_file_recovers_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "schema = 1\nsettings = [not toml").unwrap();

        let (settings, source) = load_or_default(&path);
        assert!(matches!(source, ConfigSource::Recovered(_)));
        assert_eq!(settings, Settings::default());
        assert!(source.describe().contains("回落默认"));
    }

    #[test]
    fn unknown_fields_are_rejected_not_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "schema = 1\nsurprise = true\n").unwrap();
        assert!(load_config(&path).is_err());
    }

    #[test]
    fn write_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        save_config(&path, &Config::new(Settings::default())).unwrap();
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["config.toml".to_owned()]);
    }
}
