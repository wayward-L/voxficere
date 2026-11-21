// SPDX-License-Identifier: AGPL-3.0-or-later
//! 左侧控制面板（对齐 FxSound 的 `FxAudioControls`，168×257）。
//!
//! 同一个面板里装两个视图，右上角翻转按钮切换：
//! - **效果视图**（`FxEffects`）：五个水平效果滑块（0–10，步进 1），标签在上、
//!   当前值右对齐；
//! - **高级 EQ 控制**（`FxEqualizerControl`）：频段数下拉（5/10/15/20/31）、
//!   Master Gain（±20，步进 2）、Volume Leveling（0–4，步进 0.5）、Filter Q、
//!   Balance（±20）与恢复默认按钮。
//!
//! 本模块只产出 [`ControlsEvent`]，命令拼装与发送在 `app.rs`（薄客户端约定）。
//! Filter Q 当前**显示但禁用**：DSP 内部支持，但模型/命令层还没有
//! `dsp.set_filter_q`（ADR-0035），禁用 + 提示比假装可调诚实。

use eframe::egui;
use voxficere_model::{EQ_BAND_COUNTS, Effect};

use crate::i18n::Strings;
use crate::state::EngineSnapshot;
use crate::theme::{self, Palette};
use crate::widgets;

/// 面板固定尺寸（对齐 `FxAudioControls::WIDTH/HEIGHT`）。
pub const PANEL_WIDTH: f32 = 168.0;
/// 面板固定高度。
pub const PANEL_HEIGHT: f32 = 257.0;

const X_MARGIN: f32 = 8.0;
const SLIDER_WIDTH: f32 = 160.0;
const SLIDER_HEIGHT: f32 = 18.0;
const LABEL_HEIGHT: f32 = 14.0;
/// 效果视图首行 y（`FxEffects::Y_MARGIN`）。
const EFFECTS_Y_MARGIN: f32 = 21.0;
/// 高级视图首行 y（`FxEqualizerControl::Y_MARGIN`）。
const ADVANCED_Y_MARGIN: f32 = 28.0;
const ROW_GAP: f32 = 8.0;
const COMBO_HEIGHT: f32 = 20.0;
const FLIP_BUTTON: f32 = 18.0;

/// 用户在面板里触发的动作。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ControlsEvent {
    /// 某效果的新值（0–10）。
    Effect(Effect, f32),
    /// Master gain（dB）。
    MasterGain(f32),
    /// Volume leveling（0–4）。
    Leveling(f32),
    /// Balance（dB）。
    Balance(f32),
    /// 切换 EQ 段数。
    NumBands(usize),
    /// EQ 全部段增益归零（恢复默认）。
    RestoreDefaults,
    /// 点了翻转按钮（切换效果/高级视图）。
    Flip,
}

/// 画整个左侧面板；返回这一帧触发的事件（通常 0 或 1 条）。
///
/// `effects_shown` 是当前视图状态（存在 `app.rs`，因为切换只是界面行为、不发命令）；
/// `enabled` 跟随总开关：电源关时 FxSound 把整个控制区降灰禁用。
pub fn show(
    ui: &mut egui::Ui,
    snapshot: &EngineSnapshot,
    effects_shown: bool,
    enabled: bool,
    strings: &Strings,
    palette: &Palette,
) -> Vec<ControlsEvent> {
    let mut events = Vec::new();
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(PANEL_WIDTH, PANEL_HEIGHT), egui::Sense::hover());
    theme::paint_panel(ui.painter(), rect, palette);
    // 面板内部用局部坐标：建一个裁剪到面板的子 Ui，布局从面板左上角开始。
    let mut panel = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink(0.0))
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    panel.set_clip_rect(rect);

    // 翻转按钮（右上角，对齐 `flip_button_.setBounds(width-18-5, 5, 18, 18)`）。
    let flip_rect = egui::Rect::from_min_size(
        egui::pos2(rect.right() - FLIP_BUTTON - 5.0, rect.top() + 5.0),
        egui::vec2(FLIP_BUTTON, FLIP_BUTTON),
    );
    let flip = panel.interact(
        flip_rect,
        panel.id().with("flip_view"),
        egui::Sense::click(),
    );
    flip.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, strings.flip_view.as_str())
    });
    flip.clone().on_hover_text(strings.flip_view.as_str());
    let flip_color = if flip.hovered() {
        palette.text_bright
    } else {
        palette.text
    };
    theme::paint_flip(panel.painter(), flip_rect.shrink(2.0), flip_color);
    if flip.clicked() {
        events.push(ControlsEvent::Flip);
    }

    if effects_shown {
        show_effects(&mut panel, snapshot, enabled, strings, palette, &mut events);
    } else {
        show_advanced(&mut panel, snapshot, enabled, strings, palette, &mut events);
    }
    events
}

