// SPDX-License-Identifier: AGPL-3.0-or-later
//! EQ 面板（对齐 FxSound 的 `FxEqualizer`，776×257）。
//!
//! 一列一段：垂直增益滑块（±12 dB，步进 1，0 dB 在中线）+ 频率标注 + 圆形
//! 频率旋钮（对数刻度，20 Hz–20 kHz）；段数 > 10 时隐藏旋钮、滑块拉长（对齐
//! 上游 `resized()` 的降级布局）。面板上叠加一条按各段 (log f, gain) 平滑插值
//! 的响应曲线（视觉近似，不是 DSP 的真实幅频响应）。
//!
//! 关键交互（对齐上游）：
//! - 右键增益滑块 → 该段增益归零（在 `widgets::vertical_bipolar_slider` 里）；
//! - 右键频率旋钮 → 恢复该段默认频率（仅 10 段时有模型里的默认表可用，
//!   其他段数引擎没暴露默认频率，右键不动作）；
//! - 按住 Alt 拖动 → 只高亮当前段，其余段曲线与滑块降透明度。

use eframe::egui;
use voxficere_model::DEFAULT_BAND_FREQUENCIES;

use crate::i18n::Strings;
use crate::state::{EngineSnapshot, SPECTRUM_BANDS, SpectrumSnapshot};
use crate::theme::{self, Palette};
use crate::widgets;

/// 面板固定尺寸（对齐 `FxEqualizer::WIDTH/HEIGHT`）。
pub const PANEL_WIDTH: f32 = 776.0;
/// 面板固定高度。
pub const PANEL_HEIGHT: f32 = 257.0;

const X_MARGIN: f32 = 16.0;
const Y_MARGIN: f32 = 8.0;
const SLIDER_HEIGHT: f32 = 180.0;
const LABEL_HEIGHT: f32 = 12.0;
const ROTARY_HEIGHT: f32 = 36.0;

/// 增益范围（模型 `EQ_GAIN_LIMIT_DB`）与旋钮频率范围。
const GAIN_RANGE: std::ops::RangeInclusive<f32> = -12.0..=12.0;
const FREQ_RANGE: std::ops::RangeInclusive<f32> = 20.0..=20_000.0;

/// 用户在 EQ 面板上触发的动作。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EqEvent {
    /// 某段的频率或增益变了（两者总是成对提交，对齐 `dsp.set_eq_band`）。
    Band {
        /// 段下标。
        index: usize,
        /// 中心频率（Hz）。
        frequency_hz: f32,
        /// 增益（dB）。
        gain_db: f32,
    },
}

