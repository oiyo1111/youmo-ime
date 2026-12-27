//! Hyprland 0.57 / Wayland adapter. Shortcuts belong to compositor configuration.
//!
//! Paste leaves the recognized text on the regular clipboard, so it remains recoverable if an
//! application rejects its paste shortcut. It never rewrites a newer clipboard selection later.
//! Common terminal classes use Ctrl+Shift+V; other applications use Ctrl+V. Paste sends the shortcut
//! through Hyprland using its real keyboard map and saved window selector. Successful live typing
//! uses wtype without touching the clipboard. Neither path can detect password fields on Wayland.
//! Every insertion remains bound to its saved destination and queries Hyprland's real pressed-key
//! state before injecting. A held physical modifier blocks insertion; the complete recognized text
//! is retained on the clipboard with an actionable error instead of sending a modified BackSpace.

use crate::{MicStatus, Rect};
use serde_json::{json, Value};
use std::env;
use std::io::Write;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};

mod audio;

pub(crate) use audio::{output_volume_default, output_volume_for, output_volume_write};

fn command(program: &str, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        // wl-copy's background owner retains stderr after forking. A captured stderr pipe would
        // keep wait_with_output blocked until the clipboard changes, so let it log directly.
        .stderr(if program == "wl-copy" { Stdio::inherit() } else { Stdio::piped() })
        .spawn()
        .map_err(|error| format!("Cannot start {program}: {error}"))?;
    if let Some(bytes) = input {
        let result = child.stdin.take().ok_or_else(|| format!("{program}: missing stdin"))
            .and_then(|mut stdin| stdin.write_all(bytes).map_err(|error| format!("{program}: {error}")));
        if let Err(error) = result {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    }
    let output = child.wait_with_output().map_err(|error| format!("{program}: {error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{program} exited with {}: {}", output.status, detail.trim()));
    }
    Ok(output.stdout)
}

fn hypr_json(query: &str) -> Result<Value, String> {
    let bytes = command("hyprctl", &["-j", query], None)?;
    serde_json::from_slice(&bytes).map_err(|error| format!("hyprctl {query}: {error}"))
}

fn address(window: &Value) -> Option<u64> {
    let value = window.get("address")?.as_str()?;
    let value = u64::from_str_radix(value.strip_prefix("0x")?, 16).ok()?;
    (value != 0).then_some(value)
}

fn window_identity(window: &Value) -> Option<FrontApp> {
    let pid = window.get("pid")?.as_u64()?;
    (pid > 0).then_some(FrontApp { address: address(window)?, pid })
}

fn target_window(target: Option<FrontApp>) -> Result<Value, String> {
    let target = target.ok_or("No input window was saved; focus the intended field and start dictation again")?;
    let window = hypr_json("activewindow")?;
    if window_identity(&window) != Some(target) {
        return Err("The original input window is no longer focused; select it and paste the recognized text manually".into());
    }
    Ok(window)
}

/// hl.is_key_down queries the compositor's input state across keyboards, including remapped
/// modifier keysyms. A wtype virtual keyboard cannot release modifiers held on another device.
/// https://wiki.hypr.land/0.57.0/configuring/core/advanced-configuration/lua-utilities/
fn modifier_state() -> Result<Option<String>, String> {
    const QUERY: &str = r#"(function()
        for _, key in ipairs({ "Control_L", "Control_R", "Shift_L", "Shift_R", "Alt_L", "Alt_R",
            "Super_L", "Super_R", "Meta_L", "Meta_R", "Hyper_L", "Hyper_R",
            "ISO_Level3_Shift", "ISO_Level5_Shift", "Mode_switch" }) do
            if hl.is_key_down(key) then return key end
        end
        return "released"
    end)()"#;
    let result = command("hyprctl", &["repl", QUERY], None)?;
    let state = std::str::from_utf8(&result).map_err(|error| format!("Cannot read keyboard state: {error}"))?.trim();
    match state {
        "released" => Ok(None),
        "Control_L" | "Control_R" | "Shift_L" | "Shift_R" | "Alt_L" | "Alt_R"
        | "Super_L" | "Super_R" | "Meta_L" | "Meta_R" | "Hyper_L" | "Hyper_R"
        | "ISO_Level3_Shift" | "ISO_Level5_Shift" | "Mode_switch" => Ok(Some(state.into())),
        _ => Err(format!("Cannot verify physical modifier state: {state}; release modifier keys and retry")),
    }
}

fn ensure_modifiers_released() -> Result<(), String> {
    if let Some(key) = modifier_state()? {
        return Err(format!("Release {key} and all Ctrl/Alt/Shift/Super keys before inserting text"));
    }
    Ok(())
}

pub(crate) fn recover_text(text: &str, error: String) -> String {
    match command("wl-copy", &["--type", "text/plain;charset=utf-8"], Some(text.as_bytes())) {
        Ok(_) => format!("{error}. Recognized text is on the clipboard; paste it after releasing modifiers and focusing the intended field"),
        Err(clipboard_error) => format!("{error}. Could not retain text on clipboard: {clipboard_error}. Recognized text: {text}"),
    }
}

