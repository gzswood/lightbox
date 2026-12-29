//! 全局快捷键：每个收纳盒可以绑一个系统级组合键（如 `Alt+1`），按下直接打开对应面板。
//!
//! 注册挂在 app 的隐藏宿主窗口上（`app::run` 建的那个），系统把 `WM_HOTKEY` 投到
//! 它的窗口过程（`app.rs` 转发给 [`on_hotkey`]）。配置里存的是可读字符串
//! （`"Alt+1"`、`"Ctrl+Shift+F5"`），注册前再解析成修饰键 + 虚拟键码。
//!
//! 组合键要求至少带一个修饰键（Ctrl / Alt / Shift / Win）：单独一个字母/数字注册成
//! 全局热键会把用户日常打字全抢走，不是我们要的效果。

use std::sync::Mutex;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_HOME, VK_INSERT,
    VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP,
};

use crate::app::app;
use crate::log;

const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
const LETTERS: [&str; 26] = [
    "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R",
    "S", "T", "U", "V", "W", "X", "Y", "Z",
];
const FKEYS: [&str; 24] = [
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "F13", "F14",
    "F15", "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
];

/// 修饰键位 → 显示名（如 `0b0101` → `Ctrl+Shift`），按 Ctrl → Alt → Shift → Win 排。
pub fn mods_label(mods: u32) -> String {
    let mut out = String::new();
    for (bit, name) in [(1u32, "Ctrl"), (2, "Alt"), (4, "Shift"), (8, "Win")] {
        if mods & bit != 0 {
            if !out.is_empty() {
                out.push('+');
            }
            out.push_str(name);
        }
    }
    out
}

/// 一个组合键：修饰键 + 主键（虚拟键码）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Combo {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub vk: u32,
}

impl Combo {
    /// 至少有一个修饰键？没有修饰键的组合键不能当全局热键。
    pub fn has_modifier(&self) -> bool {
        self.ctrl || self.alt || self.shift || self.win
    }

    /// 修饰键位：bit0 Ctrl / bit1 Alt / bit2 Shift / bit3 Win（和录制钩子里的编码一致）
    pub fn mods_bits(&self) -> u32 {
        (self.ctrl as u32)
            | ((self.alt as u32) << 1)
            | ((self.shift as u32) << 2)
            | ((self.win as u32) << 3)
    }

    /// 给 `RegisterHotKey` 用的修饰键位（含 NO_REPEAT：长按不连续触发）。
    pub fn modifiers(&self) -> HOT_KEY_MODIFIERS {
        let mut m = MOD_NOREPEAT.0;
        if self.ctrl {
            m |= MOD_CONTROL.0;
        }
        if self.alt {
            m |= MOD_ALT.0;
        }
        if self.shift {
            m |= MOD_SHIFT.0;
        }
        if self.win {
            m |= MOD_WIN.0;
        }
        HOT_KEY_MODIFIERS(m)
    }

    /// 规范字符串：修饰键固定按 Ctrl → Alt → Shift → Win 排列，再接主键名。
    pub fn label(&self) -> Option<String> {
        let key = key_name(self.vk)?;
        if !self.has_modifier() {
            return None;
        }
        let mut s = String::new();
        for (on, name) in [
            (self.ctrl, "Ctrl"),
            (self.alt, "Alt"),
            (self.shift, "Shift"),
            (self.win, "Win"),
        ] {
            if on {
                if !s.is_empty() {
                    s.push('+');
                }
                s.push_str(name);
            }
        }
        s.push('+');
        s.push_str(key);
        Some(s)
    }

    /// 输入框里显示的「当前按下内容」：不管有没有修饰键都拼出来，
    /// 无修饰键也显示主键（让用户看到自己按了什么）；不认识的键显示「未知按键」。
    pub fn display(&self) -> String {
        let key = key_name(self.vk).unwrap_or("未知按键");
        let mut s = String::new();
        for (on, name) in [
            (self.ctrl, "Ctrl"),
            (self.alt, "Alt"),
            (self.shift, "Shift"),
            (self.win, "Win"),
        ] {
            if on {
                if !s.is_empty() {
                    s.push('+');
                }
                s.push_str(name);
            }
        }
        if !s.is_empty() {
            s.push('+');
        }
        s.push_str(key);
        s
    }

