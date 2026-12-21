//! Call commands: joins the node's call machinery to the audio engine, and
//! moves encoded video between the webview and the network.
//!
//! Video is captured and encoded in the webview with WebCodecs (hardware
//! H.264 where available) and arrives here as raw IPC bodies; received
//! frames go back to the webview through a binary [`Channel`] for decoding.
//! Voice never touches the webview: the audio engine captures, encodes,
//! decodes and plays it natively.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
    },
    time::Duration,
};

use beacon_core::{PublicKey, ServerId};
use beacon_media::{AudioEngine, DeviceChoice};
use beacon_net::{
    Call, CallEvent, CallPeer, LinkQuality, LowRendition, MediaSink, MediaState, Node, Rendition,
    Track, TrackInfo, VideoFrame,
};
use bytes::Bytes;
use serde::Serialize;
use tauri::{
    AppHandle, Emitter, State,
    ipc::{Channel, InvokeBody, InvokeResponseBody, Request},
};

use crate::{CmdResult, err, server_id};

/// Header of a video frame from the webview: track, flags, temporal layer,
/// timestamp (µs, little endian).
const OUT_HEADER: usize = 11;

/// The call we are in, from the app's side.
struct Active {
    call: Call,
    /// Swapped when the user picks other devices mid-call.
    engine: EngineSlot,
    _speaking: tauri::async_runtime::JoinHandle<()>,
    /// Our computer's sound, going out with our screenshare.
    screen_audio: Option<beacon_media::GameAudio>,
}

type EngineSlot = Arc<Mutex<Option<Arc<AudioEngine>>>>;

impl CallApp {
    /// The running audio engine, if we are in a call.
    pub fn engine(&self) -> Option<Arc<AudioEngine>> {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Active::engine)
    }
}

impl Active {
    fn engine(&self) -> Option<Arc<AudioEngine>> {
        self.engine.lock().unwrap().clone()
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self._speaking.abort();
    }
}

#[derive(Default)]
pub struct CallApp {
    active: Mutex<Option<Active>>,
    /// Chosen mic and speakers, for this and later calls.
    devices: Mutex<DeviceChoice>,
    noise_suppression_off: AtomicBool,
    echo_cancellation_off: AtomicBool,
    /// Push-to-talk and key-click settings.
    pub ptt: crate::ptt::Ptt,
    /// Worst voice loss our listeners report plus one, for the encoder's
    /// FEC; 0 until someone reports.
    audio_loss: AtomicU8,
    /// The most upload all our video may use, in bits per second (0: no
    /// limit), for this and later calls.
    upload_limit: AtomicU32,
    /// Per-person volume, heard only by us (0 mutes them for us).
    volumes: Mutex<HashMap<PublicKey, f32>>,
    /// Volume of each person's screenshare sound, heard only by us.
    screen_volumes: Mutex<HashMap<PublicKey, f32>>,
    /// Where received video goes: the webview's decoders.
    video_out: Arc<Mutex<Option<Channel<InvokeResponseBody>>>>,
}

struct Sink {
    engine: EngineSlot,
    video_out: Arc<Mutex<Option<Channel<InvokeResponseBody>>>>,
}

impl MediaSink for Sink {
    fn audio(&self, from: PublicKey, seq: u32, packet: &[u8]) {
        if let Some(engine) = self.engine.lock().unwrap().as_ref() {
            engine.push(from, seq, packet);
        }
    }

    fn video(&self, from: PublicKey, frame: VideoFrame) {
        let Some(channel) = self.video_out.lock().unwrap().clone() else {
            return;
        };
        // peer id (32) | track | flags | timestamp (8, LE) | data
        let mut buf = Vec::with_capacity(42 + frame.data.len());
        buf.extend_from_slice(from.as_bytes());
        buf.push(frame.track as u8);
        buf.push(frame.keyframe as u8);
        buf.extend_from_slice(&frame.timestamp_us.to_le_bytes());
        buf.extend_from_slice(&frame.data);
        let _ = channel.send(InvokeResponseBody::Raw(buf));
    }

    fn screen_audio(&self, from: PublicKey, seq: u32, packet: &[u8]) {
        if let Some(engine) = self.engine.lock().unwrap().as_ref() {
            engine.push_screen(from, seq, packet);
        }
    }
}

