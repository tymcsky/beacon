//! The in-game overlay: a small transparent window, always on top and
//! click-through, that shows who's in the call and who is talking.
//!
//! It sits over games running borderless or windowed, which is how most
//! games run today. It can't draw over exclusive fullscreen: that needs code
//! injected into the game's renderer (what Discord's overlay does), which
//! anti-cheat systems can flag, so Beacon doesn't do it.

use std::sync::Mutex;

use serde::Deserialize;
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, State, WebviewUrl, WebviewWindowBuilder,
};

use crate::{CmdResult, err};

const LABEL: &str = "overlay";
/// Logical size of the overlay window. Its page only draws what it needs,
/// the rest is transparent and click-through.
const WIDTH: f64 = 260.0;
const HEIGHT: f64 = 420.0;
/// Gap from the screen edge, in logical pixels.
const MARGIN: f64 = 16.0;

/// The last call state the main window sent, for an overlay that opens or
/// reloads later.
#[derive(Default)]
pub struct Overlay(Mutex<serde_json::Value>);

/// Which corner of the main screen the overlay sits in.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// Shows or hides the overlay.
#[tauri::command]
pub fn set_overlay(app: AppHandle, on: bool, corner: Corner) -> CmdResult<()> {
    let existing = app.get_webview_window(LABEL);
    if !on {
        if let Some(w) = existing {
            w.close().map_err(err)?;
        }
        return Ok(());
    }
    let window = match existing {
        Some(w) => w,
        None => {
            let w = WebviewWindowBuilder::new(&app, LABEL, WebviewUrl::App("overlay.html".into()))
                .title("Beacon overlay")
                .inner_size(WIDTH, HEIGHT)
                .transparent(true)
                .decorations(false)
                .shadow(false)
                .resizable(false)
                .always_on_top(true)
                .skip_taskbar(true)
                .focused(false)
                .focusable(false)
                .visible_on_all_workspaces(true)
                .on_navigation(crate::window::is_app_url)
                .build()
                .map_err(err)?;
            // Clicks go through to the game underneath.
            w.set_ignore_cursor_events(true).map_err(err)?;
            w
        }
    };
    place(&window, corner).map_err(err)
}

/// Closes the overlay, if it's open.
pub fn close(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(LABEL) {
        let _ = w.close();
    }
}

fn place(window: &tauri::WebviewWindow, corner: Corner) -> tauri::Result<()> {
    let Some(monitor) = window.primary_monitor()? else {
        return Ok(());
    };
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let (w, h) = ((WIDTH * scale) as i32, (HEIGHT * scale) as i32);
    let m = (MARGIN * scale) as i32;
    let (left, top) = (area.position.x, area.position.y);
    let (right, bottom) = (left + area.size.width as i32, top + area.size.height as i32);
    let x = match corner {
        Corner::TopLeft | Corner::BottomLeft => left + m,
        Corner::TopRight | Corner::BottomRight => right - w - m,
    };
    let y = match corner {
        Corner::TopLeft | Corner::TopRight => top + m,
        Corner::BottomLeft | Corner::BottomRight => bottom - h - m,
    };
    window.set_position(PhysicalPosition::new(x, y))
}

/// The main window's view of the call: who's in it, who is talking, who is
/// muted, and the corner (so the list grows away from the screen edge).
#[tauri::command]
pub fn overlay_update(
    app: AppHandle,
    overlay: State<'_, Overlay>,
    state: serde_json::Value,
) -> CmdResult<()> {
    *overlay.0.lock().unwrap() = state.clone();
    if app.get_webview_window(LABEL).is_some() {
        app.emit_to(LABEL, "overlay:state", state).map_err(err)?;
    }
    Ok(())
}

/// For the overlay page when it loads.
#[tauri::command]
pub fn overlay_state(overlay: State<'_, Overlay>) -> serde_json::Value {
    overlay.0.lock().unwrap().clone()
}
