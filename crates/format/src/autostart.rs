// SPDX-License-Identifier: AGPL-3.0-or-later
//! 开机自启：用户级 `$XDG_CONFIG_HOME/autostart/voxficere.desktop`。
//!
//! 走的是 XDG autostart 规范（GNOME/KDE/DDE 都认），不装 systemd 单元、不要 root，
//! 也不改系统文件（ADR-0015：只写用户级 override）。
//!
//! 文件本身就是开关状态：存在即启用，删掉即关闭——不额外往 `config.toml` 里存一份，
//! 免得两处状态互相打架（用户手动删文件时我们应当立即认为「已关闭」）。因此所有
//! 写操作都是「幂等」的：重复 enable 只是原子重写一次，重复 disable 忽略
//! `NotFound`，调用方无需先查询。
//!
//! `Exec` 写的是裸命令名 `voxficere` 而非绝对路径：安装后二进制在 `PATH` 里的
//! `/usr/bin`，绝对路径反而会把构建/安装位置绑死。副作用是开发态直接跑 `cargo run`
//! 时，自启条目在登录环境里未必找得到这个命令。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::{FormatError, atomic_write, paths};

/// 自启桌面文件的文件名（与 `voxficere.desktop` 应用项同名，便于用户辨认）。
///
/// 路径由 [`paths::autostart_file`] 给出，本常量只用于拼路径与测试；不要把它当
/// 绝对路径用。
pub const AUTOSTART_FILE_NAME: &str = "voxficere.desktop";

/// 生成自启桌面文件的内容。
///
/// `Hidden=false` + `X-GNOME-Autostart-enabled=true` 是 GNOME 系的约定：GNOME 会读
/// 这两个键决定是否启动，而 KDE/DDE 只看文件是否存在、`Hidden` 是否为 true。
/// 两个键都写，才能在所有目标桌面行为一致（ADR-0015 的「用户级 override」）。
///
/// `Exec` 直接插值：调用方传的是命令名（默认 `voxficere`），不做引号转义；
/// 若将来要带参数，需要由调用方保证已经是合法的 desktop entry 命令行。
pub fn desktop_entry(exec: &str) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=voxficere\n\
         Comment=Start voxficere at login\n\
         Comment[zh_CN]=登录时启动 voxficere\n\
         Exec={exec}\n\
         Terminal=false\n\
         NoDisplay=false\n\
         Hidden=false\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

/// 默认的自启文件路径（`$XDG_CONFIG_HOME/autostart/voxficere.desktop`）。
///
/// 只是 [`paths::autostart_file`] 的转发，保留这个别名是为了让本模块的 API 自洽
/// （调用方不需要同时 import `paths`）。
pub fn autostart_file() -> Result<PathBuf, FormatError> {
    paths::autostart_file()
}

/// 指定路径上的自启是否启用（文件存在即启用）。
///
/// 用 `is_file` 而不是 `exists`：同名的目录/损坏的符号链接不算启用，避免误报。
pub fn is_enabled_at(path: &Path) -> bool {
    path.is_file()
}

/// 按默认路径判断自启是否启用；取不到路径时视为关闭。
///
/// 「取不到路径」= 没有 HOME（[`FormatError::MissingHome`]）。此时不能谎报启用，
/// 所以返回 `false`；真正执行 enable 时会再报错给调用方。
pub fn is_enabled() -> bool {
    default_path().is_some_and(|path| is_enabled_at(&path))
}

/// 在指定路径上开启/关闭自启。
///
/// 两个方向都幂等：
/// - 开启：先建父目录（首次使用时 `~/.config/autostart` 可能不存在），再原子写入
///   桌面文件；重复开启只是覆盖一份等价内容，不会报错；
/// - 关闭：删文件，`NotFound` 视为成功（用户可能已经手动删了）。
///
/// 走 [`atomic_write`] 而不是 `fs::write`：桌面环境可能正在读这个文件，不能让它
/// 读到半截内容（否则自启项会被忽略或解析出错）。
pub fn set_enabled_at(path: &Path, enabled: bool) -> Result<(), FormatError> {
    if enabled {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| FormatError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        return atomic_write(path, desktop_entry("voxficere").as_bytes());
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(FormatError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// 按默认路径开启/关闭自启。
///
/// 与 [`is_enabled`] 不同，这里取不到路径会返回错误而不是静默失败——用户明确点了
/// 「开机自启」，必须让他知道没生效。
pub fn set_enabled(enabled: bool) -> Result<(), FormatError> {
    match default_path() {
        Some(path) => set_enabled_at(&path, enabled),
        None => Err(FormatError::MissingHome),
    }
}

/// 默认路径的 `Option` 版本：把「没有 HOME」折叠成 `None`，供只读查询使用。
fn default_path() -> Option<PathBuf> {
    autostart_file().ok()
}

/// 用 tempdir 隔离的测试：desktop 文件必需键齐全；开启/关闭幂等（重复调用
/// 不报错、不重复写）。不碰真实 `~/.config/autostart`。
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn entry_has_required_keys() {
        let text = desktop_entry("voxficere");
        for required in [
            "[Desktop Entry]",
            "Type=Application",
            "Name=voxficere",
            "Exec=voxficere",
            "Hidden=false",
            "X-GNOME-Autostart-enabled=true",
        ] {
            assert!(text.contains(required), "缺少 {required}");
        }
    }

    #[test]
    fn enable_creates_file_and_disable_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("autostart").join(AUTOSTART_FILE_NAME);
        assert!(!is_enabled_at(&path));

        set_enabled_at(&path, true).unwrap();
        assert!(is_enabled_at(&path));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("Exec=voxficere"));

        set_enabled_at(&path, true).unwrap();
        assert!(is_enabled_at(&path), "重复开启应当幂等");

        set_enabled_at(&path, false).unwrap();
        assert!(!is_enabled_at(&path));
        set_enabled_at(&path, false).unwrap();
    }
}
