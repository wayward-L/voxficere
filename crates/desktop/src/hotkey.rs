// SPDX-License-Identifier: AGPL-3.0-or-later
//! 全局热键（X11 的 `XGrabKey`）。
//!
//! Wayland 下没有等价的「抢占按键」机制，只能走 portal 的
//! `org.freedesktop.portal.GlobalShortcuts`；这里先实现 X11 路径，
//! Wayland 由后面的 ADR 单独处理。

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
    /// Alt。
    pub alt: bool,
    /// Shift。
    pub shift: bool,
    /// Super（Windows 键）。
    pub super_key: bool,
    /// 主键：单个小写字母/数字，或 `f1`..`f12`。
    pub key: String,
}

/// 热键解析失败的原因。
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
    pub fn keysym(&self) -> Keysym {
        keysym_of(&self.key)
    }
}

/// 把 `"Ctrl+Alt+M"` 这样的规格解析成 [`Combo`]。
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
pub struct HotkeyHandle {
    stop: Arc<AtomicBool>,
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

fn run(
    combo: Combo,
    actions: Sender<DesktopAction>,
    stop: Arc<AtomicBool>,
) -> Result<(), HotkeyError> {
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
        if let Some(x11rb::protocol::Event::KeyPress(press)) = event
            && press.detail == keycode
            && actions.send(DesktopAction::TogglePower).is_err()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let _ = connection.ungrab_key(keycode, root, ModMask::from(base));
    let _ = connection.flush();
    Ok(())
}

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
