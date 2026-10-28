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
use voxficere_model::{Effects, Eq, Settings};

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

/// 直通预设的名字。
pub const DEFAULT_PRESET_NAME: &str = "Default";

/// 直通预设的 settings：**原始音频，不做任何处理**。
///
/// `power = false` 是本仓对「直通」的官方定义（见 [`Settings::power`] 的注释），
/// 关掉它处理器就原样拷贝样本；效果值、EQ、增益一律归零，这样即使之后重新打开
/// power，也不会突然冒出某个残留效果。设备选择由调用方保留。
pub fn default_preset_settings(output_device: Option<String>) -> Settings {
    let eq = Eq {
        on: false,
        ..Eq::default()
    };
    Settings {
        schema: voxficere_model::SCHEMA,
        power: false,
        effects: Effects::default(),
        eq,
        master_gain_db: 0.0,
        balance_db: 0.0,
        volume_leveling_db: 0.0,
        output_device,
    }
}

/// 按名字找一个内置预设（大小写不敏感，与 CLI/UI 的输入习惯一致）。
pub fn builtin(name: &str) -> Option<&'static BuiltinPreset> {
    BUILTIN_PRESETS
        .iter()
        .find(|preset| preset.name.eq_ignore_ascii_case(name))
}

/// 全部内置预设的名字，供 `preset.list` 使用。
pub fn builtin_names() -> Vec<&'static str> {
    let mut names = vec![DEFAULT_PRESET_NAME];
    names.extend(BUILTIN_PRESETS.iter().map(|preset| preset.name));
    names
}

/// 名字是不是直通预设。
pub fn is_default_preset(name: &str) -> bool {
    name.eq_ignore_ascii_case(DEFAULT_PRESET_NAME)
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
