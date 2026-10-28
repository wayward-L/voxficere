// SPDX-License-Identifier: AGPL-3.0-or-later
//! 开机自启：用户级 `$XDG_CONFIG_HOME/autostart/voxficere.desktop`。
//!
//! 走的是 XDG autostart 规范（GNOME/KDE/DDE 都认），不装 systemd 单元、不要 root。
//! 文件本身就是开关状态：存在即启用，删掉即关闭——不额外往 `config.toml` 里存一份，
//! 免得两处状态互相打架（用户手动删文件时我们应当立即认为「已关闭」）。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::{FormatError, atomic_write, paths};

/// 自启桌面文件的文件名（与 `voxficere.desktop` 应用项同名，便于用户辨认）。
pub const AUTOSTART_FILE_NAME: &str = "voxficere.desktop";

/// 生成自启桌面文件的内容。
///
/// `Hidden=false` + `X-GNOME-Autostart-enabled=true` 是 GNOME 系的约定；
/// 其他桌面只看文件存在与否。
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

/// 默认的自启文件路径。
pub fn autostart_file() -> Result<PathBuf, FormatError> {
    paths::autostart_file()
}

/// 指定路径上的自启是否启用（文件存在即启用）。
pub fn is_enabled_at(path: &Path) -> bool {
    path.is_file()
}

/// 按默认路径判断自启是否启用；取不到路径时视为关闭。
pub fn is_enabled() -> bool {
    default_path().is_some_and(|path| is_enabled_at(&path))
}

/// 在指定路径上开启/关闭自启。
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
pub fn set_enabled(enabled: bool) -> Result<(), FormatError> {
    match default_path() {
        Some(path) => set_enabled_at(&path, enabled),
        None => Err(FormatError::MissingHome),
    }
}

fn default_path() -> Option<PathBuf> {
    autostart_file().ok()
}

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
