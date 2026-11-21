// SPDX-License-Identifier: AGPL-3.0-or-later
//! 界面文案（v1 只做简体中文与英文）。
//!
//! 文案放在 `assets/strings/*.toml`，用 `include_str!` 编进二进制：运行时不需要
//! 额外的资源目录，安装包里也少一类「文件丢了就空白」的故障。语言按
//! `VOXFICERE_LANG` → `LC_ALL` → `LC_MESSAGES` → `LANG` 的顺序探测，认不出来就
//! 回落英文。
//!
//! 注意这是**首次启动**的探测：之后语言存在引擎的 config.toml 里（`[ui] language`），
//! 连上引擎后以那份为准（见 `crate::app` 的 `adopt_engine_language`），环境变量只在
//! 还没有配置时起作用。
//!
//! 两份 toml 是编译期嵌入的，校验只能靠 `#[serde(deny_unknown_fields)]` + 单测：
//! 键名拼错、多写一个键都会解析失败并回落到硬编码英文（见 [`fallback`]），这样
//! 不会把界面变成一片空白。

use std::sync::OnceLock;

use serde::Deserialize;
use voxficere_model::Effect;

/// 支持的语言。
///
/// 只区分语种、不区分地区：`zh_TW` 也归到 [`Language::Chinese`]（v1 没有繁体文案，
/// 简体至少能读）。`Default` 是英文，与「认不出来回落英文」保持一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Language {
    /// 简体中文。
    Chinese,
    /// 英文（也是默认回落）。
    #[default]
    English,
}

impl Language {
    /// 从标签（`zh_CN`、`zh-CN`、`en_US`…）解析，认不出来返回 `None`。
    ///
    /// 只取第一段：`zh_CN.UTF-8`、`zh-TW`、`en_US@euro` 分别落到 `zh` / `zh` /
    /// `en`。`C`/`POSIX` 这类非语言标签返回 `None`，让调用方继续找下一个变量。
    pub fn from_tag(tag: &str) -> Option<Self> {
        let lowered = tag.to_ascii_lowercase();
        let head = lowered.split(['.', '@', '-', '_']).next().unwrap_or("");
        match head {
            "zh" => Some(Self::Chinese),
            "en" => Some(Self::English),
            _ => None,
        }
    }

    /// 按环境变量探测当前语言。
    ///
    /// 顺序遵循 POSIX 的优先级：`LC_ALL` 覆盖所有 `LC_*`，`LC_MESSAGES` 只管
    /// 消息语言，`LANG` 是最后兜底；`VOXFICERE_LANG` 放在最前，方便在一个会话里
    /// 强制某种语言而不动系统设置（测试也用它）。
    ///
    /// 非 UTF-8 的环境变量直接跳过，不因为它把整次探测搞失败。
    pub fn detect() -> Self {
        for key in ["VOXFICERE_LANG", "LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Some(value) = std::env::var_os(key).and_then(|value| value.into_string().ok())
                && let Some(language) = Self::from_tag(&value)
            {
                return language;
            }
        }
        Self::English
    }

    /// 稳定标签（也是文案文件里的 `language` 字段）。
    ///
    /// 用 `zh_CN` 这种固定写法而不是环境里的原始值：它要写进 config.toml、也要
    /// 经 `ui.set_language` 传给引擎，必须与具体机器的 locale 拼法无关。
    pub fn tag(self) -> &'static str {
        match self {
            Self::Chinese => "zh_CN",
            Self::English => "en_US",
        }
    }
}

