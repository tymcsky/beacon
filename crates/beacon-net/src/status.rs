//! Online status: who in a server is online, idle or busy, and what game
//! they are playing.
//!
//! Each peer signs a [`Status`] per server and sends it on the server's
//! gossip topic when it changes, again every [`STATUS_EVERY`], and when a
//! new neighbor appears. Peers forget a status that isn't repeated within
//! [`STATUS_TTL`], so someone who crashes or loses their connection shows
//! as offline a couple of minutes later; someone who quits or goes
//! invisible sends [`Availability::Offline`] and disappears at once.
//!
//! Someone on several devices has one status. Friends keep the newest they
//! heard, so the devices listen to each other: one with less to say (idle,
//! while a game runs on another) stays quiet, and when one quits, those
//! still on speak up.
//!
//! A status is ~150 bytes, so this costs each server one small broadcast
//! per person per minute. Someone invisible sends nothing at all.

use std::{collections::HashMap, sync::Weak, time::Instant};

use beacon_core::{Availability, Game, MAX_GAME_CHARS, Status};

use super::*;

/// How often our status is repeated while nothing changes.
pub const STATUS_EVERY: Duration = Duration::from_secs(60);
/// How long a status counts without being repeated.
pub const STATUS_TTL: Duration = Duration::from_secs(150);
/// A status this far from our clock is refused, so an old one can't be
/// replayed to bring someone back online.
const MAX_SKEW_MS: u64 = 5 * 60 * 1000;
/// Most people whose status we track per server. Keys cost nothing to make,
/// so don't let one peer fill memory with made-up people.
const MAX_TRACKED: usize = 512;
/// Most changes one person's status can make per [`CHANGE_WINDOW`]; more
/// are dropped (except going offline), so nobody can flood the UI by
/// flipping their status.
const MAX_CHANGES: u32 = 12;
const CHANGE_WINDOW: Duration = Duration::from_secs(60);
/// How often expired statuses are swept and our status repeated.
const TICK: Duration = Duration::from_secs(10);

/// Someone's current status, for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerStatus {
    pub availability: Availability,
    /// The game they're playing, with a display-safe name.
    pub game: Option<Game>,
}

/// What we tell others about ourselves. `None` availability means
/// invisible: we send nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Mine {
    availability: Option<Availability>,
    game: Option<Game>,
}

impl Mine {
    /// How much this says about us: the device that says the most speaks
    /// for the account.
    fn weight(&self) -> (u8, bool, u64) {
        let availability = match self.availability {
            None | Some(Availability::Offline) => 0,
            Some(Availability::Idle) => 1,
            Some(Availability::Online) => 2,
            Some(Availability::DoNotDisturb) => 3,
        };
        let since = self.game.as_ref().map_or(0, |g| g.since_ms);
        (availability, self.game.is_some(), since)
    }
}

/// What another of our devices last said in a server.
struct Ours {
    said: Mine,
    at_ms: u64,
    seen: Instant,
}

struct Entry {
    status: PeerStatus,
    at_ms: u64,
    seen: Instant,
    changes: u32,
    window: Instant,
}

#[derive(Default)]
pub(crate) struct Statuses {
    mine: Mutex<Mine>,
    peers: Mutex<HashMap<ServerId, HashMap<PublicKey, Entry>>>,
    ours: Mutex<HashMap<ServerId, Ours>>,
    task: Mutex<Option<AbortOnDropHandle<()>>>,
}

impl Statuses {
    pub(crate) fn start(&self, inner: Weak<Inner>) {
        let task = tokio::spawn(status_loop(inner));
        *self.task.lock().unwrap() = Some(AbortOnDropHandle::new(task));
    }

    pub(crate) fn stop(&self) {
        self.task.lock().unwrap().take();
    }
}

impl Node {
    /// Sets what others see: `None` to be invisible (they see us as
    /// offline), else our availability and the game we're playing. Sent to
    /// every server if it changed.
    pub async fn set_status(&self, availability: Option<Availability>, game: Option<Game>) {
        let availability = availability.filter(|a| *a != Availability::Offline);
        let game = game.and_then(|g| {
            let name = beacon_core::display_safe(&g.name, MAX_GAME_CHARS);
            (!name.is_empty()).then_some(Game { name, ..g })
        });
        let new = Mine { availability, game };
        let old = std::mem::replace(&mut *self.inner.statuses.mine.lock().unwrap(), new.clone());
        if old == new {
            return;
        }
        // Going invisible: say so once, so friends don't wait for a timeout.
        if new.availability.is_none() && old.availability.is_none() {
            return;
        }
        for server in self.servers().unwrap_or_default() {
            self.announce_status(server.id).await;
        }
    }