    /// 解析配置里存的组合键字符串（大小写不敏感、修饰键顺序随意）。
    pub fn parse(s: &str) -> Option<Combo> {
        let s = s.trim();
        if s.is_empty() {
            return None;
        }
        let mut c = Combo {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            vk: 0,
        };
        for part in s.split('+').map(|p| p.trim()).filter(|p| !p.is_empty()) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => c.ctrl = true,
                "alt" => c.alt = true,
                "shift" => c.shift = true,
                "win" | "windows" => c.win = true,
                _ => {
                    if c.vk != 0 {
                        return None; // 两个主键，不是合法组合键
                    }
                    c.vk = vk_of_name(part)?;
                }
            }
        }
        if c.vk == 0 || !c.has_modifier() {
            return None;
        }
        Some(c)
    }
}

/// 虚拟键码 → 显示名（同时也是配置里存的键名）。不认识的返回 None（不能录）。
pub fn key_name(vk: u32) -> Option<&'static str> {
    if (0x30..=0x39).contains(&vk) {
        return Some(DIGITS[(vk - 0x30) as usize]);
    }
    if (0x41..=0x5A).contains(&vk) {
        return Some(LETTERS[(vk - 0x41) as usize]);
    }
    if (0x70..=0x87).contains(&vk) {
        return Some(FKEYS[(vk - 0x70) as usize]);
    }
    match vk {
        x if x == VK_SPACE.0 as u32 => Some("Space"),
        x if x == VK_TAB.0 as u32 => Some("Tab"),
        x if x == VK_RETURN.0 as u32 => Some("Enter"),
        x if x == VK_BACK.0 as u32 => Some("Backspace"),
        x if x == VK_DELETE.0 as u32 => Some("Delete"),
        x if x == VK_INSERT.0 as u32 => Some("Insert"),
        x if x == VK_HOME.0 as u32 => Some("Home"),
        x if x == VK_END.0 as u32 => Some("End"),
        x if x == VK_PRIOR.0 as u32 => Some("PageUp"),
        x if x == VK_NEXT.0 as u32 => Some("PageDown"),
        x if x == VK_UP.0 as u32 => Some("Up"),
        x if x == VK_DOWN.0 as u32 => Some("Down"),
        x if x == VK_LEFT.0 as u32 => Some("Left"),
        x if x == VK_RIGHT.0 as u32 => Some("Right"),
        _ => None,
    }
}

/// 键名 → 虚拟键码（`key_name` 的反向）
fn vk_of_name(name: &str) -> Option<u32> {
    let up = name.trim().to_ascii_uppercase();
    if up.len() == 1 {
        let c = up.as_bytes()[0];
        if c.is_ascii_uppercase() || c.is_ascii_digit() {
            return Some(c as u32); // 字母/数字的 VK 就是 ASCII 码
        }
        return None;
    }
    if let Some(rest) = up.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(0x70 + n - 1);
            }
        }
        return None;
    }
    Some(match up.as_str() {
        "SPACE" => VK_SPACE.0 as u32,
        "TAB" => VK_TAB.0 as u32,
        "ENTER" | "RETURN" => VK_RETURN.0 as u32,
        "BACKSPACE" | "BACK" => VK_BACK.0 as u32,
        "DELETE" | "DEL" => VK_DELETE.0 as u32,
        "INSERT" | "INS" => VK_INSERT.0 as u32,
        "HOME" => VK_HOME.0 as u32,
        "END" => VK_END.0 as u32,
        "PAGEUP" | "PGUP" => VK_PRIOR.0 as u32,
        "PAGEDOWN" | "PGDN" => VK_NEXT.0 as u32,
        "UP" => VK_UP.0 as u32,
        "DOWN" => VK_DOWN.0 as u32,
        "LEFT" => VK_LEFT.0 as u32,
        "RIGHT" => VK_RIGHT.0 as u32,
        _ => return None,
    })
}

