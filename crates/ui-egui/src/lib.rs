// SPDX-License-Identifier: AGPL-3.0-or-later
//! UI 层（egui）。
//!
//! 这一层是薄的：只订阅引擎事件、渲染、把用户操作变成命令。它没有特权，也不能
//! 直接触碰 DSP（`AGENTS.md` 与 ADR-0012）。
//!
//! # 与其他层的关系
//!
//! - 控制通道客户端是 `voxficere_automation::ControlClient`：UI 与 CLI 走同一条
//!   Unix socket，命令 id 形如 `dsp.set_effect`；本 crate 不依赖 engine/audio-io。
//! - 桌面集成（托盘、全局热键）在 `voxficere_desktop`，它也不依赖本 crate；两边
//!   通过 [`Intent`] 通信，由 `apps/voxficere` 在两个枚举之间做翻译（分层只允许
//!   apps 同时看到两边）。
//! - 状态是「拉」的：每帧调 `app.status` 拿快照（见 `app.rs`）；`state.changed`
//!   事件只用来触发重绘，不携带数据。
//!
//! # 字体
//!
//! 中文依赖运行时发现的系统 CJK 字体（`fonts.rs`）：不打包字体是为了避免十几 MB
//! 的体积与字体许可/资产登记（AGENTS.md 要求登记资产），代价是缺字时只能降级为
//! 方块 + 一条告警。
//!
//! M0 只有主题令牌；窗口、托盘、热键在 M4 落地。

use eframe::egui;

pub mod app;
pub mod controls;
pub mod equalizer;
pub mod fonts;
pub mod i18n;
pub mod settings;
pub mod state;
pub mod theme;
pub mod widgets;

pub use app::{Intent, VoxficereApp};
pub use i18n::{Language, Strings};
pub use state::{Command, EngineSnapshot};

/// 窗口标题与托盘名（产品显示名，全小写；托盘/窗口/日志共用这一个常量）。
pub const APP_NAME: &str = "voxficere";

/// 视觉令牌。M4 起由这里统一供色，避免组件里散落魔法值。
///
/// 每个分量是 0..=1 的 sRGB 值；`app::color` 负责乘 255 转成 `egui::Color32`。
/// 这个区间由下面的单测守住（越界会被 `from_rgb` 静默截断，颜色就不对了）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tokens {
    /// 窗口背景。
    pub background: [f32; 3],
    /// 主文字。
    pub foreground: [f32; 3],
    /// 次要文字。
    pub muted: [f32; 3],
    /// 强调色（滑块、开关的激活态）。
    pub accent: [f32; 3],
    /// 面板背景。
    pub surface: [f32; 3],
}

impl Tokens {
    /// 默认深色主题（`Default` 也指向它），对齐 FxSound 的暗色皮肤：
    /// 窗口底 `#181818`、面板底 `#0f0f0f`、常规文字 `#b1b1b1`、玫红强调 `#e33250`。
    /// 更细的配色（悬停/按下/曲线等）在 `theme.rs` 的调色板里。
    pub const DARK: Self = Self {
        background: [0.094, 0.094, 0.094],
        foreground: [0.694, 0.694, 0.694],
        muted: [0.416, 0.416, 0.416],
        accent: [0.890, 0.196, 0.314],
        surface: [0.059, 0.059, 0.059],
    };

    /// 默认浅色主题。
    pub const LIGHT: Self = Self {
        background: [0.96, 0.96, 0.97],
        foreground: [0.10, 0.11, 0.12],
        muted: [0.42, 0.44, 0.47],
        accent: [0.05, 0.52, 0.70],
        surface: [0.90, 0.91, 0.93],
    };
}

impl Default for Tokens {
    fn default() -> Self {
        Self::DARK
    }
}

/// 主界面分页（v1 只有一页，保留枚举给 M4 的双视图留口子）。
///
/// 目前界面代码并不读这个枚举（`app.rs` 直接画 Main）；保留它是为了让「以后加
/// 第二页」不需要改公开 API。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Page {
    /// 效果与 EQ。
    #[default]
    Main,
}

/// 打开主窗口（阻塞到窗口关闭）。
///
/// # Errors
/// 窗口系统不可用（无显示、GL 初始化失败等）时返回 eframe 的错误。
pub fn run() -> eframe::Result {
    run_with_intents(None)
}

/// 带桌面意图通道启动主窗口（托盘 / 全局热键）。
///
/// `intents` 来自 `apps/voxficere`：托盘点击、热键按下都会变成 [`Intent`] 从这里
/// 进来。UI 自己既不产生这些动作，也不关心来源是托盘还是热键。
///
/// 与 [`run`] 的区别只有这个通道，其余完全相同；两者都必须在主线程调用（见
/// 函数体注释）。
pub fn run_with_intents(intents: Option<std::sync::mpsc::Receiver<Intent>>) -> eframe::Result {
    let options = eframe::NativeOptions {
        // 默认 1040×400：对齐 FxSound 的「频谱隐藏」布局（FxProView 1040 宽、
        // 无频谱时控制区从 y=88 起、高 257）。窗口可以更宽更高，内容保持居中。
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1040.0, 400.0])
            .with_min_inner_size([1040.0, 380.0])
            .with_title(APP_NAME),
        ..Default::default()
    };
    // 窗口必须开在主线程上：glutin 在非主线程建 GL 上下文会直接失败
    // （`glutin error: [2] BadValue`），音频循环反过来放后台线程。
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(|context| {
            // 字体要在 App 创建前装好：`install` 只调 `Context::set_fonts`，egui
            // 到首帧才真正加载字体，所以这里失败不会 panic——字形是否覆盖汉字
            // 由 `VoxficereApp::check_fonts` 在首帧后再校验。
            match crate::fonts::install(&context.egui_ctx) {
                Some(path) => eprintln!("{APP_NAME}: 界面字体 {}", path.display()),
                None => eprintln!(
                    "{APP_NAME}: 没找到带汉字的系统字体，中文会显示为方块\
                     （可装 fonts-noto-cjk 或设 VOXFICERE_FONT）"
                ),
            }
            let app = VoxficereApp::new();
            // 没有桌面集成（测试、直接跑 UI）时不注入意图通道。
            Ok(Box::new(match intents {
                Some(intents) => app.with_intents(intents),
                None => app,
            }))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_in_range() {
        for tokens in [Tokens::DARK, Tokens::LIGHT] {
            for value in tokens
                .background
                .into_iter()
                .chain(tokens.foreground)
                .chain(tokens.muted)
                .chain(tokens.accent)
                .chain(tokens.surface)
            {
                assert!((0.0..=1.0).contains(&value), "{value} 超出 0..=1");
            }
        }
    }

    #[test]
    fn app_name_is_lowercase() {
        assert_eq!(APP_NAME, APP_NAME.to_lowercase());
    }
}
