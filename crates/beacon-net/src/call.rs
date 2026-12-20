//! Voice and video calls: one call per server, a full mesh of direct QUIC
//! connections between the people in it.
//!
//! # Who is in the call
//!
//! Joining or leaving is announced on the server's gossip topic with a
//! signed [`Presence`], repeated every [`PRESENCE_EVERY`] and forgotten after
//! [`PRESENCE_TTL`], so everyone in the server can see who is in the call
//! before joining. Of each pair of callers, the one with the lower endpoint
//! id dials the other over [`CALL_ALPN`]; the other dials only if that
//! hasn't happened after a few seconds.
//!
//! # Media on the wire
//!
//! Each connection carries:
//!
//! - a **control stream** (the first bidirectional stream): a hello naming
//!   the server, then mute/camera/screen state, which tracks the peer wants
//!   to receive, and keyframe requests;
//! - **voice** as QUIC datagrams, one 20 ms Opus frame each: unreliable and
//!   unordered, so a lost packet never holds up the next one, and QUIC sends
//!   datagrams ahead of stream data. A screenshare's sound goes the same way,
//!   with its own datagram type, only to the people watching the screen;
//! - **video** as one unidirectional stream per encoded frame. A frame that
//!   isn't acknowledged within its deadline is reset rather than left to
//!   clog the link, the frames that depended on it are cancelled, and the
//!   next frame to that peer is a keyframe.
//!
//! # Staying fast on a bad link
//!
//! Video is sent only to peers watching it, and the encoder is paused when
//! nobody is. For each peer and track the sender estimates what the link
//! can carry from how long frames take to be acknowledged (a rise over the
//! fastest time seen means a queue is building) and from missed deadlines,
//! and the encoder's bitrate follows the slowest watcher.
//!
//! So that one weak link or small tile doesn't decide the picture for
//! everyone, the app can offer a second, smaller encoding of a track (its
//! [`Rendition::Low`]). Watchers say how large they show a track, and each
//! gets the small one while its tile is small or its link can't keep up with
//! the others. To the watcher a switch is just a keyframe of another size, so
//! this works with versions from before it. A watcher that shows nothing
//! (minimized, or reading chat) gets no video at all until it looks again.
//!
//! Frames of an
//! enhancement temporal layer are skipped for a peer whose link is backed
//! up, halving its frame rate without breaking the stream. Peers reached
//! only through a relay get a lower bitrate cap, since public relays are
//! rate limited; once iroh finds a direct path the cap lifts.

use std::{
    collections::{BTreeMap, HashMap, hash_map},
    sync::{
        Weak,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Instant,
};

use beacon_core::{SecretKey, Signature};
use iroh::endpoint::{RecvStream, SendStream, VarInt};
use n0_future::FuturesUnordered;
use tokio::sync::{mpsc, watch};

use super::*;
use tracing::info;

/// ALPN of call connections.
pub const CALL_ALPN: &[u8] = b"beacon/call/0";
/// ALPN of call connections whose hello can carry a
/// [`beacon_core::DeviceCert`], for callers on a linked PC. Tried first;
/// older versions only speak [`CALL_ALPN`].
pub const CALL_ALPN_V1: &[u8] = b"beacon/call/1";

/// How often a caller re-announces that it is in a call.
const PRESENCE_EVERY: Duration = Duration::from_secs(15);
/// How long an announcement counts without being repeated.
const PRESENCE_TTL: Duration = Duration::from_secs(40);
/// Announcements this far from our clock are ignored (replays).
const PRESENCE_MAX_SKEW_MS: u64 = 120_000;
/// If the peer that should dial us hasn't after this long, we dial.
const DIAL_FALLBACK_AFTER: Duration = Duration::from_secs(3);
/// How often links are checked: paths, bitrates, missing connections.
const TICK: Duration = Duration::from_secs(2);
/// How often encoder bitrates are worked out again.
const RATE_TICK: Duration = Duration::from_millis(250);
const DIAL_TIMEOUT: Duration = Duration::from_secs(20);
/// When both sides dial at once, one connection is refused as a duplicate.
/// That only makes sense this soon after our own link or dial started. Later,
/// a PC that dials us again has lost its side (it crashed or restarted), and
/// our link to it is dead even if QUIC hasn't noticed yet.
const DUPLICATE_WINDOW: Duration = Duration::from_secs(5);

const MAX_CONTROL: usize = 64 * 1024;
const MAX_FRAME: usize = 8 * 1024 * 1024;
/// Most video frames read from one peer at once. With [`MAX_FRAME`], this
/// bounds the memory a peer can tie up by opening streams and trickling
/// data into them.
const MAX_FRAMES_RECEIVING: usize = 32;
/// Most frames held per track waiting for a missing one. More than this
/// means the gap won't fill: start over from the next keyframe.
const MAX_HELD_FRAMES: usize = 120;
/// Most control messages queued for one peer.
const CONTROL_QUEUE: usize = 256;
/// Most people shown in one server's call.
const MAX_PRESENCE: usize = 64;
/// Longest codec string accepted from a peer.
const MAX_CODEC_CHARS: usize = 64;
/// Largest video size accepted from a peer, per side.
const MAX_VIDEO_SIDE: u32 = 8192;
const DATAGRAM_AUDIO: u8 = 0;
/// Screenshare audio (the sharer's computer sound), only to screen watchers.
/// Older versions ignore datagram types they don't know.
const DATAGRAM_SCREEN_AUDIO: u8 = 1;
const FRAME_HEADER: usize = 15;

/// A frame not acknowledged within this long is dropped.
const DELTA_DEADLINE: Duration = Duration::from_millis(300);
const KEY_DEADLINE: Duration = Duration::from_millis(800);
/// Unacknowledged frames older than this mean the link is backed up.
const BACKLOG_AGE: Duration = Duration::from_millis(100);
/// Acknowledgement delay over the fastest seen that means a queue.
const QUEUE_DELAY: Duration = Duration::from_millis(60);
/// A queue counts only if every frame acknowledged over this long (and at
/// least [`QUEUE_MIN_ACKS`] of them) was held up by it. Wi-Fi jitter, a
/// resent packet or BBR probing delays the odd frame on a link with plenty of
/// room, and backing off for each of those starves the picture.
const QUEUE_WINDOW: Duration = Duration::from_millis(300);
const QUEUE_MIN_ACKS: u32 = 3;
/// Fewest keyframe requests passed on to the encoder.
const KEYFRAME_MIN_GAP: Duration = Duration::from_millis(500);
/// How long a gap in received frames is waited out before asking for a
/// keyframe.
const REORDER_WAIT: Duration = Duration::from_millis(150);

/// What a new call's video may start at in all, over every watcher of a
/// track; each estimate grows from its share of this.
const START_TOTAL_BPS: f64 = 8_000_000.0;
/// A watcher whose link takes less than this share of what the best one does
/// gets the small rendition instead of slowing everyone down.
const WEAK: f64 = 0.45;
/// How long a weak watcher stays on the small rendition before the full one
/// is tried again. Doubles each time that fails.
const WEAK_HOLD: Duration = Duration::from_secs(10);
const WEAK_HOLD_MAX: Duration = Duration::from_secs(120);

/// The most any encoder may be asked for, whatever the app sets.
const MAX_TRACK_BPS: u32 = 20_000_000;

const CLOSE_BYE: u32 = 0;
const CLOSE_REFUSED: u32 = 1;
const CLOSE_DUPLICATE: u32 = 2;

/// A video track a caller can send.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Track {
    Camera,
    Screen,
}

impl Track {
    pub const ALL: [Track; 2] = [Track::Camera, Track::Screen];

    fn idx(self) -> usize {
        self as usize
    }

    fn from_u8(b: u8) -> Option<Self> {
        Self::ALL.get(b as usize).copied()
    }

    /// Bitrate bounds, in bits per second.
    fn min_bps(self) -> u32 {
        match self {
            Track::Camera => 80_000,
            Track::Screen => 250_000,
        }
    }

    /// Where the estimate starts for a new watcher.
    fn start_bps(self) -> f64 {
        match self {
            // 540p at once; 720p after a few seconds of probing.
            Track::Camera => 900_000.0,
            Track::Screen => 2_000_000.0,
        }
    }

    /// Cap for a peer reached only through a relay.
    fn relay_cap_bps(self) -> f64 {
        match self {
            Track::Camera => 250_000.0,
            Track::Screen => 1_000_000.0,
        }
    }

    /// Stream priority base: screen frames go ahead of camera frames.
    fn priority_base(self) -> i32 {
        match self {
            Track::Camera => 0,
            Track::Screen => 1 << 22,
        }
    }
}

/// One of the encodings of a track we may make, each watcher getting one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rendition {
    #[default]
    Full,
    /// Smaller and cheaper: for small tiles and weak links.
    Low,
}

impl Rendition {
    pub const ALL: [Rendition; 2] = [Rendition::Full, Rendition::Low];

    fn idx(self) -> usize {
        self as usize
    }
}

/// The small rendition the app can make of a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowRendition {
    pub height: u32,
    /// The most its encoder should use.
    pub max_bps: u32,
}

/// How a video track is encoded, so receivers can set up a decoder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackInfo {
    /// WebCodecs codec string, e.g. `avc1.64002a` or `vp8`.
    pub codec: String,
    pub width: u32,
    pub height: u32,
}

/// One caller's mic and video state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaState {
    pub muted: bool,
    pub deafened: bool,
    pub camera: Option<TrackInfo>,
    pub screen: Option<TrackInfo>,
}

impl TrackInfo {
    /// A WebCodecs codec string we hand to the decoder, and a sane size.
    fn is_valid(&self) -> bool {
        let codec_ok = !self.codec.is_empty()
            && self.codec.len() <= MAX_CODEC_CHARS
            && self
                .codec
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
        codec_ok && self.width <= MAX_VIDEO_SIDE && self.height <= MAX_VIDEO_SIDE
    }
}

impl MediaState {
    /// The state with any invalid track dropped, or `None` if a track was
    /// invalid (a misbehaving peer).
    fn checked(self) -> Option<Self> {
        let ok = [&self.camera, &self.screen]
            .iter()
            .all(|t| t.as_ref().is_none_or(TrackInfo::is_valid));
        ok.then_some(self)
    }

    pub fn track(&self, track: Track) -> Option<&TrackInfo> {
        match track {
            Track::Camera => self.camera.as_ref(),
            Track::Screen => self.screen.as_ref(),
        }
    }
}

/// An encoded video frame, sent or received.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub track: Track,
    /// Which of the sender's encodings this is. Not sent: what a watcher
    /// receives is one stream, and always says `Full`.
    pub rendition: Rendition,
    pub keyframe: bool,
    /// Temporal layer (0 is the base). Higher layers can be skipped.
    pub layer: u8,
    /// Capture timestamp in microseconds, passed through to the decoder.
    pub timestamp_us: u64,
    pub data: Bytes,
}

/// Where received media goes. Called from network tasks: keep it quick.
pub trait MediaSink: Send + Sync + 'static {
    fn audio(&self, from: PublicKey, seq: u32, packet: &[u8]);
    fn video(&self, from: PublicKey, frame: VideoFrame);
    /// A packet of a peer's screenshare audio (Opus, like voice).
    fn screen_audio(&self, _from: PublicKey, _seq: u32, _packet: &[u8]) {}
}

/// Someone in a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallPeer {
    pub id: PublicKey,
    pub name: String,
}

/// Call news for the UI.
#[derive(Debug, Clone)]
pub enum CallEvent {
    /// Who is in a server's call, by announcement. Includes us when we are.
    Presence {
        server: ServerId,
        peers: Vec<CallPeer>,
    },
    /// A media connection to a peer opened.
    PeerJoined {
        peer: PublicKey,
        name: String,
    },
    PeerLeft {
        peer: PublicKey,
    },
    PeerState {
        peer: PublicKey,
        state: MediaState,
    },
    /// How a peer is reached: direct or through a relay, and round trip.
    PeerLink {
        peer: PublicKey,
        relayed: bool,
        rtt_ms: u32,
    },
    /// How the link to a peer is doing: sent every few seconds for each
    /// peer, for the connection badge and call stats.
    PeerQuality {
        peer: PublicKey,
        quality: LinkQuality,
    },
    /// The encoder for a track should send a keyframe now.
    KeyframeNeeded {
        track: Track,
        rendition: Rendition,
    },
    /// The encoder for a track should run at this bitrate. 0 means nobody
    /// is watching: stop encoding.
    Bitrate {
        track: Track,
        rendition: Rendition,
        bps: u32,
    },
    /// The worst voice packet loss any listener reports, in percent: tune
    /// the voice encoder's FEC for it.
    AudioLoss {
        percent: u8,
    },
    /// Our call ended without us leaving (e.g. we left the server).
    Ended {
        server: ServerId,
    },
}