/// 修饰键虚拟键码 → 录制用的位标记（bit0 Ctrl / bit1 Alt / bit2 Shift / bit3 Win）。
/// 不是修饰键返回 `None`。左右变体和通用码都认。
///
/// 录制钩子靠按键事件自己累计这些位，而不是去问 `GetAsyncKeyState`：
/// 钩子会把修饰键的按下事件吞掉，系统按键状态可能来不及更新，问出来全是 0。
pub fn modifier_bit(vk: u32) -> Option<u32> {
    match vk {
        0x11 | 0xA2 | 0xA3 => Some(1), // Ctrl / LCtrl / RCtrl
        0x12 | 0xA4 | 0xA5 => Some(2), // Alt / LAlt / RAlt
        0x10 | 0xA0 | 0xA1 => Some(4), // Shift / LShift / RShift
        0x5B | 0x5C => Some(8),        // LWin / RWin
        _ => None,
    }
}

/// 读当前按下的修饰键状态（录制钩子用来拼组合键）：(ctrl, alt, shift, win)
pub fn current_modifiers() -> (bool, bool, bool, bool) {
    unsafe {
        let down = |vk: u32| (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0;
        (
            down(0xA2) || down(0xA3), // 左/右 Ctrl
            down(0xA4) || down(0xA5), // 左/右 Alt
            down(0xA0) || down(0xA1), // 左/右 Shift
            down(0x5B) || down(0x5C), // 左/右 Win
        )
    }
}

/// 一个热键绑定的动作：打开某个收纳盒，或切换主界面模式（任务栏 ⇄ Dock）
#[derive(Clone)]
enum Target {
    Box(String),
    Mode,
}

/// 已注册的热键（用于 `WM_HOTKEY` 找回目标，以及重注册时先注销）
struct Entry {
    id: i32,
    target: Target,
}

static REGISTERED: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

const HOTKEY_ID_BASE: i32 = 0x4000;
const PROBE_ID: i32 = 0x7F00;

/// 按当前配置重新注册全部快捷键（先全部注销再注册）。
///
/// 返回没能生效的说明（被占用 / 格式无效），调用方需要提示用户时用。
pub fn refresh() -> Vec<String> {
    let host = *app().hwnd.lock().unwrap();
    let (boxes, mode_hotkey) = {
        let c = app().cfg.lock().unwrap();
        (c.boxes.clone(), c.mode_hotkey.clone())
    };
    let mut reg = REGISTERED.lock().unwrap();
    if let Some(h) = host {
        for e in reg.iter() {
            unsafe {
                let _ = UnregisterHotKey(Some(h), e.id);
            }
        }
    }
    reg.clear();
    let Some(h) = host else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    let mut next_id = HOTKEY_ID_BASE;
    for b in &boxes {
        let Some(s) = b.hotkey.as_deref() else {
            continue;
        };
        if s.trim().is_empty() {
            continue;
        }
        let Some(combo) = Combo::parse(s) else {
            let msg = format!(
                "收纳盒「{}」的快捷键 \"{}\" 格式无效，未能生效",
                b.name, s
            );
            log::info(&msg);
            warnings.push(msg);
            continue;
        };
        let id = next_id;
        next_id += 1;
        let ok = unsafe { RegisterHotKey(Some(h), id, combo.modifiers(), combo.vk) }.is_ok();
        if ok {
            reg.push(Entry {
                id,
                target: Target::Box(b.id.clone()),
            });
        } else {
            let msg = format!(
                "收纳盒「{}」的快捷键 {} 已被系统或其他程序占用，暂时无法用快捷键打开",
                b.name,
                combo.label().unwrap_or_else(|| s.to_string())
            );
            log::info(&msg);
            warnings.push(msg);
        }
    }
    // 「模式切换」的快捷键：默认留空，用户设了才注册
    if let Some(s) = mode_hotkey.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(combo) = Combo::parse(s) {
            let id = next_id;
            let ok = unsafe { RegisterHotKey(Some(h), id, combo.modifiers(), combo.vk) }.is_ok();
            if ok {
                reg.push(Entry {
                    id,
                    target: Target::Mode,
                });
            } else {
                let msg = format!(
                    "模式切换的快捷键 {} 已被系统或其他程序占用，暂时无法用快捷键切换模式",
                    combo.label().unwrap_or_else(|| s.to_string())
                );
                log::info(&msg);
                warnings.push(msg);
            }
        } else {
            let msg = format!("模式切换的快捷键 \"{s}\" 格式无效，未能生效");
            log::info(&msg);
            warnings.push(msg);
        }
    }
    warnings
}

