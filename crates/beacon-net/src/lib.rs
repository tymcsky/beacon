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

pub mod avatar;
pub mod call;
pub mod chat;
mod congestion;
pub mod devices;
pub mod dm;
pub mod friends;
pub mod media;
mod preview;
pub use beacon_store::{
    Dm, FeedMessage, Friend, FriendRequest, MessageState, Reaction, RequestState, RosterEntry,
    Standing,
};
pub mod status;
pub use call::{
    CALL_ALPN, Call, CallEvent, CallPeer, Grade, LinkQuality, LowRendition, MediaSink, MediaState,
    Rendition, Track, TrackInfo, VideoFrame,
};
pub use chat::{MAX_SEARCH_RESULTS, MentionReason};
pub use dm::DM_ALPN;
pub use friends::FriendCode;
pub use media::{MEDIA_ALPN, MediaProgress};
pub use status::PeerStatus;

/// ALPN of the history sync protocol.
pub const SYNC_ALPN: &[u8] = b"beacon/chat-sync/0";
/// Largest gossip message. A full-size message body fits with room to spare.
const MAX_GOSSIP_MESSAGE: usize = 64 * 1024;
/// Largest sync request (a version vector) we accept.
const MAX_SYNC_REQUEST: usize = 64 * 1024;
/// Largest sync response (history) we accept.
const MAX_SYNC_RESPONSE: usize = 64 * 1024 * 1024;
/// How long a sync answer waits for the requester to hang up.
const SYNC_LINGER: Duration = Duration::from_secs(60);
/// How often a topic re-syncs with its neighbors, to heal anything gossip
/// dropped.
const RESYNC_EVERY: Duration = Duration::from_secs(120);
/// How many remembered peers to try when rejoining a server.
const BOOTSTRAP_PEERS: usize = 8;
/// How long a peer stays on a deleted server's topic, so gossip can pass the
/// deletion on before it goes.
const DELETE_LINGER: Duration = Duration::from_secs(5);
/// Starts a sync response from a peer that knows about deleted servers.
/// Older peers send bare history, which never starts with these bytes.
const SYNC_RESPONSE_MAGIC: &[u8] = b"beacon-sync-v2\0";
/// Longest server name, in characters. Longer names in invites are cut.
pub const MAX_SERVER_NAME_CHARS: usize = 100;
/// How many messages [`Node::messages`] returns by default.
pub const DEFAULT_HISTORY: usize = 500;

/// Something the UI should know about.
#[derive(Debug, Clone)]
pub enum Event {
    /// A message was added to a feed, by us or by a peer. For a direct
    /// message, `server` is the conversation's id (see [`Node::dms`]).
    Message(ChatMessage),
    /// The other person in a conversation got our messages up to its new
    /// [`Dm::delivered_ms`].
    DmDelivered { dm: ServerId },
    /// Our friend list or friend requests changed.
    Friends,
    /// Someone asked to be our friend. Sent once per request, after
    /// [`Event::Friends`]; see [`Node::accept_friend`].
    FriendRequest { peer: PublicKey, name: String },
    /// A message was edited, reacted to, pinned or unpinned, by us or by a
    /// peer. Carries its new state.
    MessageChanged(FeedMessage),
    /// A message from someone else mentions us, replies to us, or says
    /// @everyone or @here. Sent once, after its [`Event::Message`].
    Mention {
        message: ChatMessage,
        reason: MentionReason,
    },
    /// The number of directly connected peers in a server changed.
    Peers { server: ServerId, online: usize },
    /// Something about calls changed.
    Call(CallEvent),
    /// A media download made progress.
    MediaProgress(MediaProgress),
    /// A server's owner deleted it, so it is gone from this device too.
    ServerDeleted { server: ServerId, name: String },
    /// Someone joined, left, was kicked or banned; see [`Node::roster`].
    Members { server: ServerId },
    /// The server's creator kicked or banned this peer, so the server is
    /// gone from this device.
    Removed {
        server: ServerId,
        name: String,
        banned: bool,
    },
    /// Someone's profile photo changed, ours included: the checked copy in
    /// the media store, or `None` when they removed it.
    Avatar {
        peer: PublicKey,
        photo: Option<beacon_core::BlobHash>,
    },
    /// Someone's online status in a server changed; `None` when they went
    /// offline. See [`Node::statuses`].
    Status {
        server: ServerId,
        peer: PublicKey,
        status: Option<PeerStatus>,
    },
}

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

