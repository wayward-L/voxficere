// SPDX-License-Identifier: AGPL-3.0-or-later
//! 全局热键（X11 的 `XGrabKey`）。
//!
//! X11 没有「注册快捷键」的协议，能做的是在根窗口上**被动抢占**某个
//! (修饰键, keycode) 组合：抢到以后这个组合的按键事件先给我们，别的程序收不到
//! （`owner_events=true`，不抢焦点窗口的普通输入）。因此这里只在 X11 上可用。
//!
//! Wayland 下没有等价的「抢占按键」机制，只能走 portal 的
//! `org.freedesktop.portal.GlobalShortcuts`（需要 portal 后端支持、由用户在
//! 合成器弹出的对话框里确认）；这里先实现 X11 路径，Wayland 由后面的 ADR 单独处理。
//! 纯 Wayland 会话里 `x11rb::connect` 会失败，调用方只告警、不影响音频服务。
//!
//! 线程模型：[`spawn`] 起 `voxficere-hotkey` 线程，连接、抢占、事件轮询都在里面；
//! 热键触发只往 mpsc 里发 [`DesktopAction::TogglePower`]，和托盘走同一条意图通道。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, Keysym, ModMask};

use crate::DesktopAction;

/// 解析后的热键组合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Combo {
    /// Ctrl。
    pub ctrl: bool,
    /// Alt（X11 的 Mod1；绝大多数键盘布局把它给 Alt）。
    pub alt: bool,
    /// Shift。
    pub shift: bool,
    /// Super（Windows 键，X11 的 Mod4）。
    pub super_key: bool,
    /// 主键：单个小写字母/数字，或 `f1`..`f12`。
    pub key: String,
}

/// 热键解析失败的原因。
///
/// 分两类：
/// - 解析期（[`Self::Empty`]、[`Self::UnknownModifier`]、[`Self::MissingKey`]、
///   [`Self::UnknownKey`]）：[`parse`] 直接返回，应用能立刻告诉用户「写法不对」。
/// - 运行期（[`Self::Display`]、[`Self::AlreadyGrabbed`]）：监听线程连上 X 之后才
///   知道，[`spawn`] 已经返回了，只能让线程结束（见 [`spawn`] 的说明）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HotkeyError {
    /// 规格为空。
    #[error("热键规格不能为空")]
    Empty,
    /// 不认识的修饰键。
    #[error("不认识的修饰键：{0}")]
    UnknownModifier(String),
    /// 没有主键。
    #[error("热键缺少主键")]
    MissingKey,
    /// 不认识的主键。
    #[error("不支持的主键：{0}（只支持 a-z、0-9、f1-f12）")]
    UnknownKey(String),
    /// 没有可用的 X 显示。
    #[error("连接 X 显示失败：{0}")]
    Display(String),
    /// 组合已被别的程序占用。
    #[error("热键已被占用：{0}")]
    AlreadyGrabbed(String),
}

impl Combo {
    /// 修饰键掩码（不含 NumLock/CapsLock）。
    ///
    /// 用 X11 的修饰位：Shift=1、Lock=2、Control=4、Mod1=8、Mod2=16、Mod4=64。
    /// Alt 映射到 Mod1、Super 映射到 Mod4 是各发行版的通行约定，个别键盘布局
    /// 可能把 Mod1 给别的键——真遇到就由用户换一个组合。
    ///
    /// 这里故意不带 Lock/Mod2：是否带锁键由 [`run`] 在抢占时用四个变体展开，
    /// 否则开着 NumLock 时热键就失效了。
    pub fn modifier_mask(&self) -> u16 {
        let mut mask = 0;
        if self.ctrl {
            mask |= u16::from(ModMask::CONTROL);
        }
        if self.alt {
            mask |= u16::from(ModMask::M1);
        }
        if self.shift {
            mask |= u16::from(ModMask::SHIFT);
        }
        if self.super_key {
            mask |= u16::from(ModMask::M4);
        }
        mask
    }

    /// 主键的 X keysym。
    ///
    /// Latin-1 范围内的字母/数字，其 keysym 值恰好等于 ASCII（X11 规范），所以
    /// [`keysym_of`] 能直接做字符到数值的转换；返回 0 表示不支持该键。
    pub fn keysym(&self) -> Keysym {
        keysym_of(&self.key)
    }
}

