//! Peer-to-peer networking: iroh QUIC connections, NAT traversal and
//! iroh-gossip topics for each server's text feed.
//!
//! Each server's text feed is one gossip topic, whose id is the server id.
//! New messages travel as CRDT updates over gossip. Gossip only reaches the
//! peers that are online, so whenever two peers become gossip neighbors they
//! also run a sync over [`SYNC_ALPN`]: each sends its feed version and gets
//! back the history it lacks. That is how a peer catches up on what was said
//! while it was offline, from whoever is online now.
//!
//! A server's creator can delete it for everyone: a signed deletion goes out
//! over gossip, and every peer that hears it keeps it and hands it to any
//! member who asks to sync that server later, so members who were offline
//! learn of it too.
//!
//! Each server also has one voice/video call; see the [`call`] module.
//! People who share a server can also message each other directly; see the
//! [`dm`] module.
//! Photos, GIFs and videos travel peer to peer as blobs, never through
//! gossip; see the [`media`] module.

use std::{
    collections::HashMap,
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use beacon_core::{
    Attachment, ChatMessage, DeviceCert, InviteExpiry, LegacyServerDeletion, Membership, ModAction,
    ModKind, PublicKey, SecretKey, Server, ServerDeletion, ServerId, ServerOwner,
};
use beacon_store::Store;
use bytes::Bytes;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl,
    address_lookup::memory::MemoryLookup,
    endpoint::{Connection, QuicTransportConfig, presets},
    protocol::{AcceptError, ProtocolHandler, Router},
};
use iroh_gossip::{Event as GossipEvent, Gossip, GossipReceiver, GossipSender, TopicId};
use n0_future::{StreamExt, task::AbortOnDropHandle};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tracing::{debug, warn};

pub mod account;
pub mod avatar;
pub mod call;
pub mod chat;
mod coalesce;
mod congestion;
pub mod devices;
pub mod dm;
mod event;
pub mod media;
pub mod people;
mod preview;
mod server_photo;
mod servers;
mod soundboard;
mod sync;
pub use account::ACCOUNT_ALPN;
pub use beacon_store::{Dm, FeedMessage, MessageState, Reaction, RosterEntry, Standing};
pub mod status;
pub use call::{
    CALL_ALPN, Call, CallEvent, CallPeer, Grade, LinkQuality, LowRendition, MediaSink, MediaState,
    Rendition, Track, TrackInfo, VideoFrame,
};
pub use chat::{MAX_SEARCH_RESULTS, MentionReason};
pub use dm::DM_ALPN;
pub use event::Event;
pub use media::{MEDIA_ALPN, MediaProgress};
pub use people::Person;
pub use status::PeerStatus;
pub use sync::SYNC_ALPN;
use sync::{SyncHandler, spawn_sync};

/// Largest gossip message. A full-size message body fits with room to spare.
const MAX_GOSSIP_MESSAGE: usize = 64 * 1024;
/// How often a topic re-syncs with its neighbors, to heal anything gossip
/// dropped.
const RESYNC_EVERY: Duration = Duration::from_secs(120);
/// How many remembered peers to try when rejoining a server.
const BOOTSTRAP_PEERS: usize = 8;
/// How long a peer stays on a deleted server's topic, so gossip can pass the
/// deletion on before it goes.
const DELETE_LINGER: Duration = Duration::from_secs(5);
/// How long quitting waits for goodbyes to go out: gossip only queues them,
/// and closing the connections drops what is queued.
const GOODBYE_LINGER: Duration = Duration::from_millis(250);
/// Longest server name, in characters. Longer names in invites are cut.
pub const MAX_SERVER_NAME_CHARS: usize = 100;
/// How many messages [`Node::messages`] returns by default.
pub const DEFAULT_HISTORY: usize = 500;

/// How the node reaches other peers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum NetMode {
    /// n0's public relays and address lookup: works across NATs and the
    /// internet. The default.
    #[default]
    Internet,
    /// Direct addresses only, with no relays or lookup services. Used in
    /// tests, and on a LAN with no internet access.
    LocalOnly,
    /// Like [`NetMode::Internet`], but through these relays instead of
    /// n0's public ones, e.g. a self-hosted `iroh-relay` without the public
    /// relays' rate limits.
    CustomRelays(Vec<RelayUrl>),
}

