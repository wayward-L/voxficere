// SPDX-License-Identifier: AGPL-3.0-or-later
//! 桌面集成层（L6）：托盘图标与全局热键。
//!
//! 这一层只产出「用户意图」，不碰引擎内部状态：托盘菜单与热键都翻译成
//! [`DesktopAction`]，由应用线程（或直接经控制通道）执行。这样它与 UI 同权，
//! 不会因为多了个托盘就出现第二条改状态的路径（见 ADR-0012、ADR-0026）。
//!
//! 线程与平台：
//! - 托盘服务（[`tray`]）在 `voxficere-tray` 线程里跑 D-Bus/SNI 事件循环，失败
//!   （没有会话总线、宿主不支持 SNI）只让托盘消失，主程序照常运行。
//! - 全局热键（[`hotkey`]）在 `voxficere-hotkey` 线程里 `XGrabKey`，仅 X11 可用；
//!   Wayland 没有等价的抢占接口，走 portal 的 `GlobalShortcuts` 是后续 ADR 的事。
//! - 本层不持有控制通道，也不阻塞调用方：所有回调只往 mpsc 里 `send` 一个意图。

pub mod hotkey;
pub mod tray;

/// 托盘/热键产生的用户意图。
///
/// 意图是「请求」不是「结果」：`TogglePower` 只表示用户想取反，最终是否开、开成
/// 什么样由引擎状态决定（界面靠回推的状态刷新菜单勾选，不会自己猜）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopAction {
    /// 显示主窗口（窗口已开着时是聚焦，而不是再开一个）。
    ShowWindow,
    /// 切换处理开关（等价于顶栏的「启用处理」）。
    TogglePower,
    /// 退出应用。
    ///
    /// 不是 `process::exit`：应用收到后走正常关闭流程（还原默认输出、保存配置、
    /// 删状态文件），否则会把系统默认输出留在虚拟 sink 上。
    Quit,
}