/// How good a link is overall, for a quick glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Grade {
    #[default]
    Good,
    Fair,
    Poor,
}

/// How the link to one peer in the call is doing, measured over the last
/// few seconds.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct LinkQuality {
    /// Reached through a relay server rather than directly.
    pub relayed: bool,
    pub rtt_ms: u32,
    /// Everything sent to and received from this peer, all media and
    /// overhead, in kilobits per second.
    pub send_kbps: u32,
    pub recv_kbps: u32,
    /// Share of the packets we sent this peer that were lost, in percent.
    pub packet_loss: f32,
    /// Voice packets lost on the way from this peer to us, and from us to
    /// them as they report it, in percent.
    pub voice_loss_in: u8,
    pub voice_loss_out: u8,
    /// Video frames shown from this peer per second, by track. Zero when
    /// the track is off or not watched.
    pub camera_fps: f32,
    pub screen_fps: f32,
    /// Video frames from this peer lost in transit in the last interval.
    pub frames_lost: u32,
    pub grade: Grade,
}

impl LinkQuality {
    fn grade(&self) -> Grade {
        let loss = self.packet_loss.max(self.voice_loss_in as f32);
        if self.rtt_ms > 300 || loss >= 10.0 {
            Grade::Poor
        } else if self.rtt_ms > 150 || loss >= 3.0 || self.frames_lost > 2 {
            Grade::Fair
        } else {
            Grade::Good
        }
    }
}

/// A signed "I'm in (or out of) this server's call" announcement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Presence {
    server: ServerId,
    peer: PublicKey,
    in_call: bool,
    name: String,
    at_ms: u64,
    signature: Signature,
}

impl Presence {
    fn new(key: &SecretKey, server: ServerId, in_call: bool, name: &str) -> Self {
        let mut p = Self {
            server,
            peer: key.public(),
            in_call,
            name: name.chars().take(beacon_core::MAX_NAME_CHARS).collect(),
            at_ms: beacon_core::now_ms(),
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        p.signature = key.sign(&p.signed_bytes());
        p
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&(
            "beacon-call-presence-v1",
            &self.server,
            self.peer.as_bytes(),
            self.in_call,
            &self.name,
            self.at_ms,
        ))
        .expect("postcard encoding to a Vec cannot fail")
    }

    fn verify(&self) -> bool {
        self.name.chars().count() <= beacon_core::MAX_NAME_CHARS
            && self
                .peer
                .verify(&self.signed_bytes(), &self.signature)
                .is_ok()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PresenceEntry {
    name: String,
    at_ms: u64,
    seen: Instant,
    since: Instant,
}

/// Messages on a call's control stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
enum Control {
    Hello {
        server: ServerId,
        name: String,
    },
    State(MediaState),
    Watch {
        track: Track,
        on: bool,
    },
    Keyframe {
        track: Track,
    },
    /// How much of the sender's voice is lost on the way to us, in percent,
    /// so its encoder can size FEC for it.
    AudioLoss {
        percent: u8,
    },
    /// [`Control::Hello`] with the caller's device certificate, when its
    /// endpoint isn't its account. Only sent on [`CALL_ALPN_V1`].
    HelloV1 {
        server: ServerId,
        name: String,
        cert: Option<Vec<u8>>,
    },
    /// How tall, in pixels, the sender shows our track, so we needn't send
    /// more than that. 0: it isn't visible now, so send no video, though a
    /// screen's sound goes on. Versions from before this skip it.
    Size {
        track: Track,
        height: u16,
    },
}

// ---- node API ----

impl Node {
    /// Joins `server`'s call, leaving any other call first. Received media
    /// goes to `sink`.
    pub async fn join_call(&self, server: ServerId, sink: Arc<dyn MediaSink>) -> Result<Call> {
        if !self.servers()?.iter().any(|s| s.id == server) {
            bail!("unknown server {server}");
        }
        self.leave_call();
        let state = Arc::new(CallState {
            server,
            me: self.id(),
            inner: Arc::downgrade(&self.inner),
            sink,
            links: Mutex::new(HashMap::new()),
            dialing: Mutex::new(HashMap::new()),
            local: Mutex::new(MediaState::default()),
            tracks: Default::default(),
            upload_limit: AtomicU32::new(0),
            wants: Mutex::new(HashMap::new()),
            keyframe_asked: Default::default(),
            audio_loss: Mutex::new(None),
            tasks: Mutex::new(Vec::new()),
            rt: self.inner.rt.clone(),
        });
        *self.inner.call.lock().unwrap() = Some(state.clone());
        let tick = tokio::spawn(call_tick(Arc::downgrade(&state)));
        let rates = tokio::spawn(rate_tick(Arc::downgrade(&state)));
        state
            .tasks
            .lock()
            .unwrap()
            .extend([tick, rates].map(AbortOnDropHandle::new));

        self.announce(server, true).await;
        self.emit_presence(server);
        // Dial whoever is already in, where it's our turn.
        for peer in self.present_peers(server) {
            if peer.id != state.me && state.me < peer.id {
                spawn_dial(state.clone(), peer.id);
            }
        }
        Ok(Call(state))
    }

    /// Leaves the current call, if any.
    pub fn leave_call(&self) {
        let Some(call) = self.inner.call.lock().unwrap().take() else {
            return;
        };
        let server = call.server;
        for link in call.links.lock().unwrap().values() {
            link.shared.conn.close(CLOSE_BYE.into(), b"bye");
        }
        drop(call);
        let node = self.clone();
        self.inner.rt.spawn(async move {
            node.announce(server, false).await;
            node.emit_presence(server);
        });
    }

    /// The call we are in, if any.
    pub fn call(&self) -> Option<Call> {
        self.inner.call.lock().unwrap().clone().map(Call)
    }

    /// Who is in `server`'s call, by announcement, us included.
    pub fn call_presence(&self, server: ServerId) -> Vec<CallPeer> {
        let mut peers = self.present_peers(server);
        if self.call().is_some_and(|c| c.server() == server) {
            peers.insert(
                0,
                CallPeer {
                    id: self.id(),
                    name: self.display_name().unwrap_or_default(),
                },
            );
        }
        peers
    }

    fn present_peers(&self, server: ServerId) -> Vec<CallPeer> {
        let presence = self.inner.presence.lock().unwrap();
        let Some(map) = presence.get(&server) else {
            return vec![];
        };
        let mut peers: Vec<_> = map
            .iter()
            .map(|(id, e)| {
                (
                    e.since,
                    CallPeer {
                        id: *id,
                        name: e.name.clone(),
                    },
                )
            })
            .collect();
        peers.sort_by_key(|(since, _)| *since);
        peers.into_iter().map(|(_, p)| p).collect()
    }

    fn emit_presence(&self, server: ServerId) {
        let peers = self.call_presence(server);
        let _ = self
            .inner
            .events
            .send(Event::Call(CallEvent::Presence { server, peers }));
    }

    /// Broadcasts our presence in `server`'s call.
    pub(crate) async fn announce(&self, server: ServerId, in_call: bool) {
        let name = self.display_name().unwrap_or_default();
        let presence = Presence::new(&self.inner.account, server, in_call, &name);
        let sender = self
            .inner
            .topics
            .lock()
            .unwrap()
            .get(&server)
            .map(|t| t.sender.clone());
        let Some(sender) = sender else { return };
        let Ok(wire) = postcard::to_stdvec(&Wire::Presence(presence)) else {
            return;
        };
        if let Err(err) = sender.broadcast(Bytes::from(wire)).await {
            debug!(%server, "presence broadcast failed: {err}");
        }
    }

    /// Re-announces after a new gossip neighbor appears, so it learns who is
    /// in the call (and our profile photo) without waiting for the next
    /// repeat.
    pub(crate) fn on_neighbor_up(&self, server: ServerId) {
        let node = self.clone();
        self.inner
            .rt
            .spawn(async move { node.announce_profile(server).await });
        if self.call().is_some_and(|c| c.server() == server) {
            let node = self.clone();
            self.inner
                .rt
                .spawn(async move { node.announce(server, true).await });
        }
    }

    pub(crate) fn on_presence(&self, server: ServerId, p: Presence) {
        if p.server != server || p.peer == self.id() || !p.verify() {
            return;
        }
        // Banned people don't show up in, or get dialed into, the call.
        if self.is_banned(server, &p.peer) {
            return;
        }
        let now_ms = beacon_core::now_ms();
        if now_ms.abs_diff(p.at_ms) > PRESENCE_MAX_SKEW_MS {
            return;
        }
        let p = Presence {
            name: safe_name(&p.name),
            ..p
        };
        let changed = {
            let mut presence = self.inner.presence.lock().unwrap();
            let map = presence.entry(server).or_default();
            let full = map.len() >= MAX_PRESENCE;
            match map.get_mut(&p.peer) {
                Some(e) if e.at_ms >= p.at_ms => return,
                Some(e) if p.in_call => {
                    e.at_ms = p.at_ms;
                    e.seen = Instant::now();
                    let renamed = e.name != p.name;
                    e.name = p.name.clone();
                    renamed
                }
                Some(_) => {
                    map.remove(&p.peer);
                    true
                }
                // Keys cost nothing to make: don't let one peer fill the
                // call with made-up people.
                None if p.in_call && full => return,
                None if p.in_call => {
                    let now = Instant::now();
                    map.insert(
                        p.peer,
                        PresenceEntry {
                            name: p.name.clone(),
                            at_ms: p.at_ms,
                            seen: now,
                            since: now,
                        },
                    );
                    true
                }
                None => false,
            }
        };
        if changed {
            self.emit_presence(server);
        }
        if p.in_call
            && let Some(call) = self.inner.call.lock().unwrap().clone()
            && call.server == server
            && call.me < p.peer
            && !call.links.lock().unwrap().contains_key(&p.peer)
        {
            spawn_dial(call, p.peer);
        }
    }

    /// Forgets announcements that weren't repeated in time.
    pub(crate) fn expire_presence(&self) {
        let mut changed = vec![];
        {
            let mut presence = self.inner.presence.lock().unwrap();
            for (server, map) in presence.iter_mut() {
                let before = map.len();
                map.retain(|_, e| e.seen.elapsed() < PRESENCE_TTL);
                if map.len() != before {
                    changed.push(*server);
                }
            }
            presence.retain(|_, m| !m.is_empty());
        }
        for server in changed {
            self.emit_presence(server);
        }
    }
}

/// Periodic presence upkeep for every server, while the node runs.
pub(crate) async fn presence_loop(inner: Weak<Inner>) {
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    let mut last_announce = Instant::now();
    loop {
        tick.tick().await;
        let Some(inner) = inner.upgrade() else { return };
        let node = inner.node();
        node.expire_presence();
        if last_announce.elapsed() >= PRESENCE_EVERY {
            last_announce = Instant::now();
            if let Some(call) = node.call() {
                node.announce(call.server(), true).await;
            }
        }
    }
}

// ---- the call ----

/// A handle to the call we are in. Cheap to clone.
#[derive(Clone)]
pub struct Call(Arc<CallState>);

impl fmt::Debug for Call {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Call")
            .field("server", &self.0.server)
            .finish()
    }
}

#[derive(Default)]
struct LocalTrack {
    /// The most the encoder should use, set by the app.
    max_bps: u32,
    /// The small rendition, if the app can make one.
    low: Option<LowRendition>,
    /// What each rendition's encoder was last told.
    encoders: [EncoderRate; 2],
}

impl LocalTrack {
    fn max_bps(&self, rendition: Rendition) -> u32 {
        match (rendition, self.low) {
            (Rendition::Low, Some(low)) => low.max_bps,
            _ if self.max_bps == 0 => 2_500_000,
            _ => self.max_bps,
        }
    }
}

#[derive(Default)]
struct EncoderRate {
    target: u32,
    last_emit: Option<Instant>,
}

impl EncoderRate {
    /// Takes a newly worked out bitrate. Returns what to tell the encoder,
    /// if it's time to: small changes wait, and raises are gradual, since
    /// every watcher's copy grows at once.
    fn change(&mut self, target: u32) -> Option<u32> {
        let since = self.last_emit.map(|i| i.elapsed());
        let target = match (self.target, target) {
            (a, b) if a == b && since.is_some() => return None,
            (0, b) | (_, b @ 0) => b,
            (a, b) if b < a => {
                if b >= a * 9 / 10 || since.is_some_and(|s| s < Duration::from_millis(250)) {
                    return None;
                }
                b
            }
            (a, b) => {
                if b <= a * 23 / 20 || since.is_some_and(|s| s < Duration::from_secs(1)) {
                    return None;
                }
                b.min(a + a / 2)
            }
        };
        self.target = target;
        self.last_emit = Some(Instant::now());
        Some(target)
    }
}

/// What we want of a peer's track. Kept apart from the link, which may be
/// replaced by a new one to the same peer.
#[derive(Debug, Clone, Copy)]
struct Want {
    on: bool,
    /// How tall we show it, once the app has said.
    height: Option<u16>,
}

impl Default for Want {
    fn default() -> Self {
        Self {
            on: true,
            height: None,
        }
    }
}

pub(crate) struct CallState {
    server: ServerId,
    me: PublicKey,
    inner: Weak<Inner>,
    sink: Arc<dyn MediaSink>,
    links: Mutex<HashMap<PublicKey, PeerLink>>,
    /// Peers we are dialing, and since when.
    dialing: Mutex<HashMap<PublicKey, Instant>>,
    local: Mutex<MediaState>,
    tracks: [Mutex<LocalTrack>; 2],
    /// The most all our video may use, over every watcher. 0: no limit.
    upload_limit: AtomicU32,
    wants: Mutex<HashMap<(PublicKey, Track), Want>>,
    /// By track, then rendition.
    keyframe_asked: [[Mutex<Option<Instant>>; 2]; 2],
    /// Voice loss last given to the app.
    audio_loss: Mutex<Option<u8>>,
    tasks: Mutex<Vec<AbortOnDropHandle<()>>>,
    rt: tokio::runtime::Handle,
}

impl Call {
    pub fn server(&self) -> ServerId {
        self.0.server
    }

