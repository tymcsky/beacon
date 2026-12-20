//! The tray icon (Windows' "hidden icons" by the clock), which keeps Beacon
//! running after its window is closed, so a call carries on while you game.
//!
//! Closing the window only hides it, unless Settings says otherwise. Beacon
//! quits from the tray menu, or from the window when closing to the tray is
//! turned off.

use std::sync::Mutex;

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Wry};

use crate::activity::Activity;

const ID: &str = "main";
/// Set once the "still running" notification has been shown, so it shows
/// only the first time the window closes to the tray.
const HINT_KEY: &str = "tray_hint_shown";

/// The menu items whose text or state changes with the call.
pub struct Tray {
    leave: MenuItem<Wry>,
    hinted: Mutex<bool>,
}

pub fn setup(app: &AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open Beacon", true, None::<&str>)?;
    let leave = MenuItem::with_id(app, "leave", "Leave call", false, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Beacon", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[&open, &leave, &PredefinedMenuItem::separator(app)?, &quit],
    )?;
    let mut tray = TrayIconBuilder::with_id(ID)
        .tooltip("Beacon")
        .menu(&menu)
        // Left click opens the window; right click shows the menu.
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show(app),
            "leave" => {
                // The page stops cameras and shares, then leaves.
                let _ = app.emit_to("main", "tray:leave-call", ());
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => show(tray.app_handle()),
            _ => {}
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    let hinted = app
        .try_state::<beacon_net::Node>()
        .and_then(|n| n.setting(HINT_KEY).ok().flatten())
        .is_some();
    app.manage(Tray {
        leave,
        hinted: Mutex::new(hinted),
    });
    Ok(())
}

/// Brings the main window back, from the tray or a second launch.
pub fn show(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Whether closing the window should hide it rather than quit.
pub fn close_to_tray(app: &AppHandle) -> bool {
    app.try_state::<Tray>().is_some()
        && app
            .try_state::<Activity>()
            .is_none_or(|a| a.prefs().close_to_tray)
}

/// Hides the main window to the tray. The first time, a notification says
/// where Beacon went.
pub fn hide(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
    let Some(tray) = app.try_state::<Tray>() else {
        return;
    };
    let first = !std::mem::replace(&mut *tray.hinted.lock().unwrap(), true);
    if !first {
        return;
    }
    if let Some(node) = app.try_state::<beacon_net::Node>()
        && let Err(e) = node.set_setting(HINT_KEY, b"1")
    {
        tracing::warn!("could not save the tray hint: {e:#}");
    }
    use tauri_plugin_notification::NotificationExt;
    let in_call = tray.leave.is_enabled().unwrap_or(false);
    let body = if in_call {
        "You're still in the call. Open Beacon or quit it from the tray icon by the clock."
    } else {
        "Beacon keeps running so friends can reach you. Open it or quit it from the tray icon by the clock."
    };
    if let Err(e) = app
        .notification()
        .builder()
        .title("Beacon is still running")
        .body(body)
        .show()
    {
        tracing::warn!("could not show the tray hint: {e}");
    }
}

/// Updates the tray for joining or leaving a call.
pub fn set_in_call(app: &AppHandle, in_call: bool) {
    if let Some(tray) = app.try_state::<Tray>() {
        let _ = tray.leave.set_enabled(in_call);
    }
    if let Some(icon) = app.tray_by_id(ID) {
        let tip = if in_call {
            "Beacon · in a call"
        } else {
            "Beacon"
        };
        let _ = icon.set_tooltip(Some(tip));
    }
}
