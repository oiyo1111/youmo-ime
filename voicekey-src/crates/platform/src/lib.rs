//! 平台相关能力：原生输入、前台窗口、权限与输出音量。
//!
//! Linux 使用 Hyprland 0.57 的 IPC 与 Wayland 虚拟键盘；全局快捷键由桌面配置调用
//! VoiceKey 命令，不安装系统键盘钩子。Linux 无公开的跨应用 caret / 安全输入查询协议。

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac as imp;
#[cfg(windows)]
mod win;
#[cfg(windows)]
use win as imp;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as imp;

mod volume;

pub use imp::{caret, front_app, secure_input, FrontApp};
#[cfg(any(target_os = "macos", windows))]
pub use imp::{inject_key, start_hook};
pub use volume::OutputVolumeDucker;

/// 插入文本。Linux 必须提供开始听写时保存的目标窗口；焦点变化时拒绝注入。
pub fn try_paste(text: &str, target: Option<FrontApp>) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    { imp::try_paste(text, target) }
    #[cfg(not(target_os = "linux"))]
    { let _ = target; imp::paste(text); Ok(()) }
}

pub const CTRL: u8 = 1;
pub const ALT: u8 = 2;
pub const SHIFT: u8 = 4;
pub const META: u8 = 8;
pub const FN: u8 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    Down,
    Up,
    /// 修饰键状态变化，true 为按下
    Modifier(bool),
}

#[derive(Clone, Debug)]
pub struct KeyEvent {
    pub kind: KeyKind,
    /// 平台原生键码（macOS virtual keycode / Windows VK / Linux evdev）
    pub code: u32,
    /// 事件发生时按住的修饰键（CTRL|ALT|SHIFT|META|FN）
    pub mods: u8,
    pub repeat: bool,
    /// 按键产生的字符（仅 Down 事件，用于显示快捷键名）
    pub chars: Option<String>,
}

/// 返回 true 表示吞掉该事件
pub type HookFn = Box<dyn FnMut(&KeyEvent) -> bool + Send>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Special {
    Escape,
    Enter,
    Up,
    Down,
    Digit(u8),
}

pub use imp::keys::{hold_keys, is_function_key, modifier, special};

/// 长按说话可选的修饰键
pub struct HoldKey {
    pub id: &'static str,
    pub code: u32,
    pub name: &'static str,
}

pub fn key_name(e: &KeyEvent) -> String {
    if let Some((_, n)) = modifier(e.code) {
        return n.into();
    }
    imp::keys::special_name(e.code)
        .map(String::from)
        .or_else(|| e.chars.as_ref().map(|c| c.trim().to_uppercase()).filter(|c| !c.is_empty()))
        .unwrap_or_else(|| format!("#{}", e.code))
}

/// 修饰键前缀，如 ⌃⌥⇧⌘ / Ctrl+Alt+Shift+Win+
pub fn mods_prefix(m: u8) -> String {
    let mut s = String::new();
    let table: &[(u8, &str)] = if cfg!(target_os = "macos") {
        &[(CTRL, "⌃"), (ALT, "⌥"), (SHIFT, "⇧"), (META, "⌘")]
    } else {
        &[(CTRL, "Ctrl+"), (ALT, "Alt+"), (SHIFT, "Shift+"), (META, if cfg!(target_os = "linux") { "Super+" } else { "Win+" })]
    };
    for (f, n) in table {
        if m & f != 0 {
            s.push_str(n);
        }
    }
    s
}

#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// true：物理像素（Windows）；false：逻辑点（macOS）
    pub physical: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicStatus {
    Granted,
    Denied,
    Undetermined,
}

/// 系统权限与平台能力（Linux 的设备可用性不代表麦克风已授权）。
pub mod perm {
    pub use crate::imp::perm::*;
}

/// 边说边上屏：与已打出的文本比对，退格删掉分歧部分再补打新内容（不经剪贴板）
pub struct Typer {
    typed: Vec<char>,
    done: bool,
    #[cfg(target_os = "linux")]
    target: Option<FrontApp>,
}

impl Typer {
    /// 将整次实时输入绑定到开始听写时的窗口；Linux 不会把新焦点当作新目标。
    pub fn new(target: Option<FrontApp>) -> Self {
        #[cfg(not(target_os = "linux"))]
        let _ = target;
        Self {
            typed: Vec::new(),
            done: false,
            #[cfg(target_os = "linux")]
            target,
        }
    }

    /// 只在注入成功后推进本地文本状态；部分注入失败后停止，避免下一次更新误删原文。
    pub fn try_update(&mut self, text: &str) -> Result<(), String> {
        if self.done {
            return Ok(());
        }
        let next: Vec<char> = text.chars().collect();
        let common = self.typed.iter().zip(&next).take_while(|(a, b)| a == b).count();
        let tail: String = next[common..].iter().collect();
        #[cfg(target_os = "linux")]
        if let Err(error) = imp::replace_tail(self.target, self.typed.len() - common, &tail) {
            self.done = true;
            return Err(imp::recover_text(text, error));
        }
        #[cfg(not(target_os = "linux"))]
        {
            imp::backspace(self.typed.len() - common);
            if !tail.is_empty() {
                imp::type_text(&tail);
            }
        }
        self.typed = next;
        Ok(())
    }

    pub fn finish(&mut self) {
        self.done = true;
    }
}