    /// Sends one encoded voice frame to everyone. Never blocks: if a link
    /// is congested, QUIC drops the oldest queued datagram instead.
    pub fn send_audio(&self, seq: u32, packet: &[u8]) {
        let mut buf = Vec::with_capacity(5 + packet.len());
        buf.push(DATAGRAM_AUDIO);
        buf.extend_from_slice(&seq.to_le_bytes());
        buf.extend_from_slice(packet);
        let buf = Bytes::from(buf);
        for link in self.0.links.lock().unwrap().values() {
            let _ = link.shared.conn.send_datagram(buf.clone());
        }
    }

    /// Sends one encoded packet of screenshare audio to everyone watching our
    /// screen. Never blocks, like [`Call::send_audio`].
    pub fn send_screen_audio(&self, seq: u32, packet: &[u8]) {
        let mut buf = Vec::with_capacity(5 + packet.len());
        buf.push(DATAGRAM_SCREEN_AUDIO);
        buf.extend_from_slice(&seq.to_le_bytes());
        buf.extend_from_slice(packet);
        let buf = Bytes::from(buf);
        for link in self.0.links.lock().unwrap().values() {
            if link.shared.watching[Track::Screen.idx()].load(Ordering::Relaxed) {
                let _ = link.shared.conn.send_datagram(buf.clone());
            }
        }
    }

    /// Sends one encoded video frame to every peer watching its track.
    pub fn send_video(&self, frame: VideoFrame) {
        let frame = Arc::new(frame);
        let links: Vec<_> = self
            .0
            .links
            .lock()
            .unwrap()
            .values()
            .map(|l| l.shared.clone())
            .collect();
        for link in links {
            self.0.offer(&link, &frame);
        }
    }

    /// Updates our mic and video state and tells everyone.
    pub fn set_state(&self, state: MediaState) {
        let old = std::mem::replace(&mut *self.0.local.lock().unwrap(), state.clone());
        for link in self.0.links.lock().unwrap().values() {
            let _ = link.shared.control.try_send(Control::State(state.clone()));
        }
        for track in Track::ALL {
            if old.track(track) != state.track(track) {
                self.0.tracks[track.idx()].lock().unwrap().encoders = Default::default();
            }
        }
        self.0.update_bitrates();
    }

    /// Sets the most bitrate the encoder of `track` may use.
    pub fn set_max_bitrate(&self, track: Track, bps: u32) {
        self.0.tracks[track.idx()].lock().unwrap().max_bps =
            bps.clamp(track.min_bps(), MAX_TRACK_BPS);
        self.0.update_bitrates();
    }

    /// Says whether the app can make a small rendition of `track`. When it
    /// can, watchers with a small tile or a weak link get that one.
    pub fn set_low_rendition(&self, track: Track, low: Option<LowRendition>) {
        self.0.tracks[track.idx()].lock().unwrap().low = low.map(|l| LowRendition {
            max_bps: l.max_bps.clamp(track.min_bps(), MAX_TRACK_BPS),
            ..l
        });
        self.0.update_bitrates();
    }

    /// Caps what all our video may use together, over every watcher
    /// (0: no limit). Below each encoder's minimum it can't be kept.
    pub fn set_upload_limit(&self, bps: u32) {
        self.0.upload_limit.store(bps, Ordering::Relaxed);
        self.0.update_bitrates();
    }

    /// Tells a peer how tall we show its track, in pixels, so it needn't
    /// send more. 0 while it isn't visible: no video comes, but a screen's
    /// sound does.
    pub fn set_video_size(&self, peer: PublicKey, track: Track, height: u16) {
        let mut wants = self.0.wants.lock().unwrap();
        wants.entry((peer, track)).or_default().height = Some(height);
        drop(wants);
        if let Some(link) = self.0.links.lock().unwrap().get(&peer) {
            let _ = link
                .shared
                .control
                .try_send(Control::Size { track, height });
        }
    }

    /// Starts or stops receiving a peer's track.
    pub fn set_watch(&self, peer: PublicKey, track: Track, on: bool) {
        let mut wants = self.0.wants.lock().unwrap();
        wants.entry((peer, track)).or_default().on = on;
        drop(wants);
        if let Some(link) = self.0.links.lock().unwrap().get(&peer) {
            let _ = link.shared.control.try_send(Control::Watch { track, on });
            let mut rx = link.shared.rx[track.idx()].lock().unwrap();
            rx.wanted = on;
            rx.reset();
        }
    }

    /// Asks a peer for a keyframe, e.g. after our decoder failed.
    pub fn request_keyframe(&self, peer: PublicKey, track: Track) {
        if let Some(link) = self.0.links.lock().unwrap().get(&peer) {
            link.shared.rx[track.idx()].lock().unwrap().reset();
            let _ = link.shared.control.try_send(Control::Keyframe { track });
        }
    }

    /// Everyone we have a media connection to.
    pub fn peers(&self) -> Vec<(CallPeer, MediaState, bool)> {
        self.0
            .links
            .lock()
            .unwrap()
            .values()
            .map(|l| {
                let s = &l.shared;
                (
                    CallPeer {
                        id: s.id,
                        name: s.name.lock().unwrap().clone(),
                    },
                    s.remote.lock().unwrap().clone(),
                    s.relayed.load(Ordering::Relaxed),
                )
            })
            .collect()
    }

    /// The latest measure of each link, by peer.
    pub fn quality(&self) -> Vec<(PublicKey, LinkQuality)> {
        self.0
            .links
            .lock()
            .unwrap()
            .values()
            .map(|l| (l.shared.id, l.shared.meter.lock().unwrap().last.clone()))
            .collect()
    }

    /// Loses every link without telling the other side, like a crash.
    #[cfg(test)]
    pub(crate) fn forget_links(&self) {
        for (_, link) in self.0.links.lock().unwrap().drain() {
            std::mem::forget(link);
        }
    }

    /// Our own state.
    pub fn state(&self) -> MediaState {
        self.0.local.lock().unwrap().clone()
    }
}

impl CallState {
    fn emit(&self, event: CallEvent) {
        if let Some(inner) = self.inner.upgrade() {
            let _ = inner.events.send(Event::Call(event));
        }
    }

    /// Tells our voice encoder the worst loss any listener reports.
    fn update_audio_loss(&self) {
        let worst = self
            .links
            .lock()
            .unwrap()
            .values()
            .map(|l| l.shared.remote_loss.load(Ordering::Relaxed))
            .max()
            .unwrap_or(0) as u8;
        let mut last = self.audio_loss.lock().unwrap();
        if *last != Some(worst) {
            *last = Some(worst);
            drop(last);
            self.emit(CallEvent::AudioLoss { percent: worst });
        }
    }

    /// Asks our encoder for a keyframe, at most every [`KEYFRAME_MIN_GAP`].
    fn request_keyframe(&self, track: Track, rendition: Rendition) {
        let mut asked = self.keyframe_asked[track.idx()][rendition.idx()]
            .lock()
            .unwrap();
        if asked.is_some_and(|t| t.elapsed() < KEYFRAME_MIN_GAP) {
            return;
        }
        *asked = Some(Instant::now());
        drop(asked);
        self.emit(CallEvent::KeyframeNeeded { track, rendition });
    }

    /// Picks the rendition each watcher gets, and each encoder's bitrate:
    /// what its slowest watcher can take, within the upload limit.
    fn update_bitrates(&self) {
        let now = Instant::now();
        let local = self.local.lock().unwrap().clone();
        let links: Vec<_> = self
            .links
            .lock()
            .unwrap()
            .values()
            .map(|l| l.shared.clone())
            .collect();
        // By track, then rendition: its bitrate, and how many get it.
        let mut plan = [[(0u32, 0u32); 2]; 2];
        for track in Track::ALL {
            if local.track(track).is_none() {
                continue;
            }
            // Read before taking a link's lock: never hold both.
            let (low, max) = {
                let t = self.tracks[track.idx()].lock().unwrap();
                (t.low, Rendition::ALL.map(|r| t.max_bps(r)))
            };
            let cap = |link: &LinkShared| {
                if link.relayed.load(Ordering::Relaxed) {
                    track.relay_cap_bps()
                } else {
                    f64::MAX
                }
            };
            let watchers: Vec<_> = links
                .iter()
                .filter(|l| l.watching[track.idx()].load(Ordering::Relaxed))
                .map(|l| (&l.tx[track.idx()], cap(l)))
                .collect();
            plan[track.idx()] = plan_track(now, &watchers, low.as_ref(), track.min_bps(), max);
        }
        let limit = self.upload_limit.load(Ordering::Relaxed) as f64;
        let total: f64 = plan
            .iter()
            .flatten()
            .map(|(bps, n)| *bps as f64 * *n as f64)
            .sum();
        let share = if limit > 0.0 && total > limit {
            limit / total
        } else {
            1.0
        };
        for track in Track::ALL {
            if local.track(track).is_none() {
                continue;
            }
            for rendition in Rendition::ALL {
                let (bps, n) = plan[track.idx()][rendition.idx()];
                let target = if n == 0 {
                    0
                } else {
                    ((bps as f64 * share) as u32).max(track.min_bps())
                };
                let change = self.tracks[track.idx()].lock().unwrap().encoders[rendition.idx()]
                    .change(target);
                if let Some(bps) = change {
                    self.emit(CallEvent::Bitrate {
                        track,
                        rendition,
                        bps,
                    });
                }
            }
        }
    }

