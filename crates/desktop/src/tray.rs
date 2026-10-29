// SPDX-License-Identifier: AGPL-3.0-or-later
//! 托盘图标（freedesktop StatusNotifierItem，经 `ksni`）。
//!
//! 托盘只发意图：左键激活 → [`DesktopAction::ShowWindow`]，菜单项 → 对应动作。
//! 真正的状态修改必须走控制通道，和 UI/CLI 完全同一条路（ADR-0012）。
//!
//! 线程模型：SNI 是一个 D-Bus 协议（服务端注册 item、宿主进程画图标、菜单通过
//! `com.canonical.dbusmenu` 导出）。`ksni` 把这些都封装成「实现 [`Tray`] trait +
//! 跑一个事件循环」，所以 [`spawn`] 把 `TrayService::run()` 放进名为
//! `voxficere-tray` 的线程，自己立刻返回句柄——托盘不能拖慢窗口启动。
//!
//! 失败语义：没有会话总线（沙箱、纯 TTY、SSH）或桌面没有 SNI 宿主时，服务线程的
//! `run()` 会直接返回，图标不出现，但音频与窗口不受影响；因此这里只把 `alive`
//! 置 false，不向调用方返回错误。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};
use ksni::{Handle, ToolTip, Tray, TrayService};

use crate::DesktopAction;

/// 托盘模型。`power_on` 由应用侧在每次刷新状态时更新，用来画菜单里的勾选状态。
///
/// 为什么用 `Arc<AtomicBool>` 而不是把引擎/状态共享进来：这个结构体被 ksni 的
/// 事件循环线程独占持有，应用侧只能通过 `Handle::update` 摸到它；勾选状态每
/// 500 ms 同步一次，用原子量传一个 bool 最省事，也不会让托盘线程去抢引擎的锁。
pub struct TrayModel {
    /// 把用户操作送回应用线程的发送端。
    actions: Sender<DesktopAction>,
    /// 引擎当前是否开着处理（只用于菜单勾选）。
    power_on: Arc<AtomicBool>,
}

impl TrayModel {
    /// 新建托盘模型。
    ///
    /// 两个参数都是克隆进来的：调用方（应用侧）还要留着自己那份发送端和原子量。
    pub fn new(actions: Sender<DesktopAction>, power_on: Arc<AtomicBool>) -> Self {
        Self { actions, power_on }
    }

    /// 菜单结构（拆出来是为了能在没有 D-Bus 的环境里单测）。
    ///
    /// 顺序是固定契约（单测断言）：显示 → 勾选「启用处理」→ 分隔线 → 退出。
    /// 勾选项的 `checked` 在每次重建菜单时从 `power_on` 读，所以应用侧只要更新
    /// 原子量并触发一次 `update`，下一次弹出菜单就是新状态。
    /// 所有回调都只 `send` 意图：点了「退出」也不会在托盘线程里碰引擎。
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

    /// 造一个普通菜单按钮（发固定意图）。
    ///
    /// `StandardItem::activate` 是 `'static` 闭包，拿不到 `&self`，所以先把
    /// `Sender` clone 进闭包；`send` 失败（应用已退出、接收端丢了）就忽略。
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
    /// SNI item 的稳定身份：宿主用它区分不同应用注册的托盘项（同一应用只应有一个
    /// 托盘项，所以这里写死产品名）。
    fn id(&self) -> String {
        "voxficere".to_string()
    }

    /// 托盘项的名字，宿主在提示/无障碍信息里用它。
    fn title(&self) -> String {
        "voxficere".to_string()
    }

    /// 用系统主题里的图标名兜底；装包后由 `assets/` 提供同名图标。
    ///
    /// 走 freedesktop 图标命名而不是内嵌 PNG：主题里有就用主题的，没有时宿主会
    /// 画一个默认图标，不会出现空白项。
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