/// 效果视图：五个「标签 + 值」行，每行下面一个水平滑块。
fn show_effects(
    ui: &mut egui::Ui,
    snapshot: &EngineSnapshot,
    enabled: bool,
    strings: &Strings,
    palette: &Palette,
    events: &mut Vec<ControlsEvent>,
) {
    let row_pitch = (PANEL_HEIGHT - EFFECTS_Y_MARGIN) / 5.0;
    for (row, effect) in Effect::ALL.iter().enumerate() {
        let y = EFFECTS_Y_MARGIN + row as f32 * row_pitch;
        let label = strings.effect(*effect);
        let value = snapshot.effects[effect.index()];
        // 标签 + 当前值（值右对齐，对齐上游 value_label_）；注意 painter 用的是
        // 窗口绝对坐标，要加面板原点。
        let panel_origin = ui.max_rect().left_top();
        ui.painter().text(
            egui::pos2(
                panel_origin.x + X_MARGIN + widgets::THUMB_RADIUS,
                panel_origin.y + y + LABEL_HEIGHT / 2.0,
            ),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(12.0),
            theme::text_color(palette, enabled),
        );
        ui.painter().text(
            egui::pos2(
                panel_origin.x + X_MARGIN + SLIDER_WIDTH,
                panel_origin.y + y + LABEL_HEIGHT / 2.0,
            ),
            egui::Align2::RIGHT_CENTER,
            format!("{value:.0}"),
            egui::FontId::proportional(12.0),
            if enabled {
                palette.text_bright
            } else {
                palette.text_disabled
            },
        );
        // 滑块定位到标签下一行：`put` 用面板局部坐标。
        let slider_rect = egui::Rect::from_min_size(
            egui::pos2(
                ui.max_rect().left() + X_MARGIN,
                ui.max_rect().top() + y + LABEL_HEIGHT + 1.0,
            ),
            egui::vec2(SLIDER_WIDTH, SLIDER_HEIGHT),
        );
        let mut row_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(slider_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let mut value = value;
        if widgets::horizontal_slider(
            &mut row_ui,
            ("effect", effect.id()),
            label,
            &mut value,
            0.0..=10.0,
            1.0,
            SLIDER_WIDTH,
            enabled,
            palette,
        )
        .changed()
        {
            events.push(ControlsEvent::Effect(*effect, value));
        }
    }
}

/// 高级 EQ 控制视图（频段数 + 三个滑块 + Balance + 恢复默认）。
fn show_advanced(
    ui: &mut egui::Ui,
    snapshot: &EngineSnapshot,
    enabled: bool,
    strings: &Strings,
    palette: &Palette,
    events: &mut Vec<ControlsEvent>,
) {
    let mut y = ADVANCED_Y_MARGIN;
    // 频段数下拉（对齐 `equalizer_.setBounds(X_MARGIN, y, 160, 20)`）。
    let combo_rect = egui::Rect::from_min_size(
        egui::pos2(ui.max_rect().left() + X_MARGIN, ui.max_rect().top() + y),
        egui::vec2(SLIDER_WIDTH, COMBO_HEIGHT),
    );
    let mut combo_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(combo_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    let num_bands = if snapshot.num_bands == 0 {
        snapshot.bands.len()
    } else {
        snapshot.num_bands
    };
    let selected = format!("{} {}", num_bands, strings.band_unit);
    widgets::combo_box(
        &mut combo_ui,
        "num_bands",
        &strings.band_count,
        egui::vec2(SLIDER_WIDTH, COMBO_HEIGHT),
        &selected,
        enabled,
        palette,
        |ui| {
            for count in EQ_BAND_COUNTS {
                let text = format!("{} {}", count, strings.band_unit);
                if widgets::combo_row(ui, &text, count == num_bands, palette).clicked() {
                    events.push(ControlsEvent::NumBands(count));
                }
            }
        },
    );
    y += COMBO_HEIGHT + ROW_GAP;

    // 三个滑块行：标题（14）+ 滑块（18），行间 8px。
    let rows: [(&str, f32, std::ops::RangeInclusive<f32>, f32, usize); 4] = [
        (
            strings.master_gain.as_str(),
            snapshot.master_gain_db,
            -20.0..=20.0,
            2.0,
            0,
        ),
        (
            strings.leveling.as_str(),
            snapshot.volume_leveling_db,
            0.0..=4.0,
            0.5,
            1,
        ),
        // Filter Q：显示但禁用（引擎没有对应命令），值固定显示为 0。
        (strings.filter_q.as_str(), 0.0, 1.0..=3.0, 0.5, 2),
        (
            strings.balance.as_str(),
            snapshot.balance_db,
            -20.0..=20.0,
            1.0,
            3,
        ),
    ];
    for (label, value, range, step, kind) in rows {
        ui.painter().text(
            egui::pos2(
                ui.max_rect().left() + X_MARGIN + widgets::THUMB_RADIUS,
                ui.max_rect().top() + y + LABEL_HEIGHT / 2.0,
            ),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(12.0),
            theme::text_color(palette, enabled && kind != 2),
        );
        let slider_rect = egui::Rect::from_min_size(
            egui::pos2(
                ui.max_rect().left() + X_MARGIN,
                ui.max_rect().top() + y + LABEL_HEIGHT + 1.0,
            ),
            egui::vec2(SLIDER_WIDTH, SLIDER_HEIGHT),
        );
        let mut row_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(slider_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let mut value = value;
        let response = widgets::horizontal_slider(
            &mut row_ui,
            ("advanced", kind),
            label,
            &mut value,
            range,
            step,
            SLIDER_WIDTH,
            enabled && kind != 2,
            palette,
        );
        if kind == 2 {
            // Filter Q 暂不可调：悬停说明原因，而不是静默没反应。
            response.on_hover_text(strings.filter_q_unsupported.as_str());
        } else if response.changed() {
            match kind {
                0 => events.push(ControlsEvent::MasterGain(value)),
                1 => events.push(ControlsEvent::Leveling(value)),
                3 => events.push(ControlsEvent::Balance(value)),
                _ => {}
            }
        }
        y += LABEL_HEIGHT + 1.0 + SLIDER_HEIGHT + ROW_GAP;
        // Balance 行下面补 L/R 标注（对齐上游 left_label_/right_label_）。
        if kind == 3 {
            ui.painter().text(
                egui::pos2(
                    ui.max_rect().left() + X_MARGIN,
                    ui.max_rect().top() + y + LABEL_HEIGHT / 2.0 - ROW_GAP / 2.0,
                ),
                egui::Align2::LEFT_CENTER,
                &strings.balance_left,
                egui::FontId::proportional(10.0),
                palette.text_disabled,
            );
            ui.painter().text(
                egui::pos2(
                    ui.max_rect().left() + X_MARGIN + SLIDER_WIDTH,
                    ui.max_rect().top() + y + LABEL_HEIGHT / 2.0 - ROW_GAP / 2.0,
                ),
                egui::Align2::RIGHT_CENTER,
                &strings.balance_right,
                egui::FontId::proportional(10.0),
                palette.text_disabled,
            );
        }
    }

    // 恢复默认（左下角 18×18 图标按钮）。
    let restore_rect = egui::Rect::from_min_size(
        egui::pos2(
            ui.max_rect().left() + X_MARGIN,
            ui.max_rect().bottom() - FLIP_BUTTON - 6.0,
        ),
        egui::vec2(FLIP_BUTTON, FLIP_BUTTON),
    );
    let restore = ui.interact(
        restore_rect,
        ui.id().with("restore_defaults"),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    restore.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            enabled,
            strings.restore_defaults.as_str(),
        )
    });
    let restore_color = if !enabled {
        palette.text_disabled
    } else if restore.hovered() {
        palette.text_bright
    } else {
        palette.text
    };
    theme::paint_restore(ui.painter(), restore_rect.shrink(1.0), restore_color);
    restore
        .clone()
        .on_hover_text(strings.restore_defaults.as_str());
    if restore.clicked() {
        events.push(ControlsEvent::RestoreDefaults);
    }
}
