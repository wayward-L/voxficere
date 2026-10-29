// SPDX-License-Identifier: AGPL-3.0-or-later
//! 文件与路径层：XDG 路径、原生预设 `.vxf`、原子写入。
//!
//! 这一层是纯文件/数据逻辑，不碰 PipeWire、不碰音频线程，因此归 L1（`format`）：
//! 上层（`engine`、`apps`）负责决定「什么时候写」，这里只负责「怎么写才不丢数据」。
//!
//! 三种持久化对象，别混：
//!
//! - **配置文件** `config.toml`（[`Config`]）：用户意图，含 schema 版本；
//! - **用户预设** `*.vxf`（[`Preset`]）：可分享的设置快照，同样带 schema；
//! - **运行状态** `state.toml`（[`AudioState`]）：只记 pid 与接管前的默认输出，
//!   崩溃恢复用，不是用户数据，正常退出即删除。
//!
//! `.fac` 是上游的定长文本交换格式（6 个 Main 值 + 7 个整数 + 每段 EQ 的 CF/Boost-Cut），
//! 只做导入/导出，导入解析在 M5 落地（见 `docs/parity-plan.md` 与 `ROADMAP.md`）。
//! 本 crate 在 M0 提供的是：路径规则、`.vxf` 往返、以及所有写入都走原子替换。
//!
//! 版本策略（[`SCHEMA`]）：不认识就报错（[`FormatError::UnsupportedSchema`]），
//! 且所有结构体都 `#[serde(deny_unknown_fields)]` —— 未知字段是错误而不是被忽略。
//! 这是有意的：宁可在升级/降级时明确失败并回落默认值，也不要静默丢掉用户刚存的
//! 参数。加字段 = 升 schema 并写迁移，不要指望旧版本忽略。
//!
//! 原子写入（[`atomic_write`]）：同目录临时文件 + `rename`。同目录保证 `rename`
//! 是单文件系统的原子替换（跨设备会退化成拷贝，先写后删）；崩溃最多留下一个
//! `.tmp.<pid>`，不会留下半截的 `config.toml` / 预设。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use voxficere_model::Settings;

/// `.vxf` 与配置文件共用的 schema 版本。
///
/// 两个格式共用一个数字是图省事，代价是任一格式加字段都要一起升版本。目前
/// `Preset` / `Config` / `AudioState` 都校验它，不匹配一律
/// [`FormatError::UnsupportedSchema`]，由调用方决定回落默认值（配置）或报错
/// （加载预设）。
pub const SCHEMA: u32 = 1;

/// 原生预设文件（`.vxf`，TOML）。
///
/// 与 `.fac` 的分工见 crate 文档：这是唯一带版本、可往返的原生格式，`.fac` 只做
/// 交换。`deny_unknown_fields` 表示「未知字段 = 解析失败」，加载时会被
/// [`load_preset`] 转成 [`FormatError::Parse`]；升级格式必须同时升 [`SCHEMA`]。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    /// schema 版本，必须等于 [`SCHEMA`]。
    pub schema: u32,
    /// 预设名（同时是默认文件名）。
    ///
    /// 文件名由命令层用「预设名 + `.vxf`」拼出来（见 `engine` 的 `preset_path`），
    /// 并拒绝含 `/`、`\`、`..` 的名字；预设名本身仍允许空格、CJK、大小写。
    pub name: String,
    /// 设置。
    ///
    /// 不含 `output_device` 的语义约束：字段在模型里存在，但命令层在 `preset.load`
    /// 之后会用当前设备覆盖它——「这台机器该输出到哪」不随预设走。
    pub settings: Settings,
}

impl Preset {
    /// 用当前设置造一个预设（schema 自动填当前版本）。
    pub fn new(name: impl Into<String>, settings: Settings) -> Self {
        Self {
            schema: SCHEMA,
            name: name.into(),
            settings,
        }
    }
}

/// 序列化并原子写入 `.vxf`。
///
/// 失败语义：序列化失败（理论上设置里有不可表示的值才会发生）是
/// [`FormatError::Serialize`]；写盘失败是 [`FormatError::Io`] 且带路径。
pub fn save_preset(path: &Path, preset: &Preset) -> Result<(), FormatError> {
    let text = toml::to_string_pretty(preset).map_err(FormatError::Serialize)?;
    atomic_write(path, text.as_bytes())
}

