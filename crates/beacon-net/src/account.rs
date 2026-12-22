//! Keeping an account's own devices in step.
//!
//! Your devices share more than your key: which servers you're in, your
//! name, whose messages you allowed, how far you've read, settings, and
//! which device is in a call. Each is an entry in the store (see
//! [`beacon_store::AccountEntry`]), and the newest one wins.
//!
//! What each entry means, and what happens when another device changes it,
//! is here; how devices swap them is in [`sync`], and removing a device in
//! [`removal`].

use beacon_store::AccountEntry;

use super::*;

mod removal;
mod sync;
pub use removal::OurDevice;
use removal::Taken;
pub(crate) use removal::open_store;
pub use sync::ACCOUNT_ALPN;
use sync::State;
pub(crate) use sync::{AccountHandler, AccountSync};

/// How long reading marks wait to be sent, so reading along in a busy chat
/// isn't a connection per message.
const READ_DELAY: Duration = Duration::from_secs(2);

/// Most peers taken in for one server.
const MAX_PEERS_TAKEN: usize = 32;

const NAME: &str = "name";
const SERVER: &str = "server.";
const READ: &str = "read.";
const DM_CLOSED: &str = "dm.closed.";
const DM_CHOICES: &str = "dm.";
const CALL: &str = "call";
/// Entries that belong to the app, not to this crate.
const APP: &str = "app.";

/// Where the account stands with a server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum ServerEntry {
    In(Server),
    /// Left from one of the account's devices.
    Left,
    /// Deleted by its owner, or the account was kicked or banned.
    Gone,
}

/// How far a feed was read, and on which device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ReadMark {
    /// Send time of the newest message read.
    upto_ms: u64,
    device: PublicKey,
}

/// The device the account last joined a call on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct CallEntry {
    server: ServerId,
    device: PublicKey,
}

/// Decodes an entry's value; `None` if it is damaged or from a version that
/// changed it.
fn decode<T: serde::de::DeserializeOwned>(value: &[u8]) -> Option<T> {
    postcard::from_bytes(value).ok()
}

fn encode<T: Serialize>(value: &T) -> Vec<u8> {
    postcard::to_stdvec(value).expect("postcard encoding to a Vec cannot fail")
}

// ---- what the account shares ----

