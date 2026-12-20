//! Push-to-talk and key-click detection.
//!
//! On Windows a small thread polls the keyboard and mouse state every 5 ms
//! with `GetAsyncKeyState`, so the push-to-talk key works while a game has
//! focus. Polling, unlike a registered hotkey, never swallows the key: the
//! game still sees it, and key releases are seen too. It also notices any
//! other key going down, so the audio engine can keep key clicks off the
//! call. Elsewhere, keys are only seen while Beacon's window has focus,
//! through [`ptt_local_key`].

use std::sync::{Arc, Mutex};

use serde::Deserialize;
use tauri::{AppHandle, State};

use crate::call::CallApp;

/// The user's push-to-talk settings.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PttConfig {
    pub enabled: bool,
    /// A `KeyboardEvent.code` ("KeyV", "CapsLock", "F13") or "Mouse3",
    /// "Mouse4", "Mouse5".
    pub key: Option<String>,
    pub release_ms: u32,
    /// Keep key clicks off the call in voice-activity mode.
    pub suppress_typing: bool,
}

#[derive(Default, Clone)]
pub struct Ptt(pub Arc<Mutex<PttConfig>>);

impl Ptt {
    pub fn config(&self) -> PttConfig {
        self.0.lock().unwrap().clone()
    }
}

/// Applies the settings to a (new) audio engine.
pub fn apply(engine: &beacon_media::AudioEngine, config: &PttConfig) {
    engine.set_push_to_talk(config.enabled && config.key.is_some());
    engine.set_ptt_release_delay(config.release_ms);
    if !config.enabled {
        engine.set_ptt_pressed(false);
    }
}

#[tauri::command]
pub fn set_push_to_talk(app: State<'_, CallApp>, config: PttConfig) {
    tracing::info!(?config, "push-to-talk settings");
    *app.ptt.0.lock().unwrap() = config.clone();
    if let Some(engine) = app.engine() {
        apply(&engine, &config);
    }
}

/// A key or mouse button went down or up while Beacon's window had focus.
/// On Windows the global poller sees these already, so this does nothing.
#[tauri::command]
pub fn ptt_local_key(app: State<'_, CallApp>, code: String, down: bool) {
    if cfg!(windows) {
        return;
    }
    let config = app.ptt.config();
    let Some(engine) = app.engine() else { return };
    if config.enabled && config.key.as_deref() == Some(code.as_str()) {
        engine.set_ptt_pressed(down);
    } else if down && config.suppress_typing && is_typing_key(&code) {
        engine.note_typing();
    }
}

fn is_typing_key(code: &str) -> bool {
    code.starts_with("Key")
        || code.starts_with("Digit")
        || matches!(
            code,
            "Space"
                | "Enter"
                | "Backspace"
                | "Minus"
                | "Equal"
                | "BracketLeft"
                | "BracketRight"
                | "Backslash"
                | "Semicolon"
                | "Quote"
                | "Comma"
                | "Period"
                | "Slash"
                | "Backquote"
        )
}

/// Starts watching the keyboard (Windows only).
pub fn spawn(app: AppHandle) {
    #[cfg(windows)]
    {
        std::thread::Builder::new()
            .name("beacon-ptt".into())
            .spawn(move || windows_poll::run(app))
            .expect("spawn push-to-talk thread");
    }
    #[cfg(not(windows))]
    let _ = app;
}

