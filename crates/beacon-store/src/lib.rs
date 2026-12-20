//! Local storage and sync: CRDT-backed chat history (loro) persisted with
//! rusqlite so offline peers catch up on reconnect.
//!
//! Each server's text feed is one [`loro::LoroDoc`] holding a map from
//! message id to the signed, encoded [`ChatMessage`]. Messages never change
//! once sent, so the map only grows, and two peers that exchange the parts of
//! their docs the other lacks always end up with the same feed.
//!
//! On disk, each feed is a snapshot plus the updates made since it. After
//! [`COMPACT_AFTER`] updates the store writes a fresh snapshot.
//!
//! Direct messages between two people use the same kind of feed, kept in
//! their own tables, with only the two of them allowed to write in it.
//!
//! The store also keeps this device's identity (its endpoint secret key and
//! display name), the servers it has joined and the peers it has seen in
//! each, so it can rejoin them after a restart.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};

use beacon_core::{
    ActionKind, BlobHash, ChatMessage, DeviceCert, LegacyServerDeletion, Membership, MessageAction,
    MessageId, ModAction, ModKind, Profile, PublicKey, SecretKey, Server, ServerDeletion, ServerId,
    ServerOwner,
};
pub mod backup;
pub use backup::{BackupError, Identity};

use loro::{ExportMode, LoroDoc, LoroValue, VersionVector};
use rusqlite::{Connection, OptionalExtension, params};

/// Number of stored updates after which a feed is compacted into a snapshot.
pub const COMPACT_AFTER: i64 = 200;

const MESSAGES: &str = "messages";
/// Map of signed [`Membership`] records, by [`Membership::key`]. Versions
/// from before it only read [`MESSAGES`], and sync this along untouched.
const MEMBERS: &str = "members";
/// Map of signed [`ModAction`] records (kicks, bans, unbans), by
/// [`ModAction::key`].
const MODERATION: &str = "moderation";
/// Map of signed [`MessageAction`]s (extras, edits, reactions, pins), by
/// [`MessageAction::key`]. Versions from before it sync it along untouched.
const ACTIONS: &str = "actions";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("crdt: {0}")]
    Loro(#[from] loro::LoroError),
    #[error("crdt encode: {0}")]
    LoroEncode(#[from] loro::LoroEncodeError),
    #[error("unknown server {0}")]
    UnknownServer(ServerId),
    #[error("message is for server {0}, not this feed")]
    WrongServer(ServerId),
    #[error("{0} is already used by another feed")]
    IdInUse(ServerId),
    #[error("unknown message {0}")]
    UnknownMessage(MessageId),
    #[error("only the person who sent a message can do that")]
    NotAuthor,
    #[error(transparent)]
    Core(#[from] beacon_core::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What an import of remote history changed.
#[derive(Debug, Default)]
pub struct Imported {
    /// Valid messages that this peer had not seen before, oldest first.
    pub new_messages: Vec<ChatMessage>,
    /// True when part of the update waits on history this peer lacks. A
    /// sync with the peer that sent it fills the gap.
    pub pending: bool,
    /// When a peer overwrote or removed messages this device knows, the
    /// update that puts them back. Send it to the other peers.
    pub repair: Option<Vec<u8>>,
    /// True when someone's join, leave, kick or ban record arrived.
    pub members_changed: bool,
    /// When a peer removed or changed kick and ban records this device
    /// accepted, the update that puts them back. Send it to the other peers.
    pub mod_repair: Option<Vec<u8>>,
    /// Valid edits, reactions, pins and message extras that this peer had
    /// not seen before, oldest first. Their messages may not have arrived.
    pub new_actions: Vec<MessageAction>,
}

/// Where someone stands in a server, from their join and leave records and
/// the moderators' kicks and bans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Joined,
    Left,
    Kicked,
    Banned,
}

/// One person in a server's roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterEntry {
    pub member: PublicKey,
    pub name: String,
    pub standing: Standing,
    /// When their standing last changed.
    pub at_ms: u64,
}

/// A person's newest known profile, and where its photo stands here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredProfile {
    pub profile: Profile,
    /// The photo as this device re-encoded it, once fetched and checked.
    /// This is what the UI shows, never the bytes the peer sent.
    pub photo: Option<BlobHash>,
    /// The peer's photo could not be fetched as a valid image. It is not
    /// tried again until they set a new one.
    pub bad: bool,
}

/// A direct message conversation with one person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dm {
    /// The conversation's feed id ([`beacon_core::dm_id`]).
    pub id: ServerId,
    /// The other person.
    pub peer: PublicKey,
    /// Send time of the newest of our messages the other person is known
    /// to have. Ours sent after it are still waiting for them.
    pub delivered_ms: u64,
    /// Send time of the newest message either of us wrote, 0 if none.
    pub last_ms: u64,
}

/// Where a friend request between us and someone stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestState {
    /// We asked them, and haven't heard back.
    Outgoing,
    /// They asked us, and we haven't answered.
    Incoming,
    /// They asked us and we said no. Kept so asking again stays quiet.
    Declined,
}

impl RequestState {
    fn to_i64(self) -> i64 {
        match self {
            Self::Outgoing => 0,
            Self::Incoming => 1,
            Self::Declined => 2,
        }
    }
    fn from_i64(v: i64) -> Option<Self> {
        Some(match v {
            0 => Self::Outgoing,
            1 => Self::Incoming,
            2 => Self::Declined,
            _ => return None,
        })
    }
}

/// A friend request we sent or got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FriendRequest {
    pub peer: PublicKey,
    /// The name they asked with (or we know them by).
    pub name: String,
    /// Where to reach them, as they said (encoded by the caller).
    pub addr: Option<Vec<u8>>,
    pub state: RequestState,
    pub at_ms: u64,
}

/// Someone this device added as a friend. Friends can message us whether
/// or not we share a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Friend {
    pub peer: PublicKey,
    /// The name their friend code gave, until we hear a newer one.
    pub name: String,
    /// Where to reach them, as their code gave it (encoded by the caller).
    pub addr: Option<Vec<u8>>,
    pub added_at_ms: u64,
}

/// The tables a feed is kept in: servers' and direct messages' are apart,
/// so neither can be mistaken for the other.
struct Tables {
    snapshots: &'static str,
    updates: &'static str,
    messages: &'static str,
    actions: &'static str,
    /// The column naming the feed in each of them.
    id: &'static str,
}

const SERVER_TABLES: Tables = Tables {
    snapshots: "feed_snapshots",
    updates: "feed_updates",
    messages: "messages",
    actions: "actions",
    id: "server_id",
};

const DM_TABLES: Tables = Tables {
    snapshots: "dm_snapshots",
    updates: "dm_updates",
    messages: "dm_messages",
    actions: "dm_actions",
    id: "dm_id",
};

/// One person's reaction with one emoji, as everyone sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reaction {
    pub emoji: String,
    /// Who reacted with it, earliest first.
    pub by: Vec<PublicKey>,
}

/// What a message looks like now, after its edits, reactions and pins.
/// Every peer with the same records works out the same state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MessageState {
    /// The current text: the newest edit's, or the original.
    pub body: String,
    /// When it was last edited, if ever.
    pub edited_at_ms: Option<u64>,
    /// The message it replies to.
    pub reply_to: Option<MessageId>,
    /// Who it mentions, as of the newest edit.
    pub mentions: Vec<PublicKey>,
    /// Reactions, in the order they were first added.
    pub reactions: Vec<Reaction>,
    /// Who pinned it and when, while it is pinned.
    pub pinned: Option<(PublicKey, u64)>,
}

/// A message and its current state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedMessage {
    pub message: ChatMessage,
    pub state: MessageState,
}

impl MessageState {
    /// Works out a message's state from its actions. Only its author's
    /// extras and edits count; anyone's reactions and pins do.
    fn of(msg: &ChatMessage, actions: &[MessageAction]) -> Self {
        let mut state = MessageState {
            body: msg.body.clone(),
            ..Default::default()
        };
        let mine = actions.iter().filter(|a| a.by == msg.author);
        // The author writes extras once, with the message. Should there be
        // more than one, the first wins, so a later one can't rewrite what
        // a message replied to.
        if let Some(ActionKind::Extras { reply_to, mentions }) = mine
            .clone()
            .filter(|a| matches!(a.kind, ActionKind::Extras { .. }))
            .min_by_key(|a| a.order())
            .map(|a| &a.kind)
        {
            state.reply_to = reply_to.filter(|r| *r != msg.id);
            state.mentions = mentions.clone();
        }
        let edit = mine
            .filter(|a| match &a.kind {
                // Text can only be emptied where media is left to show.
                ActionKind::Edit { body, .. } => !body.is_empty() || !msg.attachments.is_empty(),
                _ => false,
            })
            .max_by_key(|a| a.order());
        if let Some(a) = edit
            && let ActionKind::Edit { body, mentions } = &a.kind
        {
            state.body = body.clone();
            state.mentions = mentions.clone();
            state.edited_at_ms = Some(a.at_ms);
        }
        dedup_keys(&mut state.mentions);

        // Each person's newest record per emoji decides whether they
        // reacted with it.
        let mut newest: HashMap<(PublicKey, &str), &MessageAction> = HashMap::new();
        for a in actions {
            if let ActionKind::React { emoji, .. } = &a.kind {
                let slot = newest.entry((a.by, emoji.as_str())).or_insert(a);
                if a.order() > slot.order() {
                    *slot = a;
                }
            }
        }
        let mut on: Vec<&MessageAction> = newest
            .into_values()
            .filter(|a| matches!(a.kind, ActionKind::React { on: true, .. }))
            .collect();
        on.sort_by_key(|a| a.order());
        for a in on {
            let ActionKind::React { emoji, .. } = &a.kind else {
                continue;
            };
            match state.reactions.iter_mut().find(|r| r.emoji == *emoji) {
                Some(r) => r.by.push(a.by),
                None => state.reactions.push(Reaction {
                    emoji: emoji.clone(),
                    by: vec![a.by],
                }),
            }
        }

        let pin = actions
            .iter()
            .filter(|a| matches!(a.kind, ActionKind::Pin { .. }))
            .max_by_key(|a| a.order());
        if let Some(a) = pin
            && matches!(a.kind, ActionKind::Pin { pinned: true })
        {
            state.pinned = Some((a.by, a.at_ms));
        }
        state
    }
}

fn dedup_keys(keys: &mut Vec<PublicKey>) {
    let mut seen = std::collections::HashSet::new();
    keys.retain(|k| seen.insert(*k));
}

/// The entries of one map in a feed's doc that this device checked.
#[derive(Default)]
struct Checked {
    /// The encoded bytes of every valid entry, by key. The doc is shared
    /// with every member, so one of them can overwrite or remove another's
    /// entry; these are what the entry should hold, to put it back.
    valid: HashMap<String, Vec<u8>>,
    /// Entries already rejected, with a hash of the value that was checked,
    /// so they are checked again only if they change.
    rejected: HashMap<String, [u8; 32]>,
}

impl Checked {
    /// Decodes the entries of `map` not seen yet with `decode`, which
    /// returns `None` for invalid ones. Returns the valid new entries,
    /// with their bytes, and the keys of valid entries a peer overwrote or
    /// removed. The caller records the new entries with
    /// [`Checked::accept`].
    fn scan<T>(
        &mut self,
        map: &loro::LoroMap,
        decode: impl Fn(&str, &[u8]) -> Option<T>,
    ) -> (Vec<(T, Vec<u8>)>, Vec<String>) {
        let (mut new, mut damaged) = (Vec::new(), Vec::new());
        let LoroValue::Map(map) = map.get_value() else {
            return (new, damaged);
        };
        for (key, value) in map.iter() {
            let bytes = match value {
                LoroValue::Binary(b) => Some(b.as_slice()),
                _ => None,
            };
            if let Some(good) = self.valid.get(key) {
                if bytes != Some(good.as_slice()) {
                    damaged.push(key.clone());
                }
                continue;
            }
            let digest = *blake3::hash(bytes.unwrap_or_default()).as_bytes();
            if self.rejected.get(key) == Some(&digest) {
                continue;
            }
            match bytes.and_then(|b| decode(key, b)) {
                Some(item) => new.push((item, bytes.unwrap_or_default().to_vec())),
                None => {
                    self.rejected.insert(key.clone(), digest);
                }
            }
        }
        // Entries removed outright.
        for key in self.valid.keys() {
            if !map.contains_key(key) {
                damaged.push(key.clone());
            }
        }
        (new, damaged)
    }

    /// Records a valid entry. Returns false if it was already known.
    fn accept(&mut self, key: String, bytes: Vec<u8>) -> bool {
        if self.valid.contains_key(&key) {
            return false;
        }
        self.rejected.remove(&key);
        self.valid.insert(key, bytes);
        true
    }

    /// Writes the valid bytes back into tampered entries of `map`.
    fn repair(&self, map: &loro::LoroMap, damaged: &[String]) -> Result<()> {
        for key in damaged {
            if let Some(bytes) = self.valid.get(key) {
                map.insert(key, bytes.clone())?;
            }
        }
        Ok(())
    }
}

