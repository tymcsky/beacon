//! Beacon on a computer: it lives in the tray, updates itself and can show
//! an overlay over games.

use std::path::PathBuf;

use anyhow::Context;
use tauri::{AppHandle, Manager, RunEvent, Window, WindowEvent, Wry};

use crate::{overlay, tray, updater};

/// Plugins only computers have.
pub fn plugins(mut builder: tauri::Builder<Wry>) -> tauri::Builder<Wry> {
    // First, so a second launch hands over before doing anything else. A
    // copy run with its own BEACON_DB (for testing) is let through.
    if std::env::var_os("BEACON_DB").is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            tray::show(app);
        }));
    }
    builder.plugin(tauri_plugin_updater::Builder::new().build())
}

/// Starts what runs beside the window.
pub fn setup(app: &AppHandle) {
    app.manage(overlay::Overlay::default());
    updater::spawn(app.clone());
    // Without a tray (e.g. a Linux desktop with none), closing the window
    // quits as before.
    if let Err(e) = tray::setup(app) {
        tracing::warn!("no tray icon: {e}");
    }
}

pub fn on_window_event(window: &Window, event: &WindowEvent) {
    // Closing the window keeps Beacon, and any call, running in the tray.
    // Quit is in the tray menu.
    if let WindowEvent::CloseRequested { api, .. } = event
        && window.label() == "main"
        && tray::close_to_tray(window.app_handle())
    {
        api.prevent_close();
        tray::hide(window.app_handle());
    }
}

pub fn on_run_event(app: &AppHandle, event: &RunEvent) {
    // The overlay alone mustn't keep Beacon running once the main window
    // closes.
    if let RunEvent::WindowEvent {
        label,
        event: WindowEvent::Destroyed,
        ..
    } = event
        && label == "main"
    {
        overlay::close(app);
    }
    // macOS: clicking the Dock icon brings a hidden window back.
    #[cfg(target_os = "macos")]
    if let RunEvent::Reopen { .. } = event {
        tray::show(app);
    }
}

/// True when Beacon's window is in front and not minimized.
pub fn in_front(app: &AppHandle) -> bool {
    app.get_webview_window("main").is_some_and(|w| {
        w.is_visible().unwrap_or(true)
            && w.is_focused().unwrap_or(false)
            && !w.is_minimized().unwrap_or(false)
    })
}

/// Flashes the taskbar button, or bounces the Dock icon.
pub fn ask_for_attention(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.request_user_attention(Some(tauri::UserAttentionType::Informational));
    }
}

/// Shows the number of unread mentions on the taskbar or dock icon.
pub fn set_badge(app: &AppHandle, total: u32) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    #[cfg(windows)]
    let result = window.set_overlay_icon((total > 0).then(badge_icon));
    #[cfg(not(windows))]
    let result = window.set_badge_count((total > 0).then_some(total as i64));
    if let Err(e) = result {
        tracing::debug!("could not set the badge: {e}");
    }
}

/// A red dot for the Windows taskbar button.
#[cfg(windows)]
fn badge_icon() -> tauri::image::Image<'static> {
    const SIZE: u32 = 32;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    let c = (SIZE as f32 - 1.0) / 2.0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            // Antialiased edge, with a thin white ring so it reads on any
            // taskbar color.
            let alpha = (c + 0.5 - d).clamp(0.0, 1.0);
            let ring = d > c - 2.5;
            let (r, g, b) = if ring { (255, 255, 255) } else { (237, 66, 69) };
            rgba.extend_from_slice(&[r, g, b, (alpha * 255.0) as u8]);
        }
    }
    tauri::image::Image::new_owned(rgba, SIZE, SIZE)
}

/// Computers ask for the microphone by themselves.
pub async fn prepare_call(_app: &AppHandle) {}

/// Updates the tray for joining or leaving a call.
pub fn set_in_call(app: &AppHandle, in_call: bool) {
    tray::set_in_call(app, in_call);
}

/// Starts Beacon over, e.g. as another account.
pub fn restart(app: &AppHandle) -> ! {
    app.restart()
}

/// What this computer is called.
pub fn device_name(_app: &AppHandle) -> String {
    sysinfo::System::host_name()
        .or_else(|_| sysinfo::System::name())
        .unwrap_or_default()
}

/// Saves a file to the Downloads folder (or the app's data folder when there
/// is none), without replacing another, and returns where.
pub fn save_download(app: &AppHandle, name: &str, text: &str) -> anyhow::Result<PathBuf> {
    let dir = app
        .path()
        .download_dir()
        .or_else(|_| app.path().app_data_dir())?;
    std::fs::create_dir_all(&dir).context("creating the folder")?;
    let path = unused(dir.join(name));
    std::fs::write(&path, text).context("writing the file")?;
    Ok(path)
}

/// `path`, or `path (2)`, `path (3)`... if it exists.
fn unused(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    (2..)
        .map(|n| path.with_file_name(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .expect("some number is free")
}
