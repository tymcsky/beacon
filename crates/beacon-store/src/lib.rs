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
    BlobHash, ChatMessage, LegacyServerDeletion, Membership, MessageId, ModAction, ModKind,
    Profile, PublicKey, SecretKey, Server, ServerDeletion, ServerId, ServerOwner,
};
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
    /// The column naming the feed in each of them.
    id: &'static str,
}

const SERVER_TABLES: Tables = Tables {
    snapshots: "feed_snapshots",
    updates: "feed_updates",
    messages: "messages",
    id: "server_id",
};

const DM_TABLES: Tables = Tables {
    snapshots: "dm_snapshots",
    updates: "dm_updates",
    messages: "dm_messages",
    id: "dm_id",
};

/// One server's text feed, or one direct message conversation, in memory.
struct Feed {
    server: ServerId,
    /// For a direct message conversation, the only two people whose
    /// messages it may hold.
    pair: Option<[PublicKey; 2]>,
    /// Everyone who wrote a valid message here.
    authors: HashSet<PublicKey>,
    doc: LoroDoc,
    /// Valid messages, ordered by send time then id.
    messages: BTreeMap<(u64, MessageId), ChatMessage>,
    /// The encoded bytes of every valid message, by id. The doc is shared
    /// with every member, so one of them can overwrite or remove another's
    /// entry; these are what the entry should hold, to put it back.
    valid: HashMap<String, Vec<u8>>,
    /// Entries already rejected, with a hash of the value that was checked,
    /// so they are checked again only if they change.
    rejected: HashMap<String, [u8; 32]>,
    /// Version already written to sqlite.
    saved: VersionVector,
}

/// What a scan of a feed's doc found.
#[derive(Default)]
struct Scan {
    /// Valid messages not seen before, oldest first.
    new: Vec<ChatMessage>,
    /// Ids of valid messages whose entry a peer overwrote or removed.
    damaged: Vec<String>,
}

impl Feed {
    fn new(server: ServerId, pair: Option<[PublicKey; 2]>) -> Self {
        Self {
            server,
            pair,
            authors: HashSet::new(),
            doc: LoroDoc::new(),
            messages: BTreeMap::new(),
            valid: HashMap::new(),
            rejected: HashMap::new(),
            saved: VersionVector::default(),
        }
    }

    /// Adds a message known to be valid (from this device's own records).
    /// Returns false if it was already known.
    fn remember(&mut self, msg: ChatMessage, bytes: Vec<u8>) -> bool {
        let key = msg.id.to_string();
        if self.valid.contains_key(&key) {
            return false;
        }
        self.rejected.remove(&key);
        self.valid.insert(key, bytes);
        self.authors.insert(msg.author);
        self.messages.insert((msg.sent_at_ms, msg.id), msg);
        true
    }

    /// Scans the doc for entries not seen yet, keeps the valid ones, and
    /// notes valid messages whose entry was tampered with.
    fn scan(&mut self) -> Scan {
        let mut out = Scan::default();
        let LoroValue::Map(map) = self.doc.get_map(MESSAGES).get_value() else {
            return out;
        };
        for (key, value) in map.iter() {
            let bytes = match value {
                LoroValue::Binary(b) => Some(b.as_slice()),
                _ => None,
            };
            if let Some(good) = self.valid.get(key) {
                if bytes != Some(good.as_slice()) {
                    out.damaged.push(key.clone());
                }
                continue;
            }
            let digest = *blake3::hash(bytes.unwrap_or_default()).as_bytes();
            if self.rejected.get(key) == Some(&digest) {
                continue;
            }
            // Peers can put anything in the doc. Keep only entries that are
            // signed messages for this server, stored under their own id,
            // and in a direct message conversation, by one of its two people.
            let msg = bytes
                .and_then(|b| ChatMessage::from_bytes(b).ok())
                .filter(|m| m.server == self.server && m.id.to_string() == *key)
                .filter(|m| self.pair.is_none_or(|pair| pair.contains(&m.author)));
            match msg {
                Some(msg) => {
                    let bytes = bytes.unwrap_or_default().to_vec();
                    if self.remember(msg.clone(), bytes) {
                        out.new.push(msg);
                    }
                }
                None => {
                    self.rejected.insert(key.clone(), digest);
                }
            }
        }
        // Entries removed outright.
        for key in self.valid.keys() {
            if !map.contains_key(key) {
                out.damaged.push(key.clone());
            }
        }
        out.new.sort_by_key(|m| (m.sent_at_ms, m.id));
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

    fn repair(&mut self, damaged: &[String]) -> Result<Option<Vec<u8>>> {
        if damaged.is_empty() {
            return Ok(None);
        }
        let before = self.doc.oplog_vv();
        let map = self.doc.get_map(MESSAGES);
        for key in damaged {
            if let Some(bytes) = self.valid.get(key) {
                map.insert(key, bytes.clone())?;
            }
        }
        self.doc.commit();
        Ok(Some(self.doc.export(ExportMode::updates(&before))?))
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
             CREATE TABLE IF NOT EXISTS friends (
                 peer_id   BLOB PRIMARY KEY,
                 name      TEXT NOT NULL,
                 addr      BLOB,
                 added_at  INTEGER NOT NULL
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
             );",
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

    /// This device's endpoint key, created on first use.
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
        }
        self.feeds.insert(server, feed);
        self.scan(server)?;
        Ok(())
    }

    /// Scans a feed for new and tampered messages: saves the new ones and
    /// repairs the tampered ones. Returns the new messages and the repair.
    fn scan(&mut self, server: ServerId) -> Result<(Vec<ChatMessage>, Option<Vec<u8>>)> {
        let feed = self
            .feeds
            .get_mut(&server)
            .ok_or(Error::UnknownServer(server))?;
        let scan = feed.scan();
        let repair = feed.repair(&scan.damaged)?;
        let t = feed.tables();
        if !scan.new.is_empty() {
            let tx = self.conn.transaction()?;
            for msg in &scan.new {
                if let Some(bytes) = feed.valid.get(&msg.id.to_string()) {
                    tx.execute(
                        &format!(
                            "INSERT OR IGNORE INTO {} ({}, id, data) VALUES (?1, ?2, ?3)",
                            t.messages, t.id
                        ),
                        params![&server.0[..], &msg.id.0[..], bytes],
                    )?;
                }
            }
            tx.commit()?;
        }
        if repair.is_some() {
            self.persist(server)?;
        }
        Ok((scan.new, repair))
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
        msg.verify()?;
        let feed = self.feed(msg.server)?;
        let before = feed.doc.oplog_vv();
        feed.doc
            .get_map(MESSAGES)
            .insert(&msg.id.to_string(), msg.to_bytes())?;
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
        let (new_messages, repair) = self.scan(server)?;
        let mod_repair = if members_changed {
            self.repair_moderation(server)?
        } else {
            None
        };
        self.persist(server)?;
        Ok(Imported {
            new_messages,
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
}