/// Gossip payload. An enum so later versions can add presence, typing, etc.
#[derive(Debug, Serialize, Deserialize)]
enum Wire {
    /// A CRDT update with one or more new messages.
    Update(Vec<u8>),
    /// Someone joined or left the server's call.
    Presence(call::Presence),
    /// The owner deleted the server (an encoded [`ServerDeletion`]).
    Delete(Vec<u8>),
    /// Someone's profile (an encoded [`beacon_core::Profile`]). Versions
    /// from before profiles can't decode this and ignore it.
    Profile(Vec<u8>),
    /// A server from before creators were recorded was deleted by the
    /// author of its first message (an encoded
    /// [`beacon_core::LegacyServerDeletion`]).
    DeleteLegacy(Vec<u8>),
    /// Someone's online status (an encoded [`beacon_core::Status`]).
    /// Versions from before statuses ignore it.
    Status(Vec<u8>),
    /// A PC that speaks for an account (an encoded
    /// [`beacon_core::DeviceCert`]). Versions from before multi-device
    /// ignore it.
    Device(Vec<u8>),
}

/// An invite to a server: its id, name and owner, plus peers to connect to.
#[derive(Debug, Clone)]
pub struct Ticket {
    pub server: Server,
    pub peers: Vec<EndpointAddr>,
    /// When the invite stops working, if it does.
    pub expiry: Option<InviteExpiry>,
}

/// How a [`Ticket`] is encoded. Each version adds fields at the end, so
/// older versions, which stop reading sooner, still accept new invites.
#[derive(Serialize, Deserialize)]
struct TicketWire {
    server: (ServerId, String),
    peers: Vec<EndpointAddr>,
    owner: Option<ServerOwner>,
    expiry: Option<InviteExpiry>,
}

/// An invite from a version that didn't let invites expire.
#[derive(Deserialize)]
struct TicketWireV2 {
    server: (ServerId, String),
    peers: Vec<EndpointAddr>,
    owner: Option<ServerOwner>,
}

/// An invite from a version that didn't record owners.
#[derive(Deserialize)]
struct TicketWireV1 {
    server: (ServerId, String),
    peers: Vec<EndpointAddr>,
}

impl Ticket {
    const PREFIX: &str = "beacon";

    /// True when the invite has an expiry and it has passed.
    pub fn expired(&self) -> bool {
        self.expiry
            .as_ref()
            .is_some_and(|e| beacon_core::now_ms() >= e.expires_at_ms)
    }
}

impl fmt::Display for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let wire = TicketWire {
            server: (self.server.id, self.server.name.clone()),
            peers: self.peers.clone(),
            owner: self.server.owner,
            expiry: self.expiry.clone(),
        };
        let bytes = postcard::to_stdvec(&wire).map_err(|_| fmt::Error)?;
        let mut text = data_encoding::BASE32_NOPAD.encode(&bytes);
        text.make_ascii_lowercase();
        write!(f, "{}{text}", Self::PREFIX)
    }
}

impl FromStr for Ticket {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let body = s
            .trim()
            .strip_prefix(Self::PREFIX)
            .ok_or_else(|| anyhow!("not a Beacon invite"))?;
        let bytes = data_encoding::BASE32_NOPAD
            .decode(body.to_ascii_uppercase().as_bytes())
            .context("invite is not valid base32")?;
        let wire = if let Ok(wire) = postcard::from_bytes::<TicketWire>(&bytes) {
            wire
        } else if let Ok(old) = postcard::from_bytes::<TicketWireV2>(&bytes) {
            TicketWire {
                server: old.server,
                peers: old.peers,
                owner: old.owner,
                expiry: None,
            }
        } else {
            let old: TicketWireV1 = postcard::from_bytes(&bytes).context("invite is damaged")?;
            TicketWire {
                server: old.server,
                peers: old.peers,
                owner: None,
                expiry: None,
            }
        };
        // An expiry that was changed after signing breaks the invite.
        if let Some(e) = &wire.expiry
            && (e.server != wire.server.0 || e.verify().is_err())
        {
            bail!("invite is damaged");
        }
        let (id, name) = wire.server;
        let name = beacon_core::display_safe(&name, MAX_SERVER_NAME_CHARS);
        Ok(Ticket {
            server: Server {
                id,
                name,
                // A claim that doesn't match the id is ignored.
                owner: wire.owner.filter(|o| o.owns(id)),
            },
            peers: wire.peers,
            expiry: wire.expiry,
        })
    }
}