fn track(name: &str) -> CmdResult<Track> {
    match name {
        "camera" => Ok(Track::Camera),
        "screen" => Ok(Track::Screen),
        _ => Err(format!("unknown track {name:?}")),
    }
}

fn track_name(t: Track) -> &'static str {
    match t {
        Track::Camera => "camera",
        Track::Screen => "screen",
    }
}

fn rendition_name(r: Rendition) -> &'static str {
    match r {
        Rendition::Full => "full",
        Rendition::Low => "low",
    }
}

fn peer_id(id: &str) -> CmdResult<PublicKey> {
    id.parse().map_err(err)
}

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

fn call_dto(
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

fn with_call<T>(app: &CallApp, f: impl FnOnce(&Active) -> T) -> CmdResult<T> {
    let active = app.active.lock().unwrap();
    let active = active.as_ref().ok_or("not in a call")?;
    Ok(f(active))
}

/// Registers the channel that receives remote video frames.
#[tauri::command]
pub fn call_media(app: State<'_, CallApp>, channel: Channel<InvokeResponseBody>) {
    *app.video_out.lock().unwrap() = Some(channel);
}

#[tauri::command]
pub async fn join_call(
    handle: AppHandle,
    node: State<'_, Node>,
    app: State<'_, CallApp>,
    server_id: String,
) -> CmdResult<CallDto> {
    let server: ServerId = self::server_id(&server_id)?;
    // Leave any call first, so its audio devices are free.
    app.active.lock().unwrap().take();
    let slot: EngineSlot = Arc::default();
    let sink = Arc::new(Sink {
        engine: slot.clone(),
        video_out: app.video_out.clone(),
    });
    let call = node.join_call(server, sink).await.map_err(err)?;
    call.set_upload_limit(app.upload_limit.load(Ordering::Relaxed));
    // Don't stay in the call behind the UI's back if this fails: the UI
    // would show us out while friends still see and hear us.
    let (input, output, audio_error) = match start_engine(&app, &call, &slot).await {
        Ok(started) => started,
        Err(e) => {
            node.leave_call();
            return Err(e);
        }
    };
    crate::tray::set_in_call(&handle, true);
    let speaking = tauri::async_runtime::spawn(speaking_loop(handle, slot.clone()));
    let active = Active {
        call,
        engine: slot,
        _speaking: speaking,
        screen_audio: None,
    };
    let dto = call_dto(&active, input, output, audio_error);
    *app.active.lock().unwrap() = Some(active);
    Ok(dto)
}

/// Opens the chosen devices for `call` and puts the engine in `slot`,
/// replacing (and so closing) any engine there. Carries over mute, deafen,
/// noise suppression and per-person volumes. Returns the device names, or
/// why audio couldn't start.
async fn start_engine(
    app: &CallApp,
    call: &Call,
    slot: &EngineSlot,
) -> CmdResult<(Option<String>, Option<String>, Option<String>)> {
    // Close the old devices first: some drivers allow one stream at a time.
    slot.lock().unwrap().take();
    let choice = app.devices.lock().unwrap().clone();
    let sender = call.clone();
    let started = tauri::async_runtime::spawn_blocking(move || {
        AudioEngine::start_with(
            choice,
            Box::new(move |seq, packet| sender.send_audio(seq, packet)),
        )
    })
    .await
    .map_err(err)?;
    match started {
        Ok((engine, devices)) => {
            let state = call.state();
            engine.set_muted(state.muted);
            engine.set_deafened(state.deafened);
            engine.set_noise_suppression(!app.noise_suppression_off.load(Ordering::Relaxed));
            engine.set_echo_cancellation(!app.echo_cancellation_off.load(Ordering::Relaxed));
            if let Some(loss) = app.audio_loss.load(Ordering::Relaxed).checked_sub(1) {
                engine.set_expected_loss(loss);
            }
            crate::ptt::apply(&engine, &app.ptt.config());
            for (peer, volume) in app.volumes.lock().unwrap().iter() {
                engine.set_volume(*peer, *volume);
            }
            for (peer, volume) in app.screen_volumes.lock().unwrap().iter() {
                engine.set_screen_volume(*peer, *volume);
            }
            *slot.lock().unwrap() = Some(Arc::new(engine));
            Ok((devices.input, devices.output, None))
        }
        Err(e) => {
            tracing::warn!("call without audio: {e:#}");
            Ok((None, None, Some(format!("{e:#}"))))
        }
    }
}

#[derive(Serialize, Clone)]
pub struct DeviceDto {
    id: String,
    name: String,
    is_default: bool,
}

#[derive(Serialize, Clone)]
pub struct DevicesDto {
    inputs: Vec<DeviceDto>,
    outputs: Vec<DeviceDto>,
    input: Option<String>,
    output: Option<String>,
}

/// Microphones and speakers, and which are chosen (`None`: system default).
#[tauri::command]
pub async fn audio_devices(app: State<'_, CallApp>) -> CmdResult<DevicesDto> {
    let (inputs, outputs) = tauri::async_runtime::spawn_blocking(beacon_media::list_devices)
        .await
        .map_err(err)?
        .map_err(err)?;
    let dto = |d: beacon_media::AudioDeviceInfo| DeviceDto {
        id: d.id,
        name: d.name,
        is_default: d.is_default,
    };
    let choice = app.devices.lock().unwrap().clone();
    Ok(DevicesDto {
        inputs: inputs.into_iter().map(dto).collect(),
        outputs: outputs.into_iter().map(dto).collect(),
        input: choice.input,
        output: choice.output,
    })
}

#[derive(Serialize, Clone)]
pub struct AudioStatusDto {
    input: Option<String>,
    output: Option<String>,
    audio_error: Option<String>,
}

/// Chooses the mic and speakers (`None`: system default). In a call, the
/// switch happens right away.
#[tauri::command]
pub async fn set_audio_devices(
    app: State<'_, CallApp>,
    input: Option<String>,
    output: Option<String>,
) -> CmdResult<Option<AudioStatusDto>> {
    *app.devices.lock().unwrap() = DeviceChoice { input, output };
    let current = app
        .active
        .lock()
        .unwrap()
        .as_ref()
        .map(|a| (a.call.clone(), a.engine.clone()));
    let Some((call, slot)) = current else {
        return Ok(None);
    };
    let (input, output, audio_error) = start_engine(&app, &call, &slot).await?;
    Ok(Some(AudioStatusDto {
        input,
        output,
        audio_error,
    }))
}

/// Tells the UI who is speaking, when that changes.
async fn speaking_loop(handle: AppHandle, slot: EngineSlot) {
    #[derive(Serialize, Clone, PartialEq)]
    struct Speaking {
        me: bool,
        peers: Vec<String>,
    }
    let mut last: Option<(bool, HashSet<PublicKey>)> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        tick.tick().await;
        let Some(engine) = slot.lock().unwrap().clone() else {
            continue;
        };
        let (mine, peers) = engine.speaking();
        let peers: HashSet<_> = peers.into_iter().collect();
        if last.as_ref() == Some(&(mine, peers.clone())) {
            continue;
        }
        let _ = handle.emit(
            "call:speaking",
            Speaking {
                me: mine,
                peers: peers.iter().map(|p| p.to_string()).collect(),
            },
        );
        last = Some((mine, peers));
    }
}

