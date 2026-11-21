// SPDX-License-Identifier: AGPL-3.0-or-later
//! FxSound 风格的自定义 egui 控件。
//!
//! egui 自带的 `Slider`/`ComboBox` 画不出上游 `FxAudioSlider`/`FxComboBox` 的
//! 样子（细轨 + 圆头、玫红填充、暗色弹层），所以这里用 `Painter` 自绘，交互
//! 仍走 egui 的 `Response`（无障碍、拖拽、悬停态都保留）。
//!
//! 约定：
//! - 所有控件只返回值/事件，**不发命令**——命令拼装与发送在 `app.rs`；
//! - `enabled=false` 时统一降灰（电源关闭时 FxSound 会禁用整个控制区）；
//! - 步进吸附在控件内完成（`step` 参数），保证显示值与提交值一致。

use std::ops::RangeInclusive;

use eframe::egui;

use crate::theme::{self, Palette};

/// 圆形滑头的半径（对齐 `FxTheme::SLIDER_THUMB_RADIUS` 的视觉比例）。
pub const THUMB_RADIUS: f32 = 7.0;

/// 把连续值吸附到步进网格（相对区间起点）。
fn snap(value: f32, range: &RangeInclusive<f32>, step: f32) -> f32 {
    if step <= 0.0 {
        return value.clamp(*range.start(), *range.end());
    }
    let steps = ((value - range.start()) / step).round();
    (range.start() + steps * step).clamp(*range.start(), *range.end())
}

/// 取强调色：禁用态用灰轨色，否则按交互态取玫红变体。
fn fill_color(palette: &Palette, response: &egui::Response, enabled: bool) -> egui::Color32 {
    if !enabled {
        palette.track
    } else {
        theme::accent_for(palette, response)
    }
}

/// FxSound 风格水平滑块（`FxAudioSlider` 的 egui 版）。
///
/// 形状：3px 细轨、已填段玫红、圆形滑头；占宽由 `width` 定，高 18
/// （对齐 `FxAudioControls::SLIDER_HEIGHT`）。拖动中值实时吸附到 `step`。
/// `label` 只进无障碍树（测试用 `query_by_label` 找滑块），不画出来——
/// 滑块上方的文字标签由调用方用普通 `Label` 画（对齐上游 labels/slider 分行）。
///
/// 返回值变了才 `changed()`，调用方据此发命令；禁用时不响应拖动。
// 复刻上游控件的绘制参数（值/区间/步进/尺寸/启停/配色）天然多于 7 个，
// 收敛进结构体会让调用点更啰嗦，这里显式豁免。
#[allow(clippy::too_many_arguments)]
pub fn horizontal_slider(
    ui: &mut egui::Ui,
    id_salt: impl egui::AsIdSalt,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f32,
    width: f32,
    enabled: bool,
    palette: &Palette,
) -> egui::Response {
    let height = 18.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let mut response = ui.interact(
        rect,
        ui.id().with(id_salt),
        if enabled {
            egui::Sense::click_and_drag()
        } else {
            egui::Sense::hover()
        },
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Slider, enabled, label));
    if enabled
        && (response.dragged() || response.clicked())
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let usable = rect.width() - THUMB_RADIUS * 2.0;
        let t = ((pointer.x - rect.left() - THUMB_RADIUS) / usable).clamp(0.0, 1.0);
        let raw = range.start() + t * (range.end() - range.start());
        let snapped = snap(raw, &range, step);
        if (snapped - *value).abs() > f32::EPSILON {
            *value = snapped;
            response.mark_changed();
        }
    }

    let painter = ui.painter();
    let cy = rect.center().y;
    let track = egui::Rect::from_center_size(
        egui::pos2(rect.center().x, cy),
        egui::vec2(rect.width() - THUMB_RADIUS * 2.0, 3.0),
    );
    painter.rect_filled(track, 1.5, palette.track);
    let span = range.end() - range.start();
    let t = if span.abs() > f32::EPSILON {
        (*value - range.start()) / span
    } else {
        0.0
    };
    let thumb_x = track.left() + t * track.width();
    let fill = fill_color(palette, &response, enabled);
    painter.rect_filled(
        egui::Rect::from_min_max(track.left_top(), egui::pos2(thumb_x, track.bottom())),
        1.5,
        fill,
    );
    painter.circle_filled(egui::pos2(thumb_x, cy), THUMB_RADIUS, fill);
    if enabled && response.hovered() {
        painter.circle_stroke(
            egui::pos2(thumb_x, cy),
            THUMB_RADIUS + 2.0,
            egui::Stroke::new(1.0, palette.text),
        );
    }
    response
}