/// A running Beacon peer: the iroh endpoint, gossip, the sync protocol and
/// the local store. Cheap to clone.
#[derive(Clone, Debug)]
pub struct Node {
    inner: Arc<Inner>,
}

struct Inner {
    endpoint: Endpoint,
    /// The account key: signs everything we write. The endpoint's key is
    /// this PC's own, and the same unless this PC was linked to an account
    /// made elsewhere.
    account: SecretKey,
    /// Proof that this PC's endpoint speaks for the account, when the two
    /// keys differ.
    cert: Option<DeviceCert>,
    /// Pending "link a PC" codes: secret, and when each expires.
    links: Mutex<Vec<([u8; 16], std::time::Instant)>>,
    gossip: Gossip,
    router: Mutex<Option<Router>>,
    lookup: MemoryLookup,
    store: Mutex<Store>,
    topics: Mutex<HashMap<ServerId, Topic>>,
    online: Mutex<HashMap<ServerId, usize>>,
    /// Each server's current gossip neighbors: who to ask for media first.
    neighbors: Mutex<HashMap<ServerId, Vec<EndpointId>>>,
    media: media::Media,
    mode: NetMode,
    events: broadcast::Sender<Event>,
    call: Mutex<Option<Arc<call::CallState>>>,
    presence: Mutex<HashMap<ServerId, HashMap<PublicKey, call::PresenceEntry>>>,
    presence_task: Mutex<Option<AbortOnDropHandle<()>>>,
    /// History syncs running, by server and peer.
    syncs: coalesce::Coalesce<(ServerId, EndpointId)>,
    /// Conversations with a sync running.
    dm_syncs: coalesce::Coalesce<(ServerId, dm::With)>,
    dm_task: Mutex<Option<AbortOnDropHandle<()>>>,
    avatar_fetches: avatar::Fetching,
    server_photo_fetches: server_photo::Fetching,
    statuses: status::Statuses,
    account_sync: account::AccountSync,
    /// The runtime the node started on, for work started from other
    /// threads (UI commands, audio callbacks).
    rt: tokio::runtime::Handle,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inner")
            .field("id", &self.endpoint.id())
            .finish()
    }
}

struct Topic {
    sender: GossipSender,
    _task: AbortOnDropHandle<()>,
}

