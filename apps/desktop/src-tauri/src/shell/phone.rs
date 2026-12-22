//! Beacon on an Android phone.
//!
//! What needs Android itself goes through `PhonePlugin.kt` (in
//! `gen/android`): asking for the microphone, keeping a call going with the
//! screen off, saving files where people find them, and restarting.

use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use serde::{Deserialize, Serialize};
use tauri::{
    AppHandle, Manager, RunEvent, Window, WindowEvent, Wry,
    plugin::{Builder as PluginBuilder, PluginHandle},
};
use tauri_plugin_notification::NotificationExt;

/// The Kotlin half. Managed by Tauri.
struct Phone(PluginHandle<Wry>);

/// Whether Beacon is what the phone shows.
static IN_FRONT: AtomicBool = AtomicBool::new(true);

#[derive(Serialize)]
struct SaveArgs<'a> {
    name: &'a str,
    text: &'a str,
}

#[derive(Deserialize)]
struct Text {
    value: String,
}

/// Plugins only phones have.
pub fn plugins(builder: tauri::Builder<Wry>) -> tauri::Builder<Wry> {
    builder.plugin(
        PluginBuilder::<Wry, ()>::new("phone")
            .setup(|app, api| {
                let handle = api.register_android_plugin("app.beacon.desktop", "PhonePlugin")?;
                app.manage(Phone(handle));
                Ok(())
            })
            .build(),
    )
}

/// Starts what runs beside the window.
pub fn setup(app: &AppHandle) {
    let app = app.clone();
    // Waits for an answer, so not here.
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(e) = app.notification().request_permission() {
            tracing::warn!("could not ask to show notifications: {e}");
        }
    });
}

pub fn on_window_event(_window: &Window, event: &WindowEvent) {
    if let WindowEvent::Focused(focused) = event {
        IN_FRONT.store(*focused, Ordering::Relaxed);
    }
}

pub fn on_run_event(_app: &AppHandle, _event: &RunEvent) {}

/// True while Beacon is on the screen.
pub fn in_front(_app: &AppHandle) -> bool {
    IN_FRONT.load(Ordering::Relaxed)
}

/// The notification itself is all a phone shows.
pub fn ask_for_attention(_app: &AppHandle) {}

/// Android puts a dot on the icon by itself while a notification is up.
pub fn set_badge(_app: &AppHandle, _total: u32) {}

/// Asks for the microphone, the first time, before a call opens it. Without
/// it you can still join and listen.
pub async fn prepare_call(app: &AppHandle) {
    let asked = app
        .state::<Phone>()
        .0
        .run_mobile_plugin_async::<()>("askForMicrophone", ())
        .await;
    if let Err(e) = asked {
        tracing::warn!("could not ask for the microphone: {e}");
    }
}

/// Keeps the app running, with the screen off or another app open, for as
/// long as a call lasts.
pub fn set_in_call(app: &AppHandle, in_call: bool) {
    let command = if in_call { "startCall" } else { "endCall" };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let done = app
            .state::<Phone>()
            .0
            .run_mobile_plugin_async::<()>(command, ())
            .await;
        if let Err(e) = done {
            tracing::warn!("{command} failed: {e}");
        }
    });
}

/// Starts Beacon over, e.g. as another account.
pub fn restart(app: &AppHandle) -> ! {
    let asked = app
        .state::<Phone>()
        .0
        .run_mobile_plugin::<()>("restart", ());
    if let Err(e) = asked {
        tracing::error!("could not restart: {e}");
    }
    std::process::exit(0)
}

/// What this phone is called.
pub fn device_name(app: &AppHandle) -> String {
    app.state::<Phone>()
        .0
        .run_mobile_plugin::<Text>("deviceName", ())
        .map(|t| t.value)
        .unwrap_or_else(|_| "Android phone".into())
}

/// Saves a file to the Downloads folder and returns where.
pub fn save_download(app: &AppHandle, name: &str, text: &str) -> anyhow::Result<PathBuf> {
    let saved = app
        .state::<Phone>()
        .0
        .run_mobile_plugin::<Text>("saveDownload", SaveArgs { name, text })?;
    Ok(saved.value.into())
}