/// 读取 `.vxf`。
///
/// 校验顺序是有意的：先 IO、再 TOML、再 schema、最后 `Settings::validate`
/// （值域检查）。这样「文件是旧版本」与「文件内容越界」给出不同的错误，用户能
/// 分辨该升级还是该修参数。
///
/// 注意 schema 检查在 `validate` 之前：未来版本可能引入旧代码不认识的值域，
/// 用旧 schema 去 validate 只会给出误导性的错误。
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
/// 为什么必须原子：`config.toml` / `.vxf` 可能在任何时刻被写（用户点保存、
/// 2 秒节流落盘、退出保存），如果直接 `fs::write(path)` 截断再写，此刻崩溃/断电
/// 就留下**半截文件**，下次启动解析失败、用户设置全丢。`rename` 在同一文件系统内
/// 是原子的：读者要么看到旧内容，要么看到新内容，不存在中间态。
///
/// 细节：
/// - 目标父目录不存在时先 `create_dir_all`（首次保存预设/状态时目录还没建）；
/// - 临时文件与目标**同目录**，否则跨文件系统 `rename` 会失败（EXDEV）；
/// - 临时文件名带 pid（[`tmp_path`]），多实例/并发写时不互相覆盖；
/// - 崩溃点最多留下一个临时文件，永远不会留下半截的目标文件；
/// - 不 fsync：进程崩溃仍安全（rename 已提交页缓存顺序），只有断电才可能丢最新
///   写；可接受的取舍是避免每次保存都付一次 fsync 的延迟。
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
/// 在接管之后、进入事件循环之前把它落盘（`apps/voxficere` 的
/// `record_running_state`），正常退出时删除；下次启动发现 pid 已死就先还原
/// （ADR-0020）。
///
/// 文件本身**不是用户数据**：损坏/读不出来一律当「没有记录」，绝不阻止启动；
/// 代价是这种情况下不会自动还原（用户可手动跑 `voxficere --restore-default`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioState {
    /// schema 版本。
    pub schema: u32,
    /// 写入这份状态的进程号。
    pub pid: u32,
    /// 接管前的系统默认输出节点名。
    ///
    /// `None` = 当时系统没有默认输出（或元数据还没到）。此时崩溃恢复无事可做，
    /// 直接删文件即可。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_default: Option<String>,
}

impl AudioState {
    /// 造一份状态（schema 自动填当前版本）。
    pub fn new(pid: u32, previous_default: Option<String>) -> Self {
        Self {
            schema: SCHEMA,
            pid,
            previous_default,
        }
    }

    /// 记录这个状态的进程还活着吗？
    ///
    /// 用 `/proc/<pid>` 是否存在判断，Linux 专有（ADR-0002 只做 Linux）。
    /// 已知局限：pid 会被复用，理论上可能把「别的进程」当成自己而跳过自动还原；
    /// 窗口很小，且用户总有 `--restore-default` 兜底，不值得为此引入 pidfd/锁文件。
    pub fn owner_is_alive(&self) -> bool {
        Path::new(&format!("/proc/{}", self.pid)).exists()
    }
}

/// 读运行期状态；文件不存在或损坏都当没有。
///
/// 三级 `.ok()?` 是有意的：路径取不到（没有 HOME）、文件不存在、TOML 坏了/版本
/// 不对，对调用方都是同一件事——「没有可信的崩溃记录」。这里不报错，因为启动
/// 路径不应被一份坏状态文件拦住。
pub fn load_audio_state() -> Option<AudioState> {
    let path = paths::state_file().ok()?;
    let text = fs::read_to_string(path).ok()?;
    let state: AudioState = toml::from_str(&text).ok()?;
    (state.schema == SCHEMA).then_some(state)
}

/// 原子写入运行期状态。
///
/// 路径取不到（没有 HOME / XDG_STATE_HOME 不可用）时报 [`FormatError::MissingHome`]；
/// 调用方只记日志、不中断启动。
pub fn save_audio_state(state: &AudioState) -> Result<(), FormatError> {
    let text = toml::to_string_pretty(state).map_err(FormatError::Serialize)?;
    atomic_write(&paths::state_file()?, text.as_bytes())
}

