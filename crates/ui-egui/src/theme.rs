// SPDX-License-Identifier: AGPL-3.0-or-later
//! FxSound 风格的配色与手绘图标。
//!
//! 配色取自上游 `FxTheme.cpp` 的暗色皮肤（窗口 `#181818`、面板 `#0f0f0f`、
//! 常规文字 `#b1b1b1`、高亮文字 `#ffffff`、玫红强调 `#e33250` 及其悬停/按下
//! 变体）。图标（电源、菜单、翻转、恢复默认、下拉箭头等）全部用 `egui::Painter`
//! 的矢量原语手绘，**不复制上游 SVG**：上游资源逐一登记进 `ATTRIBUTION.md` 的
//! 成本高于重画这几个线条图标，且线条图标本身没有可保护的独创表达（ADR-0035）。
//!
//! Gilroy 字体不可复制（商业授权）；字号层级用 egui 的 `TextStyle` 近似。

use eframe::egui;

/// FxSound 暗色皮肤的完整调色板（比 `Tokens` 更细：含交互态变体）。
///
/// 值直接按上游十六进制抄，注释里保留原值便于核对。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    /// 窗口背景 `#181818`。
    pub window_bg: egui::Color32,
    /// 控制面板背景 `#0f0f0f`。
    pub panel_bg: egui::Color32,
    /// 常规文字 `#b1b1b1`。
    pub text: egui::Color32,
    /// 高亮文字（悬停、当前值）`#ffffff`。
    pub text_bright: egui::Color32,
    /// 禁用文字 `#5a5a5a`。
    pub text_disabled: egui::Color32,
    /// 玫红强调 `#e33250`。
    pub accent: egui::Color32,
    /// 强调色悬停 `#f7546f`。
    pub accent_hover: egui::Color32,
    /// 强调色按下 `#fe566a`。
    pub accent_down: egui::Color32,
    /// 滑轨未填充段 / 分隔线 `#2e2e2e`。
    pub track: egui::Color32,
    /// 面板描边 `#262626`。
    pub panel_border: egui::Color32,
    /// EQ 网格线 `#242424`。
    pub grid: egui::Color32,
    /// 错误红 `#e06450`。
    pub error: egui::Color32,
}

/// 全局唯一的暗色调色板（FxSound 复刻暂不提供浅色皮肤）。
pub const DARK: Palette = Palette {
    window_bg: egui::Color32::from_rgb(0x18, 0x18, 0x18),
    panel_bg: egui::Color32::from_rgb(0x0f, 0x0f, 0x0f),
    text: egui::Color32::from_rgb(0xb1, 0xb1, 0xb1),
    text_bright: egui::Color32::from_rgb(0xff, 0xff, 0xff),
    text_disabled: egui::Color32::from_rgb(0x5a, 0x5a, 0x5a),
    accent: egui::Color32::from_rgb(0xe3, 0x32, 0x50),
    accent_hover: egui::Color32::from_rgb(0xf7, 0x54, 0x6f),
    accent_down: egui::Color32::from_rgb(0xfe, 0x56, 0x6a),
    track: egui::Color32::from_rgb(0x2e, 0x2e, 0x2e),
    panel_border: egui::Color32::from_rgb(0x26, 0x26, 0x26),
    grid: egui::Color32::from_rgb(0x24, 0x24, 0x24),
    error: egui::Color32::from_rgb(0xe0, 0x64, 0x50),
};

/// 按 `enabled` 取文字色（禁用态统一降灰）。
pub fn text_color(palette: &Palette, enabled: bool) -> egui::Color32 {
    if enabled {
        palette.text
    } else {
        palette.text_disabled
    }
}

/// 按交互状态取强调色（按下 > 悬停 > 常态）。
pub fn accent_for(palette: &Palette, response: &egui::Response) -> egui::Color32 {
    if response.is_pointer_button_down_on() {
        palette.accent_down
    } else if response.hovered() {
        palette.accent_hover
    } else {
        palette.accent
    }
}

/// 品牌竖条（对齐 FxSound 的 white bars 标志）：四根高度错落的圆角竖条。
///
/// `color` 传强调色或白色；只画形状，不做交互。
pub fn paint_bars(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    // 相对高度（0..=1），对齐上游标志的节奏：中、高、低、中高。
    const HEIGHTS: [f32; 4] = [0.55, 1.0, 0.35, 0.75];
    let bar_width = rect.width() / 7.0;
    let gap = bar_width;
    for (index, height) in HEIGHTS.iter().enumerate() {
        let bar_height = rect.height() * height;
        let x = rect.left() + index as f32 * (bar_width + gap);
        let bar = egui::Rect::from_min_max(
            egui::pos2(x, rect.center().y - bar_height / 2.0),
            egui::pos2(x + bar_width, rect.center().y + bar_height / 2.0),
        );
        painter.rect_filled(bar, bar_width / 2.0, color);
    }
}

