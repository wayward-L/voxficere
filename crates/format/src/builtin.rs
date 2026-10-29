// SPDX-License-Identifier: AGPL-3.0-or-later
//! 编译进二进制里的内置预设。
//!
//! 12 个预设直接来自上游 FxSound 的 `Resources/Presets/Bonus/*.fac`
//! （AGPL-3.0-or-later，见 `ATTRIBUTION.md`）。这里只做两件事：把文本编进二进制，
//! 以及在需要时解析成 [`FacPreset`]——不额外维护一份等价的 Rust 常量表，避免两边
//! 漂移。
//!
//! `.fac` 是上游的交换格式，`.vxf` 才是 voxficere 的原生预设（见 crate 根文档与
//! ADR-0009/0022）。内置预设**没有** `.vxf` 副本：它们本来就不是用户文件，只读、
//! 不需要 schema/版本，直接 `include_str!` 进来最省事，也保证发布二进制里一定带全。
//!
//! 查找顺序由命令层（`crates/engine` 的 `preset.load`）决定，这里只提供「按名字
//! 找内置预设」：
//!
//! 1. 用户预设目录里的同名 `.vxf`（用户可覆盖任何内置名，包括 `Default`）；
//! 2. 名字是 `Default`（大小写不敏感）且没有同名用户文件 → 直通预设；
//! 3. 其它名字 → 本模块的 12 个 Bonus 预设（大小写不敏感）；
//! 4. 都没有 → 命令报错。
//!
//! 上游 `.fac` 只带 UI 状态（效果值档位、EQ 段），不带设备选择；套用时由命令层
//! 决定保留哪些本机设置（见 `preset.load`）。

use crate::FormatError;
use crate::fac::{FacPreset, parse_fac};
use voxficere_model::{Effects, Eq, Settings};

/// 一个内置预设：显示名 + 原始 `.fac` 文本。
///
/// `Copy` 是有意的：整张表是 `&'static` 常量，没有所有权问题，调用方拿到的是
/// 「指向编译期字符串的句柄」，不需要 clone 字符串。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinPreset {
    /// 预设名（与文件名一致，去掉 `.fac`）。
    ///
    /// 同时也是 `preset.load` 的查找键（大小写不敏感）；测试
    /// `every_builtin_parses` 断言它与 `.fac` 内部第三行的名字一致。
    pub name: &'static str,
    /// `.fac` 原文（编译期嵌入）。
    pub fac: &'static str,
}

impl BuiltinPreset {
    /// 按需解析成 [`FacPreset`]。
    ///
    /// 每次 `preset.load` 都重新解析而不是缓存：文本只有几 KB，解析是纯字符串
    /// 操作，比引入 `OnceLock`/全局状态简单，也不占常驻内存。
    ///
    /// 解析失败说明嵌入的资源坏了，属于构建缺陷；调用方应当把它当成「预设不可用」
    /// 而不是 panic（测试 `every_builtin_parses` 会把这种缺陷挡在 CI）。
    pub fn parse(&self) -> Result<FacPreset, FormatError> {
        parse_fac(self.fac)
    }
}

macro_rules! builtin {
    ($name:literal, $file:literal) => {
        BuiltinPreset {
            name: $name,
            // `include_str!` 在编译期把资产编进来：文件缺失会直接编译失败，
            // 这比运行时才发现「预设不见了」好。路径相对 crate 的 manifest，
            // 资产登记由 `cargo xtask assets` 校验（AGENTS.md 硬规则 6）。
            fac: include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../assets/presets/bonus/",
                $file
            )),
        }
    };
}

/// 全部内置预设，按显示名排序（与上游 Bonus 目录同名）。
///
/// 顺序即 `preset.list` 里 `builtin` 数组的顺序（[`builtin_names`] 在其前面插了
/// 直通的 `Default`）。加/删预设是**资产变更**：要同步 `assets/presets/bonus/`
/// 与 `ATTRIBUTION.md`，否则 `cargo xtask assets` 会拦。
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
///
/// 它不是 `.fac`，也不在 [`BUILTIN_PRESETS`] 里，而是本模块合成出来的特殊预设；
/// 用户可以存一个同名 `.vxf` 覆盖它（命令层优先查用户目录）。
pub const DEFAULT_PRESET_NAME: &str = "Default";

/// 直通预设的 settings：**原始音频，不做任何处理**。
///
/// `power = false` 是本仓对「直通」的官方定义（见 [`Settings::power`] 的注释），
/// 关掉它处理器就原样拷贝样本；效果值、EQ、增益一律归零，这样即使之后重新打开
/// power，也不会突然冒出某个残留效果。
///
/// 两个字段是**例外**，刻意不归零：
/// - `eq.on = false` 但保留默认频段表（关掉不是清空，重新打开 EQ 时仍有网格）；
/// - `output_device` 原样透传：预设不携带「这台机器该输出到哪」，调用方把当前
///   选择传进来，避免切预设把用户的设备选择重置。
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
///
/// 大小写不敏感用的是 `eq_ignore_ascii_case`：预设名都是 ASCII（含 `R&B`、`70's`），
/// 不涉及 Unicode 大小写折叠。返回 `&'static` 是因为数据来自编译期常量，不需要
/// 复制。
pub fn builtin(name: &str) -> Option<&'static BuiltinPreset> {
    BUILTIN_PRESETS
        .iter()
        .find(|preset| preset.name.eq_ignore_ascii_case(name))
}

/// 全部内置预设的名字，供 `preset.list` 使用。
///
/// 顺序有意义：`Default` 永远排第一（UI 预设列表的默认项），其余按
/// [`BUILTIN_PRESETS`] 的顺序。测试 `names_are_unique` 保证不重名——重名会让
/// `preset.load` 的查找结果取决于表的顺序。
pub fn builtin_names() -> Vec<&'static str> {
    let mut names = vec![DEFAULT_PRESET_NAME];
    names.extend(BUILTIN_PRESETS.iter().map(|preset| preset.name));
    names
}

/// 名字是不是直通预设（大小写不敏感，和 [`builtin`] 的查找规则一致）。
pub fn is_default_preset(name: &str) -> bool {
    name.eq_ignore_ascii_case(DEFAULT_PRESET_NAME)
}

/// 覆盖内置资产的关键不变量：12 个预设全部能解析且各 10 段、查找大小写不敏感、
/// 名字唯一。解析失败直接 panic 报出预设名，能定位是哪个 `.fac` 坏了。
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