/// Retain only Copy data. Both address and PID must still match before restoring focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrontApp {
    address: u64,
    pid: u64,
}

pub fn front_app() -> Option<FrontApp> {
    match hypr_json("activewindow") {
        Ok(window) => window_identity(&window),
        Err(error) => {
            eprintln!("VoiceKey focus: {error}");
            None
        }
    }
}

impl FrontApp {
    pub fn try_activate(&self) -> Result<(), String> {
        let clients = hypr_json("clients")?;
        let clients = clients.as_array().ok_or("hyprctl clients did not return an array")?;
        if !clients.iter().any(|window| window_identity(window) == Some(*self)) {
            return Err("The original input window has closed".into());
        }
        // The expression contains only a validated numeric address, never an application title.
        let expression = format!("hl.dsp.focus({{ window = \"address:0x{:x}\" }})", self.address);
        let response = command("hyprctl", &["dispatch", &expression], None)?;
        if String::from_utf8_lossy(&response).trim() != "ok" {
            return Err(format!("Hyprland could not restore focus: {}", String::from_utf8_lossy(&response).trim()));
        }
        let active = hypr_json("activewindow")?;
        if window_identity(&active) != Some(*self) {
            return Err("Hyprland did not focus the original input window".into());
        }
        Ok(())
    }
}

fn terminal_class(window: &Value) -> bool {
    let class = window.get("class").and_then(Value::as_str).unwrap_or_default().to_ascii_lowercase();
    ["alacritty", "kitty", "foot", "footclient", "ghostty", "com.mitchellh.ghostty",
        "org.wezfurlong.wezterm", "wezterm", "org.gnome.terminal", "gnome-terminal-server",
        "org.gnome.console", "kgx", "konsole", "org.kde.konsole", "terminator", "tilix", "com.gexperts.tilix"]
        .contains(&class.as_str())
}

pub fn try_paste(text: &str, target: Option<FrontApp>) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    let window = target_window(target).map_err(|error| recover_text(text, error))?;
    command("wl-copy", &["--type", "text/plain;charset=utf-8"], Some(text.as_bytes()))
        .map_err(|error| format!("{error}. Recognized text: {text}"))?;
    // wl-copy exits after acquiring the selection. Reading it back verifies the data is available
    // before issuing the paste key, and catches selection replacement by another clipboard owner.
    let clipboard = command("wl-paste", &["--no-newline", "--type", "text/plain;charset=utf-8"], None)?;
    if clipboard != text.as_bytes() {
        return Err(format!("The clipboard changed before paste; its newer contents were preserved. Recognized text: {text}"));
    }
    let modifiers = if terminal_class(&window) { "CTRL SHIFT" } else { "CTRL" };
    target_window(target).map_err(|error| format!("{error}. Recognized text is on the clipboard"))?;
    ensure_modifiers_released().map_err(|error| format!("{error}. Recognized text is on the clipboard"))?;
    let target = target.ok_or("No input window was saved")?;
    // wtype assigns synthetic keycodes that GTK may interpret as physical Escape instead of V.
    // Hyprland resolves V against the seat's keyboard map and sends both states to the saved window.
    // Explicit down/up avoids inheriting send_shortcut's state from the last compositor keybind.
    let expression = format!(r#"
        local window = "address:0x{:x}"
        local down = hl.dispatch(hl.dsp.send_key_state({{ mods = "{modifiers}", key = "V", state = "down", window = window }}))
        local up = hl.dispatch(hl.dsp.send_key_state({{ mods = "{modifiers}", key = "V", state = "up", window = window }}))
        if not down.ok then error(down.error or "Paste key press failed") end
        if not up.ok then error(up.error or "Paste key release failed") end
    "#, target.address);
    let response = command("hyprctl", &["eval", &expression], None)?;
    if String::from_utf8_lossy(&response).trim() != "ok" {
        return Err(format!("Hyprland could not send paste: {}. Recognized text is on the clipboard", String::from_utf8_lossy(&response).trim()));
    }
    Ok(())
}

/// One virtual-keyboard invocation keeps deletion and replacement in order. stdin prevents option
/// interpretation and process-list disclosure of dictated text, including leading '-' characters.
pub(crate) fn replace_tail(target: Option<FrontApp>, backspaces: usize, text: &str) -> Result<(), String> {
    if backspaces == 0 && text.is_empty() {
        return Ok(());
    }
    let mut args = Vec::with_capacity(backspaces * 2 + 1);
    for _ in 0..backspaces {
        args.extend_from_slice(&["-k", "BackSpace"]);
    }
    args.push("-");
    target_window(target)?;
    ensure_modifiers_released()?;
    command("wtype", &args, Some(text.as_bytes()))?;
    Ok(())
}

/// Hyprland IPC does not expose another client's text cursor rectangle.
pub fn caret() -> Option<Rect> {
    None
}

/// Wayland has no global secure-input query. false means "not observable", not "safe to type".
/// Callers must not use this as permission to dictate into password fields.
pub fn secure_input() -> bool {
    false
}