/// FxSound 风格垂直双极滑块（EQ 增益用）。
///
/// 0 dB 在中线：填充从中线向值的方向延伸（负值向下、正值向上），与上游
/// `FxEqualizer` 的增益滑块一致。右键点击归零（`Response` 上会标 changed）。
// 复刻上游控件的绘制参数（值/区间/步进/尺寸/启停/配色）天然多于 7 个，
// 收敛进结构体会让调用点更啰嗦，这里显式豁免。
#[allow(clippy::too_many_arguments)]
pub fn vertical_bipolar_slider(
    ui: &mut egui::Ui,
    id_salt: impl egui::AsIdSalt,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f32,
    size: egui::Vec2,
    enabled: bool,
    palette: &Palette,
) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let mut response = ui.interact(
        rect,
        ui.id().with(id_salt),
        if enabled {
            egui::Sense::click_and_drag()
        } else {
            egui::Sense::hover()
        },
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Slider, enabled, label));
    if enabled
        && (response.dragged() || response.clicked())
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let usable = rect.height() - THUMB_RADIUS * 2.0;
        // 顶部 = 区间大端。
        let t = 1.0 - ((pointer.y - rect.top() - THUMB_RADIUS) / usable).clamp(0.0, 1.0);
        let raw = range.start() + t * (range.end() - range.start());
        let snapped = snap(raw, &range, step);
        if (snapped - *value).abs() > f32::EPSILON {
            *value = snapped;
            response.mark_changed();
        }
    }
    // 右键归零（对齐上游 EQ 滑块的右键复位）。
    if enabled && response.secondary_clicked() && *value != 0.0 {
        *value = 0.0;
        response.mark_changed();
    }

    let painter = ui.painter();
    let cx = rect.center().x;
    let track = egui::Rect::from_center_size(
        rect.center(),
        egui::vec2(3.0, rect.height() - THUMB_RADIUS * 2.0),
    );
    painter.rect_filled(track, 1.5, palette.track);
    let span = range.end() - range.start();
    let t = if span.abs() > f32::EPSILON {
        (*value - range.start()) / span
    } else {
        0.0
    };
    let thumb_y = track.bottom() - t * track.height();
    let zero_t = (0.0 - range.start()) / span;
    let zero_y = track.bottom() - zero_t.clamp(0.0, 1.0) * track.height();
    let fill = fill_color(palette, &response, enabled);
    painter.rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(track.left(), thumb_y.min(zero_y)),
            egui::pos2(track.right(), thumb_y.max(zero_y)),
        ),
        1.5,
        fill,
    );
    // 中线刻度。
    painter.line_segment(
        [
            egui::pos2(track.left() - 4.0, zero_y),
            egui::pos2(track.right() + 4.0, zero_y),
        ],
        egui::Stroke::new(1.0, palette.text_disabled),
    );
    painter.circle_filled(egui::pos2(cx, thumb_y), THUMB_RADIUS, fill);
    response
}