/// One server's text feed, or one direct message conversation, in memory.
struct Feed {
    server: ServerId,
    /// For a direct message conversation, the only two people whose
    /// messages and actions it may hold.
    pair: Option<[PublicKey; 2]>,
    /// Everyone who wrote a valid message here.
    authors: HashSet<PublicKey>,
    doc: LoroDoc,
    /// Valid messages, ordered by send time then id.
    messages: BTreeMap<(u64, MessageId), ChatMessage>,
    /// When each valid message was sent, to find it in `messages`.
    sent_at: HashMap<MessageId, u64>,
    /// The checked entries of the [`MESSAGES`] map.
    message_entries: Checked,
    /// Valid actions, by the message they act on. Kept even when that
    /// message hasn't arrived yet.
    actions: HashMap<MessageId, Vec<MessageAction>>,
    /// The checked entries of the [`ACTIONS`] map.
    action_entries: Checked,
    /// Version already written to sqlite.
    saved: VersionVector,
}

/// What a scan of a feed's doc found.
#[derive(Default)]
struct Scan {
    /// Valid messages not seen before, oldest first.
    new: Vec<ChatMessage>,
    /// Valid actions not seen before, oldest first.
    new_actions: Vec<MessageAction>,
    /// Keys of valid messages whose entry a peer overwrote or removed.
    damaged: Vec<String>,
    /// Keys of valid actions whose entry a peer overwrote or removed.
    damaged_actions: Vec<String>,
}

impl Feed {
    fn new(server: ServerId, pair: Option<[PublicKey; 2]>) -> Self {
        Self {
            server,
            pair,
            authors: HashSet::new(),
            doc: LoroDoc::new(),
            messages: BTreeMap::new(),
            sent_at: HashMap::new(),
            message_entries: Checked::default(),
            actions: HashMap::new(),
            action_entries: Checked::default(),
            saved: VersionVector::default(),
        }
    }

    /// Adds a message known to be valid (from this device's own records).
    /// Returns false if it was already known.
    fn remember(&mut self, msg: ChatMessage, bytes: Vec<u8>) -> bool {
        if !self.message_entries.accept(msg.id.to_string(), bytes) {
            return false;
        }
        self.sent_at.insert(msg.id, msg.sent_at_ms);
        self.authors.insert(msg.author);
        self.messages.insert((msg.sent_at_ms, msg.id), msg);
        true
    }

    /// Adds an action known to be valid. Returns false if it was already
    /// known.
    fn remember_action(&mut self, action: MessageAction, bytes: Vec<u8>) -> bool {
        if !self.action_entries.accept(action.key(), bytes) {
            return false;
        }
        self.actions.entry(action.target).or_default().push(action);
        true
    }

    /// Scans the doc for entries not seen yet, keeps the valid ones, and
    /// notes valid entries that were tampered with.
    fn scan(&mut self) -> Scan {
        let mut out = Scan::default();
        let server = self.server;
        let pair = self.pair;
        // Peers can put anything in the doc. Keep only entries that are
        // signed messages for this server, stored under their own id,
        // and in a direct message conversation, by one of its two people.
        let (new, damaged) = self
            .message_entries
            .scan(&self.doc.get_map(MESSAGES), |key, b| {
                ChatMessage::from_bytes(b)
                    .ok()
                    .filter(|m| m.server == server && m.id.to_string() == *key)
                    .filter(|m| pair.is_none_or(|p| p.contains(&m.author)))
            });
        out.damaged = damaged;
        for (msg, bytes) in new {
            if self.remember(msg.clone(), bytes) {
                out.new.push(msg);
            }
        }
        out.new.sort_by_key(|m| (m.sent_at_ms, m.id));
        let (new, damaged) = self
            .action_entries
            .scan(&self.doc.get_map(ACTIONS), |key, b| {
                MessageAction::from_bytes(b)
                    .ok()
                    .filter(|a| a.server == server && a.key() == *key)
                    .filter(|a| pair.is_none_or(|p| p.contains(&a.by)))
            });
        out.damaged_actions = damaged;
        for (action, bytes) in new {
            if self.remember_action(action.clone(), bytes) {
                out.new_actions.push(action);
            }
        }
        out.new_actions.sort_by_key(|a| a.order());
        out
    }

    /// Writes the valid bytes back into tampered entries. Returns the
    /// update to send to the other peers, if anything changed.
    fn tables(&self) -> &'static Tables {
        if self.pair.is_some() {
            &DM_TABLES
        } else {
            &SERVER_TABLES
        }
    }

    fn repair(&mut self, scan: &Scan) -> Result<Option<Vec<u8>>> {
        if scan.damaged.is_empty() && scan.damaged_actions.is_empty() {
            return Ok(None);
        }
        let before = self.doc.oplog_vv();
        self.message_entries
            .repair(&self.doc.get_map(MESSAGES), &scan.damaged)?;
        self.action_entries
            .repair(&self.doc.get_map(ACTIONS), &scan.damaged_actions)?;
        self.doc.commit();
        Ok(Some(self.doc.export(ExportMode::updates(&before))?))
    }

    /// A message and its current state.
    fn get(&self, id: MessageId) -> Option<FeedMessage> {
        let at = *self.sent_at.get(&id)?;
        let message = self.messages.get(&(at, id))?.clone();
        Some(self.with_state(message))
    }

    fn with_state(&self, message: ChatMessage) -> FeedMessage {
        let actions = self
            .actions
            .get(&message.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        FeedMessage {
            state: MessageState::of(&message, actions),
            message,
        }
    }
}

/// A search of chat history. Words must all appear in a message's text or
/// its attachments' names, in any case. `from:name` keeps messages whose
/// author's name contains `name`, `has:media` (or `has:image`,
/// `has:video`, `has:link`) ones with that, and `is:pinned` pinned ones.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SearchQuery {
    pub words: Vec<String>,
    pub from: Option<String>,
    pub has: Vec<String>,
    pub pinned: bool,
}

impl SearchQuery {
    pub fn parse(q: &str) -> Self {
        let mut out = Self::default();
        for token in q.split_whitespace() {
            let lower = token.to_lowercase();
            if let Some(name) = lower.strip_prefix("from:").filter(|n| !n.is_empty()) {
                out.from = Some(name.trim_start_matches('@').to_string());
            } else if let Some(what) = lower.strip_prefix("has:").filter(|n| !n.is_empty()) {
                out.has.push(what.to_string());
            } else if lower == "is:pinned" {
                out.pinned = true;
            } else {
                out.words.push(lower);
            }
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.from.is_none() && self.has.is_empty() && !self.pinned
    }

    pub fn matches(&self, m: &FeedMessage) -> bool {
        let msg = &m.message;
        if self.pinned && m.state.pinned.is_none() {
            return false;
        }
        if let Some(from) = &self.from
            && !msg.author_name.to_lowercase().contains(from.as_str())
        {
            return false;
        }
        for what in &self.has {
            let ok = match what.as_str() {
                "media" | "file" | "attachment" => !msg.attachments.is_empty(),
                "image" | "photo" | "gif" => {
                    msg.attachments.iter().any(|a| a.mime.starts_with("image/"))
                }
                "video" => msg.attachments.iter().any(|a| a.mime.starts_with("video/")),
                "link" => !msg.previews.is_empty() || m.state.body.contains("://"),
                _ => false,
            };
            if !ok {
                return false;
            }
        }
        if self.words.is_empty() {
            return true;
        }
        let mut text = m.state.body.to_lowercase();
        for a in &msg.attachments {
            text.push(' ');
            text.push_str(&a.name.to_lowercase());
        }
        self.words.iter().all(|w| text.contains(w.as_str()))
    }
}

fn stored_profile(
    (profile, photo, bad): (Vec<u8>, Option<Vec<u8>>, bool),
) -> Option<StoredProfile> {
    // Checked again on the way out, so a tampered database can't slip in a
    // profile nobody signed.
    let profile = Profile::from_bytes(&profile).ok()?;
    let photo = photo.and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok().map(BlobHash));
    Some(StoredProfile {
        profile,
        photo,
        bad,
    })
}

/// The local database.
pub struct Store {
    conn: Connection,
    feeds: HashMap<ServerId, Feed>,
}

