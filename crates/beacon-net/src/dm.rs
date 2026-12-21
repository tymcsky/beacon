//! Direct messages: one-to-one conversations between two people who are in
//! a server together, or are friends.
//!
//! A conversation never touches gossip. Its history is a feed like a
//! server's (signed messages in a CRDT doc, see [`beacon_store`]) that only
//! the two people hold, and it moves over a direct, end-to-end encrypted
//! iroh connection between them on [`DM_ALPN`]. iroh authenticates both
//! ends, so each side knows exactly who it is talking to, and nobody else
//! is ever sent a conversation.
//!
//! One sync exchanges everything both sides lack, in one connection:
//!
//! 1. The caller sends its version of the conversation.
//! 2. The other side answers with the history the caller lacks, and its own
//!    version.
//! 3. The caller sends the history the other side lacks.
//! 4. The other side stores it and acknowledges, which is how the caller
//!    knows its messages were delivered.
//!
//! Sending a message runs a sync with the other person. If they are
//! offline the message waits: it goes out when either of them next sees the
//! other online (as a neighbor in any shared server, or when the app
//! starts), and a timer retries every few minutes while anything is
//! undelivered.
//!
//! Only a friend we added (see [`crate::friends`]), someone who is in a
//! server with us (they posted in it, or their newest join record says they
//! are in it), or someone we already have a conversation with, can start
//! one. Everyone else is refused before anything is read.
//!
//! # Message requests
//!
//! A conversation someone else starts is a request until we allow it (see
//! [`Node::is_dm_request`]): its messages arrive and can be read, and we
//! either allow them, which lets the conversation go both ways, or decline,
//! which deletes it and refuses anything more from them. Writing to someone
//! allows their answers, so whoever writes first never has to allow the
//! reply. Friends are allowed from the start. Declining is undone by
//! writing to them.

use std::{sync::Weak, time::Duration};

use anyhow::{Result, anyhow, bail};
use beacon_core::{PublicKey, ServerId};
use beacon_store::Dm;
use iroh::{
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::{Event, Inner, Node};

/// ALPN of the direct message sync protocol.
pub const DM_ALPN: &[u8] = b"beacon/dm/0";
/// Largest version vector we accept.
const MAX_HELLO: usize = 64 * 1024;
/// Largest history we accept in one sync, either way.
const MAX_HISTORY: usize = 64 * 1024 * 1024;
/// How long to try reaching the other person before giving up for now.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one sync may take once connected.
const SYNC_TIMEOUT: Duration = Duration::from_secs(60);
/// How often undelivered messages are retried.
const RETRY_EVERY: Duration = Duration::from_secs(120);
/// Settings that say we allowed, or declined, someone's messages.
const DM_ALLOWED: &str = "dm.allowed";
const DM_BLOCKED: &str = "dm.blocked";
/// Acknowledges that the pushed history was stored.
const ACK: &[u8] = b"ok";

#[derive(Debug, Serialize, Deserialize)]
struct Hello {
    version: Vec<u8>,
    /// The caller's [`beacon_core::DeviceCert`], when it calls from a PC
    /// whose endpoint isn't its account. Older versions don't send it.
    cert: Option<Vec<u8>>,
    /// Set when the caller is another PC of the same account: the other
    /// person in the conversation being synced.
    with: Option<PublicKey>,
}

/// A hello from a version from before multi-device.
#[derive(Debug, Deserialize)]
struct HelloV1 {
    version: Vec<u8>,
}

fn decode_hello(bytes: &[u8]) -> Result<Hello> {
    Ok(match postcard::from_bytes::<Hello>(bytes) {
        Ok(h) => h,
        Err(_) => {
            let old: HelloV1 = postcard::from_bytes(bytes)?;
            Hello {
                version: old.version,
                cert: None,
                with: None,
            }
        }
    })
}

#[derive(Debug, Serialize, Deserialize)]
struct Reply {
    /// History the caller lacks (empty if none).
    history: Vec<u8>,
    /// The answering side's version, so the caller can send what it lacks.
    version: Vec<u8>,
}

async fn write_frame(send: &mut SendStream, bytes: &[u8]) -> Result<()> {
    send.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    send.write_all(bytes).await?;
    Ok(())
}

async fn read_frame(recv: &mut RecvStream, max: usize) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > max {
        bail!("peer sent {len} bytes, more than the {max} allowed");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await?;
    Ok(buf)
}

/// Who a conversation is synced with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum With {
    Them,
    OurPcs,
}

impl Node {
    /// Every open conversation, most recently active first.
    pub fn dms(&self) -> Result<Vec<Dm>> {
        self.store(|s| s.dms())
    }

    /// The conversation `id`, if there is one.
    pub fn dm(&self, id: ServerId) -> Result<Option<Dm>> {
        self.store(|s| s.dm(id))
    }