/// The Windows virtual-key code for a `KeyboardEvent.code` or mouse button.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn virtual_key(code: &str) -> Option<u16> {
    if let Some(c) = code.strip_prefix("Key")
        && c.len() == 1
        && c.as_bytes()[0].is_ascii_uppercase()
    {
        return Some(c.as_bytes()[0] as u16);
    }
    if let Some(d) = code.strip_prefix("Digit")
        && d.len() == 1
        && d.as_bytes()[0].is_ascii_digit()
    {
        return Some(d.as_bytes()[0] as u16);
    }
    if let Some(d) = code.strip_prefix("Numpad")
        && d.len() == 1
        && d.as_bytes()[0].is_ascii_digit()
    {
        return Some(0x60 + (d.as_bytes()[0] - b'0') as u16);
    }
    if let Some(n) = code.strip_prefix('F').and_then(|n| n.parse::<u16>().ok())
        && (1..=24).contains(&n)
    {
        return Some(0x6F + n);
    }
    Some(match code {
        "Mouse3" => 0x04,
        "Mouse4" => 0x05,
        "Mouse5" => 0x06,
        "Backspace" => 0x08,
        "Tab" => 0x09,
        "Enter" => 0x0D,
        "Pause" => 0x13,
        "CapsLock" => 0x14,
        "Space" => 0x20,
        "PageUp" => 0x21,
        "PageDown" => 0x22,
        "End" => 0x23,
        "Home" => 0x24,
        "ArrowLeft" => 0x25,
        "ArrowUp" => 0x26,
        "ArrowRight" => 0x27,
        "ArrowDown" => 0x28,
        "Insert" => 0x2D,
        "Delete" => 0x2E,
        "NumpadMultiply" => 0x6A,
        "NumpadAdd" => 0x6B,
        "NumpadSubtract" => 0x6D,
        "NumpadDecimal" => 0x6E,
        "NumpadDivide" => 0x6F,
        "ScrollLock" => 0x91,
        "ShiftLeft" => 0xA0,
        "ShiftRight" => 0xA1,
        "ControlLeft" => 0xA2,
        "ControlRight" => 0xA3,
        "AltLeft" => 0xA4,
        "AltRight" => 0xA5,
        "Semicolon" => 0xBA,
        "Equal" => 0xBB,
        "Comma" => 0xBC,
        "Minus" => 0xBD,
        "Period" => 0xBE,
        "Slash" => 0xBF,
        "Backquote" => 0xC0,
        "BracketLeft" => 0xDB,
        "Backslash" => 0xDC,
        "BracketRight" => 0xDD,
        "Quote" => 0xDE,
        "IntlBackslash" => 0xE2,
        _ => return None,
    })
}

#[cfg(windows)]
mod windows_poll {
    use std::time::{Duration, Instant};

    use tauri::{AppHandle, Manager};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    use super::virtual_key;
    use crate::call::CallApp;

    /// Keys whose clicks count as typing: letters, digits, space, enter,
    /// backspace and punctuation.
    const TYPING: &[u16] = &[
        0x08, 0x0D, 0x20, 0xBA, 0xBB, 0xBC, 0xBD, 0xBE, 0xBF, 0xC0, 0xDB, 0xDC, 0xDD, 0xDE,
    ];

    fn down(vk: u16) -> bool {
        // The high bit is "down now".
        unsafe { GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0 }
    }

    pub fn run(app: AppHandle) {
        let typing: Vec<u16> = (0x30..=0x39)
            .chain(0x41..=0x5A)
            .chain(TYPING.iter().copied())
            .collect();
        let mut was_down = vec![false; typing.len()];
        let mut ptt_was = false;
        let mut last_typing_scan = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(5));
            let call_app = app.state::<CallApp>();
            let config = call_app.ptt.config();
            let Some(engine) = call_app.engine() else {
                ptt_was = false;
                continue;
            };
            let ptt_vk = config.key.as_deref().and_then(virtual_key);
            if config.enabled
                && let Some(vk) = ptt_vk
            {
                let now = down(vk);
                if now != ptt_was {
                    engine.set_ptt_pressed(now);
                    ptt_was = now;
                }
            }
            // Key clicks: a key newly down, every 10 ms.
            if config.suppress_typing && last_typing_scan.elapsed() >= Duration::from_millis(10) {
                last_typing_scan = Instant::now();
                let mut typed = false;
                for (i, &vk) in typing.iter().enumerate() {
                    let now = down(vk);
                    if now && !was_down[i] && Some(vk) != ptt_vk {
                        typed = true;
                    }
                    was_down[i] = now;
                }
                if typed {
                    engine.note_typing();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_keys_and_mouse_buttons() {
        assert_eq!(virtual_key("KeyV"), Some(0x56));
        assert_eq!(virtual_key("Digit0"), Some(0x30));
        assert_eq!(virtual_key("F1"), Some(0x70));
        assert_eq!(virtual_key("F13"), Some(0x7C));
        assert_eq!(virtual_key("Numpad5"), Some(0x65));
        assert_eq!(virtual_key("CapsLock"), Some(0x14));
        assert_eq!(virtual_key("Mouse4"), Some(0x05));
        assert_eq!(virtual_key("Backquote"), Some(0xC0));
        assert_eq!(virtual_key("Keyv"), None);
        assert_eq!(virtual_key("F25"), None);
        assert_eq!(virtual_key("Nope"), None);
    }
}