impl Node {
    /// Opens the store at `db_path`, starts networking and rejoins every
    /// server the store knows. Media is kept in a folder beside the
    /// database, named after it (`beacon.db` keeps media in `beacon-media`).
    pub async fn spawn(db_path: impl AsRef<Path>, mode: NetMode) -> Result<Self> {
        let db_path = db_path.as_ref();
        let stem = db_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "beacon".into());
        let media_dir = db_path.with_file_name(format!("{stem}-media"));
        Self::spawn_with(Store::open(db_path)?, mode, Some(media_dir)).await
    }

    /// Starts a node on an open store, keeping media in memory only.
    pub async fn spawn_with_store(store: Store, mode: NetMode) -> Result<Self> {
        Self::spawn_with(store, mode, None).await
    }

    /// Starts a node on an open store, keeping media in `media_dir`, or in
    /// memory when it is `None`.
    pub async fn spawn_with(
        store: Store,
        mode: NetMode,
        media_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let secret_key = store.device_key()?;
        let account = store.secret_key()?;
        let cert = (account.public() != secret_key.public())
            .then(|| DeviceCert::new(&account, &secret_key, beacon_core::now_ms()));
        let lookup = MemoryLookup::new();
        let builder = match &mode {
            NetMode::Internet => Endpoint::builder(presets::N0),
            NetMode::LocalOnly => {
                Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
            }
            NetMode::CustomRelays(urls) => {
                Endpoint::builder(presets::N0).relay_mode(RelayMode::custom(urls.clone()))
            }
        };
        // Calls send each video frame on its own stream, so allow plenty of
        // streams. BBR keeps queues short, which is what calls need: Cubic fills
        // buffers until packets drop, adding latency.
        let transport = QuicTransportConfig::builder()
            .congestion_controller_factory(Arc::new(congestion::CallBbrConfig::default()))
            .max_concurrent_uni_streams(512u32.into())
            // Only calls send datagrams: voice, and a screenshare's sound.
            // On a stalled link the oldest are dropped past this, about a
            // third of a second of both, rather than played late.
            .datagram_send_buffer_size(16 * 1024)
            .build();
        let endpoint = builder
            .transport_config(transport)
            .secret_key(secret_key)
            .address_lookup(lookup.clone())
            .bind()
            .await?;
        let gossip = Gossip::builder()
            .max_message_size(MAX_GOSSIP_MESSAGE)
            .spawn(endpoint.clone());
        let media = media::Media::open(media_dir.as_deref(), &endpoint).await?;
        let (events, _) = broadcast::channel(1024);
        let node = Node {
            inner: Arc::new(Inner {
                endpoint: endpoint.clone(),
                account,
                cert,
                links: Mutex::new(Vec::new()),
                gossip: gossip.clone(),
                router: Mutex::new(None),
                lookup,
                store: Mutex::new(store),
                topics: Mutex::new(HashMap::new()),
                online: Mutex::new(HashMap::new()),
                neighbors: Mutex::new(HashMap::new()),
                media,
                mode,
                events,
                call: Mutex::new(None),
                presence: Mutex::new(HashMap::new()),
                presence_task: Mutex::new(None),
                syncs: Default::default(),
                dm_syncs: Default::default(),
                dm_task: Mutex::new(None),
                avatar_fetches: Default::default(),
                server_photo_fetches: Default::default(),
                statuses: Default::default(),
                account_sync: Default::default(),
                rt: tokio::runtime::Handle::current(),
            }),
        };
        let router = Router::builder(endpoint)
            .accept(iroh_gossip::ALPN, gossip)
            .accept(SYNC_ALPN, SyncHandler(Arc::downgrade(&node.inner)))
            .accept(CALL_ALPN, call::CallHandler(Arc::downgrade(&node.inner)))
            .accept(
                call::CALL_ALPN_V1,
                call::CallHandler(Arc::downgrade(&node.inner)),
            )
            .accept(MEDIA_ALPN, node.inner.media.protocol())
            .accept(DM_ALPN, dm::DmHandler(Arc::downgrade(&node.inner)))
            .accept(
                ACCOUNT_ALPN,
                account::AccountHandler(Arc::downgrade(&node.inner)),
            )
            .accept(
                devices::LINK_ALPN,
                devices::LinkHandler(Arc::downgrade(&node.inner)),
            )
            .spawn();
        *node.inner.router.lock().unwrap() = Some(router);
        let presence = tokio::spawn(call::presence_loop(Arc::downgrade(&node.inner)));
        *node.inner.presence_task.lock().unwrap() = Some(AbortOnDropHandle::new(presence));
        let retry = tokio::spawn(dm::retry_loop(Arc::downgrade(&node.inner)));
        *node.inner.dm_task.lock().unwrap() = Some(AbortOnDropHandle::new(retry));
        node.inner.statuses.start(Arc::downgrade(&node.inner));

        node.seed_account()?;
        let servers = node.store(|s| s.servers())?;
        for server in servers {
            let peers = node.known_peers(server.id);
            // Ask directly too: if the server was deleted while we were
            // away, the others have left its topic and only a sync tells us.
            for peer in &peers {
                spawn_sync(node.clone(), server.id, *peer);
            }
            node.open_topic(server.id, peers).await?;
            // Members from before join records: say we're here.
            if let Err(err) = node.record_membership(server.id, true).await {
                warn!(server = %server.id, "could not record membership: {err:#}");
            }
        }
        node.inner.account_sync.start(Arc::downgrade(&node.inner));
        // Catch up on direct messages, both ways, with whoever is online.
        for dm in node.dms()? {
            node.spawn_dm_sync(dm.id);
        }
        Ok(node)
    }

    /// Who we are: the account id, the same on each of our PCs. It signs
    /// what we write and is how friends know us.
    pub fn id(&self) -> PublicKey {
        self.inner.account.public()
    }

    /// This PC's endpoint id: where iroh connects to reach this PC. The
    /// same as [`Node::id`] unless this PC was linked to an account made
    /// elsewhere.
    pub fn endpoint_id(&self) -> EndpointId {
        self.inner.endpoint.id()
    }

    /// Waits until the node has a home relay, so invites it makes can be
    /// reached from the internet. Returns at once in local-only mode.
    pub async fn online(&self) {
        if self.inner.mode == NetMode::LocalOnly {
            return;
        }
        self.inner.endpoint.online().await;
    }

    /// Events for the UI.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.inner.events.subscribe()
    }

    fn store<T>(&self, f: impl FnOnce(&mut Store) -> beacon_store::Result<T>) -> Result<T> {
        let mut store = self.inner.store.lock().unwrap();
        Ok(f(&mut store)?)
    }

    pub fn display_name(&self) -> Result<String> {
        let name = self.store(|s| s.display_name())?;
        Ok(name.unwrap_or_else(|| format!("user-{}", self.id().fmt_short())))
    }

    /// An app setting this device saved, e.g. the desktop app's
    /// notification choices.
    pub fn setting(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.store(|s| s.setting(key))
    }

    pub fn set_setting(&self, key: &str, value: &[u8]) -> Result<()> {
        self.store(|s| s.set_setting(key, value))
    }

    pub fn set_display_name(&self, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            bail!("name can't be empty");
        }
        if self.store(|s| s.display_name())?.as_deref() == Some(name) {
            return Ok(());
        }
        self.store(|s| s.set_display_name(name))?;
        self.share_name(name)
    }

    pub fn servers(&self) -> Result<Vec<Server>> {
        self.store(|s| s.servers())
    }

    /// A backup of this identity (key, name and servers) as text,
    /// encrypted with `password`, or with none when it is empty. See
    /// [`beacon_store::backup`].
    pub fn backup_identity(&self, password: &str) -> Result<String> {
        Ok(self.store(|s| s.export_identity())?.to_text(password))
    }

    /// Makes this device the identity in a backup. Networking keeps the old
    /// identity until the node is restarted, so restart right after.
    pub fn restore_identity(&self, text: &str, password: &str) -> Result<beacon_store::Identity> {
        let identity = beacon_store::Identity::from_text(text, password)?;
        self.store(|s| s.restore_identity(&identity))?;
        Ok(identity)
    }

    /// The newest `limit` messages of a server, oldest first.
    ///
    /// Messages from people banned from the server are left out.
    pub fn messages(&self, server: ServerId, limit: usize) -> Result<Vec<ChatMessage>> {
        self.store(|s| {
            let banned = s.banned(server)?;
            let mut msgs = s.messages(server, limit)?;
            msgs.retain(|m| !banned.contains(&m.author));
            Ok(msgs)
        })
    }

    /// Number of peers in a server this peer is directly connected to.
    pub fn online_peers(&self, server: ServerId) -> usize {
        self.inner
            .online
            .lock()
            .unwrap()
            .get(&server)
            .copied()
            .unwrap_or(0)
    }

    /// Signs, stores and broadcasts a message.
    pub async fn send(&self, server: ServerId, body: &str) -> Result<ChatMessage> {
        self.send_with_media(server, body, vec![], &[]).await
    }

    /// Signs, stores and broadcasts a message with attachments (already
    /// added with [`Node::add_media`]) and previews of `preview_urls`
    /// (already fetched with [`Node::link_preview`]). Only the media's
    /// hashes go out with the message; peers fetch the bytes as they need
    /// them.
    pub async fn send_with_media(
        &self,
        server: ServerId,
        body: &str,
        attachments: Vec<Attachment>,
        preview_urls: &[String],
    ) -> Result<ChatMessage> {
        self.send_message(server, body, attachments, preview_urls, None, vec![])
            .await
    }

    /// Signs a new message, keeping its media and fetching its previews.
    pub(crate) async fn build_message(
        &self,
        server: ServerId,
        body: &str,
        attachments: Vec<Attachment>,
        preview_urls: &[String],
    ) -> Result<ChatMessage> {
        if let Some(dm) = self.dm(server)? {
            // Writing to someone allows their answers.
            self.allow_dm(&dm.peer)?;
        } else if !self.servers()?.iter().any(|s| s.id == server) {
            bail!("unknown server {server}");
        }
        let name = self.display_name()?;
        let key = self.inner.account.clone();
        self.keep_attachments(server, &attachments).await?;
        let mut previews = Vec::new();
        for url in preview_urls.iter().take(beacon_core::MAX_PREVIEWS) {
            // A preview that didn't load just isn't sent.
            if let Some(p) = self.cached_preview(url) {
                self.keep_attachments(server, p.image.as_slice()).await?;
                previews.push(p);
            }
        }
        Ok(ChatMessage::with_media(
            &key,
            server,
            &name,
            body,
            attachments,
            previews,
            beacon_core::now_ms(),
        )?)
    }

    /// Stops networking. The store is closed when the last clone drops.
    pub async fn shutdown(&self) -> Result<()> {
        if let Some(call) = self.call() {
            let server = call.server();
            drop(call);
            self.leave_call();
            // Tell the others now rather than letting our presence time out.
            let _ = tokio::time::timeout(Duration::from_millis(500), self.announce(server, false))
                .await;
        }
        let _ = tokio::time::timeout(Duration::from_millis(500), self.announce_offline()).await;
        // The goodbyes go out while the last account changes do.
        tokio::join!(tokio::time::sleep(GOODBYE_LINGER), self.stop_account_sync());
        self.inner.presence_task.lock().unwrap().take();
        self.inner.dm_task.lock().unwrap().take();
        self.inner.statuses.stop();
        self.inner.topics.lock().unwrap().clear();
        let router = self.inner.router.lock().unwrap().take();
        if let Some(router) = router {
            router.shutdown().await?;
        }
        self.inner.media.shutdown().await;
        Ok(())
    }

    async fn open_topic(&self, server: ServerId, mut bootstrap: Vec<EndpointId>) -> Result<()> {
        // Our other devices are in it too, so history moves between them
        // with no friend online.
        for device in self.endpoints_of(&self.id()) {
            if !bootstrap.contains(&device) {
                bootstrap.push(device);
            }
        }
        let topic = self
            .inner
            .gossip
            .subscribe(TopicId::from_bytes(server.0), bootstrap)
            .await?;
        let (sender, receiver) = topic.split();
        let task = tokio::spawn(topic_loop(Arc::downgrade(&self.inner), server, receiver));
        self.inner.topics.lock().unwrap().insert(
            server,
            Topic {
                sender,
                _task: AbortOnDropHandle::new(task),
            },
        );
        Ok(())
    }
}