impl Node {
    fn account_entry<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        let entry = self.store(|s| s.account_entry(key)).ok().flatten()?;
        decode(&entry.value)
    }

    fn set_account_entry(&self, key: &str, value: &[u8]) -> Result<()> {
        self.store(|s| s.set_account_entry(key, value))?;
        self.account_changed(Duration::ZERO);
        Ok(())
    }

    /// An app setting shared by all the account's devices.
    pub fn account_setting(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let entry = self.store(|s| s.account_entry(&format!("{APP}{key}")))?;
        Ok(entry.map(|e| e.value))
    }

    /// Sets an app setting on all the account's devices. The others hear of
    /// it in [`Event::AccountSetting`].
    pub fn set_account_setting(&self, key: &str, value: &[u8]) -> Result<()> {
        self.set_account_entry(&format!("{APP}{key}"), value)
    }

    /// Shares a setting this device had before settings were shared, unless
    /// the account has one already.
    pub fn seed_account_setting(&self, key: &str, value: &[u8]) -> Result<()> {
        self.store(|s| s.seed_account_entry(&format!("{APP}{key}"), value))
    }

    pub(crate) fn share_name(&self, name: &str) -> Result<()> {
        self.set_account_entry(NAME, name.as_bytes())
    }

    /// Notes that the account joined or made `server`.
    pub(crate) fn share_joined(&self, server: &Server) -> Result<()> {
        let entry = encode(&ServerEntry::In(server.clone()));
        self.set_account_entry(&format!("{SERVER}{}", server.id), &entry)
    }

    /// Notes that the account left `server`.
    pub(crate) fn share_left(&self, server: ServerId) {
        self.share_out_of(server, &ServerEntry::Left);
    }

    /// Notes that `server` was deleted, or the account removed from it.
    pub(crate) fn share_gone(&self, server: ServerId) {
        self.share_out_of(server, &ServerEntry::Gone);
    }

    fn share_out_of(&self, server: ServerId, entry: &ServerEntry) {
        let key = format!("{SERVER}{server}");
        if let Err(err) = self.set_account_entry(&key, &encode(entry)) {
            warn!(%server, "could not tell our other devices: {err:#}");
        }
    }

    /// A choice about someone's messages, e.g. that we allowed them.
    pub(crate) fn dm_choice(&self, kind: &str, peer: &PublicKey) -> bool {
        self.store(|s| s.account_entry(&format!("{kind}.{peer}")))
            .ok()
            .flatten()
            .is_some_and(|e| e.value == b"1")
    }

    pub(crate) fn set_dm_choice(&self, kind: &str, peer: &PublicKey, on: bool) -> Result<()> {
        if self.dm_choice(kind, peer) == on {
            return Ok(());
        }
        self.set_account_entry(&format!("{kind}.{peer}"), if on { b"1" } else { b"0" })
    }

    /// Notes that the conversation with `peer` was deleted, up to its
    /// newest message then. `None` once we open it again.
    pub(crate) fn share_dm_closed(&self, peer: &PublicKey, upto_ms: Option<u64>) -> Result<()> {
        let key = format!("{DM_CLOSED}{peer}");
        if upto_ms.is_none() && self.dm_closed_upto(peer).is_none() {
            return Ok(());
        }
        self.set_account_entry(&key, &encode(&upto_ms))
    }

    /// The newest message of a conversation with `peer` that we deleted.
    fn dm_closed_upto(&self, peer: &PublicKey) -> Option<u64> {
        self.account_entry::<Option<u64>>(&format!("{DM_CLOSED}{peer}"))?
    }

    /// Whether all there is of a conversation was deleted, here or on
    /// another device: nothing new was said since.
    pub(crate) fn is_dm_closed(&self, dm: &Dm) -> bool {
        self.dm_closed_upto(&dm.peer)
            .is_some_and(|upto| dm.last_ms <= upto)
    }

    /// Notes that everything in a server's or conversation's feed was read.
    pub fn mark_read(&self, feed: ServerId) -> Result<()> {
        let newest = self.store(|s| s.messages(feed, 1))?;
        let Some(upto_ms) = newest.last().map(|m| m.sent_at_ms) else {
            return Ok(());
        };
        let key = format!("{READ}{feed}");
        if self
            .account_entry::<ReadMark>(&key)
            .is_some_and(|m| m.upto_ms >= upto_ms)
        {
            return Ok(());
        }
        let mark = ReadMark {
            upto_ms,
            device: self.endpoint_id(),
        };
        self.store(|s| s.set_account_entry(&key, &encode(&mark)))?;
        self.account_changed(READ_DELAY);
        Ok(())
    }

    /// How far another device of ours read a feed: the send time of the
    /// newest message read there. `None` when this device read last, so what
    /// reaches us late still counts as unread.
    pub fn read_elsewhere(&self, feed: ServerId) -> Option<u64> {
        self.account_entry::<ReadMark>(&format!("{READ}{feed}"))
            .filter(|m| m.device != self.endpoint_id())
            .map(|m| m.upto_ms)
    }

    /// Notes that this device joined a call, which ends it on the others.
    pub(crate) fn share_call(&self, server: ServerId) -> Result<()> {
        let call = CallEntry {
            server,
            device: self.endpoint_id(),
        };
        self.set_account_entry(CALL, &encode(&call))
    }

    /// Makes entries of what this device had before there were any, and of
    /// servers a backup brought back.
    pub(crate) fn seed_account(&self) -> Result<()> {
        if let Some(name) = self.store(|s| s.display_name())? {
            self.store(|s| s.seed_account_entry(NAME, name.as_bytes()))?;
        }
        for server in self.servers()? {
            let key = format!("{SERVER}{}", server.id);
            let entry = encode(&ServerEntry::In(server));
            match self.account_entry::<ServerEntry>(&key) {
                Some(ServerEntry::Left | ServerEntry::Gone) => {
                    self.store(|s| s.set_account_entry(&key, &entry))?;
                }
                _ => self.store(|s| s.seed_account_entry(&key, &entry))?,
            }
        }
        Ok(())
    }
}

// ---- taking in changes ----