#[tauri::command]
pub async fn leave_call(
    handle: AppHandle,
    node: State<'_, Node>,
    app: State<'_, CallApp>,
) -> CmdResult<()> {
    node.leave_call();
    app.active.lock().unwrap().take();
    crate::tray::set_in_call(&handle, false);
    Ok(())
}

/// The call we are in, for a UI that (re)loads.
#[tauri::command]
pub fn current_call(app: State<'_, CallApp>) -> Option<CallDto> {
    let active = app.active.lock().unwrap();
    active.as_ref().map(|a| call_dto(a, None, None, None))
}

#[tauri::command]
pub fn call_presence(node: State<'_, Node>, server_id: String) -> CmdResult<Vec<PeerDto>> {
    let server = self::server_id(&server_id)?;
    Ok(node
        .call_presence(server)
        .into_iter()
        .map(Into::into)
        .collect())
}

fn update_state(active: &Active, f: impl FnOnce(&mut MediaState)) -> MediaState {
    let mut state = active.call.state();
    f(&mut state);
    active.call.set_state(state.clone());
    state
}

#[tauri::command]
pub fn set_muted(app: State<'_, CallApp>, muted: bool) -> CmdResult<MediaState> {
    with_call(&app, |a| {
        if let Some(e) = a.engine() {
            e.set_muted(muted);
        }
        update_state(a, |s| s.muted = muted)
    })
}