/// 把 `"Ctrl+Alt+M"` 这样的规格解析成 [`Combo`]。
///
/// 语法：`修饰键(+修饰键)*+主键`，大小写不敏感、每个 token 前后空白会被去掉。
/// - 最后一个 token 一律当主键，前面的必须是修饰键（`ctrl`/`control`、`alt`、
///   `shift`、`super`/`meta`/`win`/`cmd`）。
/// - 结尾空 token（`"Ctrl+"`）报 [`HotkeyError::MissingKey`]；中间空 token
///   （`"Ctrl++M"`）报 [`HotkeyError::UnknownModifier`]，两者报错不同是为了好懂。
/// - 至少要有一个修饰键：裸键会被全局抢占，所有应用的这个键都收不到。
///
/// 只做静态校验；是否已被别的程序占用，要等 [`run`] 里 `XGrabKey` 才知道。
pub fn parse(spec: &str) -> Result<Combo, HotkeyError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(HotkeyError::Empty);
    }

    let mut combo = Combo {
        ctrl: false,
        alt: false,
        shift: false,
        super_key: false,
        key: String::new(),
    };

    let mut parts = trimmed.split('+').map(str::trim).peekable();
    // 用 peekable 判断「是不是最后一个」：最后一个 token 是主键，其余是修饰键。
    while let Some(part) = parts.next() {
        if part.is_empty() {
            // `Ctrl+` 这种尾部空的按「缺主键」报，比报未知修饰键更好懂。
            return Err(if parts.peek().is_none() {
                HotkeyError::MissingKey
            } else {
                HotkeyError::UnknownModifier(String::new())
            });
        }
        if parts.peek().is_none() {
            combo.key = part.to_lowercase();
            break;
        }
        match part.to_lowercase().as_str() {
            "ctrl" | "control" => combo.ctrl = true,
            "alt" => combo.alt = true,
            "shift" => combo.shift = true,
            "super" | "meta" | "win" | "cmd" => combo.super_key = true,
            other => return Err(HotkeyError::UnknownModifier(other.to_string())),
        }
    }

    if combo.key.is_empty() {
        return Err(HotkeyError::MissingKey);
    }
    if keysym_of(&combo.key) == 0 {
        return Err(HotkeyError::UnknownKey(combo.key));
    }
    if !(combo.ctrl || combo.alt || combo.super_key || combo.shift) {
        // 裸键不做全局抢占：会吞掉所有应用的这个键。
        return Err(HotkeyError::UnknownModifier(
            "至少需要一个修饰键".to_string(),
        ));
    }
    Ok(combo)
}

/// 主键名 → X keysym；不支持的键返回 0。
///
/// 有意只支持 a-z、0-9、f1-f12：热键是给人按的，够用即可。0 在 X11 里不是合法
/// keysym，正好拿来当「无效」哨兵。`f1`..`f12` 的 keysym 是规范里固定的连续区间
/// `0xffbe`..`0xffc9`。
///
/// 调用方保证 `key` 已经是小写（[`parse`] 转过了）。
fn keysym_of(key: &str) -> Keysym {
    let mut chars = key.chars();
    if let (Some(single), None) = (chars.next(), chars.next()) {
        return match single {
            'a'..='z' => single as Keysym,
            '0'..='9' => single as Keysym,
            _ => 0,
        };
    }
    match key {
        "f1" => 0xffbe,
        "f2" => 0xffbf,
        "f3" => 0xffc0,
        "f4" => 0xffc1,
        "f5" => 0xffc2,
        "f6" => 0xffc3,
        "f7" => 0xffc4,
        "f8" => 0xffc5,
        "f9" => 0xffc6,
        "f10" => 0xffc7,
        "f11" => 0xffc8,
        "f12" => 0xffc9,
        _ => 0,
    }
}

/// 热键句柄：`shutdown()` 让监听线程退出并释放按键。
///
/// 没有 `Drop`：监听线程每 20 ms 看一次 `stop`，主程序不必等它 join；不调
/// `shutdown()` 也只是让这个线程空转到进程结束（不阻塞退出）——所以 `main` 里
/// 直接 drop 句柄是安全的。
pub struct HotkeyHandle {
    /// 置 true 后监听线程退出。
    stop: Arc<AtomicBool>,
    /// 注册的热键原文（日志用）。
    spec: String,
}