    /// Sends a frame to one peer, if it is watching and can take it.
    fn offer(self: &Arc<Self>, link: &Arc<LinkShared>, frame: &Arc<VideoFrame>) {
        let ti = frame.track.idx();
        if !link.watching[ti].load(Ordering::Relaxed) {
            return;
        }
        let (id, gen_rx) = {
            let mut tx = link.tx[ti].lock().unwrap();
            if tx.hidden() {
                return;
            }
            if frame.rendition == tx.rendition {
                if tx.active != tx.rendition {
                    // Moving to this rendition, from its next keyframe on.
                    if !frame.keyframe {
                        drop(tx);
                        self.request_keyframe(frame.track, frame.rendition);
                        return;
                    }
                    tx.active = tx.rendition;
                    // Its frames are of another size: learn anew how long
                    // they take.
                    tx.min_ack = None;
                }
            } else if frame.rendition != tx.active || tx.need_key {
                // Until then the old one goes on, unless it's broken off.
                return;
            }
            if tx.need_key {
                if !frame.keyframe {
                    drop(tx);
                    self.request_keyframe(frame.track, frame.rendition);
                    return;
                }
                tx.need_key = false;
            }
            let backed_up = tx
                .inflight
                .first_key_value()
                .is_some_and(|(_, sent)| sent.elapsed() > BACKLOG_AGE);
            if backed_up && frame.layer > 0 && !frame.keyframe {
                // Nothing depends on enhancement-layer frames: skip them.
                return;
            }
            let id = tx.next_id;
            tx.next_id = tx.next_id.wrapping_add(1);
            tx.inflight.insert(id, Instant::now());
            (id, tx.cancel.subscribe())
        };
        let rtt = Duration::from_millis(link.rtt_ms.load(Ordering::Relaxed) as u64);
        let deadline = frame_deadline(frame, link.tx[ti].lock().unwrap().est_bps, rtt);
        let task = send_frame(
            Arc::downgrade(self),
            link.clone(),
            frame.clone(),
            id,
            deadline,
            gen_rx,
        );
        self.rt.spawn(task);
    }

    /// Adds a connected peer. `canonical` is whether the lower id dialed:
    /// that connection wins when both sides dialed.
    fn add_link(
        self: &Arc<Self>,
        peer: PublicKey,
        name: String,
        conn: Connection,
        send: SendStream,
        recv: RecvStream,
        canonical: bool,
    ) {
        let mut links = self.links.lock().unwrap();
        let mut rejoined = false;
        if let Some(existing) = links.get(&peer) {
            if !canonical && existing.shared.beats(&conn) {
                conn.close(CLOSE_DUPLICATE.into(), b"duplicate");
                return;
            }
            existing
                .shared
                .conn
                .close(CLOSE_DUPLICATE.into(), b"duplicate");
            rejoined = true;
        }
        // Bounded, so a peer that stops reading can't make us queue without
        // end: past this, control messages to it are dropped.
        let name = safe_name(&name);
        let (control_tx, control_rx) = mpsc::channel(CONTROL_QUEUE);
        let rx = Track::ALL.map(|track| {
            let wants = self.wants.lock().unwrap();
            Mutex::new(TrackRx {
                wanted: wants.get(&(peer, track)).is_none_or(|w| w.on),
                ..Default::default()
            })
        });
        let shared = Arc::new(LinkShared {
            id: peer,
            conn: conn.clone(),
            up_since: Instant::now(),
            name: Mutex::new(name.clone()),
            control: control_tx,
            remote: Mutex::new(MediaState::default()),
            watching: Default::default(),
            tx: Default::default(),
            rx,
            relayed: AtomicBool::new(true),
            rtt_ms: AtomicU32::new(0),
            stats: LinkStats::default(),
            frames_shown: Default::default(),
            meter: Mutex::new(QualityMeter::new(&conn)),
            audio_loss: Mutex::new(LossMeter::default()),
            remote_loss: AtomicU32::new(0),
        });
        let me = Arc::downgrade(self);
        let tasks = vec![
            AbortOnDropHandle::new(tokio::spawn(control_writer(send, control_rx))),
            AbortOnDropHandle::new(tokio::spawn(control_reader(
                me.clone(),
                shared.clone(),
                recv,
            ))),
            AbortOnDropHandle::new(tokio::spawn(datagram_reader(me.clone(), shared.clone()))),
            AbortOnDropHandle::new(tokio::spawn(frame_acceptor(me.clone(), shared.clone()))),
            AbortOnDropHandle::new(tokio::spawn(link_closed(me, shared.clone()))),
        ];
        let _ = shared
            .control
            .try_send(Control::State(self.local.lock().unwrap().clone()));
        update_path(&shared);
        let relayed = shared.relayed.load(Ordering::Relaxed);
        let rtt_ms = shared.rtt_ms.load(Ordering::Relaxed);
        links.insert(
            peer,
            PeerLink {
                shared,
                _tasks: tasks,
            },
        );
        drop(links);
        info!(peer = %peer.fmt_short(), canonical, "call link up");
        if !rejoined {
            self.emit(CallEvent::PeerJoined { peer, name });
        }
        self.emit(CallEvent::PeerLink {
            peer,
            relayed,
            rtt_ms,
        });
    }

    fn remove_link(&self, peer: PublicKey, conn_id: usize) {
        let removed = {
            let mut links = self.links.lock().unwrap();
            match links.get(&peer) {
                Some(l) if l.shared.conn.stable_id() == conn_id => links.remove(&peer),
                _ => None,
            }
        };
        if removed.is_some() {
            info!(peer = %peer.fmt_short(), "call link down");
            self.wants.lock().unwrap().retain(|(p, _), _| *p != peer);
            self.emit(CallEvent::PeerLeft { peer });
            self.update_audio_loss();
            self.update_bitrates();
        }
    }
}

struct PeerLink {
    shared: Arc<LinkShared>,
    _tasks: Vec<AbortOnDropHandle<()>>,
}

struct LinkShared {
    id: PublicKey,
    conn: Connection,
    up_since: Instant,
    name: Mutex<String>,
    control: mpsc::Sender<Control>,
    remote: Mutex<MediaState>,
    /// Which of our tracks this peer wants.
    watching: [AtomicBool; 2],
    tx: [Mutex<TrackTx>; 2],
    rx: [Mutex<TrackRx>; 2],
    relayed: AtomicBool,
    rtt_ms: AtomicU32,
    stats: LinkStats,
    /// Video frames from this peer handed to the decoder, by track, since
    /// the meter last looked.
    frames_shown: [AtomicU32; 2],
    meter: Mutex<QualityMeter>,
    /// Voice loss on the way to us from this peer.
    audio_loss: Mutex<LossMeter>,
    /// Voice loss this peer reports from us, in percent.
    remote_loss: AtomicU32,
}

/// Counts voice packets lost on a link. Senders stop sending between words,
/// and those gaps are long; a gap of a few frames inside speech is loss.
#[derive(Default)]
struct LossMeter {
    last_seq: Option<u32>,
    received: u32,
    lost: u32,
    /// Smoothed loss, percent.
    percent: f32,
    reported: Option<u8>,
    reported_at: Option<Instant>,
}

/// A gap of more frames than this is a pause, not loss.
const MAX_LOSS_GAP: u32 = 5;

impl LossMeter {
    fn packet(&mut self, seq: u32) {
        match self.last_seq {
            Some(last) if seq > last => {
                let gap = seq - last - 1;
                if gap <= MAX_LOSS_GAP {
                    self.lost += gap;
                }
                self.last_seq = Some(seq);
            }
            // Late, after we counted it lost.
            Some(last) if last - seq <= MAX_LOSS_GAP => self.lost = self.lost.saturating_sub(1),
            _ => self.last_seq = Some(seq),
        }
        self.received += 1;
    }

    /// Folds in the last interval. Returns a new percentage to report, when
    /// it changed enough or it's been a while.
    fn update(&mut self) -> Option<u8> {
        let total = self.received + self.lost;
        // Half a second of speech at least, or it's noise.
        if total >= 25 {
            let now = 100.0 * self.lost as f32 / total as f32;
            // Rise fast, fall slowly: a burst of loss should get FEC now.
            let k = if now > self.percent { 0.6 } else { 0.2 };
            self.percent += (now - self.percent) * k;
            self.received = 0;
            self.lost = 0;
        }
        let p = self.percent.round().clamp(0.0, 100.0) as u8;
        let stale = self
            .reported_at
            .is_none_or(|t| t.elapsed() > Duration::from_secs(20));
        let changed = self
            .reported
            .is_none_or(|r| r.abs_diff(p) >= 2 || (p == 0) != (r == 0));
        if changed || stale {
            self.reported = Some(p);
            self.reported_at = Some(Instant::now());
            Some(p)
        } else {
            None
        }
    }
}

/// Turns running totals into the rates in a [`LinkQuality`].
struct QualityMeter {
    at: Instant,
    udp_tx: u64,
    udp_rx: u64,
    sent_packets: u64,
    lost_packets: u64,
    frames_lost: u32,
    last: LinkQuality,
}

impl QualityMeter {
    fn new(conn: &Connection) -> Self {
        let s = conn.stats();
        Self {
            at: Instant::now(),
            udp_tx: s.udp_tx.bytes,
            udp_rx: s.udp_rx.bytes,
            sent_packets: s.sent_packets,
            lost_packets: s.lost_packets,
            frames_lost: 0,
            last: LinkQuality::default(),
        }
    }
}

/// Counters for the log, reset each time they are written.
#[derive(Default)]
struct LinkStats {
    audio_rx: AtomicU32,
    frames_sent: AtomicU32,
    frames_late: AtomicU32,
    frames_rx: AtomicU32,
    frames_rx_lost: AtomicU32,
    keyframes_asked: AtomicU32,
    last: Mutex<Option<Instant>>,
}

impl LinkShared {
    /// Whether this link stays when the peer opens `new` out of turn. It
    /// does while it is fresh, or if `new` comes from another of their PCs;
    /// otherwise the PC we had a link to is starting over.
    fn beats(&self, new: &Connection) -> bool {
        self.conn.close_reason().is_none()
            && (self.up_since.elapsed() < DUPLICATE_WINDOW
                || self.conn.remote_id() != new.remote_id())
    }

    /// Measures the link since the last call and returns the result.
    fn measure(&self) -> LinkQuality {
        let s = self.conn.stats();
        let mut m = self.meter.lock().unwrap();
        let secs = m.at.elapsed().as_secs_f64().max(0.001);
        let kbps =
            |now: u64, then: u64| (now.saturating_sub(then) as f64 * 8.0 / 1000.0 / secs) as u32;
        let sent = s.sent_packets.saturating_sub(m.sent_packets);
        let lost = s.lost_packets.saturating_sub(m.lost_packets);
        let fps = |t: Track| {
            let n = self.frames_shown[t.idx()].swap(0, Ordering::Relaxed);
            ((n as f64 / secs) * 10.0).round() as f32 / 10.0
        };
        let mut q = LinkQuality {
            relayed: self.relayed.load(Ordering::Relaxed),
            rtt_ms: self.rtt_ms.load(Ordering::Relaxed),
            send_kbps: kbps(s.udp_tx.bytes, m.udp_tx),
            recv_kbps: kbps(s.udp_rx.bytes, m.udp_rx),
            packet_loss: if sent == 0 {
                0.0
            } else {
                ((lost as f64 * 1000.0 / sent as f64).round() / 10.0) as f32
            },
            voice_loss_in: self
                .audio_loss
                .lock()
                .unwrap()
                .percent
                .round()
                .clamp(0.0, 100.0) as u8,
            voice_loss_out: self.remote_loss.load(Ordering::Relaxed).min(100) as u8,
            camera_fps: fps(Track::Camera),
            screen_fps: fps(Track::Screen),
            frames_lost: std::mem::take(&mut m.frames_lost),
            grade: Grade::Good,
        };
        q.grade = q.grade();
        m.at = Instant::now();
        m.udp_tx = s.udp_tx.bytes;
        m.udp_rx = s.udp_rx.bytes;
        m.sent_packets = s.sent_packets;
        m.lost_packets = s.lost_packets;
        m.last = q.clone();
        q
    }