/// 画 EQ 面板；返回这一帧触发的事件。
///
/// `enabled` 跟随总开关（电源关时整区降灰）；`eq_on` 只影响曲线的着色
/// （关 EQ 时滑块仍可编辑，但曲线画成灰色——处理链里没有它）。
pub fn show(
    ui: &mut egui::Ui,
    snapshot: &EngineSnapshot,
    spectrum: &SpectrumSnapshot,
    enabled: bool,
    strings: &Strings,
    palette: &Palette,
) -> Vec<EqEvent> {
    let mut events = Vec::new();
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(PANEL_WIDTH, PANEL_HEIGHT), egui::Sense::hover());
    theme::paint_panel(ui.painter(), rect, palette);
    // 频谱画在最底层：网格与响应曲线要压在柱子上才看得清（对齐上游「有频谱」形态）。
    paint_spectrum(ui.painter(), rect, spectrum, enabled, palette);

    // 未连接时快照没有频段：按模型默认 10 段（增益 0）画骨架滑块，让布局
    // 与 FxSound 一致（EQ 恒在）；拖动仍走命令通道，失败会顶栏报错——不伪造
    // 「已生效」状态。
    let fallback: Vec<(f32, f32)> = DEFAULT_BAND_FREQUENCIES
        .iter()
        .map(|&frequency| (frequency, 0.0))
        .collect();
    let bands: &[(f32, f32)] = if snapshot.bands.is_empty() {
        &fallback
    } else {
        &snapshot.bands
    };

    let count = bands.len();
    let show_knobs = count <= 10;
    paint_grid(ui.painter(), rect, count, palette);
    paint_curve(ui.painter(), rect, bands, snapshot.eq_on, None, palette);

    // 曲线区域就是滑块区域（滑块叠在曲线上，对齐上游）。
    let column_width = (PANEL_WIDTH - X_MARGIN * 2.0) / count as f32;
    // Alt 高亮：记住当前拖着的列，其余列降透明度。
    let mut dragged_column: Option<usize> = None;

    for (index, &(frequency, gain)) in bands.iter().enumerate() {
        let column_x = rect.left() + X_MARGIN + column_width * index as f32;
        let slider_height = if show_knobs {
            SLIDER_HEIGHT
        } else {
            SLIDER_HEIGHT + ROTARY_HEIGHT
        };
        let slider_rect = egui::Rect::from_min_size(
            egui::pos2(
                column_x + (column_width - widgets::THUMB_RADIUS * 4.0) / 2.0,
                rect.top() + Y_MARGIN,
            ),
            egui::vec2(widgets::THUMB_RADIUS * 4.0, slider_height),
        );
        let mut column_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(slider_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        column_ui.set_clip_rect(rect);
        let mut gain = gain;
        let slider_label = format!("{} {} dB", strings.equalizer, index + 1);
        let response = widgets::vertical_bipolar_slider(
            &mut column_ui,
            ("eq_gain", index),
            &slider_label,
            &mut gain,
            GAIN_RANGE,
            1.0,
            slider_rect.size(),
            enabled,
            palette,
        );
        if response.dragged() && ui.input(|input| input.modifiers.alt) {
            dragged_column = Some(index);
        }
        if response.changed() {
            events.push(EqEvent::Band {
                index,
                frequency_hz: frequency,
                gain_db: gain,
            });
        }

        // 频率标注（滑块下 6px，对齐上游 labels_ 布局）。
        let label_y = slider_rect.bottom() + 6.0 + LABEL_HEIGHT / 2.0;
        ui.painter().text(
            egui::pos2(column_x + column_width / 2.0, label_y),
            egui::Align2::CENTER_CENTER,
            format_frequency(frequency),
            egui::FontId::proportional(if show_knobs { 10.0 } else { 9.0 }),
            theme::text_color(palette, enabled),
        );

        // 频率旋钮（仅 ≤10 段；对齐上游 show_center_frequencies 规则）。
        if show_knobs {
            let knob_size = ROTARY_HEIGHT.min(column_width);
            let knob_rect = egui::Rect::from_center_size(
                egui::pos2(
                    column_x + column_width / 2.0,
                    label_y + LABEL_HEIGHT / 2.0 + 4.0 + knob_size / 2.0,
                ),
                egui::vec2(knob_size, knob_size),
            );
            let mut knob_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(knob_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            knob_ui.set_clip_rect(rect);
            let mut frequency = frequency;
            // 默认频率只有 10 段表；其他段数传入当前值 = 右键不动作。
            let default = if count == DEFAULT_BAND_FREQUENCIES.len() {
                DEFAULT_BAND_FREQUENCIES[index]
            } else {
                frequency
            };
            let knob_label = format!("{} {} Hz", strings.equalizer, index + 1);
            if widgets::log_knob(
                &mut knob_ui,
                ("eq_freq", index),
                &knob_label,
                &mut frequency,
                FREQ_RANGE,
                default,
                knob_size,
                enabled,
                palette,
            )
            .changed()
            {
                events.push(EqEvent::Band {
                    index,
                    frequency_hz: frequency,
                    gain_db: gain,
                });
            }
        }
    }

    // Alt 拖动高亮：重画一次曲线，非当前段降透明度。
    if let Some(active) = dragged_column {
        // 盖掉整条曲线区域再分两段画（当前段亮、其余暗）。
        let cover = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 1.0, rect.top() + 1.0),
            egui::pos2(
                rect.right() - 1.0,
                rect.top() + Y_MARGIN + SLIDER_HEIGHT + 4.0,
            ),
        );
        ui.painter().rect_filled(cover, 6.0, palette.panel_bg);
        paint_spectrum(ui.painter(), rect, spectrum, enabled, palette);
        paint_grid(ui.painter(), rect, count, palette);
        paint_curve(
            ui.painter(),
            rect,
            bands,
            snapshot.eq_on,
            Some(active),
            palette,
        );
    }
    events
}

/// 频段频率的紧凑标注：62 / 125 / 1.2k / 13k。
fn format_frequency(frequency: f32) -> String {
    if frequency < 1000.0 {
        format!("{frequency:.0}")
    } else {
        let k = frequency / 1000.0;
        if (k - k.round()).abs() < 0.05 {
            format!("{:.0}k", k)
        } else {
            format!("{k:.1}k")
        }
    }
}