    /// True when `id` is one of our conversations, not a server.
    pub fn is_dm(&self, id: ServerId) -> bool {
        self.store(|s| Ok(s.is_dm(id))).unwrap_or(false)
    }

    /// Opens (or returns) the conversation with `peer`, who must be in a
    /// server with us or a friend. Opening it allows their messages.
    pub fn open_dm(&self, peer: PublicKey) -> Result<Dm> {
        if peer == self.id() {
            bail!("you can't message yourself");
        }
        let id = beacon_core::dm_id(&self.id(), &peer);
        if let Some(dm) = self.dm(id)? {
            self.allow_dm(&peer)?;
            return Ok(dm);
        }
        if !self.may_message_us(&peer)? {
            bail!("you can only message friends and people who are in a beacon with you");
        }
        self.allow_dm(&peer)?;
        let (dm, _) = self.store(|s| s.open_dm(peer))?;
        // Picks up anything they sent before we opened it on our side.
        self.spawn_dm_sync(dm.id);
        Ok(dm)
    }

    /// True when `id` is a conversation `peer` started that we haven't
    /// allowed yet.
    pub fn is_dm_request(&self, id: ServerId) -> bool {
        match self.dm(id) {
            Ok(Some(dm)) => !self.dm_allowed(&dm.peer),
            _ => false,
        }
    }

    /// True when we take messages from `peer`: they're a friend, we allowed
    /// them, or we wrote to them (on any of our PCs).
    pub fn dm_allowed(&self, peer: &PublicKey) -> bool {
        if self.are_friends(peer) || self.dm_flag(DM_ALLOWED, peer) {
            return true;
        }
        let me = self.id();
        let id = beacon_core::dm_id(&me, peer);
        self.is_dm(id) && self.store(|s| s.last_sent_by(id, &me)).unwrap_or(0) > 0
    }

    /// True when we declined `peer`'s messages and haven't written to them
    /// since.
    pub fn dm_blocked(&self, peer: &PublicKey) -> bool {
        self.dm_flag(DM_BLOCKED, peer)
    }

    /// Allows `peer`'s messages: their request becomes a conversation, and
    /// a decline is undone.
    pub fn allow_dm(&self, peer: &PublicKey) -> Result<()> {
        self.set_dm_flag(DM_BLOCKED, peer, false)?;
        self.set_dm_flag(DM_ALLOWED, peer, true)?;
        let id = beacon_core::dm_id(&self.id(), peer);
        if self.is_dm(id) {
            // Anything they sent while we hadn't answered, both ways.
            self.spawn_dm_sync(id);
        }
        Ok(())
    }

    /// Declines `peer`'s messages: deletes the conversation, and refuses
    /// anything more from them until we write to them.
    pub fn decline_dm(&self, peer: &PublicKey) -> Result<()> {
        self.set_dm_flag(DM_ALLOWED, peer, false)?;
        self.set_dm_flag(DM_BLOCKED, peer, true)?;
        let id = beacon_core::dm_id(&self.id(), peer);
        if self.is_dm(id) {
            self.close_dm(id)?;
        }
        Ok(())
    }

    fn dm_flag(&self, kind: &str, peer: &PublicKey) -> bool {
        self.setting(&format!("{kind}.{peer}"))
            .ok()
            .flatten()
            .is_some_and(|v| v == b"1")
    }

    fn set_dm_flag(&self, kind: &str, peer: &PublicKey, on: bool) -> Result<()> {
        let key = format!("{kind}.{peer}");
        if !on && self.setting(&key)?.is_none() {
            return Ok(());
        }
        self.set_setting(&key, if on { b"1" } else { b"0" })
    }

    /// Deletes a conversation and its history from this device. The other
    /// person keeps their copy, and if they write again it comes back.
    pub fn close_dm(&self, id: ServerId) -> Result<()> {
        self.store(|s| s.remove_dm(id))?;
        self.forget_media(id);
        Ok(())
    }

