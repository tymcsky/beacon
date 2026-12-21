//! Profile photos and server photos. Each is a checked, re-encoded JPEG in
//! the media store, shown through the `beacon-media` scheme;
//! `profile:photo` and `server:photo` say when one changes.

use beacon_core::{BlobHash, PublicKey, ServerId};
use beacon_net::Node;
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

use crate::{CmdResult, err, server_id};

/// Someone's profile photo, or a server's photo (with the server's id).
/// `hash` is `None` once removed.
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

/// Sets a server's photo from a picked file (the raw body), for the server
/// named in the `x-server-id` header. Returns the hash of our copy.
#[tauri::command]
pub async fn set_server_photo(
    node: State<'_, Node>,
    request: tauri::ipc::Request<'_>,
) -> CmdResult<String> {
    let server = request
        .headers()
        .get("x-server-id")
        .and_then(|v| v.to_str().ok())
        .ok_or("missing x-server-id header")?;
    let server = server_id(server)?;
    let h = node
        .set_server_photo(server, picked_file(&request)?)
        .await
        .map_err(err)?;
    Ok(h.to_string())
}

#[tauri::command]
pub async fn clear_server_photo(node: State<'_, Node>, server_id: String) -> CmdResult<()> {
    let id = crate::server_id(&server_id)?;
    node.clear_server_photo(id).await.map_err(err)
}

/// Every server photo this device has.
#[tauri::command]
pub async fn server_photos(node: State<'_, Node>) -> CmdResult<Vec<AvatarDto>> {
    Ok(node
        .server_photos()
        .await
        .map_err(err)?
        .into_iter()
        .map(|(id, h)| AvatarDto {
            id: id.to_string(),
            hash: Some(h.to_string()),
        })
        .collect())
}

/// Tells the UI that a server's photo changed.
pub fn emit_server_photo(
    app: &AppHandle,
    server: ServerId,
    photo: Option<BlobHash>,
) -> tauri::Result<()> {
    app.emit(
        "server:photo",
        AvatarDto {
            id: server.to_string(),
            hash: photo.map(|h| h.to_string()),
        },
    )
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
