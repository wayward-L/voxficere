// SPDX-License-Identifier: AGPL-3.0-or-later
//! 设置窗口（对齐 FxSound 的 `FxSettingsDialog`，600×510，左导航 + 三页）。
//!
//! 上游是独立 OS 对话框；egui 里用内嵌 `Window` 实现（主窗口高 400，窗口按
//! 可用空间收敛到 600×380 左右，三页结构与 152px 导航分隔线保持不变）。
//! 三页：
//! - **音频**：输出设备下拉（来自 `app.status` 的 `devices`）；
//! - **通用**：界面语言、开机自启；
//! - **帮助**：版本与项目简介。
//!
//! 与上游的差异（诚实降级）：上游的音色切换、快捷键、通知等偏好在 voxficere
//! 没有对应的持久化字段或命令，不做摆设控件（ADR-0035）。

use eframe::egui;

use crate::i18n::{Language, Strings};
use crate::state::EngineSnapshot;
use crate::theme::Palette;
use crate::widgets;

/// 设置页页签。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    /// 音频（输出设备）。
    Audio,
    /// 通用（语言、自启）。
    General,
    /// 帮助（版本、关于）。
    Help,
}

/// 设置窗口里触发的动作。
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsEvent {
    /// 选输出设备（`None` = 跟随系统默认）。
    SelectDevice(Option<String>),
    /// 切界面语言。
    Language(Language),
    /// 改开机自启。
    Autostart(bool),
}

/// 画设置窗口；`open` 由调用方持有，点关闭时置 false。
///
/// 返回这一帧触发的事件。`version` 由调用方传（`env!("CARGO_PKG_VERSION")`
/// 在 bin 目标里才有意义，ui crate 自己的版本号没参考价值）。
// 复刻上游控件的绘制参数（值/区间/步进/尺寸/启停/配色）天然多于 7 个，
// 收敛进结构体会让调用点更啰嗦，这里显式豁免。
#[allow(clippy::too_many_arguments)]
pub fn show(
    ctx: &egui::Context,
    open: &mut bool,
    tab: &mut Tab,
    snapshot: &EngineSnapshot,
    language: Language,
    connected: bool,
    version: &str,
    strings: &Strings,
    palette: &Palette,
) -> Vec<SettingsEvent> {
    let mut events = Vec::new();
    let mut window_open = *open;
    egui::Window::new(&strings.settings_title)
        .open(&mut window_open)
        .resizable(false)
        .collapsible(false)
        .default_size(egui::vec2(600.0, 380.0))
        .frame(
            egui::Frame::window(&ctx.style_of(egui::Theme::Dark))
                .fill(palette.window_bg)
                .stroke(egui::Stroke::new(1.0, palette.panel_border)),
        )
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                // 左导航（分隔线在 x≈152，对齐上游 NAV_WIDTH）。
                ui.allocate_ui(egui::vec2(140.0, 320.0), |ui| {
                    ui.vertical(|ui| {
                        ui.add_space(8.0);
                        for (tab_value, label) in [
                            (Tab::Audio, strings.settings_audio.as_str()),
                            (Tab::General, strings.settings_general.as_str()),
                            (Tab::Help, strings.settings_help.as_str()),
                        ] {
                            let selected = *tab == tab_value;
                            let row = egui::Frame::default()
                                .fill(if selected {
                                    palette.accent
                                } else {
                                    egui::Color32::TRANSPARENT
                                })
                                .corner_radius(4.0)
                                .inner_margin(egui::Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_min_width(120.0);
                                    ui.label(egui::RichText::new(label).color(if selected {
                                        palette.text_bright
                                    } else {
                                        palette.text
                                    }))
                                });
                            if row.inner.interact(egui::Sense::click()).clicked() {
                                *tab = tab_value;
                            }
                            ui.add_space(4.0);
                        }
                    });
                });
                ui.separator();
                // 右内容区。
                ui.vertical(|ui| {
                    ui.add_space(8.0);
                    match *tab {
                        Tab::Audio => {
                            show_audio(ui, snapshot, connected, strings, palette, &mut events)
                        }
                        Tab::General => show_general(
                            ui,
                            snapshot,
                            language,
                            connected,
                            strings,
                            palette,
                            &mut events,
                        ),
                        Tab::Help => show_help(ui, version, strings, palette),
                    }
                });
            });
        });
    *open = window_open;
    events
}