    /// The name `peer` last went by in anything we have from them.
    pub fn peer_name(&self, peer: &PublicKey) -> String {
        self.store(|s| s.peer_name(peer))
            .ok()
            .flatten()
            .map(|n| beacon_core::display_safe(&n, beacon_core::MAX_NAME_CHARS))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("user-{}", peer.fmt_short()))
    }

    /// Syncs a conversation with its other person in the background. While
    /// one runs, further requests make it run once more afterwards, so a
    /// message sent mid-sync still goes out.
    pub(crate) fn spawn_dm_sync(&self, id: ServerId) {
        // Apart: our other PCs needn't wait for someone who can't be reached.
        self.spawn_dm_sync_with(id, With::Them);
        if self.endpoints_of(&self.id()).is_empty() {
            return;
        }
        self.spawn_dm_sync_with(id, With::OurPcs);
    }

    fn spawn_dm_sync_with(&self, id: ServerId, with: With) {
        let key = (id, with);
        {
            let mut running = self.inner.dm_syncs.lock().unwrap();
            if let Some(again) = running.get_mut(&key) {
                *again = true;
                return;
            }
            running.insert(key, false);
        }
        let node = self.clone();
        self.inner.rt.spawn(async move {
            loop {
                let result = match with {
                    With::Them => node.dm_sync(id).await,
                    With::OurPcs => node.dm_sync_our_pcs(id).await,
                };
                if let Err(err) = result {
                    debug!(dm = %id, "direct message sync failed: {err:#}");
                }
                let mut running = node.inner.dm_syncs.lock().unwrap();
                match running.get_mut(&key) {
                    Some(again) if *again => *again = false,
                    _ => {
                        running.remove(&key);
                        return;
                    }
                }
            }
        });
    }

    /// Called when `peer` shows up online, or was just added as a friend, e.g. as a gossip neighbor: if we
    /// have a conversation with them, catch up both ways.
    pub(crate) fn on_peer_online(&self, peer: PublicKey) {
        if peer == self.id() {
            // Another PC of ours: bring each other up to date on every
            // conversation.
            for dm in self.dms().unwrap_or_default() {
                self.spawn_dm_sync(dm.id);
            }
            return;
        }
        self.ask_again(peer);
        let id = beacon_core::dm_id(&self.id(), &peer);
        if self.is_dm(id) {
            self.spawn_dm_sync(id);
        }
    }

    /// One sync with the other person, on each of their PCs we can reach;
    /// see the module docs. Their PCs don't share direct messages among
    /// themselves, so each one needs its own copy.
    pub(crate) async fn dm_sync(&self, id: ServerId) -> Result<()> {
        let Some(dm) = self.dm(id)? else {
            return Ok(());
        };
        if self.dm_blocked(&dm.peer) {
            bail!("we declined their messages");
        }
        let endpoints = self.endpoints_of(&dm.peer);
        let results =
            n0_future::join_all(endpoints.iter().map(|e| self.dm_sync_with(id, *e, None))).await;
        let mut sent_upto = None;
        let mut last_err = None;
        for r in results {
            match r {
                Ok(upto) => sent_upto = sent_upto.max(Some(upto)),
                Err(e) => last_err = Some(e),
            }
        }
        let Some(sent_upto) = sent_upto else {
            return Err(last_err.unwrap_or_else(|| anyhow!("they are not reachable right now")));
        };
        if sent_upto > dm.delivered_ms {
            self.store(|s| s.set_dm_delivered(id, sent_upto))?;
            let _ = self.inner.events.send(Event::DmDelivered { dm: id });
        }
        Ok(())
    }

    /// One sync with each of our own other PCs, so a conversation shows up on
    /// every PC we use. They don't count towards "delivered".
    async fn dm_sync_our_pcs(&self, id: ServerId) -> Result<()> {
        let Some(dm) = self.dm(id)? else {
            return Ok(());
        };
        let mine = self.endpoints_of(&self.id());
        let syncs = mine
            .iter()
            .map(|e| self.dm_sync_with(id, *e, Some(dm.peer)));
        for r in n0_future::join_all(syncs).await {
            if let Err(err) = r {
                debug!(dm = %id, "sync with our other PC failed: {err:#}");
            }
        }
        Ok(())
    }

    /// One sync with one of the other person's PCs. Returns the time of our
    /// newest message it now has.
    /// `with` is set when `endpoint` is another PC of ours.
    async fn dm_sync_with(
        &self,
        id: ServerId,
        endpoint: iroh::EndpointId,
        with: Option<PublicKey>,
    ) -> Result<u64> {
        let me = self.id();
        let conn = tokio::time::timeout(
            CONNECT_TIMEOUT,
            self.inner.endpoint.connect(endpoint, DM_ALPN),
        )
        .await
        .map_err(|_| anyhow!("they are not reachable right now"))??;
        let result = tokio::time::timeout(SYNC_TIMEOUT, async {
            let (mut send, mut recv) = conn.open_bi().await?;
            let hello = Hello {
                version: self.store(|s| s.version(id))?,
                cert: self.my_cert(),
                with,
            };
            write_frame(&mut send, &postcard::to_stdvec(&hello)?).await?;
            let reply: Reply = postcard::from_bytes(&read_frame(&mut recv, MAX_HISTORY).await?)?;
            // A sync that began before a decline takes nothing after it.
            if with.is_none() && !self.dm(id)?.is_some_and(|d| !self.dm_blocked(&d.peer)) {
                bail!("we declined their messages");
            }
            if !reply.history.is_empty() {
                self.import_dm(id, &reply.history)?;
            }
            // Everything we wrote up to now goes out in this push.
            let sent_upto = self.store(|s| s.last_sent_by(id, &me))?;
            let push = self.store(|s| s.export_since(id, &reply.version))?;
            write_frame(&mut send, &push).await?;
            send.finish()?;
            let ack = read_frame(&mut recv, 16).await?;
            if ack != ACK {
                bail!("they did not take the messages");
            }
            anyhow::Ok(sent_upto)
        })
        .await
        .map_err(|_| anyhow!("sync timed out"));
        conn.close(0u32.into(), b"done");
        result?
    }

    /// Imports history of a conversation and announces new messages.
    fn import_dm(&self, id: ServerId, bytes: &[u8]) -> Result<()> {
        // A repair, if any, is in our doc now and goes out with the next
        // push; only two people share it, so there is no one else to tell.
        let imported = self.store(|s| s.import(id, bytes))?;
        for msg in &imported.new_messages {
            let _ = self.inner.events.send(Event::Message(msg.clone()));
        }
        self.announce_imported(id, &imported);
        Ok(())
    }

    /// Answers a sync: the other half of [`Node::dm_sync`].
    async fn answer_dm(&self, conn: &Connection) -> Result<()> {
        let (mut send, mut recv) = conn.accept_bi().await?;
        let hello = decode_hello(&read_frame(&mut recv, MAX_HELLO).await?)?;
        // Who it is: their endpoint, or the account its certificate names.
        let caller = self.account_of_conn(conn, hello.cert.as_deref());
        let me = self.id();
        // Another PC of ours syncs our conversation with `with`; anyone else
        // syncs their conversation with us.
        let peer = match hello.with {
            Some(with) if caller == me && with != me => with,
            Some(_) if caller == me => bail!("not a conversation"),
            _ => caller,
        };
        let own_pc = caller == me;
        let id = beacon_core::dm_id(&me, &peer);
        let existed = self.is_dm(id);
        if !own_pc && self.dm_blocked(&peer) {
            bail!("we declined their messages");
        }
        if !existed && !own_pc && !self.may_message_us(&peer)? {
            bail!("not a friend or in a server with us");
        }
        let reply = if existed {
            Reply {
                history: self.store(|s| s.export_since(id, &hello.version))?,
                version: self.store(|s| s.version(id))?,
            }
        } else {
            // Nothing here yet: don't open a conversation until they say
            // something in it.
            Reply {
                history: Vec::new(),
                version: beacon_store::Store::empty_version(),
            }
        };
        write_frame(&mut send, &postcard::to_stdvec(&reply)?).await?;
        let push = read_frame(&mut recv, MAX_HISTORY).await?;
        if !push.is_empty() {
            if !existed {
                self.store(|s| s.open_dm(peer))?;
            }
            let imported = self.import_dm(id, &push);
            if !existed && self.store(|s| s.messages(id, 1))?.is_empty() {
                // Nothing valid came: don't keep an empty conversation.
                self.store(|s| s.remove_dm(id))?;
            } else if !existed {
                info!(peer = %peer.fmt_short(), "new direct message conversation");
            }
            imported?;
        }
        write_frame(&mut send, ACK).await?;
        send.finish()?;
        // Wait for them to read the acknowledgement and hang up.
        let _ = tokio::time::timeout(Duration::from_secs(10), conn.closed()).await;
        Ok(())
    }
}

