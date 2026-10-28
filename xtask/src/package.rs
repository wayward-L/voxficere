// SPDX-License-Identifier: AGPL-3.0-or-later
//
//! 把两个二进制打成 Debian 包。
//!
//! 只做 `dpkg-deb` 能直接吃下的最小布局：/usr/bin、桌面文件、图标、版权与变更日志。
//! 不做 systemd 单元、不装驱动、不需要 root 运行（ADR-0017）。

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};

/// 打包时用到的资源（相对仓库根）。
pub const DESKTOP_FILE: &str = "assets/package/voxficere.desktop";
/// 图标（hicolor 128×128 可缩放）。
pub const ICON_FILE: &str = "assets/package/voxficere.svg";
/// 二进制（release 构建产物）。
pub const BINARIES: [(&str, &str); 2] = [
    ("voxficere", "voxficere"),
    ("voxficere-cli", "voxficere-cli"),
];
/// 运行时依赖（由 release 二进制的 `readelf -d` 直接 NEEDED 得出）。
pub const DEPENDS: &str = "libc6, libgcc-s1, libdbus-1-3, libpipewire-0.3-0";
/// 目标架构目录名（Debian 的 amd64）。
pub const ARCH: &str = "amd64";

/// 打出 `target/package/voxficere_<version>_amd64.deb`。
pub fn run(root: &Path, version: &str) -> Result<()> {
    validate_assets(root)?;

    let status = Command::new("cargo")
        .args([
            "build",
            "--release",
            "-p",
            "voxficere",
            "-p",
            "voxficere-cli",
        ])
        .current_dir(root)
        .status()
        .context("启动 cargo build 失败")?;
    ensure!(status.success(), "cargo build --release 失败：{status}");

    let staging = root.join(format!("target/package/voxficere_{version}_{ARCH}"));
    if staging.exists() {
        fs::remove_dir_all(&staging).context("清理旧的打包目录失败")?;
    }

    let bin_dir = staging.join("usr/bin");
    let app_dir = staging.join("usr/share/applications");
    let icon_dir = staging.join("usr/share/icons/hicolor/scalable/apps");
    let doc_dir = staging.join("usr/share/doc/voxficere");
    let control_dir = staging.join("DEBIAN");
    for dir in [&bin_dir, &app_dir, &icon_dir, &doc_dir, &control_dir] {
        fs::create_dir_all(dir).with_context(|| format!("创建目录 {} 失败", dir.display()))?;
    }

    for (name, _) in BINARIES {
        let from = root.join(format!("target/release/{name}"));
        ensure!(from.is_file(), "缺少构建产物 {}", from.display());
        fs::copy(&from, bin_dir.join(name)).with_context(|| format!("复制 {name} 失败"))?;
    }
    fs::copy(root.join(DESKTOP_FILE), app_dir.join("voxficere.desktop"))
        .context("复制桌面文件失败")?;
    fs::copy(root.join(ICON_FILE), icon_dir.join("voxficere.svg")).context("复制图标失败")?;

    let license = fs::read_to_string(root.join("LICENSE")).context("读 LICENSE 失败")?;
    fs::write(doc_dir.join("copyright"), copyright_text(&license)).context("写 copyright 失败")?;
    fs::write(
        doc_dir.join("changelog.Debian"),
        changelog_text(version, &today()),
    )
    .context("写 changelog 失败")?;

    // dpkg-deb 保留文件权限：可执行文件 755、数据文件 644，别把构建机的 umask 带进包里。
    for (name, _) in BINARIES {
        set_mode(&bin_dir.join(name), 0o755)?;
    }
    for path in [
        app_dir.join("voxficere.desktop"),
        icon_dir.join("voxficere.svg"),
        doc_dir.join("copyright"),
        doc_dir.join("changelog.Debian"),
    ] {
        set_mode(&path, 0o644)?;
    }

    let size = installed_kib(&staging)?;
    fs::write(
        control_dir.join("control"),
        control_text(version, size, &license),
    )
    .context("写 control 失败")?;

    let deb = root.join(format!("target/package/voxficere_{version}_{ARCH}.deb"));
    let status = Command::new("dpkg-deb")
        .args(["--build", "--root-owner-group"])
        .arg(&staging)
        .arg(&deb)
        .status()
        .context("启动 dpkg-deb 失败")?;
    ensure!(status.success(), "dpkg-deb --build 失败：{status}");

    println!("package: 已生成 {}", deb.display());
    Ok(())
}

