//! Who is in each server's call, from signed announcements on its gossip
//! topic.

use beacon_core::{SecretKey, Signature};

use super::*;

/// How often a caller re-announces that it is in a call.
const PRESENCE_EVERY: Duration = Duration::from_secs(15);
/// How long an announcement counts without being repeated.
const PRESENCE_TTL: Duration = Duration::from_secs(40);
/// Announcements this far from our clock are ignored (replays).
const PRESENCE_MAX_SKEW_MS: u64 = 120_000;
/// Most people shown in one server's call.
const MAX_PRESENCE: usize = 64;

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

/// A signed presence announcement and the topic it goes out on.
pub(super) struct Announcement {
    server: ServerId,
    sender: GossipSender,
    wire: Bytes,
}

impl Announcement {
    pub(super) async fn send(self) {
        if let Err(err) = self.sender.broadcast(self.wire).await {
            debug!(server = %self.server, "presence broadcast failed: {err}");
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PresenceEntry {
    name: String,
    at_ms: u64,
    seen: Instant,
    pub(super) since: Instant,
}

impl Node {
    /// Who is in `server`'s call, us included: everyone who announced it,
    /// and, while we are in it, everyone connected to us in it. We are
    /// listed too when we are in it on another of our devices.
    pub fn call_presence(&self, server: ServerId) -> Vec<CallPeer> {
        let mut peers = self.present_peers(server);
        let Some(call) = self.call().filter(|c| c.server() == server) else {
            return peers;
        };
        peers.retain(|p| p.id != self.id());
        // A call link is only accepted from someone in this same call, so it
        // counts even when their announcements stop reaching us. Otherwise
        // the call shows them while the list of who's in it doesn't.
        for peer in call.0.linked_peers() {
            if !peers.iter().any(|p| p.id == peer.id) {
                peers.push(peer);
            }
        }
        peers.insert(
            0,
            CallPeer {
                id: self.id(),
                name: self.display_name().unwrap_or_default(),
            },
        );
        peers
    }

    pub(super) fn present_peers(&self, server: ServerId) -> Vec<CallPeer> {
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

    /// Everyone else announced in `server`'s call, and since when.
    pub(super) fn friends_present(&self, server: ServerId) -> Vec<(PublicKey, Instant)> {
        let me = self.id();
        let presence = self.inner.presence.lock().unwrap();
        presence
            .get(&server)
            .into_iter()
            .flatten()
            .filter(|(id, _)| **id != me)
            .map(|(id, e)| (*id, e.since))
            .collect()
    }

    pub(super) fn emit_presence(&self, server: ServerId) {
        let peers = self.call_presence(server);
        let _ = self
            .inner
            .events
            .send(Event::Call(CallEvent::Presence { server, peers }));
    }

    /// Broadcasts our presence in `server`'s call.
    pub(crate) async fn announce(&self, server: ServerId, in_call: bool) {
        if let Some(announcement) = self.presence_announcement(server, in_call) {
            announcement.send().await;
        }
    }

    /// Signs our presence in `server`'s call now, ready to send on its
    /// topic. `None` when we have no topic for it.
    ///
    /// Signing and taking the topic happen here, not when it is sent: a
    /// goodbye sent later could find the topic already gone (we left the
    /// server) or carry a newer time than a join made meanwhile.
    pub(super) fn presence_announcement(
        &self,
        server: ServerId,
        in_call: bool,
    ) -> Option<Announcement> {
        let sender = self
            .inner
            .topics
            .lock()
            .unwrap()
            .get(&server)
            .map(|t| t.sender.clone())?;
        let name = self.display_name().unwrap_or_default();
        let presence = Presence::new(&self.inner.account, server, in_call, &name);
        let wire = postcard::to_stdvec(&Wire::Presence(presence)).ok()?;
        Some(Announcement {
            server,
            sender,
            wire: Bytes::from(wire),
        })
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
        if p.server != server || !p.verify() {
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
        if p.peer == self.id() {
            // Another of our devices left the call: we're still in it here.
            if !p.in_call && self.call().is_some_and(|c| c.server() == server) {
                let node = self.clone();
                self.inner
                    .rt
                    .spawn(async move { node.announce(server, true).await });
            }
            return;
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

impl CallState {
    /// Everyone we have a call link to, longest connected first.
    fn linked_peers(&self) -> Vec<CallPeer> {
        let mut links: Vec<_> = self
            .links
            .lock()
            .unwrap()
            .values()
            .map(|l| {
                let name = l.shared.name.lock().unwrap().clone();
                (
                    l.shared.up_since,
                    CallPeer {
                        id: l.shared.id,
                        name,
                    },
                )
            })
            .collect();
        links.sort_by_key(|(since, _)| *since);
        links.into_iter().map(|(_, p)| p).collect()
    }

    /// Tells the app who is in the call, after a link came up or went down.
    pub(super) fn links_changed(&self) {
        self.decoders_changed();
        if let Some(inner) = self.inner.upgrade() {
            inner.node().emit_presence(self.server);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_signature() {
        let key = SecretKey::generate();
        let p = Presence::new(&key, ServerId::random(), true, "tyler");
        assert!(p.verify());
        let mut bad = p.clone();
        bad.in_call = false;
        assert!(!bad.verify());
    }
}
