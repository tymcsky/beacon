//! The setting for passing screenshares through a friend's PC.

use std::sync::atomic::Ordering;

use tauri::State;

use super::{CallApp, with_call};

/// Whether to pass our screenshare through the best-connected friend when
/// several watch, and to forward friends' shares, for this call and later
/// ones.
#[tauri::command]
pub fn set_share_relay(app: State<'_, CallApp>, on: bool) {
    app.share_relay.store(on, Ordering::Relaxed);
    let _ = with_call(&app, |a| a.call.set_share_relay(on));
}
