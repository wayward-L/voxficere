// SPDX-License-Identifier: AGPL-3.0-or-later
//! 布局护栏：用 `egui_kittest` 起一个headless 的 eframe harness，确认主界面的控件都在。
//!
//! 这里只查「结构」不查像素：截图快照需要 GPU 与基线图，放到有显示会话的地方再补。
//! harness 里没有引擎（不连控制 socket），所以界面会走「未连接」分支——这正是测试
//! 想要的：断言的是控件与文案，而不是音频行为。控件靠无障碍标签（`query_by_label`）
//! 定位，与像素无关，换主题不会误报。

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use voxficere_ui_egui::{Language, VoxficereApp};

/// 默认用中文：`Language::detect()` 读环境变量，测试不能随机器 locale 变脸。
fn harness() -> Harness<'static, VoxficereApp> {
    harness_with(Language::Chinese)
}

/// 指定界面语言起一个 harness。
///
/// `Harness::new_eframe` 会像真正的 eframe 一样每帧调 `logic()` + `ui()`；它不建窗口、
/// 不连引擎，所以能在没有显示会话的 CI 上跑。
fn harness_with(language: Language) -> Harness<'static, VoxficereApp> {
    let mut harness = Harness::new_eframe(move |_cc| VoxficereApp::with_language(language));
    // 界面每帧都会 request_repaint_after（为了收事件），所以不能无限 run。
    // 两帧足够：第一帧完成布局与首次 poll（失败→未连接），第二帧把状态画出来。
    harness.step();
    harness.step();
    harness
}

/// 五个面板/标题都在：窗口不是空的。
#[test]
fn main_window_lists_every_panel() {
    let harness = harness();

    for label in ["voxficere", "预设", "效果", "输出", "均衡器"] {
        assert!(
            harness.query_by_label(label).is_some(),
            "主界面应该有「{label}」"
        );
    }
}

/// 五个效果滑块 + 三个输出滑块都在（用 contains 匹配，跳过标签里的单位）。
#[test]
fn effect_and_output_sliders_are_present() {
    let harness = harness();

    for label in ["清晰度", "环绕", "环境声", "动态提升", "低音"] {
        assert!(
            harness.query_all_by_label_contains(label).count() > 0,
            "应该有「{label}」效果滑块"
        );
    }
    for label in ["主增益（dB）", "平衡（dB）", "音量均衡"] {
        assert!(
            harness.query_all_by_label_contains(label).count() > 0,
            "应该有「{label}」滑块"
        );
    }
}

/// 没有引擎时也要能操作：预设按钮与总开关都在（点了会报未连接，但控件不能消失）。
#[test]
fn preset_buttons_and_power_toggle_are_present() {
    let harness = harness();

    assert!(harness.query_by_label("启用处理").is_some());
    assert!(harness.query_by_label("保存").is_some());
    assert!(harness.query_by_label("刷新").is_some());
    assert!(harness.query_by_label("重连").is_some());
}

/// 连不上控制 socket 时要明确说「未连接」，而不是静默显示默认值。
#[test]
fn disconnected_banner_is_shown_without_a_server() {
    let harness = harness();

    assert!(
        harness.query_by_label_contains("未连接").is_some(),
        "没有引擎时应该提示未连接"
    );
}

/// 英文文案同样要能完整渲染（两份 toml 都经过面板，防止只有一份能跑）。
#[test]
fn english_strings_render_too() {
    let harness = harness_with(Language::English);

    for label in ["Presets", "Effects", "Output", "Equalizer"] {
        assert!(
            harness.query_by_label(label).is_some(),
            "英文界面应该有「{label}」"
        );
    }
    for label in ["Clarity", "Surround", "Ambience", "Dynamic boost", "Bass"] {
        assert!(
            harness.query_all_by_label_contains(label).count() > 0,
            "英文界面应该有「{label}」效果滑块"
        );
    }
}