#[tauri::command]
pub fn set_deafened(app: State<'_, CallApp>, deafened: bool) -> CmdResult<MediaState> {
    with_call(&app, |a| {
        if let Some(e) = a.engine() {
            e.set_deafened(deafened);
        }
        update_state(a, |s| s.deafened = deafened)
    })
}

#[tauri::command]
pub fn set_echo_cancellation(app: State<'_, CallApp>, on: bool) {
    app.echo_cancellation_off.store(!on, Ordering::Relaxed);
    if let Some(e) = app.active.lock().unwrap().as_ref().and_then(Active::engine) {
        e.set_echo_cancellation(on);
    }
}

#[tauri::command]
pub fn set_noise_suppression(app: State<'_, CallApp>, on: bool) {
    app.noise_suppression_off.store(!on, Ordering::Relaxed);
    if let Some(e) = app.active.lock().unwrap().as_ref().and_then(Active::engine) {
        e.set_noise_suppression(on);
    }
}

#[tauri::command]
pub fn set_peer_volume(app: State<'_, CallApp>, peer_id: String, volume: f32) -> CmdResult<()> {
    let peer = self::peer_id(&peer_id)?;
    let volume = volume.clamp(0.0, 2.0);
    app.volumes.lock().unwrap().insert(peer, volume);
    if let Some(e) = app.active.lock().unwrap().as_ref().and_then(Active::engine) {
        e.set_volume(peer, volume);
    }
    Ok(())
}

/// Sets how loud a person's screenshare sound is, for us only.
#[tauri::command]
pub fn set_screen_volume(app: State<'_, CallApp>, peer_id: String, volume: f32) -> CmdResult<()> {
    let peer = self::peer_id(&peer_id)?;
    let volume = volume.clamp(0.0, 2.0);
    app.screen_volumes.lock().unwrap().insert(peer, volume);
    if let Some(e) = app.engine() {
        e.set_screen_volume(peer, volume);
    }
    Ok(())
}

/// Whether this system can share its sound with a screenshare.
#[tauri::command]
pub fn screen_audio_supported() -> bool {
    beacon_media::GameAudio::supported()
}

/// Starts or stops sending our computer's sound (minus Beacon's own) to the
/// people watching our screen.
#[tauri::command]
pub async fn set_screen_audio(app: State<'_, CallApp>, on: bool) -> CmdResult<()> {
    let call = {
        let mut active = app.active.lock().unwrap();
        let Some(active) = active.as_mut() else {
            return if on {
                Err("not in a call".into())
            } else {
                Ok(())
            };
        };
        // Stopping (or restarting): drop any capture first.
        active.screen_audio.take();
        if !on {
            return Ok(());
        }
        active.call.clone()
    };
    let server = call.server();
    let capture = tauri::async_runtime::spawn_blocking(move || {
        beacon_media::GameAudio::start(Box::new(move |seq, packet| {
            call.send_screen_audio(seq, packet)
        }))
    })
    .await
    .map_err(err)?
    .map_err(err)?;
    let mut active = app.active.lock().unwrap();
    match active.as_mut() {
        // Still in the same call: keep it. Otherwise it's dropped here.
        Some(a) if a.call.server() == server => a.screen_audio = Some(capture),
        _ => {}
    }
    Ok(())
}

/// The webview started encoding a track.
#[tauri::command]
pub fn start_video(
    app: State<'_, CallApp>,
    track: String,
    codec: String,
    width: u32,
    height: u32,
    max_bitrate: u32,
) -> CmdResult<MediaState> {
    let t = self::track(&track)?;
    with_call(&app, |a| {
        a.call.set_max_bitrate(t, max_bitrate);
        let info = Some(TrackInfo {
            codec,
            width,
            height,
        });
        update_state(a, |s| match t {
            Track::Camera => s.camera = info,
            Track::Screen => s.screen = info,
        })
    })
}