/// 删除运行期状态（正常退出时调用）。
///
/// 文件本来就不存在不算错误（幂等）：`--restore-default` 与正常退出可能先后都调。
pub fn clear_audio_state() -> Result<(), FormatError> {
    let path = paths::state_file()?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(FormatError::Io { path, source }),
    }
}

/// 目标文件同目录下的临时文件名：`<文件名>.tmp.<pid>`。
///
/// 带 pid 是为了同一台机器上多实例/多线程并发写同一目标时各写各的临时文件，
/// 不会 `rename` 到别人的半成品；`with_file_name` 保证仍在同目录（rename 原子性）。
fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp.{}", std::process::id()));
    path.with_file_name(name)
}

/// XDG 路径规则。
///
/// 所有路径都由环境变量推导，没有硬编码的 `~/.config`：这样 `VOXFICERE_*`/XDG
/// 覆盖（沙箱、CI、多实例联调）自然生效，也和桌面规范一致。
///
/// 目录**不在这里创建**：这些函数只计算路径，创建交给真正要写文件的那一方
/// （[`atomic_write`] 会建父目录）。因此路径函数对「目录不存在」没有副作用，
/// 只读查询（列出预设、读状态）在首次启动时也不会平白造目录。
pub mod paths {
    use std::env;
    use std::path::PathBuf;

    use super::FormatError;

    /// `$HOME`。XDG 规范要求有 HOME 才能推导默认目录；没有就直接报错而不是猜。
    fn home() -> Result<PathBuf, FormatError> {
        env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or(FormatError::MissingHome)
    }

    /// 取 XDG 变量，未设置或为空串时用 `$HOME/<fallback>`。
    ///
    /// 「空串等同未设置」是 XDG Base Directory 规范的明文要求（`FOO=` 表示清空
    /// 而不是当前目录），很多程序在这里踩过坑。
    fn xdg(var: &str, fallback: &str) -> Result<PathBuf, FormatError> {
        match env::var_os(var) {
            Some(value) if !value.is_empty() => Ok(PathBuf::from(value)),
            _ => Ok(home()?.join(fallback)),
        }
    }

    /// 配置目录：`$XDG_CONFIG_HOME/voxficere`（默认 `~/.config/voxficere`）。
    pub fn config_dir() -> Result<PathBuf, FormatError> {
        Ok(xdg("XDG_CONFIG_HOME", ".config")?.join("voxficere"))
    }

    /// 用户级自启文件：`$XDG_CONFIG_HOME/autostart/voxficere.desktop`。
    ///
    /// 注意 `autostart/` 在 `voxficere/` **外面**：XDG autostart 规定桌面环境只扫
    /// `$XDG_CONFIG_HOME/autostart`，放进子目录不会被读取。
    pub fn autostart_file() -> Result<PathBuf, FormatError> {
        Ok(xdg("XDG_CONFIG_HOME", ".config")?
            .join("autostart")
            .join("voxficere.desktop"))
    }

    /// 配置文件：`$XDG_CONFIG_HOME/voxficere/config.toml`。
    pub fn config_file() -> Result<PathBuf, FormatError> {
        Ok(config_dir()?.join("config.toml"))
    }

    /// 状态目录：`$XDG_STATE_HOME/voxficere`（默认 `~/.local/state/voxficere`）。
    pub fn state_dir() -> Result<PathBuf, FormatError> {
        Ok(xdg("XDG_STATE_HOME", ".local/state")?.join("voxficere"))
    }

    /// 易变状态文件：`$XDG_STATE_HOME/voxficere/state.toml`。
    ///
    /// 放 STATE 而不是 CONFIG：这类数据「丢了无所谓、跨机器无意义」，规范里正是
    /// XDG_STATE_HOME 的用途。
    pub fn state_file() -> Result<PathBuf, FormatError> {
        Ok(state_dir()?.join("state.toml"))
    }

    /// 用户预设目录：`$XDG_DATA_HOME/voxficere/presets`（默认
    /// `~/.local/share/voxficere/presets`）。
    ///
    /// 放 DATA 而不是 CONFIG：预设是用户数据（可分享、可备份），不是程序配置。
    /// 目录不存在时调用方按「没有用户预设」处理，不自动创建。
    pub fn presets_dir() -> Result<PathBuf, FormatError> {
        Ok(xdg("XDG_DATA_HOME", ".local/share")?
            .join("voxficere")
            .join("presets"))
    }