impl Node {
    /// Who to look for in a server: our own other devices, then peers seen
    /// there lately.
    fn known_peers(&self, server: ServerId) -> Vec<EndpointId> {
        let mut peers = self.endpoints_of(&self.id());
        for peer in self
            .store(|s| s.peers(server, BOOTSTRAP_PEERS))
            .unwrap_or_default()
        {
            if !peers.contains(&peer) && peer != self.endpoint_id() {
                peers.push(peer);
            }
        }
        peers
    }
}

impl Inner {
    fn node(self: &Arc<Self>) -> Node {
        Node {
            inner: Arc::clone(self),
        }
    }
}

async fn topic_loop(inner: std::sync::Weak<Inner>, server: ServerId, mut rx: GossipReceiver) {
    let mut resync = tokio::time::interval(RESYNC_EVERY);
    resync.tick().await;
    loop {
        let event = tokio::select! {
            event = rx.next() => event,
            _ = resync.tick() => {
                let Some(inner) = inner.upgrade() else { return };
                let node = inner.node();
                let mut peers: Vec<_> = rx.neighbors().collect();
                if peers.is_empty() {
                    // Alone here: ask peers we have seen before directly, in
                    // case the server was deleted while we were away.
                    peers = node.known_peers(server);
                }
                for peer in peers {
                    spawn_sync(node.clone(), server, peer);
                }
                node.announce_profile(server).await;
                node.announce_device(server).await;
                continue;
            }
        };
        let Some(inner) = inner.upgrade() else { return };
        let node = inner.node();
        // We left or lost the server, and the topic only lingers so gossip
        // can pass that on: take nothing more from it.
        if !inner.topics.lock().unwrap().contains_key(&server) {
            continue;
        }
        let event = match event {
            Some(Ok(event)) => event,
            Some(Err(err)) => {
                warn!(%server, "gossip error: {err}");
                return;
            }
            None => return,
        };
        match event {
            GossipEvent::NeighborUp(peer) => {
                debug!(%server, peer = %peer.fmt_short(), "neighbor up");
                if let Err(err) = node.store(|s| s.add_peer(server, peer)) {
                    warn!("could not save peer: {err}");
                }
                // Nothing to fetch from someone banned; they get told when
                // they sync with us.
                if !node.is_banned(server, &peer) {
                    spawn_sync(node.clone(), server, peer);
                }
                node.on_neighbor_up(server);
                node.on_peer_online(node.account_of(&peer));
                node.on_status_neighbor_up(server);
                let n = node.clone();
                tokio::spawn(async move { n.announce_device(server).await });
            }
            GossipEvent::NeighborDown(peer) => {
                debug!(%server, peer = %peer.fmt_short(), "neighbor down");
                if node.account_of(&peer) == node.id() {
                    node.on_own_device_down(server);
                }
            }
            GossipEvent::Received(msg) => match postcard::from_bytes(&msg.content) {
                Ok(Wire::Update(update)) => match node.import(server, &update) {
                    // Part of it builds on history we lack: fetch it.
                    Ok(true) => spawn_sync(node.clone(), server, msg.delivered_from),
                    Ok(false) => {}
                    Err(err) => debug!(%server, "bad update: {err}"),
                },
                Ok(Wire::Presence(presence)) => node.on_presence(server, presence),
                Ok(Wire::Delete(bytes)) => node.on_deletion(server, &bytes),
                Ok(Wire::DeleteLegacy(bytes)) => node.on_legacy_deletion(server, &bytes),
                Ok(Wire::Profile(bytes)) => node.on_profile(server, &bytes),
                Ok(Wire::Status(bytes)) => node.on_status(server, &bytes),
                Ok(Wire::Device(bytes)) => {
                    node.on_device(&bytes);
                }
                Err(_) => debug!(%server, "ignoring undecodable gossip message"),
            },
            GossipEvent::Lagged => {
                for peer in rx.neighbors() {
                    spawn_sync(node.clone(), server, peer);
                }
            }
            _ => {}
        }
        let neighbors: Vec<_> = rx.neighbors().collect();
        // Our own other devices aren't company.
        let me = node.id();
        let online = neighbors
            .iter()
            .filter(|n| node.account_of(n) != me)
            .count();
        inner.neighbors.lock().unwrap().insert(server, neighbors);
        let changed = inner.online.lock().unwrap().insert(server, online) != Some(online);
        if changed {
            let _ = inner.events.send(Event::Peers { server, online });
        }
    }
}