    /// Every 10 s, one line on how media to and from this peer is doing.
    fn log_stats(&self) {
        {
            let mut last = self.stats.last.lock().unwrap();
            if last.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
                return;
            }
            *last = Some(Instant::now());
        }
        let take = |a: &AtomicU32| a.swap(0, Ordering::Relaxed);
        // Read before logging, one lock at a time: a guard taken in the
        // macro's arguments lives to the end of the statement, and taking
        // the same lock again there never returns.
        let sent = |t: Track| {
            let tx = self.tx[t.idx()].lock().unwrap();
            (
                tx.describe(),
                tx.est_bps as u32 / 1000,
                tx.queue.as_millis() as u32,
            )
        };
        let (cam_sent, cam_kbps, cam_queue_ms) = sent(Track::Camera);
        let (screen_sent, screen_kbps, screen_queue_ms) = sent(Track::Screen);
        let audio_loss_in = self.audio_loss.lock().unwrap().percent.round() as u32;
        let packet_loss = self.meter.lock().unwrap().last.packet_loss;
        info!(
            peer = %self.id.fmt_short(),
            relayed = self.relayed.load(Ordering::Relaxed),
            rtt_ms = self.rtt_ms.load(Ordering::Relaxed),
            audio_rx = take(&self.stats.audio_rx),
            frames_sent = take(&self.stats.frames_sent),
            frames_late = take(&self.stats.frames_late),
            frames_rx = take(&self.stats.frames_rx),
            frames_rx_lost = take(&self.stats.frames_rx_lost),
            keyframes_asked = take(&self.stats.keyframes_asked),
            audio_loss_in,
            audio_loss_out = self.remote_loss.load(Ordering::Relaxed),
            watching_cam = self.watching[0].load(Ordering::Relaxed),
            watching_screen = self.watching[1].load(Ordering::Relaxed),
            cam_sent,
            screen_sent,
            cam_kbps,
            screen_kbps,
            cam_queue_ms,
            screen_queue_ms,
            packet_loss,
            "call media (last 10 s)"
        );
    }
}

/// Sending one of our tracks to one peer.
struct TrackTx {
    next_id: u32,
    need_key: bool,
    /// Frames sent and not yet acknowledged, by id.
    inflight: BTreeMap<u32, Instant>,
    /// What we think this link can carry for this track.
    est_bps: f64,
    min_ack: Option<Duration>,
    min_ack_at: Instant,
    /// The shortest queueing delay in the current [`QUEUE_WINDOW`], when the
    /// window started, and how many acknowledgements it has.
    window_queue: Duration,
    window_at: Instant,
    window_acks: u32,
    /// The standing queue the last full window showed.
    queue: Duration,
    last_decrease: Instant,
    last_increase: Instant,
    /// The rendition this peer should get, and the one it is getting until
    /// the other's next keyframe.
    rendition: Rendition,
    active: Rendition,
    /// How tall the peer shows this track, if it said. 0: not at all.
    height: Option<u16>,
    /// The estimate has come down since the full rendition was started.
    backed_off: bool,
    /// Too weak for the full rendition until then, and for how long that is
    /// tried next time.
    weak_until: Option<Instant>,
    weak_hold: Duration,
    promoted_at: Option<Instant>,
    /// Bumped to cancel every frame in flight.
    cancel: watch::Sender<u64>,
}

impl Default for TrackTx {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            next_id: 0,
            need_key: true,
            inflight: BTreeMap::new(),
            est_bps: 0.0,
            min_ack: None,
            min_ack_at: now,
            window_queue: Duration::MAX,
            window_at: now,
            window_acks: 0,
            queue: Duration::ZERO,
            last_decrease: now,
            last_increase: now,
            rendition: Rendition::Full,
            active: Rendition::Full,
            height: None,
            backed_off: false,
            weak_until: None,
            weak_hold: WEAK_HOLD,
            promoted_at: None,
            cancel: watch::channel(0).0,
        }
    }
}

impl TrackTx {
    /// The peer isn't showing this track now.
    fn hidden(&self) -> bool {
        self.height == Some(0)
    }

    /// The small rendition fills the peer's tile without upscaling.
    fn small(&self, low: &LowRendition) -> bool {
        self.height.is_some_and(|h| h as u32 <= low.height)
    }

    fn weak(&self, now: Instant) -> bool {
        self.weak_until.is_some_and(|t| now < t)
    }

    /// For the log.
    fn describe(&self) -> &'static str {
        match self.rendition {
            _ if self.hidden() => "hidden",
            Rendition::Full => "full",
            Rendition::Low => "low",
        }
    }

    /// Picks the rendition for this peer. `cap` is the most its path may
    /// carry, and `best` the most any peer that could use the full rendition
    /// takes (0 if there is none).
    fn choose(&mut self, now: Instant, cap: f64, best: f64, low: Option<&LowRendition>) {
        let Some(low) = low else {
            self.rendition = Rendition::Full;
            self.weak_until = None;
            return;
        };
        let full = self.rendition == Rendition::Full;
        if full && !self.small(low) && self.backed_off && self.est_bps.min(cap) < best * WEAK {
            // Trying the full one again failed soon after: wait longer.
            let failed = self
                .promoted_at
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(30));
            self.weak_hold = if failed {
                (self.weak_hold * 2).min(WEAK_HOLD_MAX)
            } else {
                WEAK_HOLD
            };
            self.weak_until = Some(now + self.weak_hold);
        }
        // With nobody better off there's nobody to slow down: the full
        // encoder then just follows this peer.
        let weak = best > 0.0 && (self.weak(now) || cap < best * WEAK);
        if self.small(low) || weak {
            self.rendition = Rendition::Low;
            return;
        }
        if !full && best > 0.0 {
            if self.est_bps < low.max_bps as f64 * 0.9 {
                // Struggles even with the small one.
                self.weak_until = Some(now + self.weak_hold);
                return;
            }
            // The estimate only grew as far as the small one needs. Try what
            // the others get, so they aren't slowed while we find out.
            self.est_bps = self.est_bps.max(best);
            self.backed_off = false;
            self.promoted_at = Some(now);
        }
        self.weak_until = None;
        self.rendition = Rendition::Full;
    }

    /// A frame was acknowledged `took` after it was sent. `min` and `max`
    /// bound the estimate.
    fn on_ack(&mut self, now: Instant, took: Duration, min: f64, max: f64, keyframe: bool) {
        if keyframe {
            // A keyframe is several times bigger than the frames the
            // baseline comes from: its longer transfer isn't a queue.
            return;
        }
        // The fastest acknowledgement is the link with no queue. Let it
        // drift up slowly, in case the route changed.
        if self.min_ack.is_none_or(|m| took < m)
            || now.duration_since(self.min_ack_at) > Duration::from_secs(20)
        {
            self.min_ack = Some(took);
            self.min_ack_at = now;
        }
        let base = self.min_ack.unwrap_or(took);
        self.window_queue = self.window_queue.min(took.saturating_sub(base));
        self.window_acks += 1;
        if self.window_acks < QUEUE_MIN_ACKS || now.duration_since(self.window_at) < QUEUE_WINDOW {
            return;
        }
        // Even the fastest frame of the window waited this long: that's a
        // standing queue, not one late packet.
        self.queue = std::mem::replace(&mut self.window_queue, Duration::MAX);
        self.window_at = now;
        self.window_acks = 0;
        let calm = now.duration_since(self.last_decrease);
        if self.queue > QUEUE_DELAY.max(base / 2) {
            self.decrease(now, 0.85, min);
        } else if self.queue < QUEUE_DELAY / 2
            && now.duration_since(self.last_increase) > Duration::from_secs(1)
            && calm > Duration::from_secs(2)
        {
            // Probe faster once the link has been fine for a while, so one
            // bad moment doesn't cost a minute of blurry video.
            let step = if calm > Duration::from_secs(5) {
                1.2
            } else {
                1.08
            };
            self.est_bps = (self.est_bps * step).min(max);
            self.last_increase = now;
        }
    }

    /// Lowers the estimate, but not below what the encoder is asked for at
    /// the least: from further down it would take minutes to climb back.
    fn decrease(&mut self, now: Instant, factor: f64, min: f64) {
        self.est_bps = (self.est_bps * factor).max(min.min(self.est_bps));
        self.last_decrease = now;
        self.backed_off = true;
    }

    /// A frame missed its deadline.
    fn on_loss(&mut self, now: Instant, min: f64) {
        if now.duration_since(self.last_decrease) > Duration::from_millis(200) {
            self.decrease(now, 0.6, min);
        }
        self.need_key = true;
        self.inflight.clear();
        self.cancel.send_modify(|g| *g += 1);
    }
}

/// Gives each watcher of a track (and the most its path may carry) its
/// rendition. Returns, for each rendition, the bitrate its slowest watcher
/// can take, within `min` and its `max`, and how many watchers it has.
fn plan_track(
    now: Instant,
    watchers: &[(&Mutex<TrackTx>, f64)],
    low: Option<&LowRendition>,
    min: u32,
    max: [u32; 2],
) -> [(u32, u32); 2] {
    let mut best = 0f64;
    for (tx, cap) in watchers {
        let tx = tx.lock().unwrap();
        if !tx.hidden() && !tx.weak(now) && !low.is_some_and(|l| tx.small(l)) {
            best = best.max(tx.est_bps.min(*cap));
        }
    }
    let mut slowest = [f64::MAX; 2];
    let mut plan = [(0, 0); 2];
    for (tx, cap) in watchers {
        let mut tx = tx.lock().unwrap();
        if tx.hidden() {
            continue;
        }
        tx.choose(now, *cap, best, low);
        let r = tx.rendition.idx();
        slowest[r] = slowest[r].min(tx.est_bps.min(*cap));
        plan[r].1 += 1;
    }
    for r in Rendition::ALL.map(Rendition::idx) {
        if plan[r].1 > 0 {
            plan[r].0 = (slowest[r] as u32).clamp(min, max[r].max(min));
        }
    }
    plan
}

/// Receiving one track from one peer, in order.
struct TrackRx {
    wanted: bool,
    /// Frames whose stream has started arriving, by id, and whether each
    /// is a keyframe.
    receiving: BTreeMap<u32, bool>,
    next: Option<u32>,
    held: BTreeMap<u32, VideoFrame>,
    gap_since: Option<Instant>,
    last_key_request: Option<Instant>,
}

impl Default for TrackRx {
    fn default() -> Self {
        Self {
            wanted: true,
            receiving: BTreeMap::new(),
            next: None,
            held: BTreeMap::new(),
            gap_since: None,
            last_key_request: None,
        }
    }
}

impl TrackRx {
    fn reset(&mut self) {
        // `receiving` stays: those streams are still arriving.
        self.next = None;
        self.held.clear();
        self.gap_since = None;
    }

    /// Takes a received frame and returns those now ready to decode, in
    /// order. Sets `want_key` if we need a keyframe to go on.
    fn accept(
        &mut self,
        id: u32,
        frame: VideoFrame,
        reorder_wait: Duration,
        want_key: &mut bool,
    ) -> Vec<VideoFrame> {
        let mut out = vec![];
        if !self.wanted {
            return out;
        }
        match self.next {
            None if !frame.keyframe => {
                // Unless a keyframe is on its way already: asking again
                // would only make the sender start another big one.
                if !self.receiving.values().any(|&key| key) {
                    *want_key = true;
                }
                return out;
            }
            None => self.next = Some(id),
            Some(next) if id < next && next - id < u32::MAX / 2 => return out,
            Some(_) => {}
        }
        self.held.insert(id, frame);
        if self.held.len() > MAX_HELD_FRAMES {
            // The gap isn't filling: drop what we hold and wait for a
            // keyframe rather than buffer without end.
            self.reset();
            *want_key = true;
            return out;
        }
        self.drain(&mut out);
        if self.held.is_empty() {
            self.gap_since = None;
            return out;
        }
        // A gap. A keyframe after it lets us skip ahead at once.
        if let Some(&key) = self.held.iter().find(|(_, f)| f.keyframe).map(|(id, _)| id) {
            self.held = self.held.split_off(&key);
            self.next = Some(key);
            self.drain(&mut out);
            self.gap_since = (!self.held.is_empty()).then(Instant::now);
            return out;
        }
        // A frame still arriving (a big keyframe, or one waiting for a
        // resent packet) isn't missing: the sender resets it if it misses
        // its deadline, and then we hear about it.
        let next = self.next.unwrap_or(id);
        let first_held = self.held.keys().next().copied().unwrap_or(next);
        if next < first_held && self.receiving.range(next..first_held).next().is_some() {
            return out;
        }
        let since = *self.gap_since.get_or_insert_with(Instant::now);
        if since.elapsed() > reorder_wait {
            // The missing frame isn't coming: wait for a keyframe.
            self.reset();
            *want_key = true;
        }
        out
    }

    fn drain(&mut self, out: &mut Vec<VideoFrame>) {
        while let Some(next) = self.next {
            let Some(f) = self.held.remove(&next) else {
                break;
            };
            out.push(f);
            self.next = Some(next.wrapping_add(1));
        }
    }