impl HotkeyHandle {
    /// 注册的热键原文（日志/状态用）。
    pub fn spec(&self) -> &str {
        &self.spec
    }

    /// 停止监听。
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 在 X11 上抢占 `combo`，按下时向 `actions` 发 [`DesktopAction::TogglePower`]。
///
/// 返回 `Ok` 只代表**监听线程起来了**：连接 X、抢占用键都发生在线程里，失败只会
/// 让线程结束（错误被 `let _ =` 丢弃），对外表现为「按热键没反应」。要在启动期就
/// 报错，得把 connect/grab 挪到 `spawn` 里同步做，代价是阻塞启动，这里没有这么做。
pub fn spawn(combo: Combo, actions: Sender<DesktopAction>) -> Result<HotkeyHandle, HotkeyError> {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let spec = combo.describe();
    let combo_for_thread = combo.clone();
    std::thread::Builder::new()
        .name("voxficere-hotkey".to_string())
        .spawn(move || {
            let _ = run(combo_for_thread, actions, thread_stop);
        })
        .map_err(|error| HotkeyError::Display(error.to_string()))?;
    Ok(HotkeyHandle { stop, spec })
}

impl Combo {
    /// 便于日志的可读形式。
    ///
    /// 顺序固定 `Ctrl+Alt+Shift+Super+主键`（主键大写），与用户写的顺序无关；
    /// [`HotkeyError::AlreadyGrabbed`] 的文案也用它，便于对照日志。
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        if self.super_key {
            parts.push("Super".to_string());
        }
        parts.push(self.key.to_uppercase());
        parts.join("+")
    }
}

