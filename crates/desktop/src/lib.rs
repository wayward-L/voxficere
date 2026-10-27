// SPDX-License-Identifier: AGPL-3.0-or-later
//! 桌面集成层（L6）：托盘图标与全局热键。
//!
//! 这一层只产出「用户意图」，不碰引擎内部状态：托盘菜单与热键都翻译成
//! [`DesktopAction`]，由应用线程（或直接经控制通道）执行。这样它与 UI 同权，
//! 不会因为多了个托盘就出现第二条改状态的路径（见 ADR-0012、ADR-0026）。

pub mod hotkey;
pub mod tray;

/// 托盘/热键产生的用户意图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopAction {
    /// 显示主窗口。
    ShowWindow,
    /// 切换处理开关（等价于顶栏的「启用处理」）。
    TogglePower,
    /// 退出应用。
    Quit,
}