    /// Frame `id` was lost in transit (the sender gave up on it).
    fn lost(&mut self, id: u32, want_key: &mut bool) {
        // One we had already skipped past doesn't matter.
        if let Some(next) = self.next
            && id < next
            && next - id < u32::MAX / 2
        {
            return;
        }
        self.reset();
        *want_key = true;
    }
}

// ---- tasks ----

/// Keeps the encoders' bitrates current: a link that backs up should get
/// less within a moment, not at the next [`TICK`].
async fn rate_tick(call: Weak<CallState>) {
    let mut tick = tokio::time::interval(RATE_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let Some(call) = call.upgrade() else { return };
        call.update_bitrates();
    }
}

async fn call_tick(call: Weak<CallState>) {
    let mut tick = tokio::time::interval(TICK);
    loop {
        tick.tick().await;
        let Some(call) = call.upgrade() else { return };
        let Some(inner) = call.inner.upgrade() else {
            return;
        };
        let node = inner.node();
        // Paths: relayed or direct, and round trip.
        let links: Vec<_> = call
            .links
            .lock()
            .unwrap()
            .values()
            .map(|l| l.shared.clone())
            .collect();
        for link in &links {
            let was = (
                link.relayed.load(Ordering::Relaxed),
                link.rtt_ms.load(Ordering::Relaxed),
            );
            update_path(link);
            let now = (
                link.relayed.load(Ordering::Relaxed),
                link.rtt_ms.load(Ordering::Relaxed),
            );
            if was.0 != now.0 {
                info!(
                    peer = %link.id.fmt_short(),
                    relayed = now.0,
                    rtt_ms = now.1,
                    "call path changed"
                );
            }
            link.log_stats();
            let report = link.audio_loss.lock().unwrap().update();
            if let Some(percent) = report {
                let _ = link.control.try_send(Control::AudioLoss { percent });
            }
            if was.0 != now.0 || was.1.abs_diff(now.1) > (was.1 / 5).max(5) {
                call.emit(CallEvent::PeerLink {
                    peer: link.id,
                    relayed: now.0,
                    rtt_ms: now.1,
                });
            }
            let quality = link.measure();
            call.emit(CallEvent::PeerQuality {
                peer: link.id,
                quality,
            });
        }
        // Anyone announced in the call that we have no link to.
        let present: Vec<_> = {
            let presence = inner.presence.lock().unwrap();
            presence
                .get(&call.server)
                .map(|m| m.iter().map(|(id, e)| (*id, e.since)).collect())
                .unwrap_or_default()
        };
        for (peer, since) in present {
            if call.links.lock().unwrap().contains_key(&peer) {
                continue;
            }
            if call.me < peer || since.elapsed() > DIAL_FALLBACK_AFTER {
                spawn_dial(call.clone(), peer);
            }
        }
        drop(node);
    }
}

fn update_path(link: &LinkShared) {
    let paths = link.conn.paths();
    let selected = paths.iter().find(|p| p.is_selected());
    let (relayed, rtt) = match selected {
        Some(p) => (p.is_relay(), p.rtt()),
        None => (true, Duration::ZERO),
    };
    link.relayed.store(relayed, Ordering::Relaxed);
    link.rtt_ms.store(rtt.as_millis() as u32, Ordering::Relaxed);
}

fn spawn_dial(call: Arc<CallState>, peer: PublicKey) {
    match call.dialing.lock().unwrap().entry(peer) {
        hash_map::Entry::Occupied(_) => return,
        hash_map::Entry::Vacant(e) => e.insert(Instant::now()),
    };
    let weak = Arc::downgrade(&call);
    let rt = call.rt.clone();
    drop(call);
    rt.spawn(async move {
        let result = tokio::time::timeout(DIAL_TIMEOUT, dial(weak.clone(), peer)).await;
        let Some(call) = weak.upgrade() else { return };
        call.dialing.lock().unwrap().remove(&peer);
        match result {
            Ok(Ok((name, conn, send, recv))) => {
                let canonical = call.me < peer;
                call.add_link(peer, name, conn, send, recv, canonical);
            }
            Ok(Err(err)) => warn!(peer = %peer.fmt_short(), "call dial failed: {err:#}"),
            Err(_) => warn!(peer = %peer.fmt_short(), "call dial timed out"),
        }
    });
}

async fn dial(
    call: Weak<CallState>,
    peer: PublicKey,
) -> Result<(String, Connection, SendStream, RecvStream)> {
    let (node, server, name) = {
        let call = call.upgrade().context("call ended")?;
        let inner = call.inner.upgrade().context("node stopped")?;
        let node = inner.node();
        let name = node.display_name()?;
        (node, call.server, name)
    };
    // `peer` is an account: try all its PCs at once. Only the one in the
    // call takes it. One after another, a PC that is off would use up the
    // whole timeout before the right one was tried.
    let mut dials: FuturesUnordered<_> = node
        .endpoints_of(&peer)
        .into_iter()
        .map(|endpoint| dial_endpoint(&node, endpoint, server, &name))
        .collect();
    let mut last = anyhow!("no address for them");
    while let Some(result) = dials.next().await {
        match result {
            Ok(r) => return Ok(r),
            Err(e) => last = e,
        }
    }
    Err(last)
}

async fn dial_endpoint(
    node: &Node,
    endpoint: EndpointId,
    server: ServerId,
    name: &str,
) -> Result<(String, Connection, SendStream, RecvStream)> {
    let ep = &node.inner.endpoint;
    // Newer peers take a hello with our device certificate; older ones only
    // the original protocol.
    let (conn, v1) = match ep.connect(endpoint, CALL_ALPN_V1).await {
        Ok(c) => (c, true),
        Err(_) => (ep.connect(endpoint, CALL_ALPN).await?, false),
    };
    let (mut send, mut recv) = conn.open_bi().await?;
    let _ = send.set_priority(i32::MAX);
    let name = name.to_string();
    let hello = if v1 {
        Control::HelloV1 {
            server,
            name,
            cert: node.my_cert(),
        }
    } else {
        Control::Hello { server, name }
    };
    write_control(&mut send, &hello).await?;
    match read_control(&mut recv).await? {
        Control::Hello { server: s, name }
        | Control::HelloV1 {
            server: s, name, ..
        } if s == server => Ok((name, conn, send, recv)),
        _ => bail!("unexpected hello"),
    }
}

/// Accepts call connections from peers in our current call.
#[derive(Debug, Clone)]
pub(crate) struct CallHandler(pub(crate) Weak<Inner>);

impl ProtocolHandler for CallHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let (mut send, mut recv) = conn.accept_bi().await?;
        let hello = tokio::time::timeout(Duration::from_secs(10), read_control(&mut recv))
            .await
            .map_err(AcceptError::from_err)?
            .map_err(|e| AcceptError::from_err(std::io::Error::other(e)))?;
        let (server, name, cert) = match hello {
            Control::Hello { server, name } => (server, name, None),
            Control::HelloV1 { server, name, cert } => (server, name, cert),
            _ => {
                conn.close(CLOSE_REFUSED.into(), b"no hello");
                return Ok(());
            }
        };
        let Some(inner) = self.0.upgrade() else {
            return Ok(());
        };
        let node = inner.node();
        // The account calling: its endpoint's, or the one its certificate
        // names.
        let peer = node.account_of_conn(&conn, cert.as_deref());
        let call = inner.call.lock().unwrap().clone();
        drop(inner);
        let Some(call) = call.filter(|c| c.server == server) else {
            conn.close(CLOSE_REFUSED.into(), b"not in that call");
            return Ok(());
        };
        if node.is_banned(server, &peer) {
            conn.close(CLOSE_REFUSED.into(), b"banned");
            return Ok(());
        }
        let canonical = peer < call.me;
        if !canonical {
            let has_link = call
                .links
                .lock()
                .unwrap()
                .get(&peer)
                .is_some_and(|l| l.shared.beats(&conn));
            let dialing = call
                .dialing
                .lock()
                .unwrap()
                .get(&peer)
                .is_some_and(|since| since.elapsed() < DUPLICATE_WINDOW);
            if has_link || dialing {
                conn.close(CLOSE_DUPLICATE.into(), b"duplicate");
                return Ok(());
            }
        }
        let my_name = node.display_name().unwrap_or_default();
        let _ = send.set_priority(i32::MAX);
        write_control(
            &mut send,
            &Control::Hello {
                server,
                name: my_name,
            },
        )
        .await
        .map_err(|e| AcceptError::from_err(std::io::Error::other(e)))?;
        call.add_link(peer, name, conn.clone(), send, recv, canonical);
        // Keep the handler alive as long as the connection, as the router
        // expects.
        conn.closed().await;
        Ok(())
    }
}

/// A peer's display name, made safe to show.
fn safe_name(name: &str) -> String {
    beacon_core::display_safe(name, beacon_core::MAX_NAME_CHARS)
}

async fn write_control(send: &mut SendStream, msg: &Control) -> Result<()> {
    let body = postcard::to_stdvec(msg)?;
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&body);
    send.write_all(&buf).await?;
    Ok(())
}

async fn read_control(recv: &mut RecvStream) -> Result<Control> {
    Ok(postcard::from_bytes(&read_control_body(recv).await?)?)
}

async fn read_control_body(recv: &mut RecvStream) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_CONTROL {
        bail!("control message too large");
    }
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body).await?;
    Ok(body)
}

async fn control_writer(mut send: SendStream, mut rx: mpsc::Receiver<Control>) {
    while let Some(msg) = rx.recv().await {
        if write_control(&mut send, &msg).await.is_err() {
            return;
        }
    }
}

async fn control_reader(call: Weak<CallState>, link: Arc<LinkShared>, mut recv: RecvStream) {
    loop {
        let Ok(body) = read_control_body(&mut recv).await else {
            return;
        };
        // A message from a newer version we don't know: skip it, rather
        // than stop listening to this peer.
        let Ok(msg) = postcard::from_bytes::<Control>(&body) else {
            continue;
        };
        let Some(call) = call.upgrade() else { return };
        match msg {
            Control::Hello { name, .. } | Control::HelloV1 { name, .. } => {
                *link.name.lock().unwrap() = safe_name(&name)
            }
            Control::State(state) => {
                let Some(state) = state.checked() else {
                    debug!(peer = %link.id.fmt_short(), "ignoring invalid media state");
                    continue;
                };
                let old = std::mem::replace(&mut *link.remote.lock().unwrap(), state.clone());
                for track in Track::ALL {
                    // A new or re-encoded track: watch it (unless the app
                    // said not to) and start from a keyframe.
                    if state.track(track).is_some() && old.track(track) != state.track(track) {
                        let mut rx = link.rx[track.idx()].lock().unwrap();
                        rx.reset();
                        if rx.wanted {
                            // Size first, so it starts with the right one.
                            let want = call.wants.lock().unwrap().get(&(link.id, track)).copied();
                            if let Some(height) = want.and_then(|w| w.height) {
                                let _ = link.control.try_send(Control::Size { track, height });
                            }
                            let _ = link.control.try_send(Control::Watch { track, on: true });
                        }
                    }
                }
                call.emit(CallEvent::PeerState {
                    peer: link.id,
                    state,
                });
            }
            Control::Watch { track, on } => {
                link.watching[track.idx()].store(on, Ordering::Relaxed);
                // Read before taking the link's lock: never hold both.
                let (max, others) = {
                    let t = call.tracks[track.idx()].lock().unwrap();
                    (t.max_bps as f64, t.encoders[0].target as f64)
                };
                let watchers = call.links.lock().unwrap().len().max(1) as f64;
                let rendition = {
                    let mut tx = link.tx[track.idx()].lock().unwrap();
                    tx.need_key = true;
                    tx.inflight.clear();
                    tx.cancel.send_modify(|g| *g += 1);
                    if on && tx.est_bps == 0.0 {
                        // Start at half the chosen cap (at least the
                        // default start), then probe up from there. In a
                        // big call start with a share of a modest total, but
                        // not below what the others get already.
                        tx.est_bps = track
                            .start_bps()
                            .max(max / 2.0)
                            .min(START_TOTAL_BPS / watchers)
                            .max(others);
                        if max > 0.0 {
                            tx.est_bps = tx.est_bps.min(max);
                        }
                    }
                    tx.rendition
                };
                if on {
                    call.request_keyframe(track, rendition);
                }
                call.update_bitrates();
            }
            Control::Keyframe { track } => {
                let rendition = {
                    let mut tx = link.tx[track.idx()].lock().unwrap();
                    tx.need_key = true;
                    tx.rendition
                };
                call.request_keyframe(track, rendition);
            }
            Control::Size { track, height } => {
                {
                    let mut tx = link.tx[track.idx()].lock().unwrap();
                    if tx.hidden() {
                        // Frames were left out meanwhile.
                        tx.need_key = true;
                    }
                    tx.height = Some(height);
                }
                call.update_bitrates();
            }
            Control::AudioLoss { percent } => {
                link.remote_loss.store(percent as u32, Ordering::Relaxed);
                call.update_audio_loss();
            }
        }
    }
}