fn installed(program: &str) -> bool {
    env::var_os("PATH").is_some_and(|path| env::split_paths(&path).any(|dir| {
        std::fs::metadata(dir.join(program)).is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }))
}

fn wayland_socket() -> bool {
    let Some(display) = env::var_os("WAYLAND_DISPLAY") else { return false };
    let path = PathBuf::from(display);
    let path = if path.is_absolute() {
        path
    } else {
        let Some(runtime) = env::var_os("XDG_RUNTIME_DIR") else { return false };
        PathBuf::from(runtime).join(path)
    };
    std::fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
}

pub mod perm {
    use super::*;

    /// Availability checks are separate from permissions. In particular, enumerating an audio
    /// source cannot prove that opening it for recording will succeed.
    pub fn capabilities() -> Value {
        let wayland = wayland_socket();
        let hyprland = wayland && installed("hyprctl") && hypr_json("version").is_ok();
        // wtype with empty stdin connects and verifies zwp_virtual_keyboard_v1 without sending keys.
        let typing = hyprland && installed("wtype") && modifier_state().is_ok()
            && command("wtype", &["-"], Some(&[])).is_ok();
        let clipboard = hyprland && installed("wl-copy") && installed("wl-paste");
        let (audio, output_volume) = audio::capabilities();
        json!({
            "wayland": wayland,
            "hyprland": hyprland,
            "clipboard": clipboard,
            "typing": typing,
            "audio": audio,
            "secureInputDetection": false,
            "focusRestore": hyprland,
            "outputVolume": output_volume,
            "caret": false,
            "globalShortcuts": false,
        })
    }

    /// Linux has no macOS-style Accessibility grant. This indicates text-input prerequisites only.
    pub fn accessibility(_prompt: bool) -> bool {
        let caps = capabilities();
        caps["typing"] == true && caps["clipboard"] == true
    }

    pub fn mic() -> MicStatus {
        MicStatus::Undetermined
    }

    pub fn request_mic() {
        eprintln!("VoiceKey: Linux microphone access is checked when recording starts; there is no global permission prompt");
    }

    pub fn open_accessibility() {
        eprintln!("VoiceKey: configure Hyprland command bindings and install wtype / wl-clipboard; Linux has no Accessibility permission panel");
    }

    pub fn open_mic() {
        match Command::new("pavucontrol").spawn() {
            Ok(mut child) => { std::thread::spawn(move || {
                match child.wait() {
                    Ok(status) if status.success() => {}
                    Ok(status) => eprintln!("VoiceKey audio settings exited with {status}"),
                    Err(error) => eprintln!("VoiceKey audio settings: {error}"),
                }
            }); }
            Err(error) => eprintln!("VoiceKey audio settings: {error}"),
        }
    }
}

/// Linux evdev keycodes. These identify settings values; no global key hook is installed.
pub mod keys {
    use crate::{HoldKey, Special, ALT, CTRL, META, SHIFT};

    pub fn modifier(code: u32) -> Option<(u8, &'static str)> {
        Some(match code {
            29 => (CTRL, "左 Ctrl"),
            97 => (CTRL, "右 Ctrl"),
            42 => (SHIFT, "左 Shift"),
            54 => (SHIFT, "右 Shift"),
            56 => (ALT, "左 Alt"),
            100 => (ALT, "右 Alt"),
            125 => (META, "左 Super"),
            126 => (META, "右 Super"),
            _ => return None,
        })
    }

    pub fn special(code: u32) -> Option<Special> {
        Some(match code {
            1 => Special::Escape,
            28 | 96 => Special::Enter,
            103 => Special::Up,
            108 => Special::Down,
            2..=10 => Special::Digit((code - 1) as u8),
            _ => return None,
        })
    }

    pub fn is_function_key(code: u32) -> bool {
        (59..=68).contains(&code) || (87..=88).contains(&code) || (183..=194).contains(&code)
    }

    pub fn special_name(code: u32) -> Option<&'static str> {
        const F: [&str; 24] = [
            "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
            "F13", "F14", "F15", "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
        ];
        let function = match code {
            59..=68 => Some(code - 59),
            87..=88 => Some(code - 87 + 10),
            183..=194 => Some(code - 183 + 12),
            _ => None,
        };
        if let Some(index) = function {
            return Some(F[index as usize]);
        }
        Some(match code {
            1 => "Esc", 14 => "Backspace", 15 => "Tab", 28 | 96 => "Enter", 57 => "Space",
            102 => "Home", 103 => "↑", 104 => "PgUp", 105 => "←", 106 => "→", 107 => "End",
            108 => "↓", 109 => "PgDn", 110 => "Insert", 111 => "Delete",
            _ => return None,
        })
    }

    pub fn hold_keys() -> &'static [HoldKey] {
        &[
            HoldKey { id: "rightCtrl", code: 97, name: "右 Ctrl" },
            HoldKey { id: "rightAlt", code: 100, name: "右 Alt" },
            HoldKey { id: "rightShift", code: 54, name: "右 Shift" },
        ]
    }
}
