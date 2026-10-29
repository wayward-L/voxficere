// SPDX-License-Identifier: AGPL-3.0-or-later
//! 运行时装载系统里的汉字字体。
//!
//! 界面用 egui 自带字体，只有拉丁字母与 emoji；中文会渲染成方块。按 AGPL 分发
//! 又不该把 Noto CJK（几十 MB）塞进二进制，所以走「用系统字体」：启动时按候选
//! 顺序找一个**真的覆盖汉字**的字体，追加成 egui 字体族的后备面。
//!
//! 覆盖顺序：`VOXFICERE_FONT` → `fc-match`（按 zh-CN 挑面）→ 常见发行版路径。
//! 候选只检查「文件读得出来、魔数像字体」，不在这里查字形——egui 的字体要到第一帧
//! 之后才可查。首帧后 [`covers_han`] 再实测一次，缺字只告警，不 panic。也正因为
//! 没法事先验证，候选顺序要按「简体优先」排好：`.ttc` 的第 0 面可能是日文面或
//! 韩文面，虽然同是 CJK，简体字形不一定全。

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily, FontId};

/// 环境变量：字体文件路径，`.ttc` 可用 `路径#面索引` 指定其中一面。
pub const ENV_FONT: &str = "VOXFICERE_FONT";

/// 找到的字体在字体族里的名字。
const FONT_KEY: &str = "voxficere-cjk";

/// 用来判断字体到底有没有汉字的样本（简体常用字 + 全角标点）。
const SAMPLE: &str = "中文测试，。";

/// 常见发行版里的汉字字体（索引都是 0 号面；fc-match 会给出更准的面）。
const CANDIDATES: &[&str] = &[
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf",
    "/usr/share/fonts/opentype/source-han-cjk/SourceHanSansSC-Regular.otf",
    "/usr/share/fonts/opentype/source-han-sans/SourceHanSansSC-Regular.otf",
    "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
    "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
    "/usr/share/fonts/opentype/noto/NotoSerifCJK-Regular.ttc",
];

/// 装载汉字字体；返回实际用的文件，没找到时返回 `None`（界面照常跑，中文显示方块）。
///
/// 取第一个「读得出来且像字体」的候选就装，不做字形验证：egui 的字体在第一次
/// `Context::run()` 之前不可查，验证放在 [`covers_han`]，由界面在第一帧之后调一次。
/// 返回值只用于打日志（告诉用户用的是哪个字体），不影响后续逻辑。
pub fn install(context: &egui::Context) -> Option<PathBuf> {
    // 顺序即优先级：第一个成功的候选直接返回，不再往下找。
    for (path, index) in candidates() {
        if let Some(data) = read_font(&path) {
            apply(context, index, data);
            return Some(path);
        }
    }
    None
}

/// 当前字体族里，「中文测试，。」是不是每个字都有字形。
///
/// **只能在第一帧之后调用**，否则 egui 会 panic（`No fonts available until first
/// call to Context::run()`）。查的是 14 pt 的比例字体——界面的正文就用这个字号，
/// 它缺字时用户看到的就是方块。`has_glyphs` 只查表、不排版，代价很小。
pub fn covers_han(context: &egui::Context) -> bool {
    context.fonts_mut(|fonts| fonts.has_glyphs(&FontId::proportional(14.0), SAMPLE))
}

/// 把字体挂到 egui 的两个字体族尾部。
///
/// 先 `FontDefinitions::default()` 再改：`set_fonts` 是整体替换，不是追加；默认
/// 定义里已有 egui 的内置拉丁/emoji 字体，从这里长出去不容易丢东西。`index` 是
/// `.ttc`/`.otc` 里的面号（egui 的 `FontData.index`），单面字体传 0。
fn apply(context: &egui::Context, index: u32, data: Vec<u8>) {
    let mut definitions = FontDefinitions::default();
    definitions.font_data.insert(
        FONT_KEY.to_owned(),
        Arc::new(FontData {
            font: Cow::Owned(data),
            index,
            tweak: Default::default(),
        }),
    );
    // 追加到族尾：按字回退，拉丁字母仍用 egui 自带字体，只有内置字体缺的字形才查
    // 这张表，所以英文界面的观感不会变。Monospace 族也挂一份，数值框里的中文才不
    // 会变方块。
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        definitions
            .families
            .entry(family)
            .or_default()
            .push(FONT_KEY.to_owned());
    }
    context.set_fonts(definitions);
}

