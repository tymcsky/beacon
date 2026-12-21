//! Everyone from our servers, for the "New message" picker.

use serde::Serialize;
use tauri::State;

use beacon_net::Node;

use crate::{CmdResult, StatusDto, err};

#[derive(Serialize, Clone)]
pub(crate) struct PersonDto {
    id: String,
    name: String,
    /// Names of the servers we share with them.
    servers: Vec<String>,
    /// `None` while they're offline.
    status: Option<StatusDto>,
}

/// Everyone in a server with us, online first.
#[tauri::command]
pub(crate) fn people(node: State<'_, Node>) -> CmdResult<Vec<PersonDto>> {
    let names: std::collections::HashMap<_, _> = node
        .servers()
        .map_err(err)?
        .into_iter()
        .map(|s| {
            let name = beacon_core::display_safe(&s.name, beacon_net::MAX_SERVER_NAME_CHARS);
            (s.id, name)
        })
        .collect();
    Ok(node
        .people()
        .map_err(err)?
        .into_iter()
        .map(|p| PersonDto {
            id: p.id.to_string(),
            name: p.name,
            servers: p
                .servers
                .iter()
                .filter_map(|s| names.get(s).cloned())
                .collect(),
            status: p.status.map(|s| StatusDto::new(p.id, s)),
        })
        .collect())
}
