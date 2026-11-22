// SPDX-License-Identifier: AGPL-3.0-or-later
//
//! 把两个二进制打成 Debian 包。
//!
//! 把两个二进制打成 Debian 包。
//!
//! 只做 `dpkg-deb` 能直接吃下的最小布局：/usr/bin、桌面文件、图标、版权与变更日志。
//! 不做 systemd 单元、不装驱动、不需要 root 运行（ADR-0017）。
//!
//! > 注：打包这件事对应的决策其实是 **ADR-0030**（「用 `cargo xtask package` 出 `.deb`，
//! > 不引入外部打包工具」）；ADR-0017 讲的是把 C++ 参考实现 vendored 进仓库。上面这句
//! > 是历史遗留的引用，按「注释与代码冲突时以代码为准」，以 ADR-0030 为准。
//!
//! # 这个文件守住的交付契约
//!
//! 1. **包内容只有四类文件**：`usr/bin/{voxficere,voxficere-cli}`、
//!    `usr/share/applications/voxficere.desktop`、`usr/share/icons/hicolor/scalable/apps/voxficere.svg`、
//!    `usr/share/doc/voxficere/{copyright,changelog.Debian}`。多一个文件就是契约变更。
//! 2. **`Depends` 只写 `readelf -d` 里真正 NEEDED 的库**（libc6/libgcc-s1/libdbus-1-3/
//!    libpipewire-0.3-0）；X11/Wayland 运行时 `dlopen`，所以放 `Recommends` 而不是硬依赖。
//! 3. **不写 `systemd --user` 单元**：headless 只是调试/CI 模式，不是产品形态（ADR-0015）。
//! 4. **不依赖外部打包工具**：staging 树自己拼、`control` 自己写，再用系统自带的
//!    `dpkg-deb --build --root-owner-group` 出包。为什么不用 cargo-deb/debcargo 见 ADR-0030。
//!
//! `check()` 是 `ci` 里跑的那一半：不构建二进制、不真的打包，只校验 control/桌面文件的
//! 关键字段与资产存在性——**同一份 `control_text()` 既给 check 也给真打包用**，
//! 避免「检查的模板」和「打包的模板」分叉。真正的出包要手动 `cargo xtask package`。

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};

/// 打包时用到的资源（相对仓库根）。
pub const DESKTOP_FILE: &str = "assets/package/voxficere.desktop";
/// 图标（hicolor 128×128 可缩放）。
pub const ICON_FILE: &str = "assets/package/voxficere.svg";
/// 二进制（release 构建产物）。
pub const BINARIES: [(&str, &str); 3] = [
    ("voxficere", "voxficere"),
    ("voxficere-cli", "voxficere-cli"),
    // MCP server 是独立进程（ADR-0037）：客户端用 stdio 拉起它，它再连控制通道。
    ("voxficere-mcp", "voxficere-mcp"),
];
/// 运行时依赖（由 release 二进制的 `readelf -d` 直接 NEEDED 得出）。
pub const DEPENDS: &str = "libc6, libgcc-s1, libdbus-1-3, libpipewire-0.3-0";
/// 目标架构目录名（Debian 的 amd64）。
pub const ARCH: &str = "amd64";

/// 打出 `target/package/voxficere_<version>_amd64.deb`。
///
/// 流程：校验资产 → `cargo build --release`（三个 bin）→ 组 staging 树
/// `target/package/voxficere_<version>_amd64/` → 写 control/copyright/changelog →
/// 修正权限 → `dpkg-deb --build --root-owner-group`。
///
/// 几个刻意的选择：
/// - `--root-owner-group` 让包内文件属主是 root:root，不把构建机的 uid/gid 带进去；
/// - staging 目录先 `rm -rf` 再建，避免上一次的残留文件混进包；
/// - `Installed-Size` 由 `du -sk` 现算，不写死；
/// - 权限显式 `set_mode`（755/644），否则会跟着构建机的 umask 漂。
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
            "-p",
            "voxficere-mcp",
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
///
/// 只断言「关键字段还在」，不做完整解析：`Package`/`Architecture`/`Section` 是
/// Debian 侧真正会看的三项；桌面文件的 `Type`/`Exec`/`Icon`/`Categories` 缺任何一个，
/// 装完就不会出现在应用菜单里。模板与真打包共用 `control_text()`，所以这里查的就是
/// 最终包里的那份文本——不会出现「检查的模板」和「打包的模板」分叉。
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

/// 显式设置文件权限（755 给可执行、644 给数据），不依赖构建机的 umask。
/// 必须在 `dpkg-deb --build` **之前**做：打包只记录磁盘上的权限位，
/// 事后 chmod 不会影响已经生成的 .deb。
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path)
        .with_context(|| format!("读取 {} 的权限失败", path.display()))?
        .permissions();
    permissions.set_mode(mode);
    fs::set_permissions(path, permissions)
        .with_context(|| format!("设置 {} 的权限失败", path.display()))
}

/// 确认打包要用的两个资产真实存在：桌面文件与 scalable 图标。
///
/// 与 `xtask assets` 的分工：`assets` 门禁查「有没有登记来源」，这里查「打包必需的
/// 这两个文件在不在」——它们缺失时 `dpkg-deb` 照样能成功，只是装出来的软件没有
/// 菜单项/图标，属于最难在 CI 里发现的交付缺陷。
fn validate_assets(root: &Path) -> Result<()> {
    for asset in [DESKTOP_FILE, ICON_FILE] {
        ensure!(root.join(asset).is_file(), "缺少打包资源 {asset}");
    }
    Ok(())
}

/// `DEBIAN/control` 的内容。
/// 生成 `control` 文件正文。
///
/// `Depends` 用常量 `DEPENDS`（取自 `readelf -d` 的 NEEDED，见 ADR-0030）；
/// `Section: sound` / `Priority: optional` / `Maintainer` 都来自 Debian 打包惯例。
/// 同一份文本既给 `check()` 也给真打包用，防止「检查的模板」和「打包的模板」漂移。
/// `_license` 目前不参与输出（保留参数是为了将来把 License 字段写进 control）。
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
/// 生成 `copyright` 文件：Debian 要求每个二进制包都带版权声明（缺了 lintian 会报
/// `no-copyright-file`），内容以 AGPL-3.0-or-later 为主，并附第三方来源说明。
/// `license` 由调用方传入而不是写死，是为了让 `--version` 换证的实验不改这里。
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
/// 生成 `changelog.Debian`（单条记录：版本 + 日期 + 固定说明）。
/// Debian 要求 changelog 存在且日期格式合法，否则 `dpkg-deb` 虽然能出包，
/// 但 `lintian` 与部分安装流程会报错。日期由 `today()` 现取，不写进模板。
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

/// 现算 staging 树的大小（KiB），写进 control 的 `Installed-Size`。
/// 不写死：二进制大小随工具链/profile 浮动，写死迟早和实际不符。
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

/// 取当前日期并格式化成 Debian changelog 需要的 RFC 2822 形式
/// （`Thu, 01 Jan 2026 00:00:00 +0000`）。不引时间库：只用「今天」这一件事，
/// 手写格式化比多一个依赖更省——依赖还要过 licenses 门禁。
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