impl Store {
    /// Opens or creates the database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    /// Opens a database that lives only in memory, for tests.
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS kv (
                 key   TEXT PRIMARY KEY,
                 value BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS servers (
                 id         BLOB PRIMARY KEY,
                 name       TEXT NOT NULL,
                 joined_at  INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS peers (
                 server_id  BLOB NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
                 peer_id    BLOB NOT NULL,
                 last_seen  INTEGER NOT NULL,
                 PRIMARY KEY (server_id, peer_id)
             );
             CREATE TABLE IF NOT EXISTS feed_snapshots (
                 server_id  BLOB PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
                 data       BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS feed_updates (
                 seq        INTEGER PRIMARY KEY AUTOINCREMENT,
                 server_id  BLOB NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
                 data       BLOB NOT NULL
             );
             CREATE INDEX IF NOT EXISTS feed_updates_server ON feed_updates(server_id, seq);
             CREATE TABLE IF NOT EXISTS messages (
                 server_id  BLOB NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
                 id         BLOB NOT NULL,
                 data       BLOB NOT NULL,
                 PRIMARY KEY (server_id, id)
             );
             CREATE TABLE IF NOT EXISTS actions (
                 server_id  BLOB NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
                 id         BLOB NOT NULL,
                 data       BLOB NOT NULL,
                 PRIMARY KEY (server_id, id)
             );
             CREATE TABLE IF NOT EXISTS deleted_servers (
                 id         BLOB PRIMARY KEY,
                 deletion   BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS deleted_legacy_servers (
                 id         BLOB PRIMARY KEY,
                 deletion   BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS dms (
                 id            BLOB PRIMARY KEY,
                 peer_id       BLOB NOT NULL,
                 opened_at     INTEGER NOT NULL,
                 delivered_ms  INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS dm_snapshots (
                 dm_id  BLOB PRIMARY KEY REFERENCES dms(id) ON DELETE CASCADE,
                 data   BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS dm_updates (
                 seq    INTEGER PRIMARY KEY AUTOINCREMENT,
                 dm_id  BLOB NOT NULL REFERENCES dms(id) ON DELETE CASCADE,
                 data   BLOB NOT NULL
             );
             CREATE INDEX IF NOT EXISTS dm_updates_dm ON dm_updates(dm_id, seq);
             CREATE TABLE IF NOT EXISTS dm_messages (
                 dm_id  BLOB NOT NULL REFERENCES dms(id) ON DELETE CASCADE,
                 id     BLOB NOT NULL,
                 data   BLOB NOT NULL,
                 PRIMARY KEY (dm_id, id)
             );
             CREATE TABLE IF NOT EXISTS dm_actions (
                 dm_id  BLOB NOT NULL REFERENCES dms(id) ON DELETE CASCADE,
                 id     BLOB NOT NULL,
                 data   BLOB NOT NULL,
                 PRIMARY KEY (dm_id, id)
             );
             CREATE TABLE IF NOT EXISTS friends (
                 peer_id   BLOB PRIMARY KEY,
                 name      TEXT NOT NULL,
                 addr      BLOB,
                 added_at  INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS friend_requests (
                 peer_id   BLOB PRIMARY KEY,
                 name      TEXT NOT NULL,
                 addr      BLOB,
                 state     INTEGER NOT NULL,
                 at        INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS mod_actions (
                 server_id  BLOB NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
                 key        TEXT NOT NULL,
                 data       BLOB NOT NULL,
                 PRIMARY KEY (server_id, key)
             );
             CREATE TABLE IF NOT EXISTS profiles (
                 peer_id    BLOB PRIMARY KEY,
                 profile    BLOB NOT NULL,
                 photo      BLOB,
                 bad        INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS devices (
                 device     BLOB PRIMARY KEY,
                 account    BLOB NOT NULL,
                 cert       BLOB NOT NULL,
                 seen_at    INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS devices_account ON devices(account);",
        )?;
        // Added after the first release: who created each server.
        let has_owner: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('servers') WHERE name = 'owner'")?
            .exists([])?;
        if !has_owner {
            conn.execute("ALTER TABLE servers ADD COLUMN owner BLOB", [])?;
        }
        let mut store = Self {
            conn,
            feeds: HashMap::new(),
        };
        for server in store.servers()? {
            store.load_feed(server.id, None)?;
        }
        let me = store.secret_key()?.public();
        for dm in store.dm_rows()? {
            store.load_feed(dm.0, Some([me, dm.1]))?;
        }
        Ok(store)
    }

    // ---- identity ----

    /// This PC's endpoint key: what iroh connects to. The same as the
    /// account key unless this PC was linked to, or restored, an account
    /// made elsewhere.
    pub fn device_key(&self) -> Result<SecretKey> {
        if let Some(bytes) = self.kv_get("device_key")?
            && let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice())
        {
            return Ok(SecretKey::from_bytes(&arr));
        }
        self.secret_key()
    }

    /// The account key: who you are to everyone, and what signs everything
    /// you write. Created on first use, and then also this PC's endpoint
    /// key (see [`Store::device_key`]).
    pub fn secret_key(&self) -> Result<SecretKey> {
        if let Some(bytes) = self.kv_get("secret_key")?
            && let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice())
        {
            return Ok(SecretKey::from_bytes(&arr));
        }
        let key = SecretKey::generate();
        self.kv_set("secret_key", &key.to_bytes())?;
        Ok(key)
    }

    /// The display name shown next to this device's messages.
    pub fn display_name(&self) -> Result<Option<String>> {
        Ok(self
            .kv_get("display_name")?
            .and_then(|b| String::from_utf8(b).ok()))
    }

    pub fn set_display_name(&self, name: &str) -> Result<()> {
        if name.chars().count() > beacon_core::MAX_NAME_CHARS {
            return Err(beacon_core::Error::NameTooLong.into());
        }
        self.kv_set("display_name", name.as_bytes())
    }

    /// An app setting saved with [`Store::set_setting`]. Settings share a
    /// table with the identity key, so they live under their own prefix.
    pub fn setting(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.kv_get(&format!("setting.{key}"))
    }

    pub fn set_setting(&self, key: &str, value: &[u8]) -> Result<()> {
        self.kv_set(&format!("setting.{key}"), value)
    }

    fn kv_get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM kv WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    fn kv_set(&self, key: &str, value: &[u8]) -> Result<()> {
        self.conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // ---- other people's devices ----

    /// Keeps a checked device certificate. A device belongs to one account:
    /// the newest certificate for it wins.
    pub fn save_device(&self, cert: &DeviceCert) -> Result<bool> {
        cert.verify()?;
        if cert.device == cert.account {
            return Ok(false);
        }
        let changed = self.conn.execute(
            "INSERT INTO devices (device, account, cert, seen_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(device) DO UPDATE SET account = excluded.account,
                 cert = excluded.cert, seen_at = excluded.seen_at
             WHERE excluded.account != devices.account OR excluded.seen_at > devices.seen_at + 3600000",
            params![
                &cert.device.as_bytes()[..],
                &cert.account.as_bytes()[..],
                cert.to_bytes(),
                beacon_core::now_ms() as i64
            ],
        )? > 0;
        Ok(changed)
    }

    /// The account an endpoint speaks for: from its certificate, or the
    /// endpoint itself when it has none.
    pub fn account_of(&self, device: &PublicKey) -> Result<PublicKey> {
        let cert: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT cert FROM devices WHERE device = ?1",
                [&device.as_bytes()[..]],
                |r| r.get(0),
            )
            .optional()?;
        Ok(cert
            .and_then(|c| DeviceCert::from_bytes(&c).ok())
            .filter(|c| c.device == *device)
            .map_or(*device, |c| c.account))
    }

    /// Every endpoint known to speak for `account`, the account's own key
    /// first, then its other PCs, most recently seen first.
    pub fn devices_of(&self, account: &PublicKey) -> Result<Vec<PublicKey>> {
        let mut stmt = self.conn.prepare(
            "SELECT cert FROM devices WHERE account = ?1 ORDER BY seen_at DESC LIMIT 16",
        )?;
        let rows = stmt.query_map([&account.as_bytes()[..]], |r| r.get::<_, Vec<u8>>(0))?;
        let mut out = vec![*account];
        for row in rows {
            if let Ok(c) = DeviceCert::from_bytes(&row?)
                && c.account == *account
            {
                out.push(c.device);
            }
        }
        Ok(out)
    }

    // ---- profiles ----

    /// Keeps `profile` if it is newer than the one known for its peer.
    /// Returns whether it was. The caller checks the signature.
    pub fn save_profile(&self, profile: &Profile) -> Result<bool> {
        if let Some(old) = self.profile(&profile.peer)?
            && old.profile.updated_at_ms >= profile.updated_at_ms
        {
            return Ok(false);
        }
        self.conn.execute(
            "INSERT INTO profiles (peer_id, profile, photo, bad) VALUES (?1, ?2, NULL, 0)
             ON CONFLICT(peer_id) DO UPDATE SET
                 profile = excluded.profile, photo = NULL, bad = 0",
            params![&profile.peer.as_bytes()[..], profile.to_bytes()],
        )?;
        Ok(true)
    }

    /// Records the checked, re-encoded photo of `peer`'s profile from
    /// `updated_at_ms`, or that it was bad (`None`). Ignored if a newer
    /// profile arrived meanwhile.
    pub fn set_profile_photo(
        &self,
        peer: &PublicKey,
        updated_at_ms: u64,
        photo: Option<BlobHash>,
    ) -> Result<bool> {
        match self.profile(peer)? {
            Some(p) if p.profile.updated_at_ms == updated_at_ms => {}
            _ => return Ok(false),
        }
        self.conn.execute(
            "UPDATE profiles SET photo = ?2, bad = ?3 WHERE peer_id = ?1",
            params![
                &peer.as_bytes()[..],
                photo.map(|h| h.0.to_vec()),
                photo.is_none()
            ],
        )?;
        Ok(true)
    }

    /// The newest known profile of `peer`.
    pub fn profile(&self, peer: &PublicKey) -> Result<Option<StoredProfile>> {
        let row: Option<(Vec<u8>, Option<Vec<u8>>, bool)> = self
            .conn
            .query_row(
                "SELECT profile, photo, bad FROM profiles WHERE peer_id = ?1",
                [&peer.as_bytes()[..]],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(row.and_then(stored_profile))
    }

    /// Every known profile.
    pub fn profiles(&self) -> Result<Vec<StoredProfile>> {
        let mut stmt = self
            .conn
            .prepare("SELECT profile, photo, bad FROM profiles")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.extend(stored_profile(row?));
        }
        Ok(out)
    }

    // ---- servers and peers ----

    /// Servers this device has joined, oldest first.
    pub fn servers(&self) -> Result<Vec<Server>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, owner FROM servers ORDER BY joined_at, rowid")?;
        let rows = stmt.query_map([], |r| {
            let id: Vec<u8> = r.get(0)?;
            let name: String = r.get(1)?;
            let owner: Option<Vec<u8>> = r.get(2)?;
            Ok((id, name, owner))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, name, owner) = row?;
            if let Ok(id) = <[u8; 32]>::try_from(id.as_slice()) {
                let id = ServerId(id);
                let owner = owner
                    .and_then(|b| postcard::from_bytes::<ServerOwner>(&b).ok())
                    .filter(|o| o.owns(id));
                out.push(Server { id, name, owner });
            }
        }
        Ok(out)
    }

    /// Adds a server, or keeps the existing one. Returns true if it is new.
    /// An owner that doesn't match the server id is dropped. A server we
    /// already have but didn't know the owner of learns it.
    pub fn add_server(&mut self, server: &Server) -> Result<bool> {
        // A crafted invite could name a conversation's id, to have it
        // served as a server's.
        if self.is_dm(server.id) {
            return Err(Error::IdInUse(server.id));
        }
        let owner = server
            .owner
            .filter(|o| o.owns(server.id))
            .map(|o| postcard::to_stdvec(&o).expect("postcard encoding to a Vec cannot fail"));
        let added = self.conn.execute(
            "INSERT OR IGNORE INTO servers (id, name, joined_at, owner) VALUES (?1, ?2, ?3, ?4)",
            params![
                &server.id.0[..],
                server.name,
                beacon_core::now_ms() as i64,
                owner
            ],
        )? > 0;
        if added {
            self.feeds.insert(server.id, Feed::new(server.id, None));
        } else if owner.is_some() {
            self.conn.execute(
                "UPDATE servers SET owner = ?2 WHERE id = ?1 AND owner IS NULL",
                params![&server.id.0[..], owner],
            )?;
        }
        Ok(added)
    }

    /// Records a server's deletion by its owner and removes the server and
    /// its history. Returns true if this device had the server.
    pub fn delete_server(&mut self, deletion: &ServerDeletion) -> Result<bool> {
        deletion.verify()?;
        let server = deletion.server();
        self.conn.execute(
            "INSERT OR IGNORE INTO deleted_servers (id, deletion) VALUES (?1, ?2)",
            params![&server.0[..], deletion.to_bytes()],
        )?;
        let had = self
            .conn
            .execute("DELETE FROM servers WHERE id = ?1", [&server.0[..]])?
            > 0;
        self.feeds.remove(&server);
        Ok(had)
    }

    /// The owner's deletion of a server, if it was deleted.
    pub fn deletion(&self, server: ServerId) -> Result<Option<ServerDeletion>> {
        let bytes: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT deletion FROM deleted_servers WHERE id = ?1",
                [&server.0[..]],
                |r| r.get(0),
            )
            .optional()?;
        Ok(bytes.and_then(|b| ServerDeletion::from_bytes(&b).ok()))
    }

    /// Who wrote the first message in a server's feed, as far as this
    /// device has seen. Servers from before creators were recorded treat
    /// them as the creator.
    pub fn first_author(&mut self, server: ServerId) -> Result<Option<PublicKey>> {
        Ok(self
            .feed(server)?
            .messages
            .values()
            .next()
            .map(|m| m.author))
    }

    /// True when `key` may delete `server` for everyone: it is the
    /// server's recorded creator or, for a server from before creators were
    /// recorded, the author of its first message.
    pub fn can_delete(&mut self, server: &Server, key: &PublicKey) -> Result<bool> {
        if server.owner.is_some() {
            return Ok(server.is_owned_by(key));
        }
        Ok(self.first_author(server.id)?.as_ref() == Some(key))
    }

    /// Records the deletion of a server from before creators were recorded,
    /// and removes it. Refused unless the server is one, this device has
    /// it, and the deletion is by the author of its first message.
    pub fn delete_legacy_server(&mut self, deletion: &LegacyServerDeletion) -> Result<()> {
        deletion.verify()?;
        let server = self
            .servers()?
            .into_iter()
            .find(|s| s.id == deletion.server)
            .ok_or(Error::UnknownServer(deletion.server))?;
        if server.owner.is_some() || !self.can_delete(&server, &deletion.by)? {
            return Err(beacon_core::Error::BadSignature.into());
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO deleted_legacy_servers (id, deletion) VALUES (?1, ?2)",
            params![&server.id.0[..], deletion.to_bytes()],
        )?;
        self.conn
            .execute("DELETE FROM servers WHERE id = ?1", [&server.id.0[..]])?;
        self.feeds.remove(&server.id);
        Ok(())
    }

    /// The deletion of a server from before creators were recorded, if this
    /// device accepted one.
    pub fn legacy_deletion(&self, server: ServerId) -> Result<Option<LegacyServerDeletion>> {
        let bytes: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT deletion FROM deleted_legacy_servers WHERE id = ?1",
                [&server.0[..]],
                |r| r.get(0),
            )
            .optional()?;
        Ok(bytes.and_then(|b| LegacyServerDeletion::from_bytes(&b).ok()))
    }

    /// True when the server was deleted for everyone, in either way.
    pub fn is_deleted(&self, server: ServerId) -> Result<bool> {
        Ok(self.deletion(server)?.is_some() || self.legacy_deletion(server)?.is_some())
    }

    /// Leaves a server and deletes its history from this device.
    pub fn remove_server(&mut self, server: ServerId) -> Result<()> {
        if self.is_dm(server) {
            return Err(Error::UnknownServer(server));
        }
        self.conn
            .execute("DELETE FROM servers WHERE id = ?1", [&server.0[..]])?;
        self.feeds.remove(&server);
        Ok(())
    }

    // ---- direct messages ----

    fn dm_rows(&self) -> Result<Vec<(ServerId, PublicKey, u64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, peer_id, delivered_ms FROM dms ORDER BY opened_at, rowid")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        let me = self.secret_key()?.public();
        let mut out = Vec::new();
        for row in rows {
            let (id, peer, delivered) = row?;
            let (Ok(id), Ok(peer)) = (
                <[u8; 32]>::try_from(id.as_slice()),
                <[u8; 32]>::try_from(peer.as_slice()),
            ) else {
                continue;
            };
            let Ok(peer) = PublicKey::from_bytes(&peer) else {
                continue;
            };
            // Checked on the way out, so a row can't stand for someone else.
            if ServerId(id) != beacon_core::dm_id(&me, &peer) {
                continue;
            }
            out.push((ServerId(id), peer, delivered.max(0) as u64));
        }
        Ok(out)
    }

    /// True when `id` is a direct message conversation on this device.
    pub fn is_dm(&self, id: ServerId) -> bool {
        self.feeds.get(&id).is_some_and(|f| f.pair.is_some())
    }

    /// Opens the conversation with `peer`, or returns the one already open.
    /// Returns it and whether it is new.
    pub fn open_dm(&mut self, peer: PublicKey) -> Result<(Dm, bool)> {
        let me = self.secret_key()?.public();
        let id = beacon_core::dm_id(&me, &peer);
        if let Some(dm) = self.dm(id)? {
            return Ok((dm, false));
        }
        if peer == me || self.feeds.contains_key(&id) {
            return Err(Error::IdInUse(id));
        }
        self.conn.execute(
            "INSERT INTO dms (id, peer_id, opened_at) VALUES (?1, ?2, ?3)",
            params![
                &id.0[..],
                &peer.as_bytes()[..],
                beacon_core::now_ms() as i64
            ],
        )?;
        self.feeds.insert(id, Feed::new(id, Some([me, peer])));
        let dm = self.dm(id)?.ok_or(Error::UnknownServer(id))?;
        Ok((dm, true))
    }

    /// The conversation `id`, if it is one on this device.
    pub fn dm(&self, id: ServerId) -> Result<Option<Dm>> {
        Ok(self.dms()?.into_iter().find(|d| d.id == id))
    }

    /// Every open conversation, most recently active first.
    pub fn dms(&self) -> Result<Vec<Dm>> {
        let mut out: Vec<Dm> = self
            .dm_rows()?
            .into_iter()
            .map(|(id, peer, delivered_ms)| Dm {
                id,
                peer,
                delivered_ms,
                last_ms: self
                    .feeds
                    .get(&id)
                    .and_then(|f| f.messages.keys().next_back())
                    .map_or(0, |k| k.0),
            })
            .collect();
        out.sort_by_key(|d| std::cmp::Reverse(d.last_ms));
        Ok(out)
    }

    /// Notes that the other person has our messages up to `sent_ms`.
    pub fn set_dm_delivered(&self, id: ServerId, sent_ms: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE dms SET delivered_ms = MAX(delivered_ms, ?2) WHERE id = ?1",
            params![&id.0[..], sent_ms as i64],
        )?;
        Ok(())
    }

    /// Send time of the newest message `author` wrote in a feed, 0 if none.
    pub fn last_sent_by(&mut self, id: ServerId, author: &PublicKey) -> Result<u64> {
        Ok(self
            .feed(id)?
            .messages
            .values()
            .rev()
            .find(|m| m.author == *author)
            .map_or(0, |m| m.sent_at_ms))
    }

    /// Deletes a conversation and its history from this device.
    pub fn remove_dm(&mut self, id: ServerId) -> Result<()> {
        if !self.is_dm(id) {
            return Err(Error::UnknownServer(id));
        }
        self.conn
            .execute("DELETE FROM dms WHERE id = ?1", [&id.0[..]])?;
        self.feeds.remove(&id);
        Ok(())
    }

    /// Adds or updates a friend. Returns true if they are new.
    pub fn add_friend(&self, peer: PublicKey, name: &str, addr: Option<&[u8]>) -> Result<bool> {
        if peer == self.secret_key()?.public() {
            return Err(Error::IdInUse(beacon_core::dm_id(&peer, &peer)));
        }
        let name: String = name.chars().take(beacon_core::MAX_NAME_CHARS).collect();
        let new = self.conn.execute(
            "INSERT OR IGNORE INTO friends (peer_id, name, addr, added_at) VALUES (?1, ?2, ?3, ?4)",
            params![
                &peer.as_bytes()[..],
                name,
                addr,
                beacon_core::now_ms() as i64
            ],
        )? > 0;
        if !new {
            self.conn.execute(
                "UPDATE friends SET name = ?2, addr = COALESCE(?3, addr) WHERE peer_id = ?1",
                params![&peer.as_bytes()[..], name, addr],
            )?;
        }
        Ok(new)
    }

    pub fn remove_friend(&self, peer: &PublicKey) -> Result<()> {
        self.conn.execute(
            "DELETE FROM friends WHERE peer_id = ?1",
            [&peer.as_bytes()[..]],
        )?;
        Ok(())
    }

    /// Everyone we added, oldest first.
    pub fn friends(&self) -> Result<Vec<Friend>> {
        let mut stmt = self.conn.prepare(
            "SELECT peer_id, name, addr, added_at FROM friends ORDER BY added_at, rowid",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<Vec<u8>>>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (peer, name, addr, at) = row?;
            if let Ok(arr) = <[u8; 32]>::try_from(peer.as_slice())
                && let Ok(peer) = PublicKey::from_bytes(&arr)
            {
                out.push(Friend {
                    peer,
                    name,
                    addr,
                    added_at_ms: at.max(0) as u64,
                });
            }
        }
        Ok(out)
    }

    /// Records where a friend request with `peer` stands, replacing any
    /// earlier one. Returns true if it wasn't already in that state.
    pub fn set_friend_request(
        &self,
        peer: PublicKey,
        name: &str,
        addr: Option<&[u8]>,
        state: RequestState,
    ) -> Result<bool> {
        let name: String = name.chars().take(beacon_core::MAX_NAME_CHARS).collect();
        let before = self.friend_request(&peer)?.map(|r| r.state);
        self.conn.execute(
            "INSERT INTO friend_requests (peer_id, name, addr, state, at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(peer_id) DO UPDATE SET name = ?2, addr = COALESCE(?3, addr), state = ?4,
               at = CASE WHEN state = ?4 THEN at ELSE ?5 END",
            params![
                &peer.as_bytes()[..],
                name,
                addr,
                state.to_i64(),
                beacon_core::now_ms() as i64
            ],
        )?;
        Ok(before != Some(state))
    }

    /// Forgets any friend request with `peer`.
    pub fn clear_friend_request(&self, peer: &PublicKey) -> Result<()> {
        self.conn.execute(
            "DELETE FROM friend_requests WHERE peer_id = ?1",
            [&peer.as_bytes()[..]],
        )?;
        Ok(())
    }

    /// The friend request with `peer`, if there is one.
    pub fn friend_request(&self, peer: &PublicKey) -> Result<Option<FriendRequest>> {
        Ok(self
            .friend_requests()?
            .into_iter()
            .find(|r| r.peer == *peer))
    }

    /// Every friend request, oldest first, declined ones included.
    pub fn friend_requests(&self) -> Result<Vec<FriendRequest>> {
        let mut stmt = self.conn.prepare(
            "SELECT peer_id, name, addr, state, at FROM friend_requests ORDER BY at, rowid",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<Vec<u8>>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (peer, name, addr, state, at) = row?;
            if let Ok(arr) = <[u8; 32]>::try_from(peer.as_slice())
                && let Ok(peer) = PublicKey::from_bytes(&arr)
                && let Some(state) = RequestState::from_i64(state)
            {
                out.push(FriendRequest {
                    peer,
                    name,
                    addr,
                    state,
                    at_ms: at.max(0) as u64,
                });
            }
        }
        Ok(out)
    }

    pub fn is_friend(&self, peer: &PublicKey) -> Result<bool> {
        Ok(self
            .conn
            .prepare("SELECT 1 FROM friends WHERE peer_id = ?1")?
            .exists([&peer.as_bytes()[..]])?)
    }

    /// True when `peer` is in a server with us: they wrote in it, or their
    /// newest join record says they are in it. Only they may start a
    /// conversation with us.
    pub fn shares_server(&mut self, peer: &PublicKey) -> Result<bool> {
        let ids: Vec<ServerId> = self.servers()?.into_iter().map(|s| s.id).collect();
        for id in ids {
            if self
                .feeds
                .get(&id)
                .is_some_and(|f| f.authors.contains(peer))
            {
                return Ok(true);
            }
            if self
                .members(id)?
                .iter()
                .any(|m| m.member == *peer && m.joined)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The name `peer` last went by in any feed or join record here.
    pub fn peer_name(&mut self, peer: &PublicKey) -> Result<Option<String>> {
        let mut best: Option<(u64, String)> = None;
        let mut consider = |at: u64, name: &str| {
            if !name.trim().is_empty() && best.as_ref().is_none_or(|b| at > b.0) {
                best = Some((at, name.to_string()));
            }
        };
        if let Some(f) = self.friends()?.into_iter().find(|f| f.peer == *peer) {
            consider(f.added_at_ms, &f.name);
        }
        let ids: Vec<ServerId> = self.feeds.keys().copied().collect();
        for id in ids {
            let feed = &self.feeds[&id];
            if let Some(m) = feed.messages.values().rev().find(|m| m.author == *peer) {
                consider(m.sent_at_ms, &m.author_name);
            }
            if feed.pair.is_none() {
                for m in self.members(id)? {
                    if m.member == *peer {
                        consider(m.at_ms, &m.name);
                    }
                }
            }
        }
        Ok(best.map(|b| b.1))
    }

    /// Records a peer seen in a server, so it can bootstrap a rejoin later.
    pub fn add_peer(&self, server: ServerId, peer: PublicKey) -> Result<()> {
        self.conn.execute(
            "INSERT INTO peers (server_id, peer_id, last_seen) VALUES (?1, ?2, ?3)
             ON CONFLICT(server_id, peer_id) DO UPDATE SET last_seen = excluded.last_seen",
            params![
                &server.0[..],
                &peer.as_bytes()[..],
                beacon_core::now_ms() as i64
            ],
        )?;
        Ok(())
    }

    /// Peers seen in a server, most recently seen first.
    pub fn peers(&self, server: ServerId, limit: usize) -> Result<Vec<PublicKey>> {
        let mut stmt = self.conn.prepare(
            "SELECT peer_id FROM peers WHERE server_id = ?1 ORDER BY last_seen DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![&server.0[..], limit as i64], |r| {
            r.get::<_, Vec<u8>>(0)
        })?;
        let mut out = Vec::new();
        for row in rows {
            let bytes = row?;
            if let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice())
                && let Ok(key) = PublicKey::from_bytes(&arr)
            {
                out.push(key);
            }
        }
        Ok(out)
    }

    // ---- chat feeds ----

    fn feed(&mut self, server: ServerId) -> Result<&mut Feed> {
        self.feeds
            .get_mut(&server)
            .ok_or(Error::UnknownServer(server))
    }

    fn load_feed(&mut self, server: ServerId, pair: Option<[PublicKey; 2]>) -> Result<()> {
        let mut feed = Feed::new(server, pair);
        let t = feed.tables();
        let snapshot: Option<Vec<u8>> = self
            .conn
            .query_row(
                &format!("SELECT data FROM {} WHERE {} = ?1", t.snapshots, t.id),
                [&server.0[..]],
                |r| r.get(0),
            )
            .optional()?;
        let mut blobs = Vec::new();
        blobs.extend(snapshot);
        {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT data FROM {} WHERE {} = ?1 ORDER BY seq",
                t.updates, t.id
            ))?;
            let rows = stmt.query_map([&server.0[..]], |r| r.get::<_, Vec<u8>>(0))?;
            for row in rows {
                blobs.push(row?);
            }
        }
        if !blobs.is_empty() {
            feed.doc.import_batch(&blobs)?;
        }
        feed.saved = feed.doc.oplog_vv();
        // Messages this device already checked, kept apart from the doc so
        // no peer can take them away.
        {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT data FROM {} WHERE {} = ?1",
                t.messages, t.id
            ))?;
            let rows = stmt.query_map([&server.0[..]], |r| r.get::<_, Vec<u8>>(0))?;
            for row in rows {
                let bytes = row?;
                if let Ok(msg) = ChatMessage::from_bytes(&bytes)
                    && msg.server == server
                    && pair.is_none_or(|p| p.contains(&msg.author))
                {
                    feed.remember(msg, bytes);
                }
            }
            let mut stmt = self.conn.prepare(&format!(
                "SELECT data FROM {} WHERE {} = ?1",
                t.actions, t.id
            ))?;
            let rows = stmt.query_map([&server.0[..]], |r| r.get::<_, Vec<u8>>(0))?;
            for row in rows {
                let bytes = row?;
                if let Ok(action) = MessageAction::from_bytes(&bytes)
                    && action.server == server
                    && pair.is_none_or(|p| p.contains(&action.by))
                {
                    feed.remember_action(action, bytes);
                }
            }
        }
        self.feeds.insert(server, feed);
        self.scan(server)?;
        Ok(())
    }

    /// Scans a feed for new and tampered messages and actions: saves the
    /// new ones and repairs the tampered ones. Returns the new messages,
    /// the new actions and the repair.
    fn scan(&mut self, server: ServerId) -> Result<(Scan, Option<Vec<u8>>)> {
        let feed = self
            .feeds
            .get_mut(&server)
            .ok_or(Error::UnknownServer(server))?;
        let scan = feed.scan();
        let repair = feed.repair(&scan)?;
        let t = feed.tables();
        if !scan.new.is_empty() || !scan.new_actions.is_empty() {
            let tx = self.conn.transaction()?;
            for msg in &scan.new {
                if let Some(bytes) = feed.message_entries.valid.get(&msg.id.to_string()) {
                    tx.execute(
                        &format!(
                            "INSERT OR IGNORE INTO {} ({}, id, data) VALUES (?1, ?2, ?3)",
                            t.messages, t.id
                        ),
                        params![&server.0[..], &msg.id.0[..], bytes],
                    )?;
                }
            }
            for action in &scan.new_actions {
                if let Some(bytes) = feed.action_entries.valid.get(&action.key()) {
                    tx.execute(
                        &format!(
                            "INSERT OR IGNORE INTO {} ({}, id, data) VALUES (?1, ?2, ?3)",
                            t.actions, t.id
                        ),
                        params![&server.0[..], &action.id.0[..], bytes],
                    )?;
                }
            }
            tx.commit()?;
        }
        if repair.is_some() {
            self.persist(server)?;
        }
        Ok((scan, repair))
    }

    /// Writes what changed in a feed since the last save.
    fn persist(&mut self, server: ServerId) -> Result<()> {
        let feed = self
            .feeds
            .get_mut(&server)
            .ok_or(Error::UnknownServer(server))?;
        let now = feed.doc.oplog_vv();
        if now == feed.saved {
            return Ok(());
        }
        let update = feed.doc.export(ExportMode::updates(&feed.saved))?;
        feed.saved = now;
        let t = feed.tables();
        self.conn.execute(
            &format!("INSERT INTO {} ({}, data) VALUES (?1, ?2)", t.updates, t.id),
            params![&server.0[..], update],
        )?;
        let count: i64 = self.conn.query_row(
            &format!("SELECT COUNT(*) FROM {} WHERE {} = ?1", t.updates, t.id),
            [&server.0[..]],
            |r| r.get(0),
        )?;
        if count >= COMPACT_AFTER {
            self.compact(server)?;
        }
        Ok(())
    }

    /// Replaces a feed's snapshot and updates with one fresh snapshot.
    pub fn compact(&mut self, server: ServerId) -> Result<()> {
        let feed = self.feed(server)?;
        let snapshot = feed.doc.export(ExportMode::Snapshot)?;
        let t = feed.tables();
        let tx = self.conn.transaction()?;
        tx.execute(
            &format!(
                "INSERT INTO {s} ({id}, data) VALUES (?1, ?2)
                 ON CONFLICT({id}) DO UPDATE SET data = excluded.data",
                s = t.snapshots,
                id = t.id
            ),
            params![&server.0[..], snapshot],
        )?;
        tx.execute(
            &format!("DELETE FROM {} WHERE {} = ?1", t.updates, t.id),
            [&server.0[..]],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Adds a message written on this device. Returns the CRDT update to
    /// broadcast to the other peers.
    pub fn append(&mut self, msg: &ChatMessage) -> Result<Vec<u8>> {
        self.append_with(msg, None)
    }

    /// Adds a message written on this device together with its extras
    /// (what it replies to, who it mentions), in one update so peers get
    /// both at once. Returns the CRDT update to broadcast.
    pub fn append_with(
        &mut self,
        msg: &ChatMessage,
        extras: Option<&MessageAction>,
    ) -> Result<Vec<u8>> {
        msg.verify()?;
        if let Some(a) = extras {
            a.verify()?;
            if a.target != msg.id
                || a.by != msg.author
                || a.server != msg.server
                || !matches!(a.kind, ActionKind::Extras { .. })
            {
                return Err(beacon_core::Error::BadSignature.into());
            }
        }
        let feed = self.feed(msg.server)?;
        let before = feed.doc.oplog_vv();
        feed.doc
            .get_map(MESSAGES)
            .insert(&msg.id.to_string(), msg.to_bytes())?;
        if let Some(a) = extras {
            feed.doc.get_map(ACTIONS).insert(&a.key(), a.to_bytes())?;
        }
        feed.doc.commit();
        let update = feed.doc.export(ExportMode::updates(&before))?;
        self.scan(msg.server)?;
        self.persist(msg.server)?;
        Ok(update)
    }

    /// Merges history from another peer: a live update or a sync response.
    pub fn import(&mut self, server: ServerId, bytes: &[u8]) -> Result<Imported> {
        let feed = self.feed(server)?;
        let counts = |doc: &LoroDoc| (doc.get_map(MEMBERS).len(), doc.get_map(MODERATION).len());
        let before = counts(&feed.doc);
        let status = feed.doc.import(bytes)?;
        let pending = status.pending.is_some();
        let members_changed = counts(&feed.doc) != before;
        let (scan, repair) = self.scan(server)?;
        let mod_repair = if members_changed {
            self.repair_moderation(server)?
        } else {
            None
        };
        self.persist(server)?;
        Ok(Imported {
            new_messages: scan.new,
            new_actions: scan.new_actions,
            pending,
            repair,
            members_changed,
            mod_repair,
        })
    }

    /// True when `key` may kick and ban in `server`: the same people who
    /// may delete it.
    fn is_moderator(&mut self, server: ServerId, key: &PublicKey) -> Result<bool> {
        let Some(info) = self.servers()?.into_iter().find(|s| s.id == server) else {
            return Ok(false);
        };
        self.can_delete(&info, key)
    }

    /// Adds a kick, ban or unban made on this device. Returns the CRDT
    /// update to broadcast to the other peers.
    pub fn record_mod_action(&mut self, action: &ModAction) -> Result<Vec<u8>> {
        action.verify()?;
        if !self.is_moderator(action.server, &action.by)? {
            return Err(beacon_core::Error::BadSignature.into());
        }
        let feed = self.feed(action.server)?;
        let before = feed.doc.oplog_vv();
        feed.doc
            .get_map(MODERATION)
            .insert(&action.key(), action.to_bytes())?;
        feed.doc.commit();
        let update = feed.doc.export(ExportMode::updates(&before))?;
        self.save_mod_action(action)?;
        self.persist(action.server)?;
        Ok(update)
    }

    /// Adds an edit, reaction or pin made on this device. Returns the CRDT
    /// update to broadcast to the other peers.
    ///
    /// Edits are refused unless this device has the message and the edit
    /// is by its author. Peers check the same when they work out a
    /// message's state, so a forged edit changes nothing anywhere.
    pub fn act(&mut self, action: &MessageAction) -> Result<Vec<u8>> {
        action.verify()?;
        let feed = self.feed(action.server)?;
        let target = feed
            .get(action.target)
            .ok_or(Error::UnknownMessage(action.target))?;
        match &action.kind {
            ActionKind::Extras { .. } => return Err(Error::NotAuthor),
            ActionKind::Edit { body, .. } => {
                if target.message.author != action.by {
                    return Err(Error::NotAuthor);
                }
                if body.is_empty() && target.message.attachments.is_empty() {
                    return Err(beacon_core::Error::EmptyBody.into());
                }
            }
            _ => {}
        }
        let before = feed.doc.oplog_vv();
        feed.doc
            .get_map(ACTIONS)
            .insert(&action.key(), action.to_bytes())?;
        feed.doc.commit();
        let update = feed.doc.export(ExportMode::updates(&before))?;
        self.scan(action.server)?;
        self.persist(action.server)?;
        Ok(update)
    }

    fn save_mod_action(&self, action: &ModAction) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO mod_actions (server_id, key, data) VALUES (?1, ?2, ?3)",
            params![&action.server.0[..], action.key(), action.to_bytes()],
        )?;
        Ok(())
    }

    /// Every valid kick, ban and unban in a server: those in the feed whose
    /// signer may moderate it, plus those this device accepted before, in
    /// case a peer removed them from the feed since.
    pub fn mod_actions(&mut self, server: ServerId) -> Result<Vec<ModAction>> {
        let mut all: HashMap<String, ModAction> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT data FROM mod_actions WHERE server_id = ?1")?;
            let rows = stmt.query_map([&server.0[..]], |r| r.get::<_, Vec<u8>>(0))?;
            for row in rows {
                if let Ok(a) = ModAction::from_bytes(&row?) {
                    all.insert(a.key(), a);
                }
            }
        }
        let feed = self.feed(server)?;
        let LoroValue::Map(map) = feed.doc.get_map(MODERATION).get_value() else {
            return Ok(all.into_values().collect());
        };
        let mut fresh = Vec::new();
        for (key, value) in map.iter() {
            if all.contains_key(key) {
                continue;
            }
            let LoroValue::Binary(bytes) = value else {
                continue;
            };
            let Ok(action) = ModAction::from_bytes(bytes) else {
                continue;
            };
            if action.server == server && action.key() == *key {
                fresh.push(action);
            }
        }
        for action in fresh {
            if self.is_moderator(server, &action.by)? {
                self.save_mod_action(&action)?;
                all.insert(action.key(), action);
            }
        }
        Ok(all.into_values().collect())
    }

    /// Puts accepted kick and ban records back into the feed if a peer
    /// removed or changed them. Returns the update to send, if any.
    fn repair_moderation(&mut self, server: ServerId) -> Result<Option<Vec<u8>>> {
        let actions = self.mod_actions(server)?;
        let feed = self.feed(server)?;
        let map = feed.doc.get_map(MODERATION);
        let before = feed.doc.oplog_vv();
        let mut changed = false;
        for a in actions {
            let bytes = a.to_bytes();
            let have = match map.get(&a.key()) {
                Some(loro::ValueOrContainer::Value(LoroValue::Binary(b))) => {
                    b.as_slice() == bytes.as_slice()
                }
                _ => false,
            };
            if !have {
                map.insert(&a.key(), bytes)?;
                changed = true;
            }
        }
        if !changed {
            return Ok(None);
        }
        feed.doc.commit();
        Ok(Some(feed.doc.export(ExportMode::updates(&before))?))
    }

    /// Each person's newest kick, ban or unban in a server.
    fn mod_standing(&mut self, server: ServerId) -> Result<HashMap<PublicKey, ModAction>> {
        let mut newest: HashMap<PublicKey, ModAction> = HashMap::new();
        for a in self.mod_actions(server)? {
            match newest.get(&a.target) {
                Some(have) if !a.supersedes(have) => {}
                _ => {
                    newest.insert(a.target, a);
                }
            }
        }
        Ok(newest)
    }

    /// True when `key` is banned from `server`.
    pub fn is_banned(&mut self, server: ServerId, key: &PublicKey) -> Result<bool> {
        Ok(self.ban_of(server, key)?.is_some())
    }

    /// The ban in force against `key` in `server`, if any.
    pub fn ban_of(&mut self, server: ServerId, key: &PublicKey) -> Result<Option<ModAction>> {
        Ok(self
            .mod_standing(server)?
            .remove(key)
            .filter(|a| a.kind == ModKind::Ban))
    }

    /// The people banned from `server`.
    pub fn banned(&mut self, server: ServerId) -> Result<HashSet<PublicKey>> {
        Ok(self
            .mod_standing(server)?
            .into_values()
            .filter(|a| a.kind == ModKind::Ban)
            .map(|a| a.target)
            .collect())
    }

    /// Everyone with a join, leave, kick or ban record in a server, and
    /// where they stand. A kick counts until they join again after it; a
    /// ban counts until an unban, after which they count as gone until they
    /// join again.
    pub fn roster(&mut self, server: ServerId) -> Result<Vec<RosterEntry>> {
        let mut standing = self.mod_standing(server)?;
        let mut out = Vec::new();
        for m in self.members(server)? {
            let entry = match standing.remove(&m.member) {
                Some(a) if a.kind == ModKind::Ban => RosterEntry {
                    member: m.member,
                    name: m.name,
                    standing: Standing::Banned,
                    at_ms: a.at_ms,
                },
                Some(a) if a.kind == ModKind::Kick && a.at_ms >= m.at_ms => RosterEntry {
                    member: m.member,
                    name: m.name,
                    standing: Standing::Kicked,
                    at_ms: a.at_ms,
                },
                // Unbanned, but not back yet.
                Some(a) if a.kind == ModKind::Unban && a.at_ms >= m.at_ms => RosterEntry {
                    member: m.member,
                    name: m.name,
                    standing: Standing::Left,
                    at_ms: a.at_ms,
                },
                _ => RosterEntry {
                    member: m.member,
                    name: m.name,
                    standing: if m.joined {
                        Standing::Joined
                    } else {
                        Standing::Left
                    },
                    at_ms: m.at_ms,
                },
            };
            out.push(entry);
        }
        // Banned people who never wrote a join record.
        for a in standing.into_values() {
            if a.kind == ModKind::Ban {
                out.push(RosterEntry {
                    member: a.target,
                    name: a.target_name,
                    standing: Standing::Banned,
                    at_ms: a.at_ms,
                });
            }
        }
        out.sort_by_key(|e| e.name.to_lowercase());
        Ok(out)
    }

    /// A time for a new action on message `target`: `now`, or later than
    /// every action on it this device has seen, so the new one wins over
    /// them even if a clock is off (e.g. unpinning what a friend whose
    /// clock runs ahead just pinned).
    pub fn next_action_time(
        &mut self,
        server: ServerId,
        target: MessageId,
        now: u64,
    ) -> Result<u64> {
        let feed = self.feed(server)?;
        let last = feed
            .actions
            .get(&target)
            .into_iter()
            .flatten()
            .map(|a| a.at_ms + 1)
            .max();
        Ok(now.max(last.unwrap_or(0)))
    }

    /// A message and its current state, if this device has it.
    pub fn message(&mut self, server: ServerId, id: MessageId) -> Result<Option<FeedMessage>> {
        Ok(self.feed(server)?.get(id))
    }

    /// Up to `limit` of the newest messages with their current state,
    /// oldest first.
    pub fn history(&mut self, server: ServerId, limit: usize) -> Result<Vec<FeedMessage>> {
        let feed = self.feed(server)?;
        let skip = feed.messages.len().saturating_sub(limit);
        Ok(feed
            .messages
            .values()
            .skip(skip)
            .map(|m| feed.with_state(m.clone()))
            .collect())
    }

    /// The pinned messages of a server, most recently pinned first.
    pub fn pinned(&mut self, server: ServerId) -> Result<Vec<FeedMessage>> {
        let feed = self.feed(server)?;
        let mut out: Vec<FeedMessage> = feed
            .actions
            .keys()
            .filter_map(|id| feed.get(*id))
            .filter(|m| m.state.pinned.is_some())
            .collect();
        out.sort_by_key(|m| std::cmp::Reverse(m.state.pinned.map(|(_, at)| at)));
        Ok(out)
    }

    /// Searches the history on this device, in one server or in all of
    /// them, newest first. See [`SearchQuery`] for what a query can say.
    pub fn search(
        &mut self,
        server: Option<ServerId>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<FeedMessage>> {
        let query = SearchQuery::parse(query);
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let feeds: Vec<&Feed> = match server {
            Some(id) => vec![self.feeds.get(&id).ok_or(Error::UnknownServer(id))?],
            None => self.feeds.values().collect(),
        };
        let mut hits = Vec::new();
        for feed in feeds {
            // Newest first, so each feed stops once it has `limit` hits.
            let mut found = 0;
            for msg in feed.messages.values().rev() {
                if found >= limit {
                    break;
                }
                let m = feed.with_state(msg.clone());
                if query.matches(&m) {
                    hits.push(m);
                    found += 1;
                }
            }
        }
        hits.sort_by_key(|m| std::cmp::Reverse((m.message.sent_at_ms, m.message.id)));
        hits.truncate(limit);
        Ok(hits)
    }

    /// Adds a join or leave record written on this device. Returns the CRDT
    /// update to broadcast to the other peers.
    pub fn record_membership(&mut self, record: &Membership) -> Result<Vec<u8>> {
        record.verify()?;
        let feed = self.feed(record.server)?;
        let before = feed.doc.oplog_vv();
        feed.doc
            .get_map(MEMBERS)
            .insert(&record.key(), record.to_bytes())?;
        feed.doc.commit();
        let update = feed.doc.export(ExportMode::updates(&before))?;
        self.persist(record.server)?;
        Ok(update)
    }

    /// Each person's newest valid join or leave record in a server, ordered
    /// by name. People who never wrote one (versions from before records)
    /// aren't listed.
    pub fn members(&mut self, server: ServerId) -> Result<Vec<Membership>> {
        let feed = self.feed(server)?;
        let LoroValue::Map(map) = feed.doc.get_map(MEMBERS).get_value() else {
            return Ok(Vec::new());
        };
        let mut newest: HashMap<PublicKey, Membership> = HashMap::new();
        for (key, value) in map.iter() {
            let LoroValue::Binary(bytes) = value else {
                continue;
            };
            // Anyone can write to the doc: keep only records signed by
            // their member, for this server, under their own key.
            let Ok(record) = Membership::from_bytes(bytes) else {
                continue;
            };
            if record.server != server || record.key() != *key {
                continue;
            }
            match newest.get(&record.member) {
                Some(have) if !record.supersedes(have) => {}
                _ => {
                    newest.insert(record.member, record);
                }
            }
        }
        let mut out: Vec<_> = newest.into_values().collect();
        out.sort_by_key(|m| m.name.to_lowercase());
        Ok(out)
    }

    /// The version of a feed with nothing in it.
    pub fn empty_version() -> Vec<u8> {
        VersionVector::default().encode()
    }

    /// This peer's version of a feed, to send to a peer we sync with.
    pub fn version(&mut self, server: ServerId) -> Result<Vec<u8>> {
        Ok(self.feed(server)?.doc.oplog_vv().encode())
    }

    /// The history a peer at `version` lacks. Empty if it lacks nothing.
    pub fn export_since(&mut self, server: ServerId, version: &[u8]) -> Result<Vec<u8>> {
        let feed = self.feed(server)?;
        let theirs = VersionVector::decode(version)?;
        if theirs.includes_vv(&feed.doc.oplog_vv()) {
            return Ok(Vec::new());
        }
        Ok(feed.doc.export(ExportMode::updates(&theirs))?)
    }

    /// Up to `limit` of the newest messages, oldest first.
    pub fn messages(&mut self, server: ServerId, limit: usize) -> Result<Vec<ChatMessage>> {
        let feed = self.feed(server)?;
        let skip = feed.messages.len().saturating_sub(limit);
        Ok(feed.messages.values().skip(skip).cloned().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(store: &mut Store) -> Server {
        let s = Server::create(store.secret_key().unwrap().public(), "squad");
        store.add_server(&s).unwrap();
        s
    }

    fn msg(key: &SecretKey, s: &Server, body: &str, t: u64) -> ChatMessage {
        ChatMessage::new(key, s.id, "me", body, t).unwrap()
    }

    #[test]
    fn identity_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("beacon.db");
        let key = Store::open(&path).unwrap().secret_key().unwrap();
        let store = Store::open(&path).unwrap();
        assert_eq!(store.secret_key().unwrap().public(), key.public());
        store.set_display_name("tyler").unwrap();
        assert_eq!(store.display_name().unwrap().as_deref(), Some("tyler"));
    }

    #[test]
    fn newest_profile_wins() {
        use beacon_core::AvatarRef;
        let store = Store::open_in_memory().unwrap();
        let key = SecretKey::generate();
        let avatar = |b| {
            Some(AvatarRef {
                hash: BlobHash([b; 32]),
                size: 1000,
            })
        };
        let p2 = Profile::new(&key, avatar(2), 20).unwrap();
        assert!(store.save_profile(&p2).unwrap());
        let p1 = Profile::new(&key, avatar(1), 10).unwrap();
        assert!(!store.save_profile(&p1).unwrap());
        assert!(!store.save_profile(&p2).unwrap());
        assert_eq!(store.profile(&key.public()).unwrap().unwrap().profile, p2);
        // A photo checked for an older profile doesn't stick to a newer one.
        assert!(
            !store
                .set_profile_photo(&key.public(), 10, Some(BlobHash([9; 32])))
                .unwrap()
        );
        assert!(
            store
                .set_profile_photo(&key.public(), 20, Some(BlobHash([9; 32])))
                .unwrap()
        );
        let got = store.profile(&key.public()).unwrap().unwrap();
        assert_eq!(got.photo, Some(BlobHash([9; 32])));
        assert!(!got.bad);
        // A new profile starts unchecked again.
        let p3 = Profile::new(&key, None, 30).unwrap();
        assert!(store.save_profile(&p3).unwrap());
        let got = store.profile(&key.public()).unwrap().unwrap();
        assert_eq!(got.photo, None);
        assert_eq!(store.profiles().unwrap().len(), 1);
        assert!(store.set_profile_photo(&key.public(), 30, None).unwrap());
        assert!(store.profile(&key.public()).unwrap().unwrap().bad);
    }

    #[test]
    fn live_update_reaches_other_peer() {
        let (mut a, mut b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        let s = server(&mut a);
        b.add_server(&s).unwrap();
        let key = a.secret_key().unwrap();
        let update = a.append(&msg(&key, &s, "hello", 1)).unwrap();
        let imported = b.import(s.id, &update).unwrap();
        assert_eq!(imported.new_messages.len(), 1);
        assert_eq!(imported.new_messages[0].body, "hello");
        assert!(!imported.pending);
        // Importing again changes nothing.
        assert!(b.import(s.id, &update).unwrap().new_messages.is_empty());
    }

    #[test]
    fn offline_peers_converge_after_sync() {
        let (mut a, mut b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        let s = server(&mut a);
        b.add_server(&s).unwrap();
        let (ka, kb) = (a.secret_key().unwrap(), b.secret_key().unwrap());
        // Both write while disconnected.
        a.append(&msg(&ka, &s, "a1", 10)).unwrap();
        a.append(&msg(&ka, &s, "a2", 30)).unwrap();
        b.append(&msg(&kb, &s, "b1", 20)).unwrap();
        // Reconnect: each pulls what it lacks.
        let to_b = a.export_since(s.id, &b.version(s.id).unwrap()).unwrap();
        let to_a = b.export_since(s.id, &a.version(s.id).unwrap()).unwrap();
        assert_eq!(b.import(s.id, &to_b).unwrap().new_messages.len(), 2);
        assert_eq!(a.import(s.id, &to_a).unwrap().new_messages.len(), 1);
        let bodies = |st: &mut Store| -> Vec<String> {
            st.messages(s.id, 100)
                .unwrap()
                .into_iter()
                .map(|m| m.body)
                .collect()
        };
        assert_eq!(bodies(&mut a), ["a1", "b1", "a2"]);
        assert_eq!(bodies(&mut a), bodies(&mut b));
        // Now in sync: nothing left to send.
        assert!(
            a.export_since(s.id, &b.version(s.id).unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn missing_history_is_pending_until_synced() {
        let (mut a, mut b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        let s = server(&mut a);
        b.add_server(&s).unwrap();
        let ka = a.secret_key().unwrap();
        let _missed = a.append(&msg(&ka, &s, "missed", 1)).unwrap();
        let live = a.append(&msg(&ka, &s, "live", 2)).unwrap();
        let imported = b.import(s.id, &live).unwrap();
        assert!(imported.pending);
        assert!(imported.new_messages.is_empty());
        let fill = a.export_since(s.id, &b.version(s.id).unwrap()).unwrap();
        let imported = b.import(s.id, &fill).unwrap();
        assert_eq!(imported.new_messages.len(), 2);
    }

    #[test]
    fn forged_entries_are_ignored() {
        let (mut a, mut b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        let s = server(&mut a);
        b.add_server(&s).unwrap();
        // A peer writes junk and a message signed for another server.
        let other = Server {
            id: ServerId::random(),
            name: "x".into(),
            owner: None,
        };
        let key = SecretKey::generate();
        let wrong = ChatMessage::new(&key, other.id, "e", "spoof", 1).unwrap();
        let feed = a.feed(s.id).unwrap();
        let map = feed.doc.get_map(MESSAGES);
        map.insert("junk", vec![1u8, 2, 3]).unwrap();
        map.insert(&wrong.id.to_string(), wrong.to_bytes()).unwrap();
        feed.doc.commit();
        let update = a.export_since(s.id, &b.version(s.id).unwrap()).unwrap();
        assert!(b.import(s.id, &update).unwrap().new_messages.is_empty());
        assert!(b.messages(s.id, 10).unwrap().is_empty());
    }

    #[test]
    fn tampered_messages_are_kept_and_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.db");
        let mut a = Store::open_in_memory().unwrap();
        let s = server(&mut a);
        let ka = a.secret_key().unwrap();
        let first = msg(&ka, &s, "first", 1);
        let second = msg(&ka, &s, "second", 2);
        let u1 = a.append(&first).unwrap();
        let u2 = a.append(&second).unwrap();
        {
            let mut b = Store::open(&path).unwrap();
            b.add_server(&s).unwrap();
            b.import(s.id, &u1).unwrap();
            b.import(s.id, &u2).unwrap();
            // A malicious member wipes one message and blanks the other.
            let mut evil = Store::open_in_memory().unwrap();
            evil.add_server(&s).unwrap();
            evil.import(s.id, &u1).unwrap();
            evil.import(s.id, &u2).unwrap();
            let before = b.version(s.id).unwrap();
            let feed = evil.feed(s.id).unwrap();
            let map = feed.doc.get_map(MESSAGES);
            map.delete(&first.id.to_string()).unwrap();
            map.insert(&second.id.to_string(), vec![0u8; 4]).unwrap();
            feed.doc.commit();
            let attack = evil.export_since(s.id, &before).unwrap();
            let imported = b.import(s.id, &attack).unwrap();
            assert!(imported.new_messages.is_empty());
            let repair = imported.repair.expect("tampering is repaired");
            assert_eq!(
                b.messages(s.id, 10).unwrap(),
                vec![first.clone(), second.clone()]
            );
            // The repair restores the messages for peers who took the attack.
            evil.import(s.id, &repair).unwrap();
            assert_eq!(evil.messages(s.id, 10).unwrap().len(), 2);
        }
        // And they are still there after a restart.
        let mut b = Store::open(&path).unwrap();
        assert_eq!(b.messages(s.id, 10).unwrap(), vec![first, second.clone()]);
        // A newcomer syncing from b gets both too.
        let mut c = Store::open_in_memory().unwrap();
        c.add_server(&s).unwrap();
        let all = b.export_since(s.id, &c.version(s.id).unwrap()).unwrap();
        c.import(s.id, &all).unwrap();
        assert_eq!(c.messages(s.id, 10).unwrap().len(), 2);
        assert_eq!(c.messages(s.id, 10).unwrap()[1], second);
    }

    #[test]
    fn deleting_a_server_leaves_a_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("beacon.db");
        let key;
        let (s, kept);
        {
            let mut store = Store::open(&path).unwrap();
            key = store.secret_key().unwrap();
            s = server(&mut store);
            kept = server(&mut store);
            store.append(&msg(&key, &s, "hi", 1)).unwrap();
            assert!(store.servers().unwrap()[0].is_owned_by(&key.public()));
            let d = ServerDeletion::new(&key, s.owner.unwrap(), 5).unwrap();
            assert!(store.delete_server(&d).unwrap());
            // Hearing about it again changes nothing.
            assert!(!store.delete_server(&d).unwrap());
        }
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.servers().unwrap(), vec![kept]);
        assert!(store.messages(s.id, 10).is_err());
        assert_eq!(store.deletion(s.id).unwrap().unwrap().server(), s.id);
    }

    #[test]
    fn joins_and_leaves_converge() {
        let (mut a, mut b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        let s = server(&mut a);
        b.add_server(&s).unwrap();
        let (ka, kb) = (a.secret_key().unwrap(), b.secret_key().unwrap());
        a.record_membership(&Membership::new(&ka, s.id, "alice", true, 1).unwrap())
            .unwrap();
        b.record_membership(&Membership::new(&kb, s.id, "bob", true, 2).unwrap())
            .unwrap();
        // Bob leaves while they are apart, then both sync.
        b.record_membership(&Membership::new(&kb, s.id, "bob", false, 3).unwrap())
            .unwrap();
        let to_b = a.export_since(s.id, &b.version(s.id).unwrap()).unwrap();
        let to_a = b.export_since(s.id, &a.version(s.id).unwrap()).unwrap();
        assert!(b.import(s.id, &to_b).unwrap().members_changed);
        assert!(a.import(s.id, &to_a).unwrap().members_changed);
        let state = |st: &mut Store| -> Vec<(String, bool)> {
            st.members(s.id)
                .unwrap()
                .into_iter()
                .map(|m| (m.name, m.joined))
                .collect()
        };
        assert_eq!(
            state(&mut a),
            [("alice".into(), true), ("bob".into(), false)]
        );
        assert_eq!(state(&mut a), state(&mut b));
        // Bob rejoins: his newer record wins everywhere.
        let update = b
            .record_membership(&Membership::new(&kb, s.id, "bob", true, 4).unwrap())
            .unwrap();
        a.import(s.id, &update).unwrap();
        assert_eq!(
            state(&mut a),
            [("alice".into(), true), ("bob".into(), true)]
        );
        // Nobody can write a record for someone else.
        let mut forged = Membership::new(&ka, s.id, "bob", false, 9).unwrap();
        forged.member = kb.public();
        let feed = a.feed(s.id).unwrap();
        feed.doc
            .get_map(MEMBERS)
            .insert(&forged.key(), forged.to_bytes())
            .unwrap();
        feed.doc.commit();
        assert_eq!(
            state(&mut a),
            [("alice".into(), true), ("bob".into(), true)]
        );
    }

    #[test]
    fn kicks_and_bans_sync_and_hold() {
        let (mut a, mut b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        let s = server(&mut a); // made by a
        b.add_server(&s).unwrap();
        let (ka, kb) = (a.secret_key().unwrap(), b.secret_key().unwrap());
        let sam = SecretKey::generate();
        let join = |k: &SecretKey, name: &str, t| Membership::new(k, s.id, name, true, t).unwrap();
        let sync = |from: &mut Store, to: &mut Store| {
            let u = from.export_since(s.id, &to.version(s.id).unwrap()).unwrap();
            to.import(s.id, &u).unwrap()
        };
        a.record_membership(&join(&ka, "alice", 1)).unwrap();
        b.record_membership(&join(&kb, "bob", 2)).unwrap();
        b.record_membership(&join(&sam, "sam", 3)).unwrap();
        sync(&mut b, &mut a);

        // Only the creator can kick or ban.
        let by_bob = ModAction::new(&kb, s.id, sam.public(), "sam", ModKind::Ban, 4).unwrap();
        assert!(b.record_mod_action(&by_bob).is_err());
        let standing = |st: &mut Store, who: PublicKey| {
            st.roster(s.id)
                .unwrap()
                .into_iter()
                .find(|e| e.member == who)
                .map(|e| e.standing)
        };

        // A kick holds until they join again.
        let kick = ModAction::new(&ka, s.id, sam.public(), "sam", ModKind::Kick, 5).unwrap();
        a.record_mod_action(&kick).unwrap();
        assert!(sync(&mut a, &mut b).members_changed);
        assert_eq!(standing(&mut b, sam.public()), Some(Standing::Kicked));
        b.record_membership(&join(&sam, "sam", 6)).unwrap();
        assert_eq!(standing(&mut b, sam.public()), Some(Standing::Joined));

        // A ban holds even if they join again.
        let ban = ModAction::new(&ka, s.id, sam.public(), "sam", ModKind::Ban, 7).unwrap();
        a.record_mod_action(&ban).unwrap();
        sync(&mut a, &mut b);
        b.record_membership(&join(&sam, "sam", 8)).unwrap();
        assert_eq!(standing(&mut b, sam.public()), Some(Standing::Banned));
        assert!(b.is_banned(s.id, &sam.public()).unwrap());
        assert!(b.banned(s.id).unwrap().contains(&sam.public()));

        // Someone removes the ban from the shared feed: b keeps it and puts
        // it back for everyone.
        let feed = a.feed(s.id).unwrap();
        let before = feed.doc.oplog_vv();
        feed.doc.get_map(MODERATION).delete(&ban.key()).unwrap();
        feed.doc.commit();
        let removal = feed.doc.export(ExportMode::updates(&before)).unwrap();
        let imported = b.import(s.id, &removal).unwrap();
        assert!(b.is_banned(s.id, &sam.public()).unwrap());
        let repair = imported.mod_repair.expect("repair");
        let mut c = Store::open_in_memory().unwrap();
        c.add_server(&s).unwrap();
        let all = b.export_since(s.id, &c.version(s.id).unwrap()).unwrap();
        c.import(s.id, &all).unwrap();
        c.import(s.id, &repair).unwrap();
        assert!(c.is_banned(s.id, &sam.public()).unwrap());

        // Unbanned: they still need to join again.
        let unban = ModAction::new(&ka, s.id, sam.public(), "sam", ModKind::Unban, 9).unwrap();
        a.record_mod_action(&unban).unwrap();
        sync(&mut a, &mut b);
        assert!(!b.is_banned(s.id, &sam.public()).unwrap());
        assert_eq!(standing(&mut b, sam.public()), Some(Standing::Left));
        b.record_membership(&join(&sam, "sam", 10)).unwrap();
        assert_eq!(standing(&mut b, sam.public()), Some(Standing::Joined));
    }

    #[test]
    fn first_poster_deletes_an_old_server() {
        let mut store = Store::open_in_memory().unwrap();
        let (creator, friend) = (SecretKey::generate(), SecretKey::generate());
        let s = Server {
            id: ServerId::random(),
            name: "old".into(),
            owner: None,
        };
        store.add_server(&s).unwrap();
        // No messages yet: nobody can.
        assert!(!store.can_delete(&s, &creator.public()).unwrap());
        store.append(&msg(&creator, &s, "first", 1)).unwrap();
        store.append(&msg(&friend, &s, "second", 2)).unwrap();
        assert!(store.can_delete(&s, &creator.public()).unwrap());
        assert!(!store.can_delete(&s, &friend.public()).unwrap());
        let by_friend = LegacyServerDeletion::new(&friend, s.id, 9);
        assert!(store.delete_legacy_server(&by_friend).is_err());
        assert_eq!(store.servers().unwrap().len(), 1);
        let by_creator = LegacyServerDeletion::new(&creator, s.id, 9);
        store.delete_legacy_server(&by_creator).unwrap();
        assert!(store.servers().unwrap().is_empty());
        assert!(store.is_deleted(s.id).unwrap());
        // A server with a recorded creator can't be deleted this way.
        let owned = server(&mut store);
        let key = store.secret_key().unwrap();
        store.append(&msg(&key, &owned, "hi", 1)).unwrap();
        let d = LegacyServerDeletion::new(&key, owned.id, 9);
        assert!(store.delete_legacy_server(&d).is_err());
        assert!(store.can_delete(&owned, &key.public()).unwrap());
    }

    #[test]
    fn owner_is_learned_but_never_forged() {
        let mut store = Store::open_in_memory().unwrap();
        let owner = SecretKey::generate().public();
        let real = Server::create(owner, "squad");
        // Joined from an invite that didn't carry the owner.
        let bare = Server {
            owner: None,
            ..real.clone()
        };
        store.add_server(&bare).unwrap();
        assert_eq!(store.servers().unwrap()[0].owner, None);
        // Someone else claims it: dropped.
        let mut forged = real.clone();
        forged.owner.as_mut().unwrap().key = SecretKey::generate().public();
        store.add_server(&forged).unwrap();
        assert_eq!(store.servers().unwrap()[0].owner, None);
        store.add_server(&real).unwrap();
        assert!(store.servers().unwrap()[0].is_owned_by(&owner));
    }

    #[test]
    fn history_survives_restart_and_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("beacon.db");
        let s;
        {
            let mut store = Store::open(&path).unwrap();
            s = server(&mut store);
            let key = store.secret_key().unwrap();
            for i in 0..(COMPACT_AFTER as u64 + 5) {
                store.append(&msg(&key, &s, &format!("m{i}"), i)).unwrap();
            }
            store
                .add_peer(s.id, SecretKey::generate().public())
                .unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.servers().unwrap(), vec![s.clone()]);
        let all = store.messages(s.id, usize::MAX).unwrap();
        assert_eq!(all.len(), COMPACT_AFTER as usize + 5);
        assert_eq!(
            store.messages(s.id, 3).unwrap().last().unwrap().body,
            format!("m{}", COMPACT_AFTER + 4)
        );
        assert_eq!(store.peers(s.id, 10).unwrap().len(), 1);
        let updates: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM feed_updates", [], |r| r.get(0))
            .unwrap();
        assert!(updates < COMPACT_AFTER);
    }

    /// Two people's copies of a conversation converge, and only the two of
    /// them can write in it.
    #[test]
    fn direct_messages_sync_and_stay_between_two() {
        let mut a = Store::open_in_memory().unwrap();
        let mut b = Store::open_in_memory().unwrap();
        let ka = a.secret_key().unwrap();
        let kb = b.secret_key().unwrap();
        let (da, new) = a.open_dm(kb.public()).unwrap();
        assert!(new);
        let (db, _) = b.open_dm(ka.public()).unwrap();
        assert_eq!(da.id, db.id);
        assert!(!a.open_dm(kb.public()).unwrap().1);

        let hi = ChatMessage::new(&ka, da.id, "a", "hi", 1).unwrap();
        let update = a.append(&hi).unwrap();
        b.import(db.id, &update).unwrap();
        let yo = ChatMessage::new(&kb, db.id, "b", "yo", 2).unwrap();
        b.append(&yo).unwrap();
        let theirs = b.export_since(db.id, &a.version(da.id).unwrap()).unwrap();
        a.import(da.id, &theirs).unwrap();
        let bodies = |s: &mut Store, id| -> Vec<String> {
            s.messages(id, 10)
                .unwrap()
                .into_iter()
                .map(|m| m.body)
                .collect()
        };
        assert_eq!(bodies(&mut a, da.id), ["hi", "yo"]);
        assert_eq!(bodies(&mut b, db.id), ["hi", "yo"]);
        assert_eq!(a.last_sent_by(da.id, &ka.public()).unwrap(), 1);
        assert_eq!(a.dms().unwrap()[0].last_ms, 2);

        // A third person's message, signed for this conversation, is
        // ignored even if one of the two passes it on.
        let kc = SecretKey::generate();
        let sneaky = ChatMessage::new(&kc, da.id, "c", "let me in", 3).unwrap();
        let doc = LoroDoc::new();
        doc.import(
            &a.export_since(da.id, &VersionVector::default().encode())
                .unwrap(),
        )
        .unwrap();
        let before = doc.oplog_vv();
        doc.get_map(MESSAGES)
            .insert(&sneaky.id.to_string(), sneaky.to_bytes())
            .unwrap();
        doc.commit();
        let forged = doc.export(ExportMode::updates(&before)).unwrap();
        let imported = a.import(da.id, &forged).unwrap();
        assert!(imported.new_messages.is_empty());
        assert_eq!(bodies(&mut a, da.id), ["hi", "yo"]);
    }

    /// A conversation's id can't be joined as a server, and conversations
    /// survive a restart.
    #[test]
    fn direct_messages_are_kept_apart_from_servers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("beacon.db");
        let peer = SecretKey::generate().public();
        let id;
        {
            let mut store = Store::open(&path).unwrap();
            let key = store.secret_key().unwrap();
            id = store.open_dm(peer).unwrap().0.id;
            let fake = Server {
                id,
                name: "gotcha".into(),
                owner: None,
            };
            assert!(store.add_server(&fake).is_err());
            assert!(store.remove_server(id).is_err());
            assert!(store.servers().unwrap().is_empty());
            assert!(store.open_dm(key.public()).is_err());
            store
                .append(&ChatMessage::new(&key, id, "me", "later", 5).unwrap())
                .unwrap();
            store.set_dm_delivered(id, 5).unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let dms = store.dms().unwrap();
        assert_eq!(dms.len(), 1);
        assert_eq!((dms[0].id, dms[0].peer, dms[0].delivered_ms), (id, peer, 5));
        assert_eq!(store.messages(id, 10).unwrap()[0].body, "later");
        store.remove_dm(id).unwrap();
        assert!(store.dms().unwrap().is_empty());
        assert!(!store.is_dm(id));
    }

    #[test]
    fn only_people_in_a_server_with_us_share_one() {
        let mut store = Store::open_in_memory().unwrap();
        let s = server(&mut store);
        let friend = SecretKey::generate();
        let stranger = SecretKey::generate();
        let joined = Membership::new(&friend, s.id, "pal", true, 1).unwrap();
        store.record_membership(&joined).unwrap();
        assert!(store.shares_server(&friend.public()).unwrap());
        assert!(!store.shares_server(&stranger.public()).unwrap());
        assert_eq!(
            store.peer_name(&friend.public()).unwrap().as_deref(),
            Some("pal")
        );
        let left = Membership::new(&friend, s.id, "pal", false, 2).unwrap();
        store.record_membership(&left).unwrap();
        assert!(!store.shares_server(&friend.public()).unwrap());
    }

    fn act(key: &SecretKey, m: &ChatMessage, kind: ActionKind, t: u64) -> MessageAction {
        MessageAction::new(key, m.server, m.id, kind, t).unwrap()
    }

    fn edit(body: &str) -> ActionKind {
        ActionKind::Edit {
            body: body.into(),
            mentions: vec![],
        }
    }

    fn react(emoji: &str, on: bool) -> ActionKind {
        ActionKind::React {
            emoji: emoji.into(),
            on,
        }
    }

    /// Two peers on one server, each with its own key.
    fn pair() -> (Store, Store, Server, SecretKey, SecretKey) {
        let (mut a, mut b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        let s = server(&mut a);
        b.add_server(&s).unwrap();
        let (ka, kb) = (a.secret_key().unwrap(), b.secret_key().unwrap());
        (a, b, s, ka, kb)
    }

    fn sync(a: &mut Store, b: &mut Store, s: ServerId) {
        let to_b = a.export_since(s, &b.version(s).unwrap()).unwrap();
        let to_a = b.export_since(s, &a.version(s).unwrap()).unwrap();
        if !to_b.is_empty() {
            b.import(s, &to_b).unwrap();
        }
        if !to_a.is_empty() {
            a.import(s, &to_a).unwrap();
        }
    }

    fn state(st: &mut Store, s: ServerId, id: MessageId) -> MessageState {
        st.message(s, id).unwrap().unwrap().state
    }

    #[test]
    fn edits_and_reactions_merge_offline() {
        let (mut a, mut b, s, ka, kb) = pair();
        let m = msg(&ka, &s, "gg ez", 1);
        let u = a.append(&m).unwrap();
        b.import(s.id, &u).unwrap();
        // Apart: Alice edits twice; both react, Bob twice with one emoji
        // then takes one back.
        a.act(&act(&ka, &m, edit("gg"), 10)).unwrap();
        a.act(&act(&ka, &m, edit("gg wp"), 20)).unwrap();
        a.act(&act(&ka, &m, react("🔥", true), 11)).unwrap();
        b.act(&act(&kb, &m, react("🔥", true), 12)).unwrap();
        b.act(&act(&kb, &m, react("😂", true), 13)).unwrap();
        b.act(&act(&kb, &m, react("😂", false), 14)).unwrap();
        b.act(&act(&kb, &m, ActionKind::Pin { pinned: true }, 15))
            .unwrap();
        sync(&mut a, &mut b, s.id);
        let st = state(&mut a, s.id, m.id);
        assert_eq!(st, state(&mut b, s.id, m.id));
        assert_eq!(st.body, "gg wp");
        assert_eq!(st.edited_at_ms, Some(20));
        assert_eq!(
            st.reactions,
            vec![Reaction {
                emoji: "🔥".into(),
                by: vec![ka.public(), kb.public()]
            }]
        );
        assert_eq!(st.pinned, Some((kb.public(), 15)));
        // The original stays signed and untouched underneath.
        assert_eq!(a.message(s.id, m.id).unwrap().unwrap().message, m);
        // Alice unpins it; then nothing is pinned anywhere.
        let u = a
            .act(&act(&ka, &m, ActionKind::Pin { pinned: false }, 30))
            .unwrap();
        b.import(s.id, &u).unwrap();
        assert!(b.pinned(s.id).unwrap().is_empty());
        assert_eq!(state(&mut b, s.id, m.id).pinned, None);
    }

    #[test]
    fn only_the_author_can_edit() {
        let (mut a, mut b, s, ka, kb) = pair();
        let m = msg(&ka, &s, "original", 1);
        let u = a.append(&m).unwrap();
        b.import(s.id, &u).unwrap();
        assert!(matches!(
            b.act(&act(&kb, &m, edit("hijacked"), 5)),
            Err(Error::NotAuthor)
        ));
        // Written into the doc anyway, it changes nothing for anyone.
        let before = a.version(s.id).unwrap();
        let forged = act(&kb, &m, edit("hijacked"), 5);
        let feed = b.feed(s.id).unwrap();
        feed.doc
            .get_map(ACTIONS)
            .insert(&forged.key(), forged.to_bytes())
            .unwrap();
        feed.doc.commit();
        let fake_extras = act(
            &kb,
            &m,
            ActionKind::Extras {
                reply_to: Some(MessageId::random()),
                mentions: vec![kb.public()],
            },
            0,
        );
        feed.doc
            .get_map(ACTIONS)
            .insert(&fake_extras.key(), fake_extras.to_bytes())
            .unwrap();
        feed.doc.commit();
        let update = b.export_since(s.id, &before).unwrap();
        a.import(s.id, &update).unwrap();
        for st in [state(&mut a, s.id, m.id), state(&mut b, s.id, m.id)] {
            assert_eq!(st.body, "original");
            assert_eq!(st.edited_at_ms, None);
            assert_eq!(st.reply_to, None);
            assert!(st.mentions.is_empty());
        }
        // A text-only message can't be edited to nothing.
        assert!(a.act(&act(&ka, &m, edit("   "), 6)).is_err());
    }

    #[test]
    fn replies_and_mentions_travel_with_the_message() {
        let (mut a, mut b, s, ka, kb) = pair();
        let first = msg(&kb, &s, "who's on?", 1);
        let u = b.append(&first).unwrap();
        a.import(s.id, &u).unwrap();
        let reply = msg(&ka, &s, "@bob me", 2);
        let extras = act(
            &ka,
            &reply,
            ActionKind::Extras {
                reply_to: Some(first.id),
                mentions: vec![kb.public(), kb.public()],
            },
            2,
        );
        let u = a.append_with(&reply, Some(&extras)).unwrap();
        let imported = b.import(s.id, &u).unwrap();
        assert_eq!(imported.new_messages, vec![reply.clone()]);
        assert_eq!(imported.new_actions, vec![extras.clone()]);
        let st = state(&mut b, s.id, reply.id);
        assert_eq!(st.reply_to, Some(first.id));
        assert_eq!(st.mentions, vec![kb.public()]);
        // Extras must belong to the message they come with.
        let wrong = act(
            &ka,
            &first,
            ActionKind::Extras {
                reply_to: None,
                mentions: vec![],
            },
            3,
        );
        assert!(a.append_with(&msg(&ka, &s, "x", 3), Some(&wrong)).is_err());
        // An edit replaces who is mentioned.
        let u = a
            .act(&act(
                &ka,
                &reply,
                ActionKind::Edit {
                    body: "me".into(),
                    mentions: vec![],
                },
                9,
            ))
            .unwrap();
        b.import(s.id, &u).unwrap();
        let st = state(&mut b, s.id, reply.id);
        assert!(st.mentions.is_empty());
        assert_eq!(st.reply_to, Some(first.id));
    }

    #[test]
    fn actions_before_their_message_wait_for_it() {
        let (mut a, mut b, s, ka, kb) = pair();
        let m = msg(&ka, &s, "hi", 1);
        a.append(&m).unwrap();
        // Bob reacts to a message he only has from a third peer, then that
        // reaction reaches Alice's other device before the message does.
        let mut c = Store::open_in_memory().unwrap();
        c.add_server(&s).unwrap();
        sync(&mut a, &mut b, s.id);
        b.act(&act(&kb, &m, react("👋", true), 2)).unwrap();
        let reaction_only = {
            let feed = b.feed(s.id).unwrap();
            let r = feed.actions.get(&m.id).unwrap()[0].clone();
            r.to_bytes()
        };
        let feed = c.feed(s.id).unwrap();
        feed.doc
            .get_map(ACTIONS)
            .insert(
                &MessageAction::from_bytes(&reaction_only).unwrap().key(),
                reaction_only,
            )
            .unwrap();
        feed.doc.commit();
        assert!(c.message(s.id, m.id).unwrap().is_none());
        sync(&mut a, &mut c, s.id);
        assert_eq!(state(&mut c, s.id, m.id).reactions[0].by, vec![kb.public()]);
    }

    #[test]
    fn tampered_actions_are_repaired_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.db");
        let (mut a, _, s, ka, _) = pair();
        let m = msg(&ka, &s, "hi", 1);
        a.append(&m).unwrap();
        let e = act(&ka, &m, edit("hello"), 2);
        a.act(&e).unwrap();
        {
            let mut b = Store::open(&path).unwrap();
            b.add_server(&s).unwrap();
            sync(&mut a, &mut b, s.id);
            assert_eq!(state(&mut b, s.id, m.id).body, "hello");
            // Someone wipes the edit.
            let before = b.version(s.id).unwrap();
            let feed = a.feed(s.id).unwrap();
            feed.doc.get_map(ACTIONS).delete(&e.key()).unwrap();
            feed.doc.commit();
            let attack = a.export_since(s.id, &before).unwrap();
            let imported = b.import(s.id, &attack).unwrap();
            assert!(imported.repair.is_some());
            assert_eq!(state(&mut b, s.id, m.id).body, "hello");
        }
        let mut b = Store::open(&path).unwrap();
        assert_eq!(state(&mut b, s.id, m.id).body, "hello");
    }

    #[test]
    fn search_finds_current_text() {
        let (mut a, _, s, ka, _) = pair();
        let kb = SecretKey::generate();
        let m1 = ChatMessage::new(&ka, s.id, "alice", "Valorant at 9?", 1).unwrap();
        let m2 = ChatMessage::new(&kb, s.id, "bob", "can't tonight", 2).unwrap();
        let m3 = ChatMessage::new(&kb, s.id, "bob", "valorant tomorrow", 3).unwrap();
        for m in [&m1, &m2, &m3] {
            a.append(m).unwrap();
        }
        let ids = |r: Vec<FeedMessage>| r.into_iter().map(|m| m.message.id).collect::<Vec<_>>();
        assert_eq!(
            ids(a.search(Some(s.id), "VALORANT", 10).unwrap()),
            [m3.id, m1.id]
        );
        assert_eq!(
            ids(a.search(None, "valorant from:bob", 10).unwrap()),
            [m3.id]
        );
        assert_eq!(ids(a.search(Some(s.id), "valorant", 1).unwrap()), [m3.id]);
        assert!(a.search(Some(s.id), "   ", 10).unwrap().is_empty());
        // Edits are searched, not the original text.
        a.act(&act(&ka, &m1, edit("Apex at 9?"), 5)).unwrap();
        assert_eq!(ids(a.search(Some(s.id), "valorant", 10).unwrap()), [m3.id]);
        assert_eq!(ids(a.search(Some(s.id), "apex", 10).unwrap()), [m1.id]);
        a.act(&act(&kb, &m2, ActionKind::Pin { pinned: true }, 6))
            .unwrap();
        assert_eq!(ids(a.search(Some(s.id), "is:pinned", 10).unwrap()), [m2.id]);
        assert_eq!(ids(a.pinned(s.id).unwrap()), [m2.id]);
    }
}