/// Retries undelivered direct messages now and then. Each try costs a
/// connection attempt, so only conversations with something waiting are
/// tried.
pub(crate) async fn retry_loop(inner: Weak<Inner>) {
    let mut every = tokio::time::interval(RETRY_EVERY);
    every.tick().await;
    loop {
        every.tick().await;
        let Some(inner) = inner.upgrade() else { return };
        let node = inner.node();
        drop(inner);
        let me = node.id();
        for dm in node.dms().unwrap_or_default() {
            let last = node.store(|s| s.last_sent_by(dm.id, &me)).unwrap_or(0);
            if last > dm.delivered_ms {
                node.spawn_dm_sync(dm.id);
            }
        }
    }
}

/// Serves direct message syncs.
#[derive(Debug, Clone)]
pub(crate) struct DmHandler(pub(crate) Weak<Inner>);

impl ProtocolHandler for DmHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(());
        };
        let node = inner.node();
        drop(inner);
        let peer = conn.remote_id();
        let result = tokio::time::timeout(SYNC_TIMEOUT, node.answer_dm(&conn)).await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                debug!(peer = %peer.fmt_short(), "refusing direct message sync: {err:#}");
                conn.close(1u32.into(), b"refused");
            }
            Err(_) => conn.close(2u32.into(), b"timed out"),
        }
        Ok(())
    }
}
