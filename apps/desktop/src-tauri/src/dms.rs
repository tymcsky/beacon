//! Direct message conversations: listing, opening, closing, and allowing or
//! declining someone new. Their messages use the same commands as a
//! server's.

use beacon_net::{Dm, Node};
use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use crate::{CmdResult, activity::Activity, err, server_id};

/// A direct message conversation.
#[derive(Serialize, Clone)]
pub(crate) struct DmDto {
    id: String,
    peer_id: String,
    /// The name they last went by in anything we have from them.
    name: String,
    /// Send time of our newest message they have; ours after it are still
    /// on their way.
    delivered_ms: u64,
    /// Send time of the newest message in it, 0 if none.
    last_ms: u64,
    /// They started it and we haven't allowed their messages yet.
    request: bool,
}

impl DmDto {
    pub(crate) fn new(node: &Node, d: Dm) -> Self {
        Self {
            id: d.id.to_string(),
            peer_id: d.peer.to_string(),
            name: node.peer_name(&d.peer),
            delivered_ms: d.delivered_ms,
            last_ms: d.last_ms,
            request: !node.dm_allowed(&d.peer),
        }
    }
}

#[tauri::command]
pub fn list_dms(node: State<'_, Node>) -> CmdResult<Vec<DmDto>> {
    Ok(node
        .dms()
        .map_err(err)?
        .into_iter()
        .map(|d| DmDto::new(&node, d))
        .collect())
}

/// Opens the conversation with someone in a server with us.
#[tauri::command]
pub fn open_dm(node: State<'_, Node>, peer_id: String) -> CmdResult<DmDto> {
    let peer: beacon_core::PublicKey = peer_id.parse().map_err(err)?;
    let dm = node.open_dm(peer).map_err(err)?;
    Ok(DmDto::new(&node, dm))
}

/// Deletes a conversation from this device.
#[tauri::command]
pub fn close_dm(app: AppHandle, node: State<'_, Node>, dm_id: String) -> CmdResult<()> {
    node.close_dm(server_id(&dm_id)?).map_err(err)?;
    app.state::<Activity>().forget(&app, &dm_id);
    Ok(())
}

/// Allows messages from someone whose conversation is a request.
#[tauri::command]
pub fn allow_dm(node: State<'_, Node>, peer_id: String) -> CmdResult<()> {
    node.allow_dm(&peer_id.parse().map_err(err)?).map_err(err)
}

/// Declines someone's messages: deletes the conversation and refuses more.
#[tauri::command]
pub fn decline_dm(app: AppHandle, node: State<'_, Node>, peer_id: String) -> CmdResult<()> {
    let peer: beacon_core::PublicKey = peer_id.parse().map_err(err)?;
    node.decline_dm(&peer).map_err(err)?;
    let id = beacon_core::dm_id(&node.id(), &peer).to_string();
    app.state::<Activity>().forget(&app, &id);
    Ok(())
}