/// 一套界面文案。字段与 `assets/strings/*.toml` 的键一一对应。
///
/// `deny_unknown_fields` 是刻意的：两份 toml 里多出一个键（或键名拼错）时整份解析
/// 失败、回落到英文并打日志，比静默忽略更容易发现「改了文案却没生效」。字段顺序
/// 与 toml 无关，按名字匹配。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Strings {
    /// 语言标签，仅用于自检。
    pub language: String,
    /// 总开关标签。
    pub processing: String,
    /// 「开机自启」开关。
    pub autostart: String,
    /// 已连接。
    pub connected: String,
    /// 未连接。
    pub disconnected: String,
    /// 重连按钮。
    pub reconnect: String,
    /// 「输出：」前缀。
    pub output: String,
    /// 预设面板标题。
    pub presets: String,
    /// 保存按钮。
    pub save: String,
    /// 刷新按钮。
    pub refresh: String,
    /// 效果区标题。
    pub effects: String,
    /// 输出区标题。
    pub output_section: String,
    /// 主增益滑块。
    pub master_gain: String,
    /// 平衡滑块。
    pub balance: String,
    /// 音量均衡滑块。
    pub leveling: String,
    /// 均衡器标题。
    pub equalizer: String,
    /// 均衡器启用勾选框。
    pub enable: String,
    /// 语言下拉框。
    pub language_label: String,
    /// 连接失败（带原因）。
    pub error_connect: String,
    /// 连接失败（无原因）。
    pub error_connect_bare: String,
    /// 效果名：清晰度。
    pub effect_fidelity: String,
    /// 效果名：环境声。
    pub effect_ambience: String,
    /// 效果名：环绕。
    pub effect_surround: String,
    /// 效果名：动态提升。
    pub effect_dynamic_boost: String,
    /// 效果名：低音。
    pub effect_bass: String,
    /// 汉堡菜单按钮的提示。
    pub menu: String,
    /// 菜单项：保存预设。
    pub menu_save_preset: String,
    /// 菜单项：导入 .fac。
    pub menu_import_fac: String,
    /// 菜单项：导出 .fac。
    pub menu_export_fac: String,
    /// 菜单项：打开设置。
    pub menu_settings: String,
    /// 菜单项：退出。
    pub menu_quit: String,
    /// 预设下拉框未选择时的占位文案。
    pub preset_placeholder: String,
    /// 预设下拉框分组：用户预设。
    pub user_presets: String,
    /// 预设下拉框分组：内置预设。
    pub builtin_presets: String,
    /// 设备下拉框项：跟随系统默认。
    pub default_device: String,
    /// 设备下拉框为空时的占位文案。
    pub no_devices: String,
    /// 高级控制：频段数。
    pub band_count: String,
    /// 频段数的量词/单位（中文「段」、英文「bands」）。
    ///
    /// 单独成键而不是从 `band_count` 里猜：靠 `contains('段')` 判断语言会让
    /// 改一句中文文案就悄悄改掉英文后缀。
    pub band_unit: String,
    /// 高级控制：滤波器 Q。
    pub filter_q: String,
    /// Filter Q 禁用提示（引擎未暴露该命令）。
    pub filter_q_unsupported: String,
    /// 高级控制：恢复默认按钮。
    pub restore_defaults: String,
    /// 左侧面板翻转按钮（效果 ⇄ 高级控制）的无障碍标签与提示。
    pub flip_view: String,
    /// 平衡滑块左端标注。
    pub balance_left: String,
    /// 平衡滑块右端标注。
    pub balance_right: String,
    /// 设置窗口标题。
    pub settings_title: String,
    /// 设置页：音频。
    pub settings_audio: String,
    /// 设置页：通用。
    pub settings_general: String,
    /// 设置页：帮助。
    pub settings_help: String,
    /// 设置页「音频」里的输出设备标签。
    pub settings_output_device: String,
    /// 设置页「帮助」里的版本标签。
    pub settings_version: String,
    /// 设置页「帮助」里的项目简介。
    pub settings_about: String,
    /// 通用：关闭按钮。
    pub close: String,
    /// 对话框：文件路径输入框标签。
    pub dialog_path: String,
    /// 对话框：确定。
    pub dialog_ok: String,
    /// 对话框：取消。
    pub dialog_cancel: String,
}

impl Strings {
    /// 取某个语言的文案（首次调用时解析，之后复用）。
    ///
    /// 每种语言一个 `OnceLock`：解析只做一次，之后返回 `&'static`，界面每帧取字符串
    /// 不分配。`include_str!` 把 toml 编进二进制，运行时不会因为缺文件而空白。
    pub fn for_language(language: Language) -> &'static Self {
        static ZH: OnceLock<Strings> = OnceLock::new();
        static EN: OnceLock<Strings> = OnceLock::new();
        match language {
            Language::Chinese => ZH
                .get_or_init(|| parse(include_str!("../../../assets/strings/zh_CN.toml"), "zh_CN")),
            Language::English => EN
                .get_or_init(|| parse(include_str!("../../../assets/strings/en_US.toml"), "en_US")),
        }
    }

    /// 效果名的界面文案。
    ///
    /// `match` 是穷尽的：模型里加一个新效果时，这里会编译失败，提醒同时补字段和
    /// 两份 toml，不会出现「界面显示成别的效果名」。
    pub fn effect(&self, effect: Effect) -> &str {
        match effect {
            Effect::Fidelity => &self.effect_fidelity,
            Effect::Ambience => &self.effect_ambience,
            Effect::Surround => &self.effect_surround,
            Effect::DynamicBoost => &self.effect_dynamic_boost,
            Effect::Bass => &self.effect_bass,
        }
    }

    /// 把 `error_connect` 的 `{}` 换成具体原因。
    ///
    /// 用占位符而不是 `format!`：文案来自 toml，编译期拿不到格式串。约定整条文案里
    /// 只有一个 `{}`；万一译者漏了占位符，这里就退化成只显示原句，不会 panic。
    pub fn connect_error(&self, reason: &str) -> String {
        self.error_connect.replace("{}", reason)
    }
}

