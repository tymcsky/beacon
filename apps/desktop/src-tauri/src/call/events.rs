//! Call events from the node, forwarded to the UI (and to the audio engine,
//! for the ones it needs).

use beacon_core::{PublicKey, ServerId};
use beacon_net::{CallEvent, LinkQuality, MediaState};
use serde::Serialize;
use tauri::{AppHandle, Emitter};

use super::{CallApp, Ordering, PeerDto, rendition_name, track_name};

#[derive(Serialize, Clone)]
struct PresenceDto {
    server_id: String,
    peers: Vec<PeerDto>,
}

#[derive(Serialize, Clone)]
struct PeerEventDto {
    peer_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<MediaState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    relayed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rtt_ms: Option<u32>,
}

impl PeerEventDto {
    fn new(peer: PublicKey) -> Self {
        Self {
            peer_id: peer.to_string(),
            name: None,
            state: None,
            relayed: None,
            rtt_ms: None,
        }
    }
}

#[derive(Serialize, Clone)]
struct QualityEventDto {
    peer_id: String,
    #[serde(flatten)]
    quality: LinkQuality,
}

#[derive(Serialize, Clone)]
struct TrackEventDto {
    track: &'static str,
    rendition: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    bps: Option<u32>,
}

/// Forwards a call event to the UI.
pub fn emit_event(handle: &AppHandle, app: &CallApp, event: CallEvent) -> tauri::Result<()> {
    match event {
        CallEvent::Presence { server, peers } => handle.emit(
            "call:presence",
            PresenceDto {
                server_id: server.to_string(),
                peers: peers.into_iter().map(Into::into).collect(),
            },
        ),
        CallEvent::PeerJoined { peer, name } => handle.emit(
            "call:peer-joined",
            PeerEventDto {
                name: Some(name),
                ..PeerEventDto::new(peer)
            },
        ),
        CallEvent::PeerLeft { peer } => {
            if let Some(active) = app.active.lock().unwrap().as_ref()
                && let Some(engine) = active.engine()
            {
                engine.remove_peer(&peer);
            }
            handle.emit("call:peer-left", PeerEventDto::new(peer))
        }
        CallEvent::PeerState { peer, state } => handle.emit(
            "call:peer-state",
            PeerEventDto {
                state: Some(state),
                ..PeerEventDto::new(peer)
            },
        ),
        CallEvent::PeerLink {
            peer,
            relayed,
            rtt_ms,
        } => handle.emit(
            "call:peer-link",
            PeerEventDto {
                relayed: Some(relayed),
                rtt_ms: Some(rtt_ms),
                ..PeerEventDto::new(peer)
            },
        ),
        CallEvent::PeerQuality { peer, quality } => handle.emit(
            "call:peer-quality",
            QualityEventDto {
                peer_id: peer.to_string(),
                quality,
            },
        ),
        CallEvent::KeyframeNeeded { track, rendition } => handle.emit(
            "call:keyframe",
            TrackEventDto {
                track: track_name(track),
                rendition: rendition_name(rendition),
                bps: None,
            },
        ),
        CallEvent::Bitrate {
            track,
            rendition,
            bps,
        } => handle.emit(
            "call:bitrate",
            TrackEventDto {
                track: track_name(track),
                rendition: rendition_name(rendition),
                bps: Some(bps),
            },
        ),
        CallEvent::AudioLoss { percent } => {
            app.audio_loss
                .store(percent.saturating_add(1), Ordering::Relaxed);
            if let Some(active) = app.active.lock().unwrap().as_ref()
                && let Some(engine) = active.engine()
            {
                engine.set_expected_loss(percent);
            }
            tracing::info!(percent, "voice FEC tuned for listeners' loss");
            Ok(())
        }
        CallEvent::Sound { peer, sound } => {
            super::soundboard::on_remote_sound(handle, app, peer, sound);
            Ok(())
        }
        CallEvent::Decoders { families } => handle.emit("call:decoders", families),
        CallEvent::Ended { server } => {
            app.drop_call(server);
            handle.emit("call:ended", server.to_string())
        }
        CallEvent::Moved { server } => {
            app.drop_call(server);
            handle.emit("call:moved", server.to_string())
        }
    }
}

impl CallApp {
    /// Stops our side of a call the node already ended.
    fn drop_call(&self, server: ServerId) {
        let mut active = self.active.lock().unwrap();
        if active.as_ref().is_some_and(|a| a.call.server() == server) {
            active.take();
        }
    }
}