/// 十段频谱柱（画在网格与曲线之下）。
///
/// 柱宽按面板等分，与 EQ 的段数无关：上游的频谱也是固定十段、固定对数分段，
/// 换 EQ 段数不会改变频谱的柱子。`available` 为假时整块留空——没有音频图时
/// 画一排零高柱子没有意义，真要显示也应该是「没有信号」而不是「信号为零」。
fn paint_spectrum(
    painter: &egui::Painter,
    rect: egui::Rect,
    spectrum: &SpectrumSnapshot,
    enabled: bool,
    palette: &Palette,
) {
    if !spectrum.available {
        return;
    }
    let area = curve_area(rect);
    let column = area.width() / SPECTRUM_BANDS as f32;
    let bar_width = (column * 0.6).max(2.0);
    // 低透明度强调色：柱子在曲线和滑块后面，太亮会把可编辑的控件压下去。
    let color = if enabled {
        with_alpha(palette.accent, 64)
    } else {
        with_alpha(palette.text_disabled, 40)
    };
    for (index, level) in spectrum.bands.iter().enumerate() {
        let height = level.clamp(0.0, 1.0) * area.height();
        if height <= 0.5 {
            continue;
        }
        let left = area.left() + column * index as f32 + (column - bar_width) / 2.0;
        let bar = egui::Rect::from_min_max(
            egui::pos2(left, area.bottom() - height),
            egui::pos2(left + bar_width, area.bottom()),
        );
        painter.rect_filled(bar, 2.0, color);
    }
}

/// 给颜色换一个 alpha（egui 没有现成的「保留 rgb」构造，这里手工拆）。
fn with_alpha(color: egui::Color32, alpha: u8) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

/// 网格：0 dB 中线（亮）+ ±6/±12 参考线（暗）+ 每段一条竖线（极暗）。
fn paint_grid(painter: &egui::Painter, rect: egui::Rect, count: usize, palette: &Palette) {
    let area = curve_area(rect);
    for gain in [-12.0_f32, -6.0, 0.0, 6.0, 12.0] {
        let y = gain_to_y(area, gain);
        let color = if gain.abs() < f32::EPSILON {
            palette.track
        } else {
            palette.grid
        };
        painter.line_segment(
            [egui::pos2(area.left(), y), egui::pos2(area.right(), y)],
            egui::Stroke::new(1.0, color),
        );
    }
    let column_width = (PANEL_WIDTH - X_MARGIN * 2.0) / count.max(1) as f32;
    for index in 1..count {
        let x = rect.left() + X_MARGIN + column_width * index as f32;
        painter.line_segment(
            [egui::pos2(x, area.top()), egui::pos2(x, area.bottom())],
            egui::Stroke::new(1.0, palette.grid),
        );
    }
}

/// 曲线绘制区域（滑块所在的垂直区间，留出滑头半径）。
fn curve_area(rect: egui::Rect) -> egui::Rect {
    egui::Rect::from_min_max(
        egui::pos2(
            rect.left() + X_MARGIN,
            rect.top() + Y_MARGIN + widgets::THUMB_RADIUS,
        ),
        egui::pos2(
            rect.right() - X_MARGIN,
            rect.top() + Y_MARGIN + SLIDER_HEIGHT - widgets::THUMB_RADIUS,
        ),
    )
}

fn gain_to_y(area: egui::Rect, gain: f32) -> f32 {
    let t = (gain - *GAIN_RANGE.start()) / (*GAIN_RANGE.end() - *GAIN_RANGE.start());
    area.bottom() - t * area.height()
}

/// 响应曲线：各段 (log f, gain) 的 Catmull-Rom 平滑插值。
///
/// `highlight` = Alt 拖动中的段下标：该段正常色，其余段暗化（视觉弱化非
/// 编辑段，对齐上游 Alt 高亮模式）。这是**示意曲线**，不是真实幅频响应——
/// 真实响应需要 DSP 的滤波器系数，控制通道不传输它们。
fn paint_curve(
    painter: &egui::Painter,
    rect: egui::Rect,
    bands: &[(f32, f32)],
    eq_on: bool,
    highlight: Option<usize>,
    palette: &Palette,
) {
    let area = curve_area(rect);
    if bands.len() < 2 {
        return;
    }
    let log = |f: f32| f.max(1.0).ln();
    let (lo, hi) = (log(*FREQ_RANGE.start()), log(*FREQ_RANGE.end()));
    // 各段锚点（按面板 x 均匀分布：与滑块列对齐，而不是按真实频率轴——
    // 上游曲线也是按段位画的）。
    let column_width = (PANEL_WIDTH - X_MARGIN * 2.0) / bands.len() as f32;
    let anchor = |index: usize| -> egui::Pos2 {
        let (frequency, gain) = bands[index];
        let _ = (log(frequency), lo, hi); // 频率轴留作将来按真实频率定位的口子。
        egui::pos2(
            rect.left() + X_MARGIN + column_width * (index as f32 + 0.5),
            gain_to_y(area, gain),
        )
    };
    let color_for = |index: usize| -> egui::Color32 {
        let base = if eq_on {
            palette.accent
        } else {
            palette.text_disabled
        };
        match highlight {
            Some(active) if active != index => base.gamma_multiply(0.25),
            _ => base,
        }
    };
    // 分段画 Catmull-Rom（每对相邻锚点一段），方便按段着色。
    const SAMPLES: usize = 24;
    for index in 0..bands.len() - 1 {
        let p0 = anchor(index.saturating_sub(1));
        let p1 = anchor(index);
        let p2 = anchor(index + 1);
        let p3 = anchor((index + 2).min(bands.len() - 1));
        let color = color_for(index);
        let mut points = Vec::with_capacity(SAMPLES + 1);
        for sample in 0..=SAMPLES {
            let t = sample as f32 / SAMPLES as f32;
            points.push(catmull_rom(p0, p1, p2, p3, t));
        }
        painter.add(egui::Shape::line(points, egui::Stroke::new(2.0, color)));
    }
    // 填充曲线到 0 dB 线的区域（半透明，对齐上游的曲线下填充）。
    let zero_y = gain_to_y(area, 0.0);
    if highlight.is_none() {
        let column_width_half = column_width / 2.0;
        let mut fill_points = Vec::with_capacity(bands.len() * SAMPLES + 2);
        for index in 0..bands.len() - 1 {
            let p0 = anchor(index.saturating_sub(1));
            let p1 = anchor(index);
            let p2 = anchor(index + 1);
            let p3 = anchor((index + 2).min(bands.len() - 1));
            for sample in 0..SAMPLES {
                let t = sample as f32 / SAMPLES as f32;
                fill_points.push(catmull_rom(p0, p1, p2, p3, t));
            }
        }
        fill_points.push(anchor(bands.len() - 1));
        let last_x = fill_points.last().map(|p| p.x).unwrap_or(area.right());
        let first_x = fill_points
            .first()
            .map(|p| p.x)
            .unwrap_or(area.left() + column_width_half);
        fill_points.push(egui::pos2(last_x, zero_y));
        fill_points.push(egui::pos2(first_x, zero_y));
        let fill = if eq_on {
            palette.accent.gamma_multiply(0.12)
        } else {
            palette.text_disabled.gamma_multiply(0.08)
        };
        painter.add(egui::Shape::convex_polygon(
            fill_points,
            fill,
            egui::Stroke::NONE,
        ));
    }
}