async fn datagram_reader(call: Weak<CallState>, link: Arc<LinkShared>) {
    let sink = match call.upgrade() {
        Some(c) => c.sink.clone(),
        None => return,
    };
    drop(call);
    while let Ok(d) = link.conn.read_datagram().await {
        if d.len() <= 5 {
            continue;
        }
        let seq = u32::from_le_bytes([d[1], d[2], d[3], d[4]]);
        match d[0] {
            DATAGRAM_AUDIO => {
                link.stats.audio_rx.fetch_add(1, Ordering::Relaxed);
                link.audio_loss.lock().unwrap().packet(seq);
                sink.audio(link.id, seq, &d[5..]);
            }
            // Only while the peer is sharing a screen.
            DATAGRAM_SCREEN_AUDIO if link.remote.lock().unwrap().screen.is_some() => {
                sink.screen_audio(link.id, seq, &d[5..]);
            }
            _ => {}
        }
    }
}

async fn frame_acceptor(call: Weak<CallState>, link: Arc<LinkShared>) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_FRAMES_RECEIVING));
    loop {
        // Wait for a free slot before taking the next stream; meanwhile QUIC
        // flow control holds the sender back.
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let Ok(recv) = link.conn.accept_uni().await else {
            return;
        };
        let (call, link) = (call.clone(), link.clone());
        tokio::spawn(async move {
            recv_frame(call, link, recv).await;
            drop(slot);
        });
    }
}

async fn recv_frame(call: Weak<CallState>, link: Arc<LinkShared>, mut recv: RecvStream) {
    let mut header = [0u8; FRAME_HEADER];
    if recv.read_exact(&mut header).await.is_err() {
        return;
    }
    let Some(track) = Track::from_u8(header[0]) else {
        return;
    };
    let flags = header[1];
    let layer = header[2];
    let id = u32::from_le_bytes(header[3..7].try_into().unwrap());
    let timestamp_us = u64::from_le_bytes(header[7..15].try_into().unwrap());
    let keyframe = flags & 1 != 0;
    link.rx[track.idx()]
        .lock()
        .unwrap()
        .receiving
        .insert(id, keyframe);
    let data = recv.read_to_end(MAX_FRAME).await;
    let rtt = Duration::from_millis(link.rtt_ms.load(Ordering::Relaxed).min(1000) as u64);
    let mut want_key = false;
    let Some(call) = call.upgrade() else { return };
    {
        let mut rx = link.rx[track.idx()].lock().unwrap();
        rx.receiving.remove(&id);
        // Forget streams that never finished (they were reset, or the
        // connection is going away) once they are far behind.
        while rx.receiving.len() > 256 {
            rx.receiving.pop_first();
        }
        let ready = match data {
            Ok(data) => {
                link.stats.frames_rx.fetch_add(1, Ordering::Relaxed);
                rx.accept(
                    id,
                    VideoFrame {
                        track,
                        rendition: Rendition::Full,
                        keyframe,
                        layer,
                        timestamp_us,
                        data: Bytes::from(data),
                    },
                    REORDER_WAIT + rtt,
                    &mut want_key,
                )
            }
            Err(_) => {
                link.stats.frames_rx_lost.fetch_add(1, Ordering::Relaxed);
                link.meter.lock().unwrap().frames_lost += 1;
                // The sender gave up on this frame (deadline): the next one
                // it sends will be a keyframe, so just wait for it.
                rx.lost(id, &mut false);
                vec![]
            }
        };
        // Still under the lock: each frame has its own task, and after it two
        // of them could hand their frames over in the wrong order.
        for frame in ready {
            link.frames_shown[frame.track.idx()].fetch_add(1, Ordering::Relaxed);
            call.sink.video(link.id, frame);
        }
    }
    if want_key {
        let mut rx = link.rx[track.idx()].lock().unwrap();
        let due = rx
            .last_key_request
            .is_none_or(|t| t.elapsed() > Duration::from_millis(300));
        if due {
            rx.last_key_request = Some(Instant::now());
            link.stats.keyframes_asked.fetch_add(1, Ordering::Relaxed);
            let _ = link.control.try_send(Control::Keyframe { track });
        }
    }
}

/// How long a frame may take to be acknowledged. A keyframe is several
/// times larger than other frames; on a slow link give it the time it needs
/// to get through (twice its transfer time at the estimated rate), or it
/// would miss its deadline over and over and the picture never start.
///
/// Either way a frame needs at least one round trip to be acknowledged, and
/// a second one if a packet of it is lost and resent; over a relay or a long
/// route that alone can pass a fixed deadline, which would reset every frame
/// and keep asking for keyframes. So the deadline grows with the round trip.
fn frame_deadline(frame: &VideoFrame, est_bps: f64, rtt: Duration) -> Duration {
    let rtt = rtt.min(Duration::from_secs(1));
    if !frame.keyframe {
        return DELTA_DEADLINE.max(rtt * 2 + Duration::from_millis(100));
    }
    let transfer = if est_bps > 0.0 {
        Duration::from_secs_f64(frame.data.len() as f64 * 8.0 / est_bps)
    } else {
        Duration::ZERO
    };
    (transfer * 2 + rtt * 2 + Duration::from_millis(200))
        .clamp(KEY_DEADLINE, Duration::from_secs(4))
}

async fn send_frame(
    call: Weak<CallState>,
    link: Arc<LinkShared>,
    frame: Arc<VideoFrame>,
    id: u32,
    deadline: Duration,
    mut cancel: watch::Receiver<u64>,
) {
    let track = frame.track;
    let start = Instant::now();
    let deadline = start + deadline;
    let generation = *cancel.borrow_and_update();

    let mut header = [0u8; FRAME_HEADER];
    header[0] = track as u8;
    header[1] = frame.keyframe as u8;
    header[2] = frame.layer;
    header[3..7].copy_from_slice(&id.to_le_bytes());
    header[7..15].copy_from_slice(&frame.timestamp_us.to_le_bytes());

    enum Outcome {
        Acked,
        Failed,
        Late,
        Cancelled,
    }
    let opened = tokio::time::timeout_at(deadline.into(), link.conn.open_uni()).await;
    let outcome = match opened {
        Ok(Ok(mut send)) => {
            // Older frames first; screen ahead of camera.
            let _ = send.set_priority(track.priority_base() - (id % (1 << 20)) as i32);
            let outcome = {
                let work = async {
                    send.write_all(&header).await?;
                    send.write_chunk(frame.data.clone()).await?;
                    send.finish()?;
                    match send.stopped().await? {
                        None => anyhow::Ok(()),
                        Some(code) => bail!("stopped by peer: {code}"),
                    }
                };
                tokio::select! {
                    r = work => if r.is_ok() { Outcome::Acked } else { Outcome::Failed },
                    _ = tokio::time::sleep_until(deadline.into()) => Outcome::Late,
                    _ = cancel.wait_for(|g| *g != generation) => Outcome::Cancelled,
                }
            };
            if matches!(outcome, Outcome::Late | Outcome::Cancelled) {
                let _ = send.reset(VarInt::from_u32(0));
            }
            outcome
        }
        Ok(Err(_)) => Outcome::Failed,
        Err(_) => Outcome::Late,
    };
    let Some(call) = call.upgrade() else { return };
    let max = {
        let t = call.tracks[track.idx()].lock().unwrap();
        t.max_bps(frame.rendition) as f64
    };
    let min = track.min_bps() as f64;
    let mut tx = link.tx[track.idx()].lock().unwrap();
    match outcome {
        Outcome::Acked => {
            link.stats.frames_sent.fetch_add(1, Ordering::Relaxed);
            tx.inflight.remove(&id);
            let now = Instant::now();
            tx.on_ack(now, now - start, min, max, frame.keyframe);
        }
        Outcome::Late => {
            link.stats.frames_late.fetch_add(1, Ordering::Relaxed);
            debug!(peer = %link.id.fmt_short(), ?track, id, "frame missed its deadline");
            tx.on_loss(Instant::now(), min);
            let rendition = tx.rendition;
            drop(tx);
            call.request_keyframe(track, rendition);
        }
        Outcome::Failed | Outcome::Cancelled => {
            tx.inflight.remove(&id);
        }
    }
}