#[tauri::command]
pub fn stop_video(app: State<'_, CallApp>, track: String) -> CmdResult<MediaState> {
    let t = self::track(&track)?;
    with_call(&app, |a| {
        update_state(a, |s| match t {
            Track::Camera => s.camera = None,
            Track::Screen => s.screen = None,
        })
    })
}

/// The webview can make a small version of a track, `height` pixels tall, for
/// friends with a small tile or a weak link (0: it can't).
#[tauri::command]
pub fn set_low_rendition(
    app: State<'_, CallApp>,
    track: String,
    height: u32,
    max_bitrate: u32,
) -> CmdResult<()> {
    let t = self::track(&track)?;
    let low = (height > 0).then_some(LowRendition {
        height,
        max_bps: max_bitrate,
    });
    with_call(&app, |a| a.call.set_low_rendition(t, low))
}

/// Caps the upload of all our video together (0: no limit).
#[tauri::command]
pub fn set_upload_limit(app: State<'_, CallApp>, bps: u32) {
    app.upload_limit.store(bps, Ordering::Relaxed);
    let _ = with_call(&app, |a| a.call.set_upload_limit(bps));
}

/// How tall we show a friend's track, in pixels (0: not visible now).
#[tauri::command]
pub fn set_video_size(
    app: State<'_, CallApp>,
    peer_id: String,
    track: String,
    height: u16,
) -> CmdResult<()> {
    let peer = self::peer_id(&peer_id)?;
    let t = self::track(&track)?;
    with_call(&app, |a| a.call.set_video_size(peer, t, height))
}

/// One encoded frame from the webview, as a raw body.
#[tauri::command]
pub async fn video_frame(app: State<'_, CallApp>, request: Request<'_>) -> CmdResult<()> {
    let InvokeBody::Raw(body) = request.body() else {
        return Err("expected a binary body".into());
    };
    if body.len() <= OUT_HEADER {
        return Err("frame too short".into());
    }
    let track = match body[0] {
        0 => Track::Camera,
        1 => Track::Screen,
        _ => return Err("bad track".into()),
    };
    let frame = VideoFrame {
        track,
        rendition: if body[1] & 2 != 0 {
            Rendition::Low
        } else {
            Rendition::Full
        },
        keyframe: body[1] & 1 != 0,
        layer: body[2],
        timestamp_us: u64::from_le_bytes(body[3..11].try_into().unwrap()),
        data: Bytes::copy_from_slice(&body[OUT_HEADER..]),
    };
    let call = with_call(&app, |a| a.call.clone())?;
    call.send_video(frame);
    Ok(())
}

#[tauri::command]
pub fn watch(app: State<'_, CallApp>, peer_id: String, track: String, on: bool) -> CmdResult<()> {
    let peer = self::peer_id(&peer_id)?;
    let t = self::track(&track)?;
    with_call(&app, |a| a.call.set_watch(peer, t, on))
}

#[tauri::command]
pub fn request_keyframe(app: State<'_, CallApp>, peer_id: String, track: String) -> CmdResult<()> {
    let peer = self::peer_id(&peer_id)?;
    let t = self::track(&track)?;
    with_call(&app, |a| a.call.request_keyframe(peer, t))
}

/// A line from the UI for the log file (video encoder and decoder trouble
/// happens in the webview, where nobody can see the console).
#[tauri::command]
pub fn ui_log(level: String, message: String) {
    let message: String = message.chars().take(2000).collect();
    match level.as_str() {
        "error" => tracing::error!(target: "beacon::ui", "{message}"),
        "warn" => tracing::warn!(target: "beacon::ui", "{message}"),
        _ => tracing::info!(target: "beacon::ui", "{message}"),
    }
}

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
        CallEvent::Ended { server } => {
            let mut active = app.active.lock().unwrap();
            if active.as_ref().is_some_and(|a| a.call.server() == server) {
                active.take();
            }
            handle.emit("call:ended", server.to_string())
        }
    }
}

impl CallApp {
    /// Drops the call (and its audio devices) on exit.
    pub fn leave(&self) {
        self.active.lock().unwrap().take();
    }
}