    /// 左键点击托盘图标：只发「显示窗口」，坐标不用（菜单由 SNI 宿主画）。
    ///
    /// 窗口已开着时应用侧会把它聚焦/取消最小化，不会开出第二个窗口。
    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.actions.send(DesktopAction::ShowWindow);
    }
}

/// 托盘句柄：应用侧用它更新勾选状态、退出时关掉服务。
///
/// 可以 clone（`Handle` 内部是引用的服务队列 + `Arc`）：应用侧一份给 `power_watch`
/// 线程定时更新，一份留在主线程收尾。
#[derive(Clone)]
pub struct TrayHandle {
    /// 与服务线程通信的 ksni 句柄。
    handle: Handle<TrayModel>,
    /// 服务线程是否还活着；`run()` 返回后置 false。
    alive: Arc<AtomicBool>,
}

impl TrayHandle {
    /// 同步「处理是否开着」，托盘菜单的勾选会跟着变。
    ///
    /// `update` 把闭包丢给服务线程执行并触发菜单重建，所以可以从任何线程调；
    /// `Relaxed` 足够——它只影响菜单显示，不是同步原语。
    pub fn set_power(&self, on: bool) {
        self.handle
            .update(|model| model.power_on.store(on, Ordering::Relaxed));
    }

    /// 关闭托盘服务（退出时调用，否则进程会留着 SNI 名字）。
    ///
    /// 注意 `TrayHandle` 没有 `Drop`：结束进程时 D-Bus 连接一断，SNI 名自然被回收，
    /// 所以不调也行；要在**进程还活着**时先摘掉图标才需要显式调这个。
    pub fn shutdown(&self) {
        self.handle.shutdown();
    }

    /// 托盘服务线程还在跑（注册成功且没被踢下线）。
    ///
    /// 没会话总线、或会话不支持 SNI 时这里会是 `false`。
    /// 初始值是 `true`（线程刚起、结果未知），所以它只能用来判断「已经确认失败」。
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

/// 起托盘服务。
///
/// 没有会话总线（比如沙箱、纯 TTY）时服务线程会直接结束，托盘只是不出现，
/// 不影响主程序——所以这里不把失败当致命错误，也不向调用方返回 `Result`。
///
/// 线程创建失败（极端资源耗尽）时闭包根本没跑，`alive` 会停在 `true`；
/// 句柄仍可调用（操作落进无人消费的队列），只是图标永远不会出现。
pub fn spawn(actions: Sender<DesktopAction>, power_on: Arc<AtomicBool>) -> TrayHandle {
    let service = TrayService::new(TrayModel::new(actions, power_on));
    // 句柄要在把 `service` move 进线程之前取：`run()` 拿走所有权后就没法再要了。
    let handle = service.handle();
    let alive = Arc::new(AtomicBool::new(true));
    let alive_for_thread = Arc::clone(&alive);
    let _ = std::thread::Builder::new()
        .name("voxficere-tray".to_string())
        .spawn(move || {
            // `run()` 阻塞到 D-Bus 断开/被 shutdown；返回值（总线错误）只用来结束
            // 线程，托盘失败不该让主程序看到错误。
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

    /// 造一个模型和它的接收端（不启动 D-Bus）。
    fn model(power: bool) -> (TrayModel, std::sync::mpsc::Receiver<DesktopAction>) {
        let (tx, rx) = mpsc::channel();
        (TrayModel::new(tx, Arc::new(AtomicBool::new(power))), rx)
    }

    /// 菜单项的顺序与文案是契约：宿主按这个顺序画，改动要同步改测试。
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

    /// 勾选状态必须在「重建菜单」时从原子量重新读，否则应用侧改了 power 托盘不跟。
    #[test]
    fn checkmark_follows_power_state() {
        let (model, _rx) = model(false);
        let items = model.menu_items();
        let MenuItem::Checkmark(check) = &items[1] else {
            panic!("第二个条目应该是勾选项");
        };
        assert!(!check.checked);
    }

    /// 直接调菜单项的回调（不经过 D-Bus），确认每个条目发出的意图对得上。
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
