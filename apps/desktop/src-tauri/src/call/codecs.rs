//! Which video codecs the webview can decode, told to everyone in the call
//! so senders pick one we can show.

use tauri::State;

use super::{CallApp, with_call};

/// The codec families (e.g. `av01`, `hvc1`, `avc1`) the webview decodes,
/// for this call and later ones.
#[tauri::command]
pub fn set_decoders(app: State<'_, CallApp>, families: Vec<String>) {
    *app.decoders.lock().unwrap() = families.clone();
    let _ = with_call(&app, |a| a.call.set_decoders(families));
}
