// SPDX-License-Identifier: AGPL-3.0-or-later
//! 配置文件（`$XDG_CONFIG_HOME/voxficere/config.toml`）。
//!
//! 只有「用户意图」进配置：效果档位、EQ、主增益/平衡/音量均衡、EQ 开关、段数。
//! 注：上一台输出设备（`settings.output_device`）在模型里算设置的一部分，因此也
//! 落在这里；而「上次接管过的默认 sink」属于运行时状态，放在 `state.toml`（见
//! crate 根的 [`AudioState`]），由 M1 的崩溃恢复逻辑管理，两者不混。
//!
//! 读取分两层，别用错：
//!
//! - [`load_config`]：库级 API，老实返回 `Result`；文件不存在是 `Ok(None)`。
//! - [`load_or_default`] / [`load_or_default_with_ui`]：应用启动用，**永不失败**，
//!   把「首次启动 / 读不出来」折叠成 [`ConfigSource`] 让调用方只记日志、不中断
//!   启动（`ROADMAP.md` M5 的验收项：损坏配置不崩且回落默认）。
//!
//! 写盘走 [`crate::atomic_write`]。节流不在这里做：`crates/engine` 用脏标记 +
//! 2 秒合并（ADR-0027），因为拖滑块这类高频命令不能每条都碰磁盘。

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use voxficere_model::Settings;

use crate::{FormatError, SCHEMA, atomic_write};

/// `config.toml` 的内容。
///
/// `schema` 与预设共用 [`SCHEMA`]；`deny_unknown_fields` 让「新版本写的字段被旧
/// 版本读到」变成解析错误，而不是静默丢弃（宁可回落默认值并在日志里说明）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// schema 版本，必须等于 [`SCHEMA`]。
    pub schema: u32,
    /// 用户意图。
    pub settings: Settings,
    /// 界面偏好（不影响声音，但同样属于用户意图）。
    ///
    /// `#[serde(default)]`：早期版本写的 `config.toml` 没有 `[ui]` 段，缺省即空，
    /// 不能因为少一个段就让整份配置回落默认值。
    #[serde(default)]
    pub ui: UiConfig,
}

/// 界面偏好。
///
/// 与 `settings` 一样属于「用户意图」，所以跟着配置走；但与声音无关，因此单独成段。
/// 目前只有语言一项，将来加主题/缩放等也放这里，不动 `Settings` 的 schema 语义。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiConfig {
    /// 界面语言标签（`zh_CN` / `en_US`）；`None` = 跟随系统。
    ///
    /// `skip_serializing_if` 保证默认配置里不出现 `language = ...` 这一行，
    /// 手改配置时一眼能看出「用户显式设过语言」。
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
///
/// 设计意图：把「读配置失败」从**错误**降级成**状态**。启动路径不需要 `match`
/// 一堆错误分支，只需要在日志里说清「这次用的是默认值还是用户配置」；`Recovered`
/// 带上原因，排障时能直接看到坏在哪。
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
    ///
    /// `engine.load_config` 用它决定要不要立刻把默认值落盘：否则每次启动都被当成
    /// 「首次启动」，用户改了什么也留不下来。
    pub fn is_default(&self) -> bool {
        !matches!(self, Self::Loaded)
    }

    /// 给日志用的说明（中文，直接 `eprintln!`）。
    ///
    /// `Fresh` 的文案写死了「Fidelity 5.0，其余效果关闭」——这是当前默认预设的
    /// 语义，改 `Settings::default` 时记得同步这句，否则日志会撒谎。
    pub fn describe(&self) -> String {
        match self {
            Self::Fresh => "首次启动：套用默认预设（Fidelity 5.0，其余效果关闭）".to_owned(),
            Self::Loaded => "已读取配置文件".to_owned(),
            Self::Recovered(reason) => format!("配置文件不可用（{reason}），已回落默认设置"),
        }
    }
}

/// 原子写入 `config.toml`。
///
/// 不负责节流与脏标记，那是 `engine` 的事（ADR-0027：脏标记 + 2 秒合并写盘）。
/// 这里每次都完整序列化整份配置——配置很小，简单性优先。
pub fn save_config(path: &Path, config: &Config) -> Result<(), FormatError> {
    let text = toml::to_string_pretty(config).map_err(FormatError::Serialize)?;
    atomic_write(path, text.as_bytes())
}

/// 读取 `config.toml`；文件不存在返回 `Ok(None)`。
///
/// 与 [`super::load_preset`] 的差别：这里**不**做 `Settings::validate`，值域校验
/// 由 `Settings` 的反序列化/使用方保证；schema 不匹配则返回
/// [`FormatError::UnsupportedSchema`]（调用方 `load_or_default` 会折叠成
/// [`ConfigSource::Recovered`]）。
///
/// `NotFound` 单独放行而不是当作错误，是因为「首次启动」是正常路径。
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
/// 调用方不需要（也不应该）因此中断启动。这是 `ROADMAP.md` M5 的验收项：
/// 配置文件损坏时不崩、回落默认、并在日志里留下原因。
pub fn load_or_default(path: &Path) -> (Settings, ConfigSource) {
    let (settings, _, source) = load_or_default_with_ui(path);
    (settings, source)
}

/// 同 [`load_or_default`]，但连界面偏好一起返回。
///
/// 启动路径用这个版本（语言偏好要跟着设置一起生效）；CLI/无 UI 场景可以直接用
/// [`load_or_default`] 忽略界面偏好。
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

/// 配置读写的契约：往返一致、文件缺失 → `Fresh` 默认、坏文件 → `Recovered` 默认、
/// 未知字段被拒（`deny_unknown_fields` 而不是静默忽略）、原子写不残留临时文件。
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
