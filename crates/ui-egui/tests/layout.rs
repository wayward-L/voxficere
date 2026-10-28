// SPDX-License-Identifier: AGPL-3.0-or-later
//! 布局护栏：用 `egui_kittest` 起一个headless 的 eframe harness，确认主界面的控件都在。
//!
//! 这里只查「结构」不查像素：截图快照需要 GPU 与基线图，放到有显示会话的地方再补。

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use voxficere_ui_egui::{Language, VoxficereApp};

fn harness() -> Harness<'static, VoxficereApp> {
    harness_with(Language::Chinese)
}

fn harness_with(language: Language) -> Harness<'static, VoxficereApp> {
    let mut harness = Harness::new_eframe(move |_cc| VoxficereApp::with_language(language));
    // 界面每帧都会 request_repaint_after（为了收事件），所以不能无限 run。
    harness.step();
    harness.step();
    harness
}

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

#[test]
fn preset_buttons_and_power_toggle_are_present() {
    let harness = harness();

    assert!(harness.query_by_label("启用处理").is_some());
    assert!(harness.query_by_label("保存").is_some());
    assert!(harness.query_by_label("刷新").is_some());
    assert!(harness.query_by_label("重连").is_some());
}

#[test]
fn disconnected_banner_is_shown_without_a_server() {
    let harness = harness();

    assert!(
        harness.query_by_label_contains("未连接").is_some(),
        "没有引擎时应该提示未连接"
    );
}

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