/// 监听线程主体：连 X → 抢键 → 轮询 KeyPress → 退出时释放。
///
/// 几个容易踩的点：
/// - `x11rb::connect(None)` 读 `$DISPLAY`；纯 Wayland 会话没有可连的 X server，
///   这里会返回 [`HotkeyError::Display`]，线程结束。
/// - 键码不能按字符硬编码：同一个 keysym 在不同键盘映射里对应不同 keycode，必须
///   查服务端给的表（[`keysym_to_keycode`]）。
/// - 四种修饰变体都要抢：NumLock 是 Mod2、CapsLock 是 Lock，它们会让实际生效的
///   修饰位多出高位，只抢基础掩码的话开着锁键就收不到。
/// - 每个 `grab_key` 后面都 `.check()`：X 的错误是异步回的，不 check 就不知道
///   这个组合是不是已经被别的程序占了。
/// - 20 ms 轮询一次而不是阻塞等事件：`stop` 置位后最迟一个周期就能退出，退出前
///   还会握手释放 grab。
fn run(
    combo: Combo,
    actions: Sender<DesktopAction>,
    stop: Arc<AtomicBool>,
) -> Result<(), HotkeyError> {
    // 默认屏幕的根窗口：被动 grab 挂在根窗口上，才能做到「全局」。
    let (connection, screen) =
        x11rb::connect(None).map_err(|error| HotkeyError::Display(error.to_string()))?;
    let root = connection
        .setup()
        .roots
        .get(screen)
        .map(|screen| screen.root)
        .ok_or_else(|| HotkeyError::Display("X 屏幕信息缺失".to_string()))?;

    let keycode = keysym_to_keycode(&connection, combo.keysym())
        .ok_or_else(|| HotkeyError::UnknownKey(combo.key.clone()))?;

    // NumLock(Mod2) 与 CapsLock(Lock) 会改变修饰键状态，所以四种组合都要抢。
    let base = combo.modifier_mask();
    let variants = [
        base,
        base | u16::from(ModMask::M2),
        base | u16::from(ModMask::LOCK),
        base | u16::from(ModMask::M2) | u16::from(ModMask::LOCK),
    ];
    for modifiers in variants {
        // X 的 grab 错误是异步回的，`check()` 会把它同步取回来。
        connection
            .grab_key(
                true,
                root,
                ModMask::from(modifiers),
                keycode,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .map_err(|error| HotkeyError::Display(error.to_string()))?
            .check()
            .map_err(|_| HotkeyError::AlreadyGrabbed(combo.describe()))?;
    }
    connection
        .flush()
        .map_err(|error| HotkeyError::Display(error.to_string()))?;

    while !stop.load(Ordering::Relaxed) {
        let event = match connection.poll_for_event() {
            Ok(event) => event,
            Err(error) => return Err(HotkeyError::Display(error.to_string())),
        };
        // 只认按下、且 keycode 对得上的事件；接收端没了（应用已退出）就结束线程。
        if let Some(x11rb::protocol::Event::KeyPress(press)) = event
            && press.detail == keycode
            && actions.send(DesktopAction::TogglePower).is_err()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // 显式释放基础变体；其余三个变体随连接关闭由 X 服务端回收（客户端断开时
    // 它的所有 grab 都会被释放）。
    let _ = connection.ungrab_key(keycode, root, ModMask::from(base));
    let _ = connection.flush();
    Ok(())
}

/// keysym → keycode：扫服务端给的 keyboard mapping。
///
/// 映射是一张扁平数组，每个 keycode 占 `keysyms_per_keycode` 个槽（同一个键的
/// 无修饰/Shift/AltGr 等变体连在一起）。按块扫，找到第一个包含目标 keysym 的
/// keycode 就返回。keycode 在 X 协议里是 8 位，转换失败（表异常）时返回 `None`。
fn keysym_to_keycode(connection: &impl Connection, keysym: Keysym) -> Option<u8> {
    let setup = connection.setup();
    let min = setup.min_keycode;
    let max = setup.max_keycode;
    let count = max - min + 1;
    let reply = connection
        .get_keyboard_mapping(min, count)
        .ok()?
        .reply()
        .ok()?;
    let per = usize::from(reply.keysyms_per_keycode);
    if per == 0 {
        return None;
    }
    for (index, chunk) in reply.keysyms.chunks(per).enumerate() {
        if chunk.contains(&keysym) {
            return u8::try_from(usize::from(min) + index).ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// 规格 → 结构体的往返，顺带锁住 `describe()` 的输出格式（日志/错误文案都靠它）。
    #[test]
    fn parses_modifiers_and_key() {
        let combo = parse("Ctrl+Alt+M").unwrap();
        assert!(combo.ctrl);
        assert!(combo.alt);
        assert!(!combo.shift);
        assert!(!combo.super_key);
        assert_eq!(combo.key, "m");
        assert_eq!(combo.describe(), "Ctrl+Alt+M");
    }

    /// 别名、大小写、空白都要能处理；F 键的 keysym 是固定值（不许算错）。
    #[test]
    fn accepts_aliases_and_is_case_insensitive() {
        let combo = parse(" SUPER + shift + F5 ").unwrap();
        assert!(combo.super_key);
        assert!(combo.shift);
        assert_eq!(combo.key, "f5");
        assert_eq!(combo.keysym(), 0xffc2);
        assert_eq!(parse("meta+f12").unwrap().key, "f12");
        assert_eq!(parse("win+3").unwrap().keysym(), u32::from('3'));
    }

    /// 必须拒绝的写法：空、缺主键、未知修饰键/主键、以及裸键（裸键会吞掉所有应用
    /// 的同名按键，这是全局抢占最危险的一种）。
    #[test]
    fn rejects_specs_that_must_not_be_grabbed() {
        assert_eq!(parse("  ").unwrap_err(), HotkeyError::Empty);
        assert_eq!(parse("Ctrl+").unwrap_err(), HotkeyError::MissingKey);
        assert!(matches!(
            parse("Ctrl+Cmd+Space").unwrap_err(),
            HotkeyError::UnknownModifier(_) | HotkeyError::UnknownKey(_)
        ));
        // 裸键会吞掉所有应用的同名按键，必须拒绝。
        assert!(matches!(
            parse("m").unwrap_err(),
            HotkeyError::UnknownModifier(_)
        ));
    }

    /// 锁住 X11 的修饰位数值：Alt 是 Mod1(8)、Super 是 Mod4(0x40)，写错就会抢错键。
    #[test]
    fn modifier_mask_matches_x11_bits() {
        assert_eq!(
            parse("Ctrl+Alt+Shift+Super+M").unwrap().modifier_mask(),
            0x4 | 0x8 | 0x1 | 0x40
        );
        assert_eq!(
            parse("Ctrl+M").unwrap().modifier_mask(),
            u16::from(ModMask::CONTROL)
        );
    }
}