/// 电源图标：圆弧 + 顶部竖线。
pub fn paint_power(painter: &egui::Painter, center: egui::Pos2, radius: f32, color: egui::Color32) {
    let stroke = egui::Stroke::new((radius * 0.22).max(1.5), color);
    // 圆弧：从 135° 绕到底部再到 45°（顶部留缺口）。
    let points: Vec<egui::Pos2> = (0..=24)
        .map(|step| {
            let angle = std::f32::consts::TAU * (0.375 + 0.75 * step as f32 / 24.0);
            center + egui::vec2(angle.cos() * radius, angle.sin() * radius)
        })
        .collect();
    painter.add(egui::Shape::line(points, stroke));
    // 顶部竖线。
    painter.line_segment(
        [
            center + egui::vec2(0.0, -radius),
            center + egui::vec2(0.0, -radius * 0.2),
        ],
        stroke,
    );
}

/// 汉堡菜单图标：三条横线。
pub fn paint_menu(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let stroke = egui::Stroke::new((rect.height() * 0.11).max(1.5), color);
    for row in 0..3 {
        let y = rect.top() + rect.height() * (0.2 + 0.3 * row as f32);
        painter.line_segment(
            [
                egui::pos2(rect.left() + rect.width() * 0.15, y),
                egui::pos2(rect.right() - rect.width() * 0.15, y),
            ],
            stroke,
        );
    }
}

/// 翻转图标（效果 ⇄ 高级控制）：两条反向的箭头横线。
pub fn paint_flip(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let stroke = egui::Stroke::new((rect.height() * 0.12).max(1.2), color);
    let (left, right) = (
        rect.left() + rect.width() * 0.12,
        rect.right() - rect.width() * 0.12,
    );
    let (top, bottom) = (
        rect.top() + rect.height() * 0.32,
        rect.top() + rect.height() * 0.68,
    );
    let head = rect.width() * 0.18;
    // 上线向右 →
    painter.line_segment([egui::pos2(left, top), egui::pos2(right, top)], stroke);
    painter.add(egui::Shape::line(
        vec![
            egui::pos2(right - head, top - head),
            egui::pos2(right, top),
            egui::pos2(right - head, top + head),
        ],
        stroke,
    ));
    // 下线向左 ←
    painter.line_segment(
        [egui::pos2(left, bottom), egui::pos2(right, bottom)],
        stroke,
    );
    painter.add(egui::Shape::line(
        vec![
            egui::pos2(left + head, bottom - head),
            egui::pos2(left, bottom),
            egui::pos2(left + head, bottom + head),
        ],
        stroke,
    ));
}

/// 恢复默认图标：接近一整圈的逆时针圆弧 + 箭头。
pub fn paint_restore(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let center = rect.center();
    let radius = rect.width().min(rect.height()) * 0.36;
    let stroke = egui::Stroke::new((radius * 0.28).max(1.2), color);
    let points: Vec<egui::Pos2> = (0..=20)
        .map(|step| {
            // 从 -60° 逆时针转 300°，缺口留在右上，箭头补在那里。
            let angle = std::f32::consts::TAU * (-0.167 + 0.833 * step as f32 / 20.0);
            center + egui::vec2(angle.cos() * radius, -angle.sin() * radius)
        })
        .collect();
    painter.add(egui::Shape::line(points, stroke));
    // 起点处的箭头（指向切线方向）。
    let tip = center
        + egui::vec2(
            radius * (-0.167f32 * std::f32::consts::TAU).cos(),
            -radius * (-0.167f32 * std::f32::consts::TAU).sin(),
        );
    let head = radius * 0.55;
    painter.add(egui::Shape::line(
        vec![
            tip + egui::vec2(head * 0.2, -head),
            tip,
            tip + egui::vec2(head, -head * 0.2),
        ],
        stroke,
    ));
}

/// 下拉箭头（chevron down）。
pub fn paint_chevron(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let stroke = egui::Stroke::new((rect.height() * 0.16).max(1.2), color);
    let mid = egui::pos2(rect.center().x, rect.top() + rect.height() * 0.68);
    painter.add(egui::Shape::line(
        vec![
            egui::pos2(
                rect.left() + rect.width() * 0.2,
                rect.top() + rect.height() * 0.36,
            ),
            mid,
            egui::pos2(
                rect.right() - rect.width() * 0.2,
                rect.top() + rect.height() * 0.36,
            ),
        ],
        stroke,
    ));
}

/// 画一个 FxSound 风格的圆角面板（填充 `#0f0f0f` + 1px 描边）。
pub fn paint_panel(painter: &egui::Painter, rect: egui::Rect, palette: &Palette) {
    painter.rect_filled(rect, 6.0, palette.panel_bg);
    painter.rect_stroke(
        rect,
        6.0,
        egui::Stroke::new(1.0, palette.panel_border),
        egui::StrokeKind::Inside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 调色板必须与上游 FxTheme 的暗色值一致（防手滑改色）。
    #[test]
    fn palette_matches_fxsound_dark_theme() {
        assert_eq!(DARK.window_bg, egui::Color32::from_rgb(0x18, 0x18, 0x18));
        assert_eq!(DARK.panel_bg, egui::Color32::from_rgb(0x0f, 0x0f, 0x0f));
        assert_eq!(DARK.text, egui::Color32::from_rgb(0xb1, 0xb1, 0xb1));
        assert_eq!(DARK.accent, egui::Color32::from_rgb(0xe3, 0x32, 0x50));
    }

    /// 禁用态文字要比常态暗（否则禁用视觉失效）。
    #[test]
    fn disabled_text_is_dimmer() {
        let normal = text_color(&DARK, true);
        let disabled = text_color(&DARK, false);
        assert!(disabled.r() < normal.r());
    }
}
