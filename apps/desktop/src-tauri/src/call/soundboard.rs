//! Soundboard commands: adding and removing sounds, and playing them in the
//! call.
//!
//! The webview decodes a picked audio file (any format it can play) to
//! 48 kHz mono samples and sends them here; `beacon_media::clip` trims,
//! levels and encodes them. Clips are decoded once and kept, so a sound
//! plays the moment someone presses it. Sounds play through the audio
//! engine's mixer, never the webview, so echo cancellation hears them like
//! the rest of the call.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use beacon_core::{PublicKey, Sound, SoundId};
use beacon_media::clip::{decode_clip, encode_clip};
use beacon_net::Node;
use serde::Serialize;
use tauri::{
    AppHandle, Emitter, Manager, State,
    async_runtime::JoinHandle,
    ipc::{InvokeBody, Request},
};

use super::CallApp;
use crate::{CmdResult, err, server_id};

/// Longest picked sound accepted before trimming: room for silence around
/// a short clip, while keeping what crosses IPC bounded.
const MAX_PICKED_SECONDS: usize = 30;
/// A sound someone else played that takes longer than this to fetch is
/// skipped: by then it would land out of place.
const STALE_AFTER: Duration = Duration::from_secs(2);
/// Decoded clips kept at once. A board holds at most `MAX_SOUNDS`, so this
/// fits the current server's and a little more.
const MAX_CACHED: usize = 64;

/// Soundboard state on this device.
pub struct Soundboard {
    /// Volume of every sound, 0.0 (muted) to 2.0.
    volume: Mutex<f32>,
    /// Decoded clips, by sound.
    clips: Mutex<HashMap<SoundId, Arc<[f32]>>>,
    /// Fetches running now: the board's clips and any sound played before
    /// its clip arrived. Stopped when another server's board is fetched.
    fetches: Mutex<Vec<JoinHandle<()>>>,
}

impl Default for Soundboard {
    fn default() -> Self {
        Soundboard {
            volume: Mutex::new(1.0),
            clips: Mutex::new(HashMap::new()),
            fetches: Mutex::new(Vec::new()),
        }
    }
}

impl Soundboard {
    fn cached(&self, id: SoundId) -> Option<Arc<[f32]>> {
        self.clips.lock().unwrap().get(&id).cloned()
    }

    fn keep(&self, id: SoundId, pcm: Arc<[f32]>) {
        let mut clips = self.clips.lock().unwrap();
        if clips.len() >= MAX_CACHED && !clips.contains_key(&id) {
            clips.clear();
        }
        clips.insert(id, pcm);
    }

    fn track(&self, task: JoinHandle<()>) {
        let mut fetches = self.fetches.lock().unwrap();
        fetches.retain(|t| !t.inner().is_finished());
        fetches.push(task);
    }

    fn stop_fetches(&self) {
        for task in self.fetches.lock().unwrap().drain(..) {
            task.abort();
        }
    }
}

/// A sound's clip as samples: from the cache, or fetched and decoded.
async fn clip_samples(
    node: &Node,
    board: &Soundboard,
    sound: &Sound,
) -> anyhow::Result<Arc<[f32]>> {
    if let Some(pcm) = board.cached(sound.id) {
        return Ok(pcm);
    }
    let bytes = node.sound_clip(sound).await?;
    let pcm: Arc<[f32]> = tauri::async_runtime::spawn_blocking(move || decode_clip(&bytes))
        .await??
        .into();
    board.keep(sound.id, pcm.clone());
    Ok(pcm)
}

#[derive(Serialize, Clone)]
pub struct SoundDto {
    id: String,
    name: String,
    author_id: String,
    duration_ms: u32,
    can_remove: bool,
}

fn sound_dto(node: &Node, s: &Sound) -> SoundDto {
    SoundDto {
        id: s.id.to_string(),
        name: s.name.clone(),
        author_id: s.author.to_string(),
        duration_ms: s.duration_ms,
        can_remove: node.may_remove_sound(s),
    }
}

#[derive(Serialize, Clone)]
struct PlayedDto {
    server_id: String,
    sound_id: String,
    name: String,
    peer_id: String,
    /// Who played it, to show: their name, or "You".
    who: String,
}

fn sound_id(id: &str) -> CmdResult<SoundId> {
    id.parse().map_err(err)
}