/// 圆形旋钮（EQ 中心频率用），对数刻度。
///
/// 垂直拖动调值：向上 = 频率升高。角度范围 −135°..+135°（顶部为 12 点）。
/// 右键恢复 `default`（该段出厂频率）。
// 复刻上游控件的绘制参数（值/区间/步进/尺寸/启停/配色）天然多于 7 个，
// 收敛进结构体会让调用点更啰嗦，这里显式豁免。
#[allow(clippy::too_many_arguments)]
pub fn log_knob(
    ui: &mut egui::Ui,
    id_salt: impl egui::AsIdSalt,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    default: f32,
    diameter: f32,
    enabled: bool,
    palette: &Palette,
) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(diameter, diameter), egui::Sense::hover());
    let mut response = ui.interact(
        rect,
        ui.id().with(id_salt),
        if enabled {
            egui::Sense::click_and_drag()
        } else {
            egui::Sense::hover()
        },
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Slider, enabled, label));
    let log_of = |v: f32| (v.max(1.0)).ln();
    let (lo, hi) = (log_of(*range.start()), log_of(*range.end()));
    if enabled {
        if response.dragged() {
            let delta = response.drag_delta().y;
            if delta.abs() > f32::EPSILON {
                // 全行程约 200px。
                let t = ((log_of(*value) - lo) / (hi - lo) - delta / 200.0).clamp(0.0, 1.0);
                *value = (lo + t * (hi - lo))
                    .exp()
                    .clamp(*range.start(), *range.end());
                response.mark_changed();
            }
        }
        // 右键恢复该段默认频率（对齐上游）。
        if response.secondary_clicked() && (*value - default).abs() > 0.5 {
            *value = default;
            response.mark_changed();
        }
    }

    let painter = ui.painter();
    let center = rect.center();
    let radius = diameter / 2.0 - 2.0;
    let t = ((log_of(*value) - lo) / (hi - lo)).clamp(0.0, 1.0);
    // −135°（左下）到 +135°（右下），0 点在正上方。
    let angle_of = |t: f32| std::f32::consts::PI * (0.75 + 1.5 * t);
    let accent = fill_color(palette, &response, enabled);
    // 轨道弧（整圈行程）。
    let track_points: Vec<egui::Pos2> = (0..=32)
        .map(|step| {
            let angle = angle_of(step as f32 / 32.0);
            center + egui::vec2(-angle.cos() * radius, -angle.sin() * radius)
        })
        .collect();
    painter.add(egui::Shape::line(
        track_points,
        egui::Stroke::new(2.0, palette.track),
    ));
    // 值弧。
    let value_steps = (t * 32.0).ceil() as usize;
    if value_steps > 0 {
        let points: Vec<egui::Pos2> = (0..=value_steps)
            .map(|step| {
                let angle = angle_of(step as f32 / 32.0);
                center + egui::vec2(-angle.cos() * radius, -angle.sin() * radius)
            })
            .collect();
        painter.add(egui::Shape::line(points, egui::Stroke::new(2.0, accent)));
    }
    // 指针。
    let angle = angle_of(t);
    painter.line_segment(
        [
            center + egui::vec2(-angle.cos() * radius * 0.35, -angle.sin() * radius * 0.35),
            center + egui::vec2(-angle.cos() * radius * 0.8, -angle.sin() * radius * 0.8),
        ],
        egui::Stroke::new(2.0, theme::text_color(palette, enabled)),
    );
    painter.circle_filled(center, radius * 0.28, accent);
    response
}

/// 图标按钮：无色底，悬停时图标变亮（白），常态灰。
///
/// `paint_icon` 是 `theme::paint_*` 之一；返回 egui `Response`，点击由调用方处理。
pub fn icon_button(
    ui: &mut egui::Ui,
    id_salt: impl egui::AsIdSalt,
    size: f32,
    tooltip: &str,
    paint_icon: impl FnOnce(&egui::Painter, egui::Rect, egui::Color32),
) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let response = ui.interact(rect, ui.id().with(id_salt), egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tooltip));
    let color = if response.hovered() {
        theme::DARK.text_bright
    } else {
        theme::DARK.text
    };
    let icon_rect = rect.shrink(size * 0.18);
    paint_icon(ui.painter(), icon_rect, color);
    if !tooltip.is_empty() {
        response.clone().on_hover_text(tooltip);
    }
    response
}

