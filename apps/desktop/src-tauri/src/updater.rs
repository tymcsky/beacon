//! Automatic updates from GitHub Releases.
//!
//! The release workflow signs each installer and uploads `latest.json` to the
//! release. Beacon checks it shortly after starting and every few hours,
//! downloads a newer version in the background, checks its signature against
//! the public key built into the app, and then tells the UI with an
//! `update:ready` event. The update is installed when the person clicks
//! Restart (or on Windows, when the installer takes over and reopens Beacon).
//!
//! Builds without an updater public key (local and debug builds) never check.

use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::{CmdResult, err};

/// First check after start, to keep startup quick.
const FIRST_CHECK: Duration = Duration::from_secs(10);
/// Time between checks while no update is waiting.
const RECHECK: Duration = Duration::from_secs(3 * 60 * 60);

#[derive(Serialize, Clone)]
pub struct UpdateDto {
    version: String,
    notes: Option<String>,
}

/// What the background checker is doing.
#[derive(Default)]
enum Status {
    #[default]
    Idle,
    Checking,
    /// Downloaded and verified, waiting for a restart.
    Ready(Box<Update>, Vec<u8>),
}

#[derive(Default)]
pub struct Updates {
    status: Mutex<Status>,
    /// Serializes checks, so the timer and the Settings button don't race.
    check: tokio::sync::Mutex<()>,
}

/// True when this build has a public key to check updates against.
fn enabled(app: &AppHandle) -> bool {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|u| u.get("pubkey"))
        .and_then(|k| k.as_str())
        .is_some_and(|k| !k.trim().is_empty())
}

/// Starts the background checker.
pub fn spawn(app: AppHandle) {
    app.manage(Updates::default());
    if !enabled(&app) {
        tracing::info!("updates are off in this build (no updater public key)");
        return;
    }
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            match check(&app).await {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(e) => tracing::warn!("update check failed: {e}"),
            }
            tokio::time::sleep(RECHECK).await;
        }
    });
}

/// Checks for a newer version and, if there is one, downloads it.
/// Returns the waiting update, if any.
async fn check(app: &AppHandle) -> anyhow::Result<Option<UpdateDto>> {
    let updates = app.state::<Updates>();
    let _one = updates.check.lock().await;
    if let Status::Ready(update, _) = &*updates.status.lock().unwrap() {
        return Ok(Some(dto(update)));
    }
    *updates.status.lock().unwrap() = Status::Checking;
    let result = fetch(app).await;
    let mut status = updates.status.lock().unwrap();
    match result {
        Ok(Some((update, bytes))) => {
            let ready = dto(&update);
            tracing::info!(version = %ready.version, "update downloaded");
            *status = Status::Ready(Box::new(update), bytes);
            if let Err(e) = app.emit("update:ready", ready.clone()) {
                tracing::warn!("could not emit event: {e}");
            }
            Ok(Some(ready))
        }
        Ok(None) => {
            *status = Status::Idle;
            Ok(None)
        }
        Err(e) => {
            *status = Status::Idle;
            Err(e)
        }
    }
}

async fn fetch(app: &AppHandle) -> anyhow::Result<Option<(Update, Vec<u8>)>> {
    let Some(update) = app.updater()?.check().await? else {
        return Ok(None);
    };
    tracing::info!(
        from = %update.current_version,
        to = %update.version,
        "update found, downloading"
    );
    let bytes = update.download(|_, _| {}, || {}).await?;
    Ok(Some((update, bytes)))
}

fn dto(update: &Update) -> UpdateDto {
    UpdateDto {
        version: update.version.clone(),
        notes: update.body.clone(),
    }
}

/// The update waiting for a restart, if any. The UI asks on start in case it
/// missed `update:ready`.
#[tauri::command]
pub fn update_ready(updates: State<'_, Updates>) -> Option<UpdateDto> {
    match &*updates.status.lock().unwrap() {
        Status::Ready(update, _) => Some(dto(update)),
        _ => None,
    }
}

/// Checks now (from Settings). Returns the update that is ready, if any.
#[tauri::command]
pub async fn check_for_update(app: AppHandle) -> CmdResult<Option<UpdateDto>> {
    if !enabled(&app) {
        return Err("Updates are off in this build.".into());
    }
    check(&app).await.map_err(err)
}

/// Installs the downloaded update and restarts Beacon.
#[tauri::command]
pub fn install_update(app: AppHandle, updates: State<'_, Updates>) -> CmdResult<()> {
    let status = std::mem::take(&mut *updates.status.lock().unwrap());
    let Status::Ready(update, bytes) = status else {
        return Err("No update is ready yet.".into());
    };
    tracing::info!(version = %update.version, "installing update");
    // On Windows this starts the installer and exits; it reopens Beacon.
    update.install(bytes).map_err(err)?;
    app.restart()
}