/// 打包前的静态检查（ci 里跑，不构建二进制）。
pub fn check(root: &Path) -> Result<()> {
    validate_assets(root)?;
    let control = control_text("0.0.0", 0, "");
    for required in [
        "Package: voxficere",
        "Architecture: amd64",
        "Section: sound",
    ] {
        ensure!(control.contains(required), "control 缺少 {required}");
    }
    let desktop = fs::read_to_string(root.join(DESKTOP_FILE)).context("读桌面文件失败")?;
    for required in [
        "Type=Application",
        "Exec=voxficere",
        "Icon=voxficere",
        "Categories=AudioVideo;",
    ] {
        ensure!(desktop.contains(required), "桌面文件缺少 {required}");
    }
    println!("package: 打包描述检查通过");
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path)
        .with_context(|| format!("读取 {} 的权限失败", path.display()))?
        .permissions();
    permissions.set_mode(mode);
    fs::set_permissions(path, permissions)
        .with_context(|| format!("设置 {} 的权限失败", path.display()))
}

fn validate_assets(root: &Path) -> Result<()> {
    for asset in [DESKTOP_FILE, ICON_FILE] {
        ensure!(root.join(asset).is_file(), "缺少打包资源 {asset}");
    }
    Ok(())
}

/// `DEBIAN/control` 的内容。
pub fn control_text(version: &str, installed_kib: u64, _license: &str) -> String {
    format!(
        "Package: voxficere
Version: {version}
Architecture: {ARCH}
Maintainer: voxficere <dev@voxficere.invalid>
Installed-Size: {installed_kib}
Depends: {DEPENDS}
Recommends: libxkbcommon0, libwayland-client0
Section: sound
Priority: optional
Description: PipeWire system-wide audio enhancer
 voxficere 以进程内虚拟 sink 接管系统输出，把 DFX 的 EQ、Fidelity、
 Ambience、Surround、Dynamic Boost、Bass 与音量均衡跑在同一个进程里，
 界面用 egui，控制通道走 Unix socket，所有操作都是同一条命令通道上的命令。
 .
 本包不需要 root 运行，也不安装驱动或 systemd 单元。
"
    )
}

/// `usr/share/doc/voxficere/copyright` 的内容。
pub fn copyright_text(license: &str) -> String {
    let body = if license.trim().is_empty() {
        "（打包校验模式下未读取 LICENSE）\n"
    } else {
        license
    };
    format!(
        "Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: voxficere
Source: https://github.com/

Files: *
License: AGPL-3.0-or-later
Copyright: 2024-2026 voxficere contributors

{body}
"
    )
}

/// `usr/share/doc/voxficere/changelog.Debian` 的内容。
pub fn changelog_text(version: &str, date: &str) -> String {
    format!(
        "voxficere ({version}) unstable; urgency=low

  * PipeWire 虚拟 sink + DFX 移植（EQ/音量均衡/Maximizer/Aural/Wide/Lex/Dly8/Play 链）
  * egui 主界面、托盘、X11 全局热键、JSONL 控制通道
  * 预设（.vxf/.fac）与设置持久化

 -- voxficere <dev@voxficere.invalid>  {date}
"
    )
}

fn installed_kib(staging: &Path) -> Result<u64> {
    let output = Command::new("du")
        .args(["-sk"])
        .arg(staging.join("usr"))
        .output()
        .context("运行 du 失败")?;
    let text = String::from_utf8_lossy(&output.stdout);
    let kib = text
        .split_whitespace()
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    Ok(kib)
}

fn today() -> String {
    let output = Command::new("date").arg("-R").output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        _ => "Thu, 01 Jan 1970 00:00:00 +0000".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn control_lists_runtime_dependencies() {
        let text = control_text("1.2.3", 4096, "");
        assert!(text.contains("Package: voxficere"));
        assert!(text.contains("Version: 1.2.3"));
        assert!(text.contains("Architecture: amd64"));
        assert!(text.contains("libpipewire-0.3-0"));
        assert!(text.contains("Installed-Size: 4096"));
        let depends = text
            .lines()
            .find(|line| line.starts_with("Depends:"))
            .unwrap_or_default();
        assert!(!depends.contains("systemd"));
    }

    #[test]
    fn copyright_carries_agpl_and_license_body() {
        let text = copyright_text("GNU AFFERO GENERAL PUBLIC LICENSE");
        assert!(text.contains("Files: *"));
        assert!(text.contains("License: AGPL-3.0-or-later"));
        assert!(text.contains("GNU AFFERO GENERAL PUBLIC LICENSE"));
    }

    #[test]
    fn changelog_has_debian_format() {
        let text = changelog_text("0.1.0", "Thu, 01 Jan 1970 00:00:00 +0000");
        assert!(text.starts_with("voxficere (0.1.0) unstable; urgency=low"));
        assert!(text.contains(" -- voxficere <dev@voxficere.invalid>"));
    }

    #[test]
    fn staging_dir_name_matches_debian_convention() {
        assert_eq!(ARCH, "amd64");
        let name = format!("voxficere_{}_{}", "0.1.0", ARCH);
        assert_eq!(name, "voxficere_0.1.0_amd64");
    }
}
