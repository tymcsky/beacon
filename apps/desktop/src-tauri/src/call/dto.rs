//! What the UI is told about a call.

use beacon_net::{CallPeer, MediaState};
use serde::Serialize;

use super::Active;

#[derive(Serialize, Clone)]
pub struct PeerDto {
    id: String,
    name: String,
}

impl From<CallPeer> for PeerDto {
    fn from(p: CallPeer) -> Self {
        Self {
            id: p.id.to_string(),
            name: p.name,
        }
    }
}

#[derive(Serialize, Clone)]
pub struct CallPeerDto {
    id: String,
    name: String,
    state: MediaState,
    relayed: bool,
}

#[derive(Serialize, Clone)]
pub struct CallDto {
    server_id: String,
    state: MediaState,
    peers: Vec<CallPeerDto>,
    /// Microphone and speakers in use, or why audio isn't working.
    input: Option<String>,
    output: Option<String>,
    audio_error: Option<String>,
}

pub(super) fn call_dto(
    active: &Active,
    input: Option<String>,
    output: Option<String>,
    audio_error: Option<String>,
) -> CallDto {
    CallDto {
        server_id: active.call.server().to_string(),
        state: active.call.state(),
        peers: active
            .call
            .peers()
            .into_iter()
            .map(|(p, state, relayed)| CallPeerDto {
                id: p.id.to_string(),
                name: p.name,
                state,
                relayed,
            })
            .collect(),
        input,
        output,
        audio_error,
    }
}
