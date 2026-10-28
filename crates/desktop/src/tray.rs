// SPDX-License-Identifier: AGPL-3.0-or-later
//! 托盘图标（freedesktop StatusNotifierItem，经 `ksni`）。
//!
//! 托盘只发意图：左键激活 → [`DesktopAction::ShowWindow`]，菜单项 → 对应动作。
//! 真正的状态修改必须走控制通道，和 UI/CLI 完全同一条路（ADR-0012）。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};
use ksni::{Handle, ToolTip, Tray, TrayService};

use crate::DesktopAction;

/// 托盘模型。`power_on` 由应用侧在每次刷新状态时更新，用来画菜单里的勾选状态。
pub struct TrayModel {
    actions: Sender<DesktopAction>,
    power_on: Arc<AtomicBool>,
}

impl TrayModel {
    /// 新建托盘模型。
    pub fn new(actions: Sender<DesktopAction>, power_on: Arc<AtomicBool>) -> Self {
        Self { actions, power_on }
    }

    /// 菜单结构（拆出来是为了能在没有 D-Bus 的环境里单测）。
    pub fn menu_items(&self) -> Vec<MenuItem<Self>> {
        vec![
            self.button("显示主界面", DesktopAction::ShowWindow),
            MenuItem::Checkmark(CheckmarkItem {
                label: "启用处理".to_string(),
                checked: self.power_on.load(Ordering::Relaxed),
                activate: Box::new(|model: &mut Self| {
                    let _ = model.actions.send(DesktopAction::TogglePower);
                }),
                ..Default::default()
            }),
            MenuItem::Separator,
            self.button("退出", DesktopAction::Quit),
        ]
    }

    fn button(&self, label: &str, action: DesktopAction) -> MenuItem<Self> {
        let actions = self.actions.clone();
        MenuItem::Standard(StandardItem {
            label: label.to_string(),
            activate: Box::new(move |_model: &mut Self| {
                let _ = actions.send(action);
            }),
            ..Default::default()
        })
    }
}

impl Tray for TrayModel {
    fn id(&self) -> String {
        "voxficere".to_string()
    }

    fn title(&self) -> String {
        "voxficere".to_string()
    }

    /// 用系统主题里的图标名兜底；装包后由 `assets/` 提供同名图标。
    fn icon_name(&self) -> String {
        "audio-volume-high".to_string()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "voxficere".to_string(),
            description: "音频增强器：点击打开主界面".to_string(),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        self.menu_items()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.actions.send(DesktopAction::ShowWindow);
    }
}

/// 托盘句柄：应用侧用它更新勾选状态、退出时关掉服务。
#[derive(Clone)]
pub struct TrayHandle {
    handle: Handle<TrayModel>,
    alive: Arc<AtomicBool>,
}

impl TrayHandle {
    /// 同步「处理是否开着」，托盘菜单的勾选会跟着变。
    pub fn set_power(&self, on: bool) {
        self.handle
            .update(|model| model.power_on.store(on, Ordering::Relaxed));
    }

    /// 关闭托盘服务（退出时调用，否则进程会留着 SNI 名字）。
    pub fn shutdown(&self) {
        self.handle.shutdown();
    }

    /// 托盘服务线程还在跑（注册成功且没被踢下线）。
    ///
    /// 没会话总线、或会话不支持 SNI 时这里会是 `false`。
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

/// 起托盘服务。
///
/// 没有会话总线（比如沙箱、纯 TTY）时服务线程会直接结束，托盘只是不出现，
/// 不影响主程序——所以这里不把失败当致命错误。
pub fn spawn(actions: Sender<DesktopAction>, power_on: Arc<AtomicBool>) -> TrayHandle {
    let service = TrayService::new(TrayModel::new(actions, power_on));
    let handle = service.handle();
    let alive = Arc::new(AtomicBool::new(true));
    let alive_for_thread = Arc::clone(&alive);
    let _ = std::thread::Builder::new()
        .name("voxficere-tray".to_string())
        .spawn(move || {
            let _ = service.run();
            alive_for_thread.store(false, Ordering::Relaxed);
        });
    TrayHandle { handle, alive }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;
    use std::sync::mpsc;

    fn model(power: bool) -> (TrayModel, std::sync::mpsc::Receiver<DesktopAction>) {
        let (tx, rx) = mpsc::channel();
        (TrayModel::new(tx, Arc::new(AtomicBool::new(power))), rx)
    }

    #[test]
    fn menu_lists_the_four_entries() {
        let (model, _rx) = model(true);
        let items = model.menu_items();
        assert_eq!(items.len(), 4);
        let labels: Vec<&str> = items
            .iter()
            .map(|item| match item {
                MenuItem::Standard(standard) => standard.label.as_str(),
                MenuItem::Checkmark(check) => check.label.as_str(),
                MenuItem::Separator => "—",
                _ => "?",
            })
            .collect();
        assert_eq!(labels, ["显示主界面", "启用处理", "—", "退出"]);
    }

    #[test]
    fn checkmark_follows_power_state() {
        let (model, _rx) = model(false);
        let items = model.menu_items();
        let MenuItem::Checkmark(check) = &items[1] else {
            panic!("第二个条目应该是勾选项");
        };
        assert!(!check.checked);
    }

    #[test]
    fn clicking_sends_the_matching_action() {
        let (mut model, rx) = model(true);
        let items = model.menu_items();

        let MenuItem::Standard(standard) = &items[0] else {
            panic!("第一个条目是普通按钮");
        };
        (standard.activate)(&mut model);
        assert_eq!(rx.try_recv().unwrap(), DesktopAction::ShowWindow);

        let MenuItem::Checkmark(check) = &items[1] else {
            panic!("第二个条目是勾选项");
        };
        (check.activate)(&mut model);
        assert_eq!(rx.try_recv().unwrap(), DesktopAction::TogglePower);

        let MenuItem::Standard(quit) = &items[3] else {
            panic!("最后一个是普通按钮");
        };
        (quit.activate)(&mut model);
        assert_eq!(rx.try_recv().unwrap(), DesktopAction::Quit);
    }
}