/// Catmull-Rom 样条取点（t ∈ [0,1]，曲线过 p1、p2）。
fn catmull_rom(
    p0: egui::Pos2,
    p1: egui::Pos2,
    p2: egui::Pos2,
    p3: egui::Pos2,
    t: f32,
) -> egui::Pos2 {
    let t2 = t * t;
    let t3 = t2 * t;
    let f = |a: f32, b: f32, c: f32, d: f32| {
        0.5 * ((2.0 * b)
            + (-a + c) * t
            + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2
            + (-a + 3.0 * b - 3.0 * c + d) * t3)
    };
    egui::pos2(f(p0.x, p1.x, p2.x, p3.x), f(p0.y, p1.y, p2.y, p3.y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frequency_labels_are_compact() {
        assert_eq!(format_frequency(62.5), "62");
        assert_eq!(format_frequency(125.0), "125");
        // 1250 Hz 按 `{:.1}` 显示 1.2k（Rust 格式化对 .25 采用银行家舍入）。
        assert_eq!(format_frequency(1250.0), "1.2k");
        assert_eq!(format_frequency(1300.0), "1.3k");
        assert_eq!(format_frequency(13_000.0), "13k");
    }

    /// 频谱柱只在 `available` 时画，且十段各一根。
    ///
    /// 用无窗口的 `Context::run` 跑一帧，数返回的 `Rect` 形状里有几块是我们的
    /// 强调色（低透明度）。这比截图比对便宜，又比「只要不 panic」有实质断言。
    #[test]
    fn spectrum_bars_are_painted_only_when_available() {
        fn bar_count(available: bool) -> usize {
            let context = egui::Context::default();
            let spectrum = SpectrumSnapshot {
                bands: [0.5; SPECTRUM_BANDS],
                available,
            };
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1100.0, 640.0),
                )),
                ..Default::default()
            };
            // egui 0.36 把「跑一帧」拆成 run_ui（直接给一个 Ui）；不用 begin_pass/end_pass，
            // 那套要求调用方自己处理 pass 的配对。
            let mut output = context.run_ui(input, |ui| {
                let snapshot = EngineSnapshot::default();
                let strings = crate::i18n::Strings::for_language(crate::i18n::Language::English);
                let _ = show(ui, &snapshot, &spectrum, true, strings, &theme::DARK);
            });
            let bar_color = with_alpha(theme::DARK.accent, 64);
            let count = output
                .shapes
                .iter()
                .filter(|clipped| match &clipped.shape {
                    egui::Shape::Rect(rect) => rect.fill == bar_color,
                    _ => false,
                })
                .count();
            // 没有渲染后端来消费字体图集的增量，不清掉会在 drop 时 panic。
            output.textures_delta.clear();
            count
        }

        assert_eq!(bar_count(false), 0, "没有音频图时不该画柱子");
        assert_eq!(bar_count(true), SPECTRUM_BANDS, "可用时十段各一根");
    }
}