    /// Everyone in `server` whose status we know, us excluded.
    pub fn statuses(&self, server: ServerId) -> Vec<(PublicKey, PeerStatus)> {
        self.inner
            .statuses
            .peers
            .lock()
            .unwrap()
            .get(&server)
            .map(|m| m.iter().map(|(k, e)| (*k, e.status.clone())).collect())
            .unwrap_or_default()
    }

    /// Sends our status on `server`'s topic: our current one, or offline
    /// when we are invisible.
    pub(crate) async fn announce_status(&self, server: ServerId) {
        let mine = self.inner.statuses.mine.lock().unwrap().clone();
        let availability = mine.availability.unwrap_or(Availability::Offline);
        let game = mine.game.filter(|_| availability != Availability::Offline);
        self.broadcast_status(server, availability, game).await;
    }

    /// Repeats our status on `server`'s topic, unless another of our devices
    /// has more to say and is saying it.
    async fn repeat_status(&self, server: ServerId) {
        let mine = self.inner.statuses.mine.lock().unwrap().clone();
        let outdone = self
            .said_elsewhere(server)
            .is_some_and(|said| said.weight() > mine.weight());
        if mine.availability.is_some() && !outdone {
            self.announce_status(server).await;
        }
    }

    /// Another of our devices left `server`'s topic, maybe without a word:
    /// stop leaving our status to it.
    pub(crate) fn on_own_device_down(&self, server: ServerId) {
        if let Some(o) = self.inner.statuses.ours.lock().unwrap().get_mut(&server) {
            o.said = Mine::default();
        }
        self.on_status_neighbor_up(server);
    }

    /// What another of our devices says in `server`, if it is still on.
    fn said_elsewhere(&self, server: ServerId) -> Option<Mine> {
        let ours = self.inner.statuses.ours.lock().unwrap();
        ours.get(&server)
            .filter(|o| o.said.availability.is_some() && o.seen.elapsed() < STATUS_TTL)
            .map(|o| o.said.clone())
    }

    /// Hears another of our devices, and corrects it if we have more to
    /// say: it may have gone offline while we're still here.
    fn on_own_status(&self, server: ServerId, status: Status) {
        let said = Mine {
            availability: Some(status.availability).filter(|a| *a != Availability::Offline),
            game: status.game,
        };
        let mine = self.inner.statuses.mine.lock().unwrap().clone();
        let more = mine.weight() > said.weight();
        {
            let mut ours = self.inner.statuses.ours.lock().unwrap();
            if ours.get(&server).is_some_and(|o| o.at_ms >= status.at_ms) {
                return;
            }
            let heard = Ours {
                said,
                at_ms: status.at_ms,
                seen: Instant::now(),
            };
            ours.insert(server, heard);
        }
        if more {
            let node = self.clone();
            self.inner
                .rt
                .spawn(async move { node.announce_status(server).await });
        }
    }

    async fn broadcast_status(
        &self,
        server: ServerId,
        availability: Availability,
        game: Option<Game>,
    ) {
        let sender = self
            .inner
            .topics
            .lock()
            .unwrap()
            .get(&server)
            .map(|t| t.sender.clone());
        let Some(sender) = sender else { return };
        let key = &self.inner.account;
        // Newer than what our other devices said, even if their clock is
        // ahead, or friends would keep theirs.
        let last = {
            let ours = self.inner.statuses.ours.lock().unwrap();
            ours.get(&server).map_or(0, |o| o.at_ms + 1)
        };
        let at = beacon_core::now_ms().max(last);
        let Ok(status) = Status::new(key, server, availability, game, at) else {
            return;
        };
        let Ok(wire) = postcard::to_stdvec(&Wire::Status(status.to_bytes())) else {
            return;
        };
        if let Err(err) = sender.broadcast(Bytes::from(wire)).await {
            debug!(%server, "status broadcast failed: {err}");
        }
    }