impl Node {
    /// Keeps what is newer in another device's state and acts on it.
    async fn take_state(&self, from: EndpointId, state: State) -> Result<Taken> {
        let taken = self.check_removal(&from, &state)?;
        if taken != Taken::Merged {
            return Ok(taken);
        }
        self.note_device_seen(&from);
        for cert in &state.devices {
            self.on_device(cert);
        }
        let changed = self.store(|s| s.merge_account_entries(state.entries))?;
        if changed.is_empty() {
            return Ok(Taken::Merged);
        }
        debug!(from = %from.fmt_short(), count = changed.len(), "account changed on another device");
        let mut listed = false;
        for entry in &changed {
            match self.apply(entry, &state.peers).await {
                Ok(shown) => listed |= shown,
                Err(err) => warn!(key = %entry.key, "could not apply a change: {err:#}"),
            }
        }
        if listed {
            let _ = self.inner.events.send(Event::AccountChanged);
        }
        // Pass it on to any third device that only one of us can reach, and
        // tell a removed one, which may be easier to reach from here.
        let removed = changed.iter().any(|e| removal::is_removal(&e.key));
        if removed || self.endpoints_of(&self.id()).len() > 1 {
            self.account_changed(Duration::ZERO);
        }
        Ok(Taken::Merged)
    }

    /// Acts on one changed entry. Returns whether it changed our name,
    /// servers, conversations or devices.
    async fn apply(
        &self,
        entry: &AccountEntry,
        peers: &[(ServerId, Vec<PublicKey>)],
    ) -> Result<bool> {
        let events = &self.inner.events;
        if entry.key == NAME {
            let name = String::from_utf8(entry.value.clone())?;
            self.store(|s| s.set_display_name(&name))?;
            return Ok(true);
        }
        if entry.key == CALL {
            self.on_call_elsewhere(&entry.value);
            return Ok(false);
        }
        if let Some(server) = entry.key.strip_prefix(SERVER) {
            return self
                .apply_server(server.parse()?, entry, peers)
                .await
                .map(|()| true);
        }
        if let Some(feed) = entry.key.strip_prefix(READ) {
            let feed = feed.parse()?;
            let _ = events.send(Event::ReadElsewhere { feed });
            return Ok(false);
        }
        if let Some(key) = entry.key.strip_prefix(APP) {
            let _ = events.send(Event::AccountSetting { key: key.into() });
            return Ok(false);
        }
        if let Some(peer) = entry.key.strip_prefix(DM_CLOSED) {
            let id = beacon_core::dm_id(&self.id(), &peer.parse()?);
            if self.dm(id)?.is_some_and(|dm| self.is_dm_closed(&dm)) {
                self.forget_dm(id)?;
            }
            return Ok(true);
        }
        // Anything else is from a newer version: kept, but not understood.
        Ok(entry.key.starts_with(DM_CHOICES) || removal::is_device_entry(&entry.key))
    }

    async fn apply_server(
        &self,
        id: ServerId,
        entry: &AccountEntry,
        peers: &[(ServerId, Vec<PublicKey>)],
    ) -> Result<()> {
        let here = self.servers()?.iter().any(|s| s.id == id);
        match decode::<ServerEntry>(&entry.value).context("unknown server entry")? {
            ServerEntry::In(server) => {
                if here || server.id != id || self.store(|s| s.is_deleted(id))? {
                    return Ok(());
                }
                let peers: Vec<_> = peers
                    .iter()
                    .filter(|(server, _)| *server == id)
                    .flat_map(|(_, peers)| peers.iter().copied())
                    .filter(|p| *p != self.endpoint_id())
                    .take(MAX_PEERS_TAKEN)
                    .collect();
                self.enter_server(&server, peers).await?;
            }
            ServerEntry::Left if here => {
                // Not knowing, we may have said since that we're still in it.
                let me = self.id();
                let said_since = self
                    .members(id)?
                    .iter()
                    .any(|m| m.member == me && m.joined && m.at_ms > entry.at_ms);
                if said_since {
                    self.record_membership(id, false).await?;
                }
                self.exit_server(id)?;
            }
            ServerEntry::Gone if here => self.exit_server(id)?,
            ServerEntry::Left | ServerEntry::Gone => {}
        }
        Ok(())
    }

    /// Another device joined a call after us: the call is there now.
    fn on_call_elsewhere(&self, value: &[u8]) {
        let Some(entry) = decode::<CallEntry>(value) else {
            return;
        };
        if entry.device != self.endpoint_id() {
            self.move_call_away();
        }
    }
}