/// FxSound 风格下拉框（`FxComboBox` 的 egui 版）。
///
/// 常态：深底圆角框 + 右侧 chevron；悬停描边变亮。弹层用 egui 的 popup，
/// 行由 `add_contents` 画（用 [`combo_row`]）。`enabled=false` 时降灰且不弹层。
///
/// 返回按钮的 `Response`（弹层内部交互通过闭包里的 [`combo_row`] 处理）。
// 复刻上游控件的绘制参数（值/区间/步进/尺寸/启停/配色）天然多于 7 个，
// 收敛进结构体会让调用点更啰嗦，这里显式豁免。
#[allow(clippy::too_many_arguments)]
pub fn combo_box(
    ui: &mut egui::Ui,
    id_salt: impl egui::AsIdSalt,
    label: &str,
    size: egui::Vec2,
    selected_text: &str,
    enabled: bool,
    palette: &Palette,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let popup_id = ui.id().with(id_salt);
    let button = ui.interact(
        rect,
        popup_id.with("button"),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    button.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::ComboBox, enabled, label));

    let painter = ui.painter();
    let bg = palette.panel_bg;
    painter.rect_filled(rect, 4.0, bg);
    let border = if enabled && button.hovered() {
        palette.text_disabled
    } else {
        palette.panel_border
    };
    painter.rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    let text_col = theme::text_color(palette, enabled);
    painter.text(
        egui::pos2(rect.left() + 12.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        selected_text,
        egui::FontId::proportional(13.0),
        text_col,
    );
    theme::paint_chevron(
        painter,
        egui::Rect::from_center_size(
            egui::pos2(rect.right() - 20.0, rect.center().y),
            egui::vec2(12.0, 12.0),
        ),
        text_col,
    );

    if enabled {
        // 与 egui 自带 ComboBox 同款弹层：点按钮开合、选中即关。
        egui::Popup::menu(&button)
            .id(popup_id)
            .width(size.x)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
            .frame(
                egui::Frame::default()
                    .fill(palette.panel_bg)
                    .stroke(egui::Stroke::new(1.0, palette.panel_border))
                    .corner_radius(4.0)
                    .inner_margin(egui::Margin::symmetric(4, 4)),
            )
            .show(|ui| {
                egui::ScrollArea::vertical()
                    .max_height(260.0)
                    .show(ui, add_contents);
            });
    }
    button
}

/// 下拉框里的一行：全宽可选，悬停/选中用玫红底白字（对齐 `FxComboBox` 弹层行）。
///
/// 行文本手绘但同步注册无障碍信息，测试可以用行文本定位这一行。
pub fn combo_row(
    ui: &mut egui::Ui,
    text: &str,
    selected: bool,
    palette: &Palette,
) -> egui::Response {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 24.0), egui::Sense::hover());
    let response = ui.interact(
        rect,
        ui.id().with(("combo_row", text)),
        egui::Sense::click(),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, text));
    let highlighted = response.hovered() || selected;
    if highlighted {
        ui.painter().rect_filled(rect, 3.0, palette.accent);
    }
    ui.painter().text(
        egui::pos2(rect.left() + 8.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        egui::FontId::proportional(13.0),
        if highlighted {
            palette.text_bright
        } else {
            palette.text
        },
    );
    response
}

/// 下拉框里的分组标题（用户预设 / 内置预设）。
pub fn combo_header(ui: &mut egui::Ui, text: &str, palette: &Palette) {
    ui.add_space(2.0);
    ui.label(
        egui::RichText::new(text)
            .size(10.0)
            .color(palette.text_disabled),
    );
    ui.separator();
}

/// 电源按钮：圆形，开 = 玫红图标，关 = 灰图标，悬停描边。
/// `label` 进无障碍树（测试按它找总开关）。
pub fn power_button(
    ui: &mut egui::Ui,
    label: &str,
    on: bool,
    enabled: bool,
    palette: &Palette,
) -> egui::Response {
    let size = 26.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let response = ui.interact(rect, ui.id().with("power_button"), egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    let color = if !enabled {
        palette.text_disabled
    } else if on {
        theme::accent_for(palette, &response)
    } else {
        palette.text
    };
    if response.hovered() {
        ui.painter().circle_stroke(
            rect.center(),
            size / 2.0,
            egui::Stroke::new(1.0, palette.text_disabled),
        );
    }
    theme::paint_power(ui.painter(), rect.center(), size * 0.32, color);
    response
}