/// The sounds on a server's board, oldest first.
#[tauri::command]
pub fn sounds(node: State<'_, Node>, server_id: String) -> CmdResult<Vec<SoundDto>> {
    let server = self::server_id(&server_id)?;
    let sounds = node.sounds(server).map_err(err)?;
    Ok(sounds.iter().map(|s| sound_dto(&node, s)).collect())
}

/// Adds a sound to the board of the server in the `x-server-id` header.
/// The body is the name's length (`u16`, little endian), the name in
/// UTF-8, then 48 kHz mono `f32` samples, little endian.
#[tauri::command]
pub async fn add_sound(
    node: State<'_, Node>,
    app: State<'_, CallApp>,
    request: Request<'_>,
) -> CmdResult<SoundDto> {
    let InvokeBody::Raw(body) = request.body() else {
        return Err("expected a binary body".into());
    };
    let server = request
        .headers()
        .get("x-server-id")
        .and_then(|v| v.to_str().ok())
        .ok_or("missing x-server-id header")?;
    let server = server_id(server)?;
    let (name, samples) = parse_picked(body)?;
    let (clip, duration_ms) = tauri::async_runtime::spawn_blocking(move || encode_clip(&samples))
        .await
        .map_err(err)?
        .map_err(err)?;
    let decoded = decode_clip(&clip).map_err(err)?;
    let sound = node
        .add_sound(server, &name, clip.into(), duration_ms)
        .await
        .map_err(err)?;
    app.sounds.keep(sound.id, decoded.into());
    Ok(sound_dto(&node, &sound))
}

fn parse_picked(body: &[u8]) -> CmdResult<(String, Vec<f32>)> {
    let [a, b, rest @ ..] = body else {
        return Err("the sound is empty".into());
    };
    let len = u16::from_le_bytes([*a, *b]) as usize;
    if rest.len() < len {
        return Err("the sound's name is cut short".into());
    }
    let (name, pcm) = rest.split_at(len);
    let name = std::str::from_utf8(name).map_err(err)?.to_string();
    if pcm.len() % 4 != 0 {
        return Err("the sound's samples are cut short".into());
    }
    if pcm.len() / 4 > MAX_PICKED_SECONDS * 48_000 {
        return Err(format!(
            "pick a shorter sound (at most {MAX_PICKED_SECONDS} seconds before trimming)"
        ));
    }
    let samples = pcm
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .map(|s| if s.is_finite() { s } else { 0.0 })
        .collect();
    Ok((name, samples))
}

/// Takes a sound off a server's board for everyone.
#[tauri::command]
pub async fn remove_sound(
    node: State<'_, Node>,
    server_id: String,
    sound_id: String,
) -> CmdResult<()> {
    let server = self::server_id(&server_id)?;
    node.remove_sound(server, self::sound_id(&sound_id)?)
        .await
        .map_err(err)
}

/// Plays a sound for everyone in our call, us included.
#[tauri::command]
pub async fn play_sound(
    handle: AppHandle,
    node: State<'_, Node>,
    app: State<'_, CallApp>,
    sound_id: String,
) -> CmdResult<()> {
    let id = self::sound_id(&sound_id)?;
    let call = app.active.lock().unwrap().as_ref().map(|a| a.call.clone());
    let call = call.ok_or("join the call to play sounds")?;
    let pcm = match app.sounds.cached(id) {
        Some(pcm) => Some(pcm),
        None => {
            let sound = node
                .sounds(call.server())
                .map_err(err)?
                .into_iter()
                .find(|s| s.id == id)
                .ok_or("that sound is no longer on the board")?;
            Some(
                clip_samples(&node, &app.sounds, &sound)
                    .await
                    .map_err(err)?,
            )
        }
    };
    let sound = call.play_sound(id).map_err(err)?;
    if let Some(pcm) = pcm {
        play_here(&app, pcm);
    }
    emit_played(&handle, &sound, node.id(), "You".into());
    Ok(())
}

/// Fetches and decodes every clip on a server's board, so sounds play
/// without delay. Stops the fetches for any other board.
#[tauri::command]
pub fn prefetch_sounds(
    handle: AppHandle,
    node: State<'_, Node>,
    app: State<'_, CallApp>,
    server_id: String,
) -> CmdResult<()> {
    let server = self::server_id(&server_id)?;
    let sounds = node.sounds(server).map_err(err)?;
    app.sounds.stop_fetches();
    let task = tauri::async_runtime::spawn(async move {
        let node = handle.state::<Node>();
        let app = handle.state::<CallApp>();
        for sound in sounds {
            if let Err(e) = clip_samples(&node, &app.sounds, &sound).await {
                tracing::debug!(sound = %sound.id, "sound not fetched: {e:#}");
            }
        }
    });
    app.sounds.track(task);
    Ok(())
}

