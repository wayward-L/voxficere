// SPDX-License-Identifier: AGPL-3.0-or-later
//! 布局护栏：用 `egui_kittest` 起一个 headless 的 eframe harness，确认 FxSound 布局
//! 的控件都在、关键交互（翻转视图、菜单、设置页）可达。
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
/// 屏幕设成 1100×640：默认的 800×600 装不下 1040 宽的 FxSound 布局，右上的
/// 菜单按钮会被裁出屏幕外，点击也落不到控件上。
/// `build_eframe` 会像真正的 eframe 一样每帧调 `logic()` + `ui()`；它不建窗口、
/// 不连引擎，所以能在没有显示会话的 CI 上跑。
fn harness_with(language: Language) -> Harness<'static, VoxficereApp> {
    let mut harness = Harness::builder()
        .with_size([1100.0, 640.0])
        .build_eframe(move |_cc| VoxficereApp::with_language(language));
    // 界面每帧都会 request_repaint_after（为了收事件），所以不能无限 run。
    // 两帧足够：第一帧完成布局与首次 poll（失败→未连接），第二帧把状态画出来。
    harness.step();
    harness.step();
    harness
}

/// 点一下控件并推进两帧：第一帧消费点击，第二帧让无障碍树反映新状态。
fn click(harness: &mut Harness<'static, VoxficereApp>, label: &str) {
    harness.get_by_label(label).click();
    harness.step();
    harness.step();
}

/// FxSound 主布局的骨架都在：品牌、双下拉框、电源、菜单。
#[test]
fn main_window_lists_fx_layout() {
    let harness = harness();

    for label in ["voxficere", "预设", "输出设备", "启用处理", "菜单"] {
        assert!(
            harness.query_by_label(label).is_some(),
            "主界面应该有「{label}」"
        );
    }
}

/// 默认显示效果视图：五个效果滑块（标签进无障碍树）。
#[test]
fn effect_sliders_are_present_by_default() {
    let harness = harness();

    for label in ["清晰度", "环境声", "环绕", "动态提升", "低音"] {
        assert!(
            harness.query_all_by_label_contains(label).count() > 0,
            "应该有「{label}」效果滑块"
        );
    }
    // 此时高级视图的控件不该出现。
    assert!(harness.query_by_label("频段数").is_none());
}

/// EQ 面板：每段一个增益滑块（无障碍标签形如「均衡器 N dB」）。
#[test]
fn eq_band_sliders_are_present() {
    let harness = harness();

    assert!(
        harness.query_all_by_label_contains("均衡器").count() > 0,
        "应该有 EQ 段滑块"
    );
}

/// 翻转按钮在效果视图与高级 EQ 控制之间切换（对齐上游 flip 按钮）。
#[test]
fn flip_button_toggles_effects_and_advanced_views() {
    let mut harness = harness();

    click(&mut harness, "切换效果 / 高级控制");
    // 高级视图：频段数下拉 + 三个滑块 + 恢复默认。
    for label in [
        "频段数",
        "主增益（dB）",
        "音量均衡",
        "平衡（dB）",
        "恢复默认",
    ] {
        assert!(
            harness.query_all_by_label_contains(label).count() > 0,
            "高级视图应该有「{label}」"
        );
    }
    // Filter Q 显示但禁用（引擎没有对应命令），控件仍要在。
    assert!(harness.query_all_by_label_contains("滤波器 Q").count() > 0);
    // 效果滑块退场。
    assert!(harness.query_by_label("清晰度").is_none());

    click(&mut harness, "切换效果 / 高级控制");
    assert!(harness.query_by_label("清晰度").is_some());
    assert!(harness.query_by_label("频段数").is_none());
}

/// 汉堡菜单：预设操作 + 设置 + 退出。
#[test]
fn hamburger_menu_lists_actions() {
    let mut harness = harness();

    click(&mut harness, "菜单");
    for label in [
        "保存预设…",
        "导入 .fac 预设…",
        "导出 .fac 预设…",
        "设置…",
        "退出",
    ] {
        assert!(
            harness.query_by_label(label).is_some(),
            "菜单里应该有「{label}」"
        );
    }
}

/// 设置窗口：三页导航；通用页有语言与自启。
#[test]
fn settings_window_has_three_pages() {
    let mut harness = harness();

    click(&mut harness, "菜单");
    click(&mut harness, "设置…");
    for label in ["设置", "音频", "通用", "帮助"] {
        assert!(
            harness.query_all_by_label_contains(label).count() > 0,
            "设置窗口应该有「{label}」"
        );
    }

    // 音频页默认显示输出设备。
    assert!(harness.query_all_by_label_contains("输出设备").count() > 0);

    // 切到通用页：语言下拉 + 开机自启。
    click(&mut harness, "通用");
    assert!(harness.query_all_by_label_contains("语言").count() > 0);
    assert!(harness.query_all_by_label_contains("开机自启").count() > 0);
}

/// 连不上控制 socket 时要明确说「未连接」，并给出重连入口。
#[test]
fn disconnected_banner_is_shown_without_a_server() {
    let harness = harness();

    assert!(
        harness.query_by_label_contains("未连接").is_some(),
        "没有引擎时应该提示未连接"
    );
    assert!(harness.query_by_label("重连").is_some());
}

/// 英文文案同样要能完整渲染（两份 toml 都经过面板，防止只有一份能跑）。
#[test]
fn english_strings_render_too() {
    let harness = harness_with(Language::English);

    for label in ["Presets", "Output device", "Enable processing", "Menu"] {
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