impl Node {
    /// Imports remote history and announces new messages. Returns whether
    /// part of it is still waiting on history we lack.
    fn import(&self, server: ServerId, bytes: &[u8]) -> Result<bool> {
        let imported = self.store(|s| s.import(server, bytes))?;
        let banned = self.store(|s| s.banned(server))?;
        for msg in &imported.new_messages {
            if !banned.contains(&msg.author) {
                let _ = self.inner.events.send(Event::Message(msg.clone()));
            }
        }
        if let Some(repair) = imported.mod_repair.clone() {
            // Someone removed kicks or bans we accepted: put them back.
            warn!(%server, "a peer tampered with kicks or bans; repairing them");
            let node = self.clone();
            self.inner.rt.spawn(async move {
                node.broadcast_update(server, repair).await;
            });
        }
        if imported.members_changed {
            let _ = self.inner.events.send(Event::Members { server });
            self.check_standing(server);
        }
        if imported.sounds_changed {
            let _ = self.inner.events.send(Event::Sounds { server });
        }
        self.check_server_photo(server);
        self.announce_imported(server, &imported);
        if let Some(repair) = imported.repair {
            // Someone overwrote or removed messages we have: put them back
            // for everyone.
            warn!(%server, "a peer tampered with chat history; repairing it");
            let sender = self
                .inner
                .topics
                .lock()
                .unwrap()
                .get(&server)
                .map(|t| t.sender.clone());
            if let Some(sender) = sender
                && let Ok(wire) = postcard::to_stdvec(&Wire::Update(repair))
            {
                self.inner.rt.spawn(async move {
                    let _ = sender.broadcast(Bytes::from(wire)).await;
                });
            }
        }
        Ok(imported.pending)
    }
}

#[cfg(test)]
mod tests;
