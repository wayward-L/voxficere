// SPDX-License-Identifier: AGPL-3.0-or-later
//! 编译进二进制里的内置预设。
//!
//! 12 个预设直接来自上游 FxSound 的 `Resources/Presets/Bonus/*.fac`
//! （AGPL-3.0-or-later，见 `ATTRIBUTION.md`）。这里只做两件事：把文本编进二进制，
//! 以及在需要时解析成 [`FacPreset`]——不额外维护一份等价的 Rust 常量表，避免两边
//! 漂移。
//!
//! 上游 `.fac` 只带 UI 状态（效果值档位、EQ 段），不带设备选择；套用时由命令层
//! 决定保留哪些本机设置（见 `preset.load`）。

use crate::FormatError;
use crate::fac::{FacPreset, parse_fac};

/// 一个内置预设：显示名 + 原始 `.fac` 文本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinPreset {
    /// 预设名（与文件名一致，去掉 `.fac`）。
    pub name: &'static str,
    /// `.fac` 原文（编译期嵌入）。
    pub fac: &'static str,
}

impl BuiltinPreset {
    /// 按需解析成 [`FacPreset`]。
    ///
    /// 解析失败说明嵌入的资源坏了，属于构建缺陷；调用方应当把它当成「预设不可用」
    /// 而不是 panic。
    pub fn parse(&self) -> Result<FacPreset, FormatError> {
        parse_fac(self.fac)
    }
}

macro_rules! builtin {
    ($name:literal, $file:literal) => {
        BuiltinPreset {
            name: $name,
            fac: include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../assets/presets/bonus/",
                $file
            )),
        }
    };
}

/// 全部内置预设，按显示名排序（与上游 Bonus 目录同名）。
pub const BUILTIN_PRESETS: &[BuiltinPreset] = &[
    builtin!("70's", "70's.fac"),
    builtin!("80's", "80's.fac"),
    builtin!("Alternative Rock", "Alternative Rock.fac"),
    builtin!("Classic Rock", "Classic Rock.fac"),
    builtin!("Classical", "Classical.fac"),
    builtin!("Jazz", "Jazz.fac"),
    builtin!("Metal", "Metal.fac"),
    builtin!("Modern Country", "Modern Country.fac"),
    builtin!("Modern Rock", "Modern Rock.fac"),
    builtin!("Pop", "Pop.fac"),
    builtin!("R&B", "R&B.fac"),
    builtin!("Trap", "Trap.fac"),
];

/// 按名字找一个内置预设（大小写不敏感，与 CLI/UI 的输入习惯一致）。
pub fn builtin(name: &str) -> Option<&'static BuiltinPreset> {
    BUILTIN_PRESETS
        .iter()
        .find(|preset| preset.name.eq_ignore_ascii_case(name))
}

/// 全部内置预设的名字，供 `preset.list` 使用。
pub fn builtin_names() -> Vec<&'static str> {
    BUILTIN_PRESETS.iter().map(|preset| preset.name).collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;

    #[test]
    fn every_builtin_parses() {
        assert_eq!(BUILTIN_PRESETS.len(), 12);
        for preset in BUILTIN_PRESETS {
            let parsed = preset
                .parse()
                .unwrap_or_else(|error| panic!("{} 解析失败：{error}", preset.name));
            assert_eq!(parsed.name, preset.name);
            assert_eq!(parsed.bands.len(), 10);
        }
    }

    #[test]
    fn lookup_is_case_insensitive() {
        assert!(builtin("jazz").is_some());
        assert!(builtin("Trap").is_some());
        assert!(builtin("不存在的预设").is_none());
    }

    #[test]
    fn names_are_unique() {
        let mut names = builtin_names();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total);
    }
}