/// 试注册一个组合键：先临时摘掉本程序已注册的热键 → 注册候选 → 注销 → 恢复原注册。
///
/// 返回 `Err` 说明该组合键当前被系统或其他程序占用，不能分配给盒子。
pub fn probe(combo: &Combo) -> Result<(), String> {
    let Some(host) = *app().hwnd.lock().unwrap() else {
        return Ok(());
    };
    {
        let mut reg = REGISTERED.lock().unwrap();
        for e in reg.iter() {
            unsafe {
                let _ = UnregisterHotKey(Some(host), e.id);
            }
        }
        reg.clear();
    }
    let res = unsafe { RegisterHotKey(Some(host), PROBE_ID, combo.modifiers(), combo.vk) };
    if res.is_ok() {
        unsafe {
            let _ = UnregisterHotKey(Some(host), PROBE_ID);
        }
    }
    // 不管探测结果如何，都恢复现有配置的热键
    let _ = refresh();
    res.map_err(|e| e.to_string())
}

/// 宿主窗口收到 `WM_HOTKEY`：按热键 id 找回目标并执行动作。
pub fn on_hotkey(id: i32) {
    let target = {
        let reg = REGISTERED.lock().unwrap();
        reg.iter().find(|e| e.id == id).map(|e| e.target.clone())
    };
    let Some(target) = target else {
        return;
    };
    match target {
        Target::Box(box_id) => {
            if !crate::bar::open_box_by_id(&box_id) {
                log::info("快捷键触发：主界面当前不显示（已隐藏 / 全屏让位中），忽略");
            }
        }
        Target::Mode => crate::menu::toggle_desktop_mode(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 快捷键解析与显示互为逆运算() {
        let c = Combo::parse("alt+1").expect("Alt+1 应当能解析");
        assert!(c.alt && !c.ctrl && !c.shift && !c.win);
        assert_eq!(c.vk, 0x31);
        assert_eq!(c.label().as_deref(), Some("Alt+1"));

        let c2 = Combo::parse("Shift+Ctrl+F5").expect("修饰键顺序随意");
        assert_eq!(c2.label().as_deref(), Some("Ctrl+Shift+F5"));
        assert_eq!(Combo::parse("Control+Alt+Delete").unwrap().label().as_deref(), Some("Ctrl+Alt+Delete"));
        assert_eq!(Combo::parse("Win+PageDown").unwrap().vk, 0x22);
        assert_eq!(Combo::parse("Ctrl+Space").unwrap().label().as_deref(), Some("Ctrl+Space"));
    }

    #[test]
    fn 快捷键必须带修饰键且只认一个主键() {
        assert!(Combo::parse("1").is_none(), "单个数字不能当全局热键");
        assert!(Combo::parse("F5").is_none(), "没修饰键的组合键不接受");
        assert!(Combo::parse("Alt+NotAKey").is_none());
        assert!(Combo::parse("Alt+1+2").is_none(), "两个主键不合法");
        assert!(Combo::parse("").is_none());
        // 修饰键本身不能当主键
        assert!(Combo::parse("Alt+Shift").is_none());
    }

    #[test]
    fn 键名表覆盖常用键() {
        for (vk, name) in [
            (0x31u32, "1"),
            (0x41, "A"),
            (0x7A, "F11"),
            (0x87, "F24"),
            (0x20, "Space"),
            (0x2D, "Insert"),
            (0x22, "PageDown"),
        ] {
            assert_eq!(key_name(vk), Some(name));
            assert_eq!(Combo::parse(&format!("Ctrl+{name}")).map(|c| c.vk), Some(vk));
        }
        assert_eq!(key_name(0x0D), Some("Enter"));
        assert_eq!(key_name(0xFE), None);
    }
}