async fn link_closed(call: Weak<CallState>, link: Arc<LinkShared>) {
    let id = link.conn.stable_id();
    link.conn.closed().await;
    if let Some(call) = call.upgrade() {
        call.remove_link(link.id, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(key: bool) -> VideoFrame {
        VideoFrame {
            track: Track::Camera,
            rendition: Rendition::Full,
            keyframe: key,
            layer: 0,
            timestamp_us: 0,
            data: Bytes::new(),
        }
    }

    #[test]
    fn held_frames_are_capped() {
        let mut rx = TrackRx::default();
        let mut want = false;
        rx.accept(0, frame(true), REORDER_WAIT, &mut want);
        // Frame 1 never comes, and a peer floods frames after the gap.
        for id in 2..(2 + MAX_HELD_FRAMES as u32) {
            rx.accept(id, frame(false), Duration::from_secs(60), &mut want);
        }
        assert!(!want);
        rx.accept(9999, frame(false), Duration::from_secs(60), &mut want);
        assert!(want, "past the cap it starts over from a keyframe");
        assert!(rx.held.is_empty());
    }

    #[test]
    fn odd_media_state_is_refused() {
        let track = |codec: &str, width| TrackInfo {
            codec: codec.into(),
            width,
            height: 720,
        };
        let state = |t: TrackInfo| MediaState {
            camera: Some(t),
            ..Default::default()
        };
        assert!(state(track("avc1.64002a", 1280)).checked().is_some());
        assert!(state(track("vp09.00.10.08", 1280)).checked().is_some());
        assert!(state(track("vp8\"><script>", 1280)).checked().is_none());
        assert!(state(track(&"a".repeat(65), 1280)).checked().is_none());
        assert!(state(track("vp8", 100_000)).checked().is_none());
        assert!(MediaState::default().checked().is_some());
    }

    #[test]
    fn reorder_waits_for_keyframe_then_orders() {
        let mut rx = TrackRx::default();
        let mut want = false;
        assert!(
            rx.accept(5, frame(false), REORDER_WAIT, &mut want)
                .is_empty()
        );
        assert!(want, "a delta first needs a keyframe");
        want = false;
        assert_eq!(rx.accept(6, frame(true), REORDER_WAIT, &mut want).len(), 1);
        // 8 before 7: held, then both.
        assert!(
            rx.accept(8, frame(false), REORDER_WAIT, &mut want)
                .is_empty()
        );
        assert_eq!(rx.accept(7, frame(false), REORDER_WAIT, &mut want).len(), 2);
        // Late duplicate is dropped.
        assert!(
            rx.accept(7, frame(false), REORDER_WAIT, &mut want)
                .is_empty()
        );
        assert!(!want);
    }

    #[test]
    fn reorder_skips_ahead_to_keyframe() {
        let mut rx = TrackRx::default();
        let mut want = false;
        rx.accept(0, frame(true), REORDER_WAIT, &mut want);
        // 1 and 2 lost, 3 is a keyframe: play it at once.
        assert!(
            rx.accept(4, frame(false), REORDER_WAIT, &mut want)
                .is_empty()
        );
        let out = rx.accept(3, frame(true), REORDER_WAIT, &mut want);
        assert_eq!(out.len(), 2);
        assert!(out[0].keyframe);
        assert!(!want);
    }

    /// A big keyframe still arriving while the small frames after it are
    /// already here: wait for it, don't ask for yet another keyframe. (On a
    /// real link this looped forever and the picture never started.)
    #[test]
    fn slow_keyframe_is_waited_for() {
        let mut rx = TrackRx::default();
        let mut want = false;
        rx.receiving.insert(0, true);
        let wait = Duration::ZERO;
        assert!(rx.accept(1, frame(false), wait, &mut want).is_empty());
        assert!(rx.accept(2, frame(false), wait, &mut want).is_empty());
        assert!(!want, "asked for a keyframe while one was arriving");
        rx.receiving.remove(&0);
        // Now playing from 0: 1 and 2 were dropped before it started, so
        // the next delta after a gap waits, and the gap is real.
        assert_eq!(rx.accept(0, frame(true), wait, &mut want).len(), 1);
        rx.receiving.insert(1, false);
        assert!(rx.accept(2, frame(false), wait, &mut want).is_empty());
        assert!(!want, "frame 1 is still arriving");
        rx.receiving.remove(&1);
        assert_eq!(rx.accept(1, frame(false), wait, &mut want).len(), 2);
    }

    #[test]
    fn stale_loss_is_ignored() {
        let mut rx = TrackRx::default();
        let mut want = false;
        rx.accept(5, frame(true), REORDER_WAIT, &mut want);
        rx.lost(3, &mut want);
        assert!(!want);
        assert_eq!(rx.accept(6, frame(false), REORDER_WAIT, &mut want).len(), 1);
        rx.lost(7, &mut want);
        assert!(want);
    }

    #[test]
    fn deadlines_grow_with_round_trip() {
        let mut f = frame(false);
        assert_eq!(
            frame_deadline(&f, 1e6, Duration::from_millis(20)),
            DELTA_DEADLINE
        );
        assert!(frame_deadline(&f, 1e6, Duration::from_millis(250)) >= Duration::from_millis(600));
        f.keyframe = true;
        f.data = Bytes::from(vec![0u8; 60_000]);
        // 60 KB at 250 kbps is ~2 s of transfer.
        assert!(
            frame_deadline(&f, 250_000.0, Duration::from_millis(150)) >= Duration::from_secs(4)
        );
    }

    #[test]
    fn loss_meter_tells_loss_from_pauses() {
        let mut m = LossMeter::default();
        // 100 frames of speech with every 10th lost, then a long pause,
        // then more speech: 10% loss, the pause isn't counted.
        for seq in 0..100u32 {
            if seq % 10 != 5 {
                m.packet(seq);
            }
        }
        for seq in 400..450u32 {
            m.packet(seq);
        }
        let first = m.update().unwrap();
        // 10 of 150 lost, smoothed up from 0 on the first report.
        assert!((3..=7).contains(&first), "{first}");
        for _ in 0..5 {
            for seq in 0..100u32 {
                if seq % 10 != 5 {
                    m.packet(1000 + seq);
                }
            }
            m.update();
        }
        assert!((m.percent - 10.0).abs() < 2.0, "{}", m.percent);
        // Clean from now on: it comes back down to 0 and says so.
        let mut last = None;
        for round in 0..30u32 {
            for seq in 0..100u32 {
                m.packet(5000 + round * 100 + seq);
            }
            if let Some(p) = m.update() {
                last = Some(p);
            }
        }
        assert_eq!(last, Some(0));
    }

    #[test]
    fn presence_signature() {
        let key = SecretKey::generate();
        let p = Presence::new(&key, ServerId::random(), true, "tyler");
        assert!(p.verify());
        let mut bad = p.clone();
        bad.in_call = false;
        assert!(!bad.verify());
    }

    /// Acknowledges a frame every 66 ms (15 fps) for `secs`, each taking what
    /// `took` says for its number, and returns the time after.
    fn run_acks(
        tx: &mut TrackTx,
        mut now: Instant,
        secs: u64,
        took: impl Fn(u32) -> u64,
    ) -> Instant {
        for i in 0..(secs * 15) as u32 {
            now += Duration::from_millis(66);
            tx.on_ack(now, Duration::from_millis(took(i)), 80e3, 1.5e6, false);
        }
        now
    }

    #[test]
    fn estimate_backs_off_on_queue_and_loss() {
        let mut tx = TrackTx {
            est_bps: 1_000_000.0,
            ..Default::default()
        };
        let now = run_acks(&mut tx, Instant::now(), 1, |_| 20);
        let before = tx.est_bps;
        let now = run_acks(&mut tx, now, 2, |_| 200);
        assert!(tx.est_bps < before * 0.7, "{}", tx.est_bps);
        let before = tx.est_bps;
        tx.on_loss(now + Duration::from_secs(5), 80e3);
        assert!(tx.est_bps < before * 0.7);
        assert!(tx.need_key);
    }

    /// From a real call: a direct 36 ms link with no loss to speak of, where
    /// the odd late frame took the camera from 900 to 0 kbps in 40 s.
    #[test]
    fn estimate_survives_jitter() {
        let mut tx = TrackTx {
            est_bps: 900_000.0,
            ..Default::default()
        };
        run_acks(&mut tx, Instant::now(), 60, |i| {
            if i % 4 == 3 { 150 } else { 36 }
        });
        assert_eq!(tx.est_bps, 1.5e6);
    }

    #[test]
    fn estimate_has_a_floor_and_recovers() {
        let mut tx = TrackTx {
            est_bps: 900_000.0,
            ..Default::default()
        };
        let now = run_acks(&mut tx, Instant::now(), 1, |_| 20);
        let now = run_acks(&mut tx, now, 15, |_| 250);
        assert_eq!(tx.est_bps, 80e3);
        run_acks(&mut tx, now, 30, |_| 20);
        assert_eq!(tx.est_bps, 1.5e6);
    }

    /// A watcher's link in [`simulate`]: what it can carry, with a queue
    /// that fills when it's given more.
    struct SimLink {
        capacity: f64,
        queued_bits: f64,
        tx: Mutex<TrackTx>,
        /// Bits it got over the last half of the run, and how long frames
        /// took there at worst.
        bits: f64,
        worst_ms: u64,
        switches: u32,
    }

    /// Plays `secs` of 30 fps video to links of these capacities.
    fn simulate(capacities: &[f64], low: Option<LowRendition>, secs: u32) -> Vec<SimLink> {
        let max = [1_500_000, low.map_or(1, |l| l.max_bps)];
        let mut links: Vec<_> = capacities
            .iter()
            .map(|&capacity| SimLink {
                capacity,
                queued_bits: 0.0,
                tx: Mutex::new(TrackTx {
                    est_bps: 900_000.0,
                    ..Default::default()
                }),
                bits: 0.0,
                worst_ms: 0,
                switches: 0,
            })
            .collect();
        let mut rates: [EncoderRate; 2] = Default::default();
        let start = Instant::now();
        let mut told_at = [start; 2];
        for i in 0..secs * 30 {
            let now = start + Duration::from_millis(i as u64 * 33);
            if i % 8 == 0 {
                let watchers: Vec<_> = links.iter().map(|l| (&l.tx, f64::MAX)).collect();
                let plan = plan_track(now, &watchers, low.as_ref(), 80_000, max);
                for r in 0..2 {
                    // Real time hardly passes here: stand in for it.
                    rates[r].last_emit = rates[r]
                        .last_emit
                        .and(Instant::now().checked_sub(now - told_at[r]));
                    if rates[r].change(plan[r].0).is_some() {
                        told_at[r] = now;
                    }
                }
            }
            for l in &mut links {
                let mut tx = l.tx.lock().unwrap();
                if tx.active != tx.rendition {
                    tx.active = tx.rendition;
                    tx.min_ack = None;
                    l.switches += 1;
                }
                let r = tx.active.idx();
                let bits = rates[r].target as f64 / 30.0;
                l.queued_bits = (l.queued_bits - l.capacity / 30.0).max(0.0) + bits;
                let took = Duration::from_secs_f64(0.03 + l.queued_bits / l.capacity);
                if took > DELTA_DEADLINE {
                    // Late: cancelled, with everything queued.
                    l.queued_bits = 0.0;
                    tx.on_loss(now, 80e3);
                } else {
                    tx.on_ack(now, took, 80e3, max[r] as f64, false);
                }
                if i >= secs * 15 {
                    l.bits += bits;
                    l.worst_ms = l.worst_ms.max(took.as_millis() as u64);
                }
            }
        }
        links
    }

    const LOW: LowRendition = LowRendition {
        height: 360,
        max_bps: 400_000,
    };

    /// Five friends with good links and one with a bad one: only the bad one
    /// gets a worse picture.
    #[test]
    fn one_weak_link_doesnt_slow_the_others() {
        let capacities = [10e6, 10e6, 10e6, 10e6, 10e6, 500e3];
        let kbps = |l: &SimLink| l.bits / 30.0 / 1000.0;
        let before = simulate(&capacities, None, 60);
        let after = simulate(&capacities, Some(LOW), 60);
        for (i, (b, a)) in before.iter().zip(&after).enumerate() {
            println!(
                "{:>5.1} Mbps link: {:>5.0} kbps before, {:>5.0} after, {} switches",
                capacities[i] / 1e6,
                kbps(b),
                kbps(a),
                a.switches
            );
        }
        assert!(kbps(&before[0]) < 600.0, "{}", kbps(&before[0]));
        for l in &after[..5] {
            assert!(kbps(l) > 1300.0, "{}", kbps(l));
            assert_eq!(l.switches, 0);
        }
        assert!(kbps(&after[5]) > 250.0, "{}", kbps(&after[5]));
        // It is tried again now and then, not over and over.
        assert!(after[5].switches <= 7, "{}", after[5].switches);
    }

    /// Alone, or all equally weak: everyone stays on the full encoder, which
    /// follows them, rather than paying for two.
    #[test]
    fn equal_links_share_one_rendition() {
        for links in [vec![500e3], vec![500e3; 4]] {
            for l in simulate(&links, Some(LOW), 60) {
                assert_eq!(l.tx.lock().unwrap().rendition, Rendition::Full);
                assert!(l.bits / 30.0 > 200e3, "{}", l.bits / 30.0);
            }
        }
    }

    #[test]
    fn small_tiles_get_the_small_rendition() {
        let watcher = |height| {
            Mutex::new(TrackTx {
                est_bps: 1_500_000.0,
                height,
                ..Default::default()
            })
        };
        let now = Instant::now();
        let max = [1_500_000, LOW.max_bps];
        let plan = |heights: &[Option<u16>], low| {
            let tx: Vec<_> = heights.iter().map(|h| watcher(*h)).collect();
            let w: Vec<_> = tx.iter().map(|t| (t, f64::MAX)).collect();
            plan_track(now, &w, low, 80_000, max)
        };
        // A version that doesn't say gets the full one; hidden gets nothing.
        let mixed = [None, Some(720), Some(214), Some(300), Some(0)];
        assert_eq!(plan(&mixed, Some(&LOW)), [(1_500_000, 2), (400_000, 2)]);
        // Nobody needs the full one: its encoder rests.
        assert_eq!(plan(&[Some(200)], Some(&LOW)), [(0, 0), (400_000, 1)]);
        // The app can't make a small one.
        assert_eq!(plan(&mixed, None), [(1_500_000, 4), (0, 0)]);
        assert_eq!(plan(&[Some(0)], Some(&LOW)), [(0, 0), (0, 0)]);
    }

    /// A tile made large gets what the others have at once, and doesn't pull
    /// them down to what the small one needed.
    #[test]
    fn enlarging_a_tile_keeps_the_others_rate() {
        let big = Mutex::new(TrackTx {
            est_bps: 1.5e6,
            height: Some(720),
            ..Default::default()
        });
        let grows = Mutex::new(TrackTx {
            est_bps: 400e3,
            height: Some(200),
            ..Default::default()
        });
        let w = [(&big, f64::MAX), (&grows, f64::MAX)];
        let max = [1_500_000, LOW.max_bps];
        let now = Instant::now();
        plan_track(now, &w, Some(&LOW), 80_000, max);
        assert_eq!(grows.lock().unwrap().rendition, Rendition::Low);
        grows.lock().unwrap().height = Some(700);
        let plan = plan_track(now, &w, Some(&LOW), 80_000, max);
        assert_eq!(plan, [(1_500_000, 2), (0, 0)]);
        // Through a relay it can't have it: the small one, at once.
        let w = [(&big, f64::MAX), (&grows, 250e3)];
        let plan = plan_track(now, &w, Some(&LOW), 80_000, max);
        assert_eq!(plan, [(1_500_000, 1), (250_000, 1)]);
    }
}
