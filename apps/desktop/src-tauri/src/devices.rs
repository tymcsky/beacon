//! The account's devices (Settings > App & updates > Your devices), and
//! removing one; see [`beacon_net::account`].

use beacon_net::Node;
use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use crate::{CmdResult, call, err, shell};

#[derive(Serialize, Clone)]
pub struct DeviceDto {
    id: String,
    /// Empty when it runs a version that doesn't say.
    name: String,
    /// The one in use.
    this: bool,
    /// When this device last met it, if it has.
    seen_ms: Option<u64>,
    /// Removed, but not online since to hear it.
    leaving: bool,
}

#[tauri::command]
pub fn our_devices(node: State<'_, Node>) -> CmdResult<Vec<DeviceDto>> {
    let devices = node.our_devices().map_err(err)?;
    Ok(devices
        .into_iter()
        .map(|d| DeviceDto {
            id: d.id.to_string(),
            name: d.name,
            this: d.this,
            seen_ms: d.seen_ms,
            leaving: d.leaving,
        })
        .collect())
}

#[tauri::command]
pub fn remove_device(node: State<'_, Node>, device_id: String) -> CmdResult<()> {
    node.remove_device(device_id.parse().map_err(err)?)
        .map_err(err)
}

/// Tells the account's other devices what this one is called.
pub fn announce(app: &AppHandle, node: &Node) {
    let (app, node) = (app.clone(), node.clone());
    // A phone has to ask Android, which answers later.
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(e) = node.name_device(&shell::device_name(&app)) {
            tracing::warn!("could not name this device: {e:#}");
        }
    });
}

/// This device was removed from the account: restarts, which erases what it
/// had.
pub fn sign_out(app: &AppHandle, node: &Node) {
    tracing::warn!("removed from the account, restarting");
    app.state::<call::CallApp>().inner().leave();
    let (app, node) = (app.clone(), node.clone());
    tauri::async_runtime::spawn(async move {
        let _ = node.shutdown().await;
        shell::restart(&app);
    });
}