    /// 运行目录：`$XDG_RUNTIME_DIR/voxficere`（控制 socket 所在）。
    ///
    /// 没有 `XDG_RUNTIME_DIR`（登录会话之外、某些沙箱）时退回系统临时目录：
    /// 控制 socket 的权限仍然是 0600，且 socket 不属于需要持久化的东西，放 tmp
    /// 不会污染磁盘。
    pub fn runtime_dir() -> Result<PathBuf, FormatError> {
        match env::var_os("XDG_RUNTIME_DIR") {
            Some(value) if !value.is_empty() => Ok(PathBuf::from(value).join("voxficere")),
            // 没有 XDG_RUNTIME_DIR 时退回临时目录：M3 的控制 socket 会在这里，
            // 权限仍然是 0600，且不会污染磁盘。
            _ => Ok(std::env::temp_dir().join("voxficere")),
        }
    }

    /// 控制 socket 路径。
    ///
    /// `VOXFICERE_CONTROL_SOCKET` 可以整条覆盖（沙箱/测试/多实例联调时用），
    /// 否则落在 `$XDG_RUNTIME_DIR/voxficere/control.sock`。覆盖发生在目录拼接之前，
    /// 因此环境变量可以指向任意路径，不要求它在 `runtime_dir()` 之下。
    pub fn control_socket() -> Result<PathBuf, FormatError> {
        if let Some(path) = std::env::var_os("VOXFICERE_CONTROL_SOCKET") {
            return Ok(PathBuf::from(path));
        }
        Ok(runtime_dir()?.join("control.sock"))
    }
}

/// 文件层错误。
///
/// 设计原则：每个变体都带**足够定位问题**的信息（路径或原因），因为它们最终会
/// 出现在 CLI 输出/Ui 通知里；不在这里区分「可恢复/不可恢复」——那是调用方的
/// 判断（配置损坏回落默认，预设损坏报错）。
#[derive(Debug, Error)]
pub enum FormatError {
    /// IO 失败（读写/建目录/rename）。
    #[error("读写 {path} 失败: {source}")]
    Io {
        /// 路径。
        path: PathBuf,
        /// 底层错误。
        #[source]
        source: io::Error,
    },
    /// TOML 解析失败。
    ///
    /// `#[from]` 让 `?` 能直接把 `toml::de::Error` 转进来；解析错误的消息里已经
    /// 带行号列号，不再额外包装。
    #[error("TOML 解析失败: {0}")]
    Parse(#[from] toml::de::Error),
    /// TOML 序列化失败。
    ///
    /// 理论上只会在数据里有 NaN/Inf 或不可表示的类型时发生（`f32` 的 NaN 能被
    /// TOML 表示成 `nan`，实际上很少触发），保留变体是为了不 panic。
    #[error("TOML 序列化失败: {0}")]
    Serialize(#[from] toml::ser::Error),
    /// schema 版本不认识。
    ///
    /// 正向不兼容（文件比程序新）与降级（文件比程序旧）都用它；两个数字都带出来，
    /// 用户能直接看出该升级程序还是该迁移文件。
    #[error("预设 schema 版本 {found} 不受支持（本版本只认 {supported}）")]
    UnsupportedSchema {
        /// 文件里的版本。
        found: u32,
        /// 支持的版本。
        supported: u32,
    },
    /// 预设内容不合法（值域/段数校验失败）。
    #[error("预设内容不合法: {0}")]
    InvalidPreset(String),
    /// 找不到 HOME，无法定位 XDG 目录。
    ///
    /// 不是「配置读失败」，而是环境本身不完整：调用方通常降级为「设置只活在内存
    /// 里」（`apps/voxficere` 对 `config_file()` 失败的处理就是打印提示继续跑）。
    #[error("环境变量 HOME 未设置，无法定位用户目录")]
    MissingHome,
}

/// 预设与原子写的契约：往返一致、坏 TOML 返回错误（不 panic）、未来 schema 被拒、
/// 原子写覆盖成功且不残留临时文件。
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