/// 解析一份文案；编进来的文件不该坏，坏了也只是打一行而不是 panic。
///
/// 遵循「库代码不 panic」的约定：文案坏掉时界面还能开，英文兜底总比白屏强。
/// 日志带 `tag`（文件名），方便定位是哪一份 toml 写坏了。
fn parse(text: &str, tag: &str) -> Strings {
    match toml::from_str(text) {
        Ok(strings) => strings,
        Err(error) => {
            eprintln!("voxficere: 文案 {tag} 解析失败（{error}），使用英文兜底");
            fallback()
        }
    }
}

/// 极端兜底：文案文件坏了也要能开机。
///
/// 全部字段手写英文；[`Strings`] 以后加字段时这里会编译失败，强制补上兜底值。
fn fallback() -> Strings {
    Strings {
        language: "en_US".to_owned(),
        processing: "Enable processing".to_owned(),
        autostart: "Start at login".to_owned(),
        connected: "Engine connected".to_owned(),
        disconnected: "Engine not connected".to_owned(),
        reconnect: "Reconnect".to_owned(),
        output: "Output: ".to_owned(),
        presets: "Presets".to_owned(),
        save: "Save".to_owned(),
        refresh: "Refresh".to_owned(),
        effects: "Effects".to_owned(),
        output_section: "Output".to_owned(),
        master_gain: "Master gain (dB)".to_owned(),
        balance: "Balance (dB)".to_owned(),
        leveling: "Volume leveling".to_owned(),
        equalizer: "Equalizer".to_owned(),
        enable: "Enable".to_owned(),
        language_label: "Language".to_owned(),
        error_connect: "Cannot reach engine: {}".to_owned(),
        error_connect_bare: "Cannot reach engine".to_owned(),
        effect_fidelity: "Clarity".to_owned(),
        effect_ambience: "Ambience".to_owned(),
        effect_surround: "Surround".to_owned(),
        effect_dynamic_boost: "Dynamic boost".to_owned(),
        effect_bass: "Bass".to_owned(),
        menu: "Menu".to_owned(),
        menu_save_preset: "Save preset…".to_owned(),
        menu_import_fac: "Import .fac preset…".to_owned(),
        menu_export_fac: "Export .fac preset…".to_owned(),
        menu_settings: "Settings…".to_owned(),
        menu_quit: "Quit".to_owned(),
        preset_placeholder: "Select preset".to_owned(),
        user_presets: "User presets".to_owned(),
        builtin_presets: "Built-in presets".to_owned(),
        default_device: "System default".to_owned(),
        no_devices: "(No output devices found)".to_owned(),
        band_count: "EQ bands".to_owned(),
        band_unit: "bands".to_owned(),
        filter_q: "Filter Q".to_owned(),
        filter_q_unsupported: "Filter Q is not exposed by the engine yet".to_owned(),
        restore_defaults: "Restore defaults".to_owned(),
        flip_view: "Effects / advanced EQ controls".to_owned(),
        balance_left: "L".to_owned(),
        balance_right: "R".to_owned(),
        settings_title: "Settings".to_owned(),
        settings_audio: "Audio".to_owned(),
        settings_general: "General".to_owned(),
        settings_help: "Help".to_owned(),
        settings_output_device: "Output device".to_owned(),
        settings_version: "Version".to_owned(),
        settings_about: "voxficere — a PipeWire system-wide audio enhancer".to_owned(),
        close: "Close".to_owned(),
        dialog_path: "File path".to_owned(),
        dialog_ok: "OK".to_owned(),
        dialog_cancel: "Cancel".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// 两条语言路径都必须能完整解析，且每个效果都有非空文案（漏翻会在这里挂）。
    #[test]
    fn both_languages_parse_and_cover_every_effect() {
        for language in [Language::Chinese, Language::English] {
            let strings = Strings::for_language(language);
            assert_eq!(strings.language, language.tag());
            for effect in Effect::ALL {
                assert!(!strings.effect(effect).is_empty());
            }
            assert!(!strings.processing.is_empty());
        }
    }

    /// 防止两份文案被误复制成同一份（那样切语言会「点了没反应」）。
    #[test]
    fn chinese_and_english_differ() {
        let zh = Strings::for_language(Language::Chinese);
        let en = Strings::for_language(Language::English);
        assert_ne!(zh.effects, en.effects);
        assert!(zh.effects.contains('效'));
        assert_eq!(en.effects, "Effects");
    }

    /// 覆盖 locale 的常见拼法，并确认 `C`/其他语种被判为「不认识」。
    #[test]
    fn tags_are_recognised() {
        assert_eq!(Language::from_tag("zh_CN.UTF-8"), Some(Language::Chinese));
        assert_eq!(Language::from_tag("zh-TW"), Some(Language::Chinese));
        assert_eq!(Language::from_tag("en_US.utf8"), Some(Language::English));
        assert_eq!(Language::from_tag("C"), None);
        assert_eq!(Language::from_tag("de_DE"), None);
    }

    #[test]
    fn connect_error_formats_reason() {
        let en = Strings::for_language(Language::English);
        assert_eq!(en.connect_error("timeout"), "Cannot reach engine: timeout");
    }
}
