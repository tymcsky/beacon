//! Profile photos. Each is a checked, re-encoded JPEG in the media store,
//! shown through the `beacon-media` scheme; `profile:photo` says when one
//! changes.

use beacon_core::{BlobHash, PublicKey};
use beacon_net::Node;
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

use crate::{CmdResult, err};

/// Someone's profile photo. `hash` is `None` once removed.
#[derive(Serialize, Clone)]
pub struct AvatarDto {
    id: String,
    hash: Option<String>,
}

/// The raw body of a command that takes a picked file.
fn picked_file(request: &tauri::ipc::Request<'_>) -> CmdResult<bytes::Bytes> {
    let tauri::ipc::InvokeBody::Raw(body) = request.body() else {
        return Err("expected a binary body".into());
    };
    Ok(body.clone().into())
}

/// Sets our profile photo from a picked file (the raw body). Returns the
/// hash of the cleaned-up copy everyone will see.
#[tauri::command]
pub async fn set_avatar(
    node: State<'_, Node>,
    request: tauri::ipc::Request<'_>,
) -> CmdResult<String> {
    let h = node.set_avatar(picked_file(&request)?).await.map_err(err)?;
    Ok(h.to_string())
}

#[tauri::command]
pub async fn clear_avatar(node: State<'_, Node>) -> CmdResult<()> {
    node.clear_avatar().await.map_err(err)
}

/// Every profile photo this device has, ours included.
#[tauri::command]
pub fn avatars(node: State<'_, Node>) -> CmdResult<Vec<AvatarDto>> {
    Ok(node
        .avatars()
        .map_err(err)?
        .into_iter()
        .map(|(id, h)| AvatarDto {
            id: id.to_string(),
            hash: Some(h.to_string()),
        })
        .collect())
}

/// Tells the UI that someone's profile photo changed.
pub fn emit_avatar(app: &AppHandle, peer: PublicKey, photo: Option<BlobHash>) -> tauri::Result<()> {
    app.emit(
        "profile:photo",
        AvatarDto {
            id: peer.to_string(),
            hash: photo.map(|h| h.to_string()),
        },
    )
}