/// 音频页：输出设备下拉（与主界面设备下拉共用一套数据）。
fn show_audio(
    ui: &mut egui::Ui,
    snapshot: &EngineSnapshot,
    connected: bool,
    strings: &Strings,
    palette: &Palette,
    events: &mut Vec<SettingsEvent>,
) {
    ui.label(
        egui::RichText::new(&strings.settings_output_device)
            .size(13.0)
            .color(palette.text),
    );
    ui.add_space(6.0);
    let selected_text = device_display_name(snapshot, strings);
    widgets::combo_box(
        ui,
        "settings_device",
        &strings.settings_output_device,
        egui::vec2(320.0, 32.0),
        &selected_text,
        connected,
        palette,
        |ui| {
            if widgets::combo_row(
                ui,
                &strings.default_device,
                snapshot.output_device.is_none(),
                palette,
            )
            .clicked()
            {
                events.push(SettingsEvent::SelectDevice(None));
            }
            for device in &snapshot.devices {
                let text = if device.is_default {
                    format!("{} ({})", device_label(device), strings.default_device)
                } else {
                    device_label(device)
                };
                let selected = snapshot.output_device.as_deref() == Some(device.name.as_str());
                if widgets::combo_row(ui, &text, selected, palette).clicked() {
                    events.push(SettingsEvent::SelectDevice(Some(device.name.clone())));
                }
            }
        },
    );
}

/// 通用页：界面语言 + 开机自启。
fn show_general(
    ui: &mut egui::Ui,
    snapshot: &EngineSnapshot,
    language: Language,
    connected: bool,
    strings: &Strings,
    palette: &Palette,
    events: &mut Vec<SettingsEvent>,
) {
    ui.label(
        egui::RichText::new(&strings.language_label)
            .size(13.0)
            .color(palette.text),
    );
    ui.add_space(6.0);
    let selected = match language {
        Language::Chinese => "中文",
        Language::English => "English",
    };
    widgets::combo_box(
        ui,
        "settings_language",
        &strings.language_label,
        egui::vec2(320.0, 32.0),
        selected,
        connected,
        palette,
        |ui| {
            for (value, label) in [(Language::Chinese, "中文"), (Language::English, "English")] {
                if widgets::combo_row(ui, label, value == language, palette).clicked() {
                    events.push(SettingsEvent::Language(value));
                }
            }
        },
    );
    ui.add_space(16.0);
    // 自启复选框（沿用原有语义：写的是用户级 autostart 目录）。
    let mut autostart = snapshot.autostart;
    if ui.checkbox(&mut autostart, &strings.autostart).changed() {
        events.push(SettingsEvent::Autostart(autostart));
    }
}

/// 帮助页：版本 + 简介。
fn show_help(ui: &mut egui::Ui, version: &str, strings: &Strings, palette: &Palette) {
    ui.label(
        egui::RichText::new(format!("{}: {version}", strings.settings_version))
            .size(13.0)
            .color(palette.text),
    );
    ui.add_space(8.0);
    ui.label(
        egui::RichText::new(&strings.settings_about)
            .size(12.0)
            .color(palette.text),
    );
    ui.add_space(8.0);
    ui.label(
        egui::RichText::new("AGPL-3.0-or-later")
            .size(11.0)
            .color(palette.text_disabled),
    );
}

/// 设备下拉的当前选中显示文本。
pub fn device_display_name(snapshot: &EngineSnapshot, strings: &Strings) -> String {
    match &snapshot.output_device {
        None => strings.default_device.clone(),
        Some(name) => snapshot
            .devices
            .iter()
            .find(|device| &device.name == name)
            .map(device_label)
            .unwrap_or_else(|| name.clone()),
    }
}

/// 设备显示名：`description` 优先，空则回落 `name`。
pub fn device_label(device: &crate::state::DeviceInfo) -> String {
    if device.description.trim().is_empty() {
        device.name.clone()
    } else {
        device.description.trim().to_owned()
    }
}

/// 主界面设备下拉也要用这两个 helper（别各写一份）。
pub use device_display_name as device_display;
pub use device_label as label_of;
