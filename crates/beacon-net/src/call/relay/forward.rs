//! Forwarding friends' screenshares, as their hub: each frame goes on to
//! the watchers the sharer named, paced per watcher, and what each link
//! takes goes back to the sharer.

use std::collections::HashSet;

use super::*;

pub(super) struct Forward {
    origin: Arc<LinkShared>,
    /// Who the sharer asked us to forward to, with where to start.
    peers: Vec<(PublicKey, u32)>,
    /// Their links now.
    targets: Vec<Arc<LinkShared>>,
    key_asked: Option<Instant>,
    reported: Option<Instant>,
}

impl Forward {
    /// Where the rate to a watcher starts: what the sharer's direct link to
    /// it took, if it said.
    fn start_rate(&self, peer: PublicKey) -> f64 {
        let said = self
            .peers
            .iter()
            .find(|(p, _)| *p == peer)
            .map(|(_, bps)| *bps as f64);
        said.filter(|b| *b > 0.0)
            .unwrap_or(Track::Screen.start_bps())
    }
}

impl CallState {
    /// The sharer behind `origin` asks us to forward its screen to `peers`
    /// (none: stop).
    pub(in crate::call) fn on_relay_to(
        &self,
        origin: &Arc<LinkShared>,
        peers: Vec<(PublicKey, u32)>,
    ) {
        let mut seen = HashSet::new();
        let peers: Vec<(PublicKey, u32)> = peers
            .into_iter()
            .filter(|(p, _)| *p != self.me && *p != origin.id && seen.insert(*p))
            .take(MAX_RELAY_PEERS)
            .collect();
        {
            let mut forwarding = self.relay.forwarding.lock().unwrap();
            if !self.relay.enabled() || peers.is_empty() {
                forwarding.remove(&origin.id);
            } else {
                info!(origin = %origin.id.fmt_short(), peers = peers.len(), "forwarding a screen");
                let entry = forwarding.entry(origin.id).or_insert_with(|| Forward {
                    origin: origin.clone(),
                    peers: vec![],
                    targets: vec![],
                    key_asked: None,
                    reported: None,
                });
                entry.peers = peers;
            }
        }
        self.refresh_forwarding();
    }

    /// Points each forwarded share at the current links to its watchers,
    /// and forgets the sending state of those no longer forwarded to.
    pub(in crate::call) fn refresh_forwarding(&self) {
        let links = self.links_now();
        // By share, each watcher we forward to and where its rate starts.
        let mut kept: HashMap<PublicKey, Vec<(PublicKey, f64)>> = HashMap::new();
        {
            let mut forwarding = self.relay.forwarding.lock().unwrap();
            forwarding.retain(|origin, _| links.iter().any(|l| l.id == *origin));
            for (origin, f) in forwarding.iter_mut() {
                if let Some(l) = links.iter().find(|l| l.id == *origin) {
                    f.origin = l.clone();
                }
                f.targets = links
                    .iter()
                    .filter(|l| f.peers.iter().any(|(p, _)| *p == l.id))
                    .cloned()
                    .collect();
                let starts = f.targets.iter().map(|t| (t.id, f.start_rate(t.id)));
                kept.insert(*origin, starts.collect());
            }
        }
        // The forwarding lock is let go first: reporting takes it, then these.
        for l in &links {
            let mut tx = l.relay.tx.lock().unwrap();
            let start_for = |origin: &PublicKey| {
                let targets = kept.get(origin)?;
                targets.iter().find(|(p, _)| *p == l.id).map(|(_, s)| *s)
            };
            tx.retain(|origin, _| start_for(origin).is_some());
            for origin in kept.keys() {
                if let Some(start) = start_for(origin).filter(|_| !tx.contains_key(origin)) {
                    tx.insert(*origin, relay_tx(start));
                }
            }
        }
    }

    /// Forwards a frame of `origin`'s screen to whoever it asked us to.
    /// Called in order, as frames are handed to our own decoder.
    pub(in crate::call) fn forward(self: &Arc<Self>, origin: &LinkShared, frame: &Arc<VideoFrame>) {
        let targets = {
            let forwarding = self.relay.forwarding.lock().unwrap();
            match forwarding.get(&origin.id) {
                Some(f) => f.targets.clone(),
                None => return,
            }
        };
        let route = Route::Relayed { origin: origin.id };
        let mut need_key = false;
        for t in &targets {
            let admit = t
                .relay
                .tx
                .lock()
                .unwrap()
                .get_mut(&origin.id)
                .map(|tx| tx.admit(frame));
            match admit {
                Some(Admit::Send(id, cancel)) => self.send_to(t, frame, id, route, cancel),
                Some(Admit::NeedKey) => need_key = true,
                Some(Admit::Skip) | None => {}
            }
        }
        if need_key {
            self.ask_relayed_keyframe(origin.id);
        }
    }

    /// Asks the sharer of a screen we forward for a keyframe.
    pub(in crate::call) fn ask_relayed_keyframe(&self, origin: PublicKey) {
        let mut forwarding = self.relay.forwarding.lock().unwrap();
        let Some(f) = forwarding.get_mut(&origin) else {
            return;
        };
        if f.key_asked.is_some_and(|t| t.elapsed() < KEY_ASK_GAP) {
            return;
        }
        f.key_asked = Some(Instant::now());
        let _ = f.origin.control.try_send(Control::Keyframe {
            track: Track::Screen,
        });
    }

    /// Tells each sharer whose screen we forward what our links take.
    pub(in crate::call) fn report_relay_rates(&self) {
        let mut forwarding = self.relay.forwarding.lock().unwrap();
        for (origin, f) in forwarding.iter_mut() {
            if f.reported.is_some_and(|t| t.elapsed() < RATES_EVERY) {
                continue;
            }
            f.reported = Some(Instant::now());
            let rates = f
                .targets
                .iter()
                .filter_map(|t| {
                    let tx = t.relay.tx.lock().unwrap();
                    tx.get(origin).map(|tx| (t.id, tx.est_bps as u32))
                })
                .collect();
            let _ = f.origin.control.try_send(Control::RelayRates { rates });
        }
    }
}

/// Sending state for a newly forwarded watcher: from a keyframe, at `start`.
fn relay_tx(start: f64) -> TrackTx {
    TrackTx {
        est_bps: start,
        ..Default::default()
    }
}