/// Sets the volume of every sound, heard only by us (0 mutes them).
#[tauri::command]
pub fn set_soundboard_volume(app: State<'_, CallApp>, volume: f32) {
    let volume = if volume.is_finite() {
        volume.clamp(0.0, 2.0)
    } else {
        1.0
    };
    *app.sounds.volume.lock().unwrap() = volume;
    if let Some(engine) = app.engine() {
        engine.set_clip_volume(volume);
    }
}

fn play_here(app: &CallApp, pcm: Arc<[f32]>) {
    let volume = *app.sounds.volume.lock().unwrap();
    if let Some(engine) = app.engine() {
        engine.set_clip_volume(volume);
        engine.play_clip(pcm);
    }
}

fn emit_played(handle: &AppHandle, sound: &Sound, peer: PublicKey, who: String) {
    let _ = handle.emit(
        "soundboard:played",
        PlayedDto {
            server_id: sound.server.to_string(),
            sound_id: sound.id.to_string(),
            name: sound.name.clone(),
            peer_id: peer.to_string(),
            who,
        },
    );
}

/// The name of someone in our call, as their call link gives it.
fn peer_name(app: &CallApp, peer: PublicKey) -> String {
    let active = app.active.lock().unwrap();
    let peers = active.as_ref().map(|a| a.call.peers()).unwrap_or_default();
    peers
        .into_iter()
        .find(|(p, _, _)| p.id == peer)
        .map_or_else(|| "Someone".to_string(), |(p, _, _)| p.name)
}

/// Someone in the call played a sound: play it, unless we muted sounds or
/// muted them.
pub(super) fn on_remote_sound(handle: &AppHandle, app: &CallApp, peer: PublicKey, sound: Sound) {
    let muted_them = app.volumes.lock().unwrap().get(&peer) == Some(&0.0);
    if muted_them || *app.sounds.volume.lock().unwrap() == 0.0 {
        return;
    }
    emit_played(handle, &sound, peer, peer_name(app, peer));
    if let Some(pcm) = app.sounds.cached(sound.id) {
        play_here(app, pcm);
        return;
    }
    // Not fetched yet (added after we joined, or the board's fetch is still
    // running): fetch it, and play it if that was quick.
    let handle = handle.clone();
    let asked = Instant::now();
    let task = tauri::async_runtime::spawn(async move {
        let node = handle.state::<Node>();
        let app = handle.state::<CallApp>();
        match clip_samples(&node, &app.sounds, &sound).await {
            Ok(pcm) if asked.elapsed() < STALE_AFTER => play_here(&app, pcm),
            Ok(_) => tracing::debug!(sound = %sound.id, "sound arrived too late to play"),
            Err(e) => tracing::debug!(sound = %sound.id, "sound not fetched: {e:#}"),
        }
    });
    app.sounds.track(task);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(name: &str, samples: &[f32]) -> Vec<u8> {
        let mut b = (name.len() as u16).to_le_bytes().to_vec();
        b.extend_from_slice(name.as_bytes());
        for s in samples {
            b.extend_from_slice(&s.to_le_bytes());
        }
        b
    }

    #[test]
    fn picked_sounds_parse() {
        let (name, samples) = parse_picked(&body("boing 🎺", &[0.5, -0.25, f32::NAN])).unwrap();
        assert_eq!(name, "boing 🎺");
        assert_eq!(samples, vec![0.5, -0.25, 0.0]);
    }

    #[test]
    fn bad_picked_sounds_are_refused() {
        assert!(parse_picked(&[]).is_err());
        assert!(parse_picked(&[10, 0, b'a']).is_err(), "name cut short");
        let mut odd = body("x", &[0.1]);
        odd.pop();
        assert!(parse_picked(&odd).is_err(), "samples cut short");
        let long = vec![0.0; MAX_PICKED_SECONDS * 48_000 + 1];
        assert!(parse_picked(&body("long", &long)).is_err());
    }
}