/// 候选清单（路径, ttc 面索引），已去重。
///
/// 三段来源按优先级拼：显式环境变量（用户说了算）→ `fc-match`（尊重发行版和用户
/// 的 fontconfig 配置）→ 硬编码的常见路径（兜底，覆盖 fc-match 不在或没配好的
/// 系统）。去重按路径保留第一次出现的那条，也就保留了它的面索引。
fn candidates() -> Vec<(PathBuf, u32)> {
    let mut ordered = Vec::new();
    if let Some(raw) = std::env::var_os(ENV_FONT) {
        ordered.push(parse_override(&raw.to_string_lossy()));
    }
    if let Some(from_fontconfig) = fontconfig_match() {
        ordered.push(from_fontconfig);
    }
    for candidate in CANDIDATES {
        ordered.push((PathBuf::from(candidate), 0));
    }
    let mut seen: Vec<PathBuf> = Vec::new();
    ordered.retain(|item| {
        if seen.contains(&item.0) {
            return false;
        }
        seen.push(item.0.clone());
        true
    });
    ordered
}

/// 解析「路径#面索引」；`#` 后面不是数字时按整串当路径，不去猜。
///
/// 从**最右**的 `#` 切：路径本身可能含 `#`（`/tmp/a#b.ttf`），最右一段才可能是
/// 面索引；解析失败说明用户写的是个带 `#` 的普通路径，原样返回比报错好。
fn parse_override(raw: &str) -> (PathBuf, u32) {
    match raw.rsplit_once('#') {
        Some((path, index)) => match index.trim().parse::<u32>() {
            Ok(index) => (PathBuf::from(path), index),
            Err(_) => (PathBuf::from(raw), 0),
        },
        None => (PathBuf::from(raw), 0),
    }
}

/// 问 fontconfig 要一个能显示中文的字体（返回「文件#面」）。
///
/// 比硬编码路径靠谱：fontconfig 知道发行版的字体布局、用户 `~/.config/fontconfig`
/// 的覆盖，也能挑出 `.ttc` 里真正带 SC 字形的那一面。系统没装 fontconfig、命令
/// 不存在或返回空时静默跳过，交给后面的路径清单。
fn fontconfig_match() -> Option<(PathBuf, u32)> {
    let output = std::process::Command::new("fc-match")
        .args(["-f", "%{file}#%{index}", "sans-serif:lang=zh-cn"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let answer = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if answer.is_empty() {
        return None;
    }
    Some(parse_override(&answer))
}

/// 读字体文件；不像字体的（太小、魔数不对）直接跳过，免得 egui 内部报错。
fn read_font(path: &Path) -> Option<Vec<u8>> {
    let data = std::fs::read(path).ok()?;
    looks_like_font(&data).then_some(data)
}

/// TrueType/OpenType 的魔数：`0x00010000`、`OTTO`、`true`、`ttcf`（字体集合）。
///
/// 1024 字节下限用来挡掉空文件、误命中的文本/软链；egui 拿到不认识的字节会在
/// 解析时出错，而错误发生在窗口创建流程里，不如在门口筛掉。
fn looks_like_font(data: &[u8]) -> bool {
    data.len() > 1024
        && (data.starts_with(&[0x00, 0x01, 0x00, 0x00])
            || data.starts_with(b"OTTO")
            || data.starts_with(b"true")
            || data.starts_with(b"ttcf"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_path_with_face_index() {
        assert_eq!(
            parse_override("/usr/share/fonts/x.ttc#3"),
            (PathBuf::from("/usr/share/fonts/x.ttc"), 3)
        );
        assert_eq!(
            parse_override("/usr/share/fonts/x.otf"),
            (PathBuf::from("/usr/share/fonts/x.otf"), 0)
        );
        assert_eq!(
            parse_override("/tmp/a#b.ttf"),
            (PathBuf::from("/tmp/a#b.ttf"), 0)
        );
    }

    #[test]
    fn rejects_non_font_files() {
        assert!(!looks_like_font(b"hello"));
        assert!(!looks_like_font(&[0x00, 0x01, 0x00, 0x00]));
        let mut fake = vec![0u8; 2048];
        fake[0..4].copy_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        assert!(looks_like_font(&fake));
    }

    /// 防「方块」的回归测试：系统里确实有汉字字体时才断言装上且能用。
    #[test]
    fn installs_a_font_that_covers_han() {
        let context = egui::Context::default();
        let loaded = install(&context);
        // 字体要跑过一帧才解析得出来。
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(320.0, 240.0),
            )),
            ..Default::default()
        };
        let mut output = context.run_ui(input, |_| {});
        // 字体位图纹理我们不需要，但 epaint 要求显式清掉。
        output.textures_delta.clear();
        let after = covers_han(&context);
        match loaded {
            Some(path) => assert!(after, "{} 装上了却仍然缺字", path.display()),
            None => {
                eprintln!("跳过：本机没有覆盖汉字的系统字体（ci 机器应装 fonts-noto-cjk）");
                assert!(!after, "没装字体却报告有汉字，判定逻辑有 bug");
            }
        }
    }
}