    /// Tells every server we're gone, e.g. when quitting. Skipped when
    /// invisible, since we never said we were here.
    pub(crate) async fn announce_offline(&self) {
        if self
            .inner
            .statuses
            .mine
            .lock()
            .unwrap()
            .availability
            .is_none()
        {
            return;
        }
        for server in self.servers().unwrap_or_default() {
            // Another of our devices that is still on hears this and speaks up.
            self.broadcast_status(server.id, Availability::Offline, None)
                .await;
        }
    }

    /// A new neighbor in `server`: tell it our status now rather than at
    /// the next repeat.
    pub(crate) fn on_status_neighbor_up(&self, server: ServerId) {
        if self
            .inner
            .statuses
            .mine
            .lock()
            .unwrap()
            .availability
            .is_none()
        {
            return;
        }
        let node = self.clone();
        self.inner
            .rt
            .spawn(async move { node.repeat_status(server).await });
    }

    /// Takes in a status heard on `server`'s topic.
    pub(crate) fn on_status(&self, server: ServerId, bytes: &[u8]) {
        let status = match Status::from_bytes(bytes) {
            Ok(s) if s.server == server => s,
            _ => {
                debug!(%server, "ignoring invalid status");
                return;
            }
        };
        if beacon_core::now_ms().abs_diff(status.at_ms) > MAX_SKEW_MS {
            return;
        }
        if status.peer == self.id() {
            return self.on_own_status(server, status);
        }
        let peer = status.peer;
        let new = PeerStatus {
            availability: status.availability,
            game: status.game.map(|g| Game {
                name: beacon_core::display_safe(&g.name, MAX_GAME_CHARS),
                since_ms: g.since_ms,
            }),
        };
        let changed = {
            let mut all = self.inner.statuses.peers.lock().unwrap();
            let map = all.entry(server).or_default();
            let full = map.len() >= MAX_TRACKED;
            match map.get_mut(&peer) {
                Some(e) if e.at_ms >= status.at_ms => return,
                Some(_) if new.availability == Availability::Offline => {
                    map.remove(&peer);
                    Some(None)
                }
                Some(e) => {
                    let changed = e.status != new;
                    if changed {
                        if e.window.elapsed() >= CHANGE_WINDOW {
                            e.window = Instant::now();
                            e.changes = 0;
                        }
                        if e.changes >= MAX_CHANGES {
                            return;
                        }
                        e.changes += 1;
                    }
                    e.at_ms = status.at_ms;
                    e.seen = Instant::now();
                    e.status = new.clone();
                    changed.then_some(Some(new))
                }
                None if new.availability == Availability::Offline => None,
                None if full => return,
                None => {
                    map.insert(
                        peer,
                        Entry {
                            status: new.clone(),
                            at_ms: status.at_ms,
                            seen: Instant::now(),
                            changes: 0,
                            window: Instant::now(),
                        },
                    );
                    Some(Some(new))
                }
            }
        };
        if let Some(status) = changed {
            let _ = self.inner.events.send(Event::Status {
                server,
                peer,
                status,
            });
        }
    }

    /// Forgets statuses that weren't repeated in time.
    fn expire_statuses(&self) {
        let mut gone = vec![];
        {
            let mut all = self.inner.statuses.peers.lock().unwrap();
            for (server, map) in all.iter_mut() {
                map.retain(|peer, e| {
                    let keep = e.seen.elapsed() < STATUS_TTL;
                    if !keep {
                        gone.push((*server, *peer));
                    }
                    keep
                });
            }
            all.retain(|_, m| !m.is_empty());
        }
        for (server, peer) in gone {
            let _ = self.inner.events.send(Event::Status {
                server,
                peer,
                status: None,
            });
        }
    }

    /// Drops what we know of a server's statuses, when leaving it.
    pub(crate) fn forget_statuses(&self, server: ServerId) {
        self.inner.statuses.peers.lock().unwrap().remove(&server);
        self.inner.statuses.ours.lock().unwrap().remove(&server);
    }
}

async fn status_loop(inner: Weak<Inner>) {
    let mut tick = tokio::time::interval(TICK);
    let mut last_announce = Instant::now();
    loop {
        tick.tick().await;
        let Some(inner) = inner.upgrade() else { return };
        let node = inner.node();
        drop(inner);
        node.expire_statuses();
        if last_announce.elapsed() >= STATUS_EVERY {
            last_announce = Instant::now();
            for server in node.servers().unwrap_or_default() {
                node.repeat_status(server.id).await;
            }
        }
    }
}