/// A sync request. Older peers send only the server and version and ignore
/// the trailing `flags`, which postcard lets them do.
#[derive(Debug, Serialize, Deserialize)]
struct SyncRequest {
    server: ServerId,
    version: Vec<u8>,
    /// [`SYNC_V2`] when the requester understands [`SyncResponse`].
    flags: u8,
}

/// The part of a [`SyncRequest`] every version sends.
#[derive(Debug, Deserialize)]
struct SyncRequestV1 {
    server: ServerId,
    version: Vec<u8>,
}

const SYNC_V2: u8 = 1;

/// A sync response to a peer that set [`SYNC_V2`], after
/// [`SYNC_RESPONSE_MAGIC`].
#[derive(Debug, Serialize, Deserialize)]
enum SyncResponse {
    /// History the requester lacks (empty if none).
    History(Vec<u8>),
    /// The server was deleted (an encoded [`ServerDeletion`]).
    Deleted(Vec<u8>),
    /// The server, from before creators were recorded, was deleted (an
    /// encoded [`beacon_core::LegacyServerDeletion`]).
    DeletedLegacy(Vec<u8>),
    /// The requester is banned (an encoded [`beacon_core::ModAction`]).
    Banned(Vec<u8>),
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
    /// Conversations with a sync running, and whether to run another after.
    dm_syncs: Mutex<HashMap<(ServerId, dm::With), bool>>,
    dm_task: Mutex<Option<AbortOnDropHandle<()>>>,
    /// Resends unanswered friend requests.
    friend_task: Mutex<Option<AbortOnDropHandle<()>>>,
    /// People we are sending a friend request (or our answer) to right now.
    friend_asks: Mutex<std::collections::HashSet<PublicKey>>,
    avatar_fetches: avatar::Fetching,
    statuses: status::Statuses,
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
                dm_syncs: Mutex::new(HashMap::new()),
                dm_task: Mutex::new(None),
                friend_task: Mutex::new(None),
                friend_asks: Mutex::new(Default::default()),
                avatar_fetches: Default::default(),
                statuses: Default::default(),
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
                friends::FRIEND_ALPN,
                friends::FriendHandler(Arc::downgrade(&node.inner)),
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
        let asks = tokio::spawn(friends::retry_loop(Arc::downgrade(&node.inner)));
        *node.inner.friend_task.lock().unwrap() = Some(AbortOnDropHandle::new(asks));
        node.inner.statuses.start(Arc::downgrade(&node.inner));

        let servers = node.store(|s| s.servers())?;
        for server in servers {
            let peers = node.store(|s| s.peers(server.id, BOOTSTRAP_PEERS))?;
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
        node.remember_friend_addrs();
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
        self.store(|s| s.set_display_name(name))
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

    /// Creates a new server with this peer as its only member.
    pub async fn create_server(&self, name: &str) -> Result<Server> {
        let name = beacon_core::display_safe(name, MAX_SERVER_NAME_CHARS);
        if name.is_empty() {
            bail!("beacon name can't be empty");
        }
        let name = name.as_str();
        let server = Server::create(self.id(), name);
        self.store(|s| s.add_server(&server))?;
        self.open_topic(server.id, vec![]).await?;
        self.record_membership(server.id, true).await?;
        Ok(server)
    }

    /// Joins a server from an invite. Returns at once; history arrives as
    /// peers connect.
    pub async fn join(&self, ticket: &str) -> Result<Server> {
        let ticket: Ticket = ticket.parse()?;
        if ticket.expired() {
            bail!(
                "this invite to {} has expired; ask for a new one",
                ticket.server.name
            );
        }
        let me = self.id();
        let mut peers = Vec::new();
        for addr in ticket.peers {
            if addr.id == me {
                continue;
            }
            peers.push(addr.id);
            if !addr.is_empty() {
                self.inner.lookup.add_endpoint_info(addr);
            }
        }
        let server = ticket.server;
        if self.store(|s| s.is_deleted(server.id))? {
            bail!("{} was deleted by the person who made it", server.name);
        }
        let added = self.store(|s| {
            let added = s.add_server(&server)?;
            for peer in &peers {
                s.add_peer(server.id, *peer)?;
            }
            Ok(added)
        })?;
        for peer in &peers {
            spawn_sync(self.clone(), server.id, *peer);
        }
        if added {
            self.open_topic(server.id, peers).await?;
        } else if let Some(topic) = self.inner.topics.lock().unwrap().get(&server.id) {
            // Already a member: just try the invite's peers too.
            let sender = topic.sender.clone();
            tokio::spawn(async move { sender.join_peers(peers).await.ok() });
        }
        self.record_membership(server.id, true).await?;
        Ok(server)
    }

    /// Makes an invite for a server, listing this peer and a few others
    /// recently seen there.
    pub fn ticket(&self, server: ServerId) -> Result<Ticket> {
        let server = self
            .servers()?
            .into_iter()
            .find(|s| s.id == server)
            .ok_or_else(|| anyhow!("unknown server {server}"))?;
        let mut peers = vec![self.inner.endpoint.addr()];
        let others = self.store(|s| s.peers(server.id, 3))?;
        peers.extend(others.into_iter().map(EndpointAddr::from));
        Ok(Ticket {
            server,
            peers,
            expiry: None,
        })
    }

    /// Makes an invite that stops working after `valid_for`, or never with
    /// `None`. Newer versions refuse it once it expires; older ones ignore
    /// the expiry.
    pub fn ticket_expiring(&self, server: ServerId, valid_for: Option<Duration>) -> Result<Ticket> {
        let mut ticket = self.ticket(server)?;
        ticket.expiry = valid_for.map(|d| {
            InviteExpiry::new(
                &self.inner.account,
                server,
                beacon_core::now_ms().saturating_add(d.as_millis() as u64),
            )
        });
        Ok(ticket)
    }

    /// Leaves a server and deletes its history from this device.
    ///
    /// Before going, it records the leave in the server's feed and sends it
    /// to whoever is online, so friends see you leave; friends who are
    /// offline get it when they next sync with any of them.
    pub async fn leave(&self, server: ServerId) -> Result<()> {
        if self.is_dm(server) {
            bail!("that is a conversation, not a server");
        }
        if let Err(err) = self.record_membership(server, false).await {
            warn!(%server, "could not record leaving: {err:#}");
        }
        self.forget_server(server, true);
        self.store(|s| s.remove_server(server))
    }

    /// Everyone's newest join or leave record in a server.
    pub fn members(&self, server: ServerId) -> Result<Vec<Membership>> {
        self.store(|s| s.members(server))
    }

    /// Records that this peer joined or left a server, and broadcasts it.
    /// Does nothing when the newest record already says so.
    async fn record_membership(&self, server: ServerId, joined: bool) -> Result<()> {
        let me = self.id();
        let mine = self.members(server)?.into_iter().find(|m| m.member == me);
        if mine.as_ref().is_some_and(|m| m.joined == joined) {
            return Ok(());
        }
        // Newer than our last record even if the clock went backwards.
        let at = beacon_core::now_ms().max(mine.map_or(0, |m| m.at_ms + 1));
        let name = beacon_core::display_safe(&self.display_name()?, beacon_core::MAX_NAME_CHARS);
        let record = Membership::new(&self.inner.account, server, &name, joined, at)?;
        let update = self.store(|s| s.record_membership(&record))?;
        let _ = self.inner.events.send(Event::Members { server });
        let sender = self
            .inner
            .topics
            .lock()
            .unwrap()
            .get(&server)
            .map(|t| t.sender.clone());
        if let Some(sender) = sender {
            let wire = postcard::to_stdvec(&Wire::Update(update))?;
            // With no neighbors, it goes out with the next sync instead.
            if let Err(err) = sender.broadcast(Bytes::from(wire)).await {
                warn!(%server, "broadcast failed: {err}");
            }
        }
        Ok(())
    }

    /// True when this peer may delete `server` for everyone: it made the
    /// server or, for a server from before creators were recorded, wrote
    /// its first message.
    pub fn can_delete(&self, server: &Server) -> bool {
        let me = self.id();
        self.store(|s| s.can_delete(server, &me)).unwrap_or(false)
    }

    /// Deletes a server for every member. Only its creator can.
    pub async fn delete_server(&self, server: ServerId) -> Result<()> {
        let info = self
            .servers()?
            .into_iter()
            .find(|s| s.id == server)
            .ok_or_else(|| anyhow!("unknown server {server}"))?;
        if !self.can_delete(&info) {
            bail!("only the person who made {} can delete it", info.name);
        }
        let key = &self.inner.account;
        let now = beacon_core::now_ms();
        let (wire, deletion) = match info.owner {
            Some(owner) => {
                let d = ServerDeletion::new(key, owner, now)?;
                (Wire::Delete(d.to_bytes()), Ok(d))
            }
            None => {
                let d = LegacyServerDeletion::new(key, server, now);
                (Wire::DeleteLegacy(d.to_bytes()), Err(d))
            }
        };
        let sender = self
            .inner
            .topics
            .lock()
            .unwrap()
            .get(&server)
            .map(|t| t.sender.clone());
        if let Some(sender) = sender {
            let wire = postcard::to_stdvec(&wire)?;
            // Members who miss this hear it at their next sync with anyone
            // who did.
            if let Err(err) = sender.broadcast(Bytes::from(wire)).await {
                warn!(%server, "broadcast of deletion failed: {err}");
            }
        }
        self.forget_server(server, true);
        match deletion {
            Ok(d) => self.store(|s| s.delete_server(&d).map(|_| ()))?,
            Err(d) => self.store(|s| s.delete_legacy_server(&d))?,
        }
        Ok(())
    }

    /// Applies the deletion of a server from before creators were
    /// recorded, heard from a peer. Ignored unless it is valid, for
    /// `server`, and by the author of the server's first message.
    fn on_legacy_deletion(&self, server: ServerId, bytes: &[u8]) {
        let deletion = match LegacyServerDeletion::from_bytes(bytes) {
            Ok(d) if d.server == server => d,
            _ => {
                debug!(%server, "ignoring invalid deletion");
                return;
            }
        };
        let Some(info) = self
            .servers()
            .ok()
            .and_then(|all| all.into_iter().find(|s| s.id == server))
        else {
            return;
        };
        if !self
            .store(|s| s.can_delete(&info, &deletion.by))
            .unwrap_or(false)
        {
            debug!(%server, "ignoring deletion by someone who didn't make the server");
            return;
        }
        self.forget_server(server, true);
        match self.store(|s| s.delete_legacy_server(&deletion)) {
            Ok(()) => {
                let _ = self.inner.events.send(Event::ServerDeleted {
                    server,
                    name: info.name,
                });
            }
            Err(err) => warn!(%server, "could not delete server: {err:#}"),
        }
    }

    /// Applies an owner's deletion heard from a peer. Ignores it unless it
    /// is valid and for `server`.
    fn on_deletion(&self, server: ServerId, bytes: &[u8]) {
        let deletion = match ServerDeletion::from_bytes(bytes) {
            Ok(d) if d.server() == server => d,
            _ => {
                debug!(%server, "ignoring invalid deletion");
                return;
            }
        };
        let name = self
            .servers()
            .ok()
            .and_then(|all| all.into_iter().find(|s| s.id == server))
            .map(|s| s.name);
        self.forget_server(server, true);
        match self.store(|s| s.delete_server(&deletion)) {
            Ok(true) => {
                let _ = self.inner.events.send(Event::ServerDeleted {
                    server,
                    name: name.unwrap_or_default(),
                });
            }
            Ok(false) => {}
            Err(err) => warn!(%server, "could not delete server: {err:#}"),
        }
    }

    /// Drops everything this node holds in memory for a server: its call,
    /// presence, topic and media. With `linger`, the topic stays up a few
    /// more seconds so gossip can pass on a deletion.
    fn forget_server(&self, server: ServerId, linger: bool) {
        if self.call().is_some_and(|c| c.server() == server) {
            self.leave_call();
            let _ = self
                .inner
                .events
                .send(Event::Call(CallEvent::Ended { server }));
        }
        self.inner.presence.lock().unwrap().remove(&server);
        self.forget_statuses(server);
        let topic = self.inner.topics.lock().unwrap().remove(&server);
        if linger && let Some(topic) = topic {
            self.inner.rt.spawn(async move {
                tokio::time::sleep(DELETE_LINGER).await;
                drop(topic);
            });
        }
        self.inner.online.lock().unwrap().remove(&server);
        self.inner.neighbors.lock().unwrap().remove(&server);
        self.forget_media(server);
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

    /// Where everyone stands in a server: joined, left, kicked or banned.
    pub fn roster(&self, server: ServerId) -> Result<Vec<beacon_store::RosterEntry>> {
        self.store(|s| s.roster(server))
    }

    /// True when `peer` (an account, or an endpoint of one) is banned from
    /// `server`.
    pub fn is_banned(&self, server: ServerId, peer: &PublicKey) -> bool {
        let account = self.account_of(peer);
        self.store(|s| s.is_banned(server, &account))
            .unwrap_or(false)
    }

    /// Kicks, bans or unbans someone. Only the server's creator can.
    /// Everyone online hears it at once, and the rest at their next sync.
    pub async fn moderate(&self, server: ServerId, target: PublicKey, kind: ModKind) -> Result<()> {
        if target == self.id() {
            bail!("you can't do that to yourself");
        }
        let info = self
            .servers()?
            .into_iter()
            .find(|s| s.id == server)
            .ok_or_else(|| anyhow!("unknown server {server}"))?;
        if !self.can_delete(&info) {
            bail!("only the person who made {} can do that", info.name);
        }
        let name = self
            .roster(server)?
            .into_iter()
            .find(|e| e.member == target)
            .map(|e| e.name)
            .unwrap_or_default();
        // Newer than any earlier action on them, even if the clock went back.
        let last = self
            .store(|s| s.mod_actions(server))?
            .into_iter()
            .filter(|a| a.target == target)
            .map(|a| a.at_ms + 1)
            .max()
            .unwrap_or(0);
        let at = beacon_core::now_ms().max(last);
        let action = ModAction::new(&self.inner.account, server, target, &name, kind, at)?;
        let update = self.store(|s| s.record_mod_action(&action))?;
        let _ = self.inner.events.send(Event::Members { server });
        self.broadcast_update(server, update).await;
        Ok(())
    }

    /// Applies a ban on this peer that a member answered a sync with. Ignored
    /// unless it is valid: signed by someone who may moderate the server,
    /// as far as this device can tell.
    fn on_banned(&self, server: ServerId, bytes: &[u8]) {
        let action = match ModAction::from_bytes(bytes) {
            Ok(a) if a.server == server && a.target == self.id() && a.kind == ModKind::Ban => a,
            _ => {
                debug!(%server, "ignoring invalid ban");
                return;
            }
        };
        if let Err(err) = self.store(|s| s.record_mod_action(&action)) {
            debug!(%server, "ignoring ban we can't check: {err:#}");
            return;
        }
        self.check_standing(server);
    }

    /// Removes a server from this device if its creator kicked or banned
    /// this peer.
    fn check_standing(&self, server: ServerId) {
        let me = self.id();
        let Ok(roster) = self.roster(server) else {
            return;
        };
        let Some(entry) = roster.into_iter().find(|e| e.member == me) else {
            return;
        };
        let banned = match entry.standing {
            beacon_store::Standing::Kicked => false,
            beacon_store::Standing::Banned => true,
            _ => return,
        };
        let name = self
            .servers()
            .ok()
            .and_then(|all| all.into_iter().find(|s| s.id == server))
            .map(|s| s.name)
            .unwrap_or_default();
        self.forget_server(server, true);
        if let Err(err) = self.store(|s| s.remove_server(server)) {
            warn!(%server, "could not remove server: {err:#}");
            return;
        }
        let _ = self.inner.events.send(Event::Removed {
            server,
            name,
            banned,
        });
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
            if !self.are_friends(&dm.peer) {
                bail!("you can only message friends");
            }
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
        self.inner.presence_task.lock().unwrap().take();
        self.inner.dm_task.lock().unwrap().take();
        self.inner.friend_task.lock().unwrap().take();
        self.inner.statuses.stop();
        self.inner.topics.lock().unwrap().clear();
        let router = self.inner.router.lock().unwrap().take();
        if let Some(router) = router {
            router.shutdown().await?;
        }
        self.inner.media.shutdown().await;
        Ok(())
    }

    async fn open_topic(&self, server: ServerId, bootstrap: Vec<PublicKey>) -> Result<()> {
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
                    peers = node.store(|s| s.peers(server, BOOTSTRAP_PEERS)).unwrap_or_default();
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
        // Deleted, and only lingering so gossip can pass that on.
        if node.store(|s| s.is_deleted(server)).unwrap_or(false) {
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
        let online = neighbors.len();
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

    /// Fetches from `peer` the history of `server` that we lack.
    async fn sync_with(&self, server: ServerId, peer: EndpointId) -> Result<()> {
        let version = self.store(|s| s.version(server))?;
        let conn = self.inner.endpoint.connect(peer, SYNC_ALPN).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        let request = postcard::to_stdvec(&SyncRequest {
            server,
            version,
            flags: SYNC_V2,
        })?;
        send.write_all(&request).await?;
        send.finish()?;
        let response = recv.read_to_end(MAX_SYNC_RESPONSE).await?;
        conn.close(0u32.into(), b"done");
        let history = match response.strip_prefix(SYNC_RESPONSE_MAGIC) {
            Some(rest) => match postcard::from_bytes::<SyncResponse>(rest)? {
                SyncResponse::History(history) => history,
                SyncResponse::Deleted(deletion) => {
                    self.on_deletion(server, &deletion);
                    return Ok(());
                }
                SyncResponse::DeletedLegacy(deletion) => {
                    self.on_legacy_deletion(server, &deletion);
                    return Ok(());
                }
                SyncResponse::Banned(action) => {
                    self.on_banned(server, &action);
                    return Ok(());
                }
            },
            // An older peer: bare history.
            None => response,
        };
        if !history.is_empty() {
            self.import(server, &history)?;
        }
        Ok(())
    }
}

fn spawn_sync(node: Node, server: ServerId, peer: EndpointId) {
    tokio::spawn(async move {
        if let Err(err) = node.sync_with(server, peer).await {
            debug!(%server, peer = %peer.fmt_short(), "sync failed: {err:#}");
        }
    });
}

impl Node {
    /// Answers a sync request: the history the requester lacks, or, for a
    /// requester that understands it, the server's deletion.
    fn sync_response(&self, request: &[u8], requester: &PublicKey) -> Result<Vec<u8>> {
        let (v2, server, version) = match postcard::from_bytes::<SyncRequest>(request) {
            Ok(req) => (req.flags & SYNC_V2 != 0, req.server, req.version),
            Err(_) => {
                let req: SyncRequestV1 = postcard::from_bytes(request)?;
                (false, req.server, req.version)
            }
        };
        // Only answer for servers we are in, or that we saw deleted. Knowing
        // the server id is what makes someone a member. Conversations' ids
        // can be worked out by anyone, so they are only ever synced with
        // their other person, over the direct message protocol.
        if self.is_dm(server) {
            bail!("not a server");
        }
        let response = if v2 && let Some(deletion) = self.store(|s| s.deletion(server))? {
            SyncResponse::Deleted(deletion.to_bytes())
        } else if v2 && let Some(deletion) = self.store(|s| s.legacy_deletion(server))? {
            SyncResponse::DeletedLegacy(deletion.to_bytes())
        } else if let Some(ban) = {
            let requester = self.account_of(requester);
            self.store(|s| s.ban_of(server, &requester))?
        } {
            // Banned people get no history, whatever invite they used. Newer
            // versions are told why.
            if !v2 {
                bail!("requester is banned");
            }
            SyncResponse::Banned(ban.to_bytes())
        } else {
            let history = self.store(|s| s.export_since(server, &version))?;
            if !v2 {
                return Ok(history);
            }
            SyncResponse::History(history)
        };
        let mut out = SYNC_RESPONSE_MAGIC.to_vec();
        out.extend(postcard::to_stdvec(&response)?);
        Ok(out)
    }
}

/// Serves sync requests: replies with the history the requester lacks.
#[derive(Debug, Clone)]
struct SyncHandler(std::sync::Weak<Inner>);

impl ProtocolHandler for SyncHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(());
        };
        let node = inner.node();
        drop(inner);
        let (mut send, mut recv) = conn.accept_bi().await?;
        let request = recv
            .read_to_end(MAX_SYNC_REQUEST)
            .await
            .map_err(AcceptError::from_err)?;
        let response = node.sync_response(&request, &conn.remote_id());
        match response {
            Ok(bytes) => {
                send.write_all(&bytes)
                    .await
                    .map_err(AcceptError::from_err)?;
                send.finish()?;
                // Give the peer time to read it, but don't wait forever on
                // one that never hangs up.
                let _ = tokio::time::timeout(SYNC_LINGER, conn.closed()).await;
            }
            Err(err) => {
                debug!("refusing sync: {err:#}");
                conn.close(1u32.into(), b"refused");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
