//! Passing a screenshare through a friend's PC.
//!
//! In a mesh the sharer uploads one copy of the full picture per watcher,
//! and with a few friends watching that is most of a home upload. When
//! [`RELAY_MIN_WATCHERS`] or more watch the full picture, the sharer sends
//! it to one of them, the hub, which forwards each frame to the others over
//! its own links, pacing each one as the sharer would. The sharer's upload
//! for the full picture drops to one copy; the hub's grows by the rest.
//!
//! - Only the full rendition of a screen goes through a hub. Small tiles and
//!   weak links still get the small one straight from the sharer, and so do
//!   watchers on versions from before this.
//! - The hub is the watcher with the best direct link from the sharer that
//!   has the setting on. It stays unless it stops qualifying, or another is
//!   clearly better after [`HUB_HOLD`]: each change costs a keyframe.
//! - The hub reports what each of its links can carry
//!   ([`Control::RelayRates`]), and the sharer plans with those as with any
//!   watcher's: the encoder follows the slowest, and a weak one moves to the
//!   small rendition, sent directly.
//! - The sharer tells each watcher which hub its frames come through
//!   ([`Control::RelayVia`]). A watcher takes the sharer's frames from that
//!   hub only, so no one else can pass frames off as someone's screen. The
//!   hub itself could alter what it forwards, as any server could.
//! - Keyframe requests always go straight to the sharer.
//! - If the hub leaves, hides the screen or turns the setting off, its
//!   watchers go back to direct from the next keyframe.

use super::*;

mod forward;

use forward::Forward;

/// Fewest watchers of the full picture for which a hub is used: below
/// this the extra hop saves at most one copy.
pub(super) const RELAY_MIN_WATCHERS: usize = 3;
/// Most watchers one hub forwards to.
const MAX_RELAY_PEERS: usize = 32;
/// A hub stays while its link is at least this share of the best one.
const HUB_KEEP: f64 = 0.8;
/// How long a new hub stays before a better one may replace it.
const HUB_HOLD: Duration = Duration::from_secs(15);
/// How often a hub reports its rates to the sharer.
const RATES_EVERY: Duration = Duration::from_millis(500);
/// Least time between a hub's keyframe requests for one share.
const KEY_ASK_GAP: Duration = Duration::from_millis(300);
/// First byte of a forwarded frame's header, where a direct frame has its
/// track (0 or 1). The sharer's id follows the usual header.
pub(super) const RELAYED_SCREEN: u8 = 2;
pub(super) const ORIGIN_LEN: usize = 32;

/// What a caller does with forwarded screenshares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RelayCaps {
    /// It takes them: every version since relaying.
    pub(super) receive: bool,
    /// It forwards friends' shares (and uses a hub for its own).
    pub(super) forward: bool,
}

/// Relaying state of one link.
#[derive(Default)]
pub(super) struct LinkRelay {
    pub(super) caps: Mutex<RelayCaps>,
    /// Screens this peer forwards to us, by whose they are.
    pub(super) rx: Mutex<HashMap<PublicKey, TrackRx>>,
    /// Screens we forward to this peer, by whose they are.
    pub(super) tx: Mutex<HashMap<PublicKey, TrackTx>>,
}

/// Relaying state of the call.
#[derive(Default)]
pub(super) struct Relay {
    /// The setting: use a hub for our share, and be one for others.
    enabled: AtomicBool,
    /// As sharer: our hub, if any.
    sharing: Mutex<Option<Sharing>>,
    /// As hub: whose screens we forward.
    forwarding: Mutex<HashMap<PublicKey, Forward>>,
    /// As watcher: whose screen comes through which hub.
    via: Mutex<HashMap<PublicKey, PublicKey>>,
}

struct Sharing {
    hub: PublicKey,
    since: Instant,
    /// Who we asked the hub to forward to.
    asked: Vec<PublicKey>,
    /// Those the hub reached, with what their link takes, and who were told
    /// to take our screen from it.
    via: HashMap<PublicKey, u32>,
}

/// A watcher of our screen, as the hub choice sees it.
#[derive(Debug, Clone)]
pub(super) struct Watcher {
    pub(super) id: PublicKey,
    pub(super) caps: RelayCaps,
    /// Reached without a public relay server.
    pub(super) direct: bool,
    /// Gets the full rendition and shows it.
    pub(super) full: bool,
    pub(super) est_bps: f64,
}

/// The hub for our screen and who goes through it, or `None` for each
/// watcher getting it from us. `current` is the hub now, and whether it may
/// be swapped for a better one yet.
pub(super) fn pick_hub(
    watchers: &[Watcher],
    current: Option<(PublicKey, bool)>,
) -> Option<(PublicKey, Vec<PublicKey>)> {
    let full: Vec<&Watcher> = watchers.iter().filter(|w| w.full).collect();
    if full.len() < RELAY_MIN_WATCHERS {
        return None;
    }
    let can_hub = |w: &Watcher| w.caps.forward && w.caps.receive && w.direct;
    let best = full
        .iter()
        .copied()
        .filter(|w| can_hub(w))
        .max_by(|a, b| a.est_bps.total_cmp(&b.est_bps))?;
    let kept = current.and_then(|(id, may_swap)| {
        let w = full.iter().copied().find(|w| w.id == id && can_hub(w))?;
        (!may_swap || w.est_bps >= best.est_bps * HUB_KEEP).then_some(w)
    });
    let hub = kept.unwrap_or(best);
    let through: Vec<PublicKey> = full
        .iter()
        .filter(|w| w.id != hub.id && w.caps.receive)
        .map(|w| w.id)
        .take(MAX_RELAY_PEERS)
        .collect();
    (through.len() + 1 >= RELAY_MIN_WATCHERS).then_some((hub.id, through))
}

impl Relay {
    pub(super) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(super) fn caps(&self) -> RelayCaps {
        RelayCaps {
            receive: true,
            forward: self.enabled(),
        }
    }

    /// The hub that forwards `origin`'s screen to us, if it goes through one.
    pub(super) fn via(&self, origin: PublicKey) -> Option<PublicKey> {
        self.via.lock().unwrap().get(&origin).copied()
    }
}

impl Call {
    /// Whether to pass our screenshare through the best-connected friend
    /// when several watch, and to forward friends' shares the same way.
    pub fn set_share_relay(&self, on: bool) {
        self.0.relay.enabled.store(on, Ordering::Relaxed);
        if !on {
            self.0.relay.forwarding.lock().unwrap().clear();
        }
        let caps = self.0.relay.caps();
        for link in self.0.links.lock().unwrap().values() {
            if !on {
                link.shared.relay.tx.lock().unwrap().clear();
            }
            let _ = link.shared.control.try_send(Control::Relay(caps));
        }
        self.0.update_bitrates();
    }

    /// The friend our screen goes through now, for tests.
    #[cfg(test)]
    pub(crate) fn share_hub(&self) -> Option<(PublicKey, Vec<PublicKey>)> {
        let sharing = self.0.relay.sharing.lock().unwrap();
        sharing
            .as_ref()
            .map(|s| (s.hub, s.via.keys().copied().collect()))
    }

    /// The friend `origin`'s screen comes to us through, for tests.
    #[cfg(test)]
    pub(crate) fn screen_via(&self, origin: PublicKey) -> Option<PublicKey> {
        self.0.relay.via(origin)
    }
}

impl CallState {
    fn links_now(&self) -> Vec<Arc<LinkShared>> {
        let links = self.links.lock().unwrap();
        links.values().map(|l| l.shared.clone()).collect()
    }

    // ---- as sharer ----

    /// Whether this frame goes to `peer` through a hub rather than from us.
    pub(super) fn relays_to(&self, peer: PublicKey, frame: &VideoFrame) -> bool {
        frame.track == Track::Screen
            && frame.rendition == Rendition::Full
            && self
                .relay
                .sharing
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| s.via.contains_key(&peer))
    }

    /// How many watchers get our full screen through the hub.
    pub(super) fn relayed_copies(&self) -> u32 {
        let sharing = self.relay.sharing.lock().unwrap();
        sharing.as_ref().map_or(0, |s| s.via.len() as u32)
    }

    /// Picks our screen's hub, if one is worth it, after the renditions are.
    pub(super) fn plan_relay(&self, links: &[Arc<LinkShared>]) {
        let sharing_screen = self.local.lock().unwrap().screen.is_some();
        let watchers: Vec<Watcher> = if self.relay.enabled() && sharing_screen {
            links.iter().filter_map(|l| screen_watcher(l)).collect()
        } else {
            vec![]
        };
        let mut sharing = self.relay.sharing.lock().unwrap();
        let current = sharing
            .as_ref()
            .map(|s| (s.hub, s.since.elapsed() > HUB_HOLD));
        let plan = pick_hub(&watchers, current);
        let mut reverted = vec![];
        match (sharing.as_mut(), plan) {
            (Some(s), Some((hub, asked))) if s.hub == hub => {
                if s.asked != asked {
                    s.via
                        .retain(|w, _| asked.contains(w) || !reverted_push(&mut reverted, *w));
                    s.asked = asked;
                    send_relay_to(links, s, &watchers);
                }
            }
            (_, plan) => {
                if let Some(old) = sharing.take() {
                    info!(hub = %old.hub.fmt_short(), "screen no longer through a hub");
                    send(links, old.hub, Control::RelayTo { peers: vec![] });
                    reverted.extend(old.via.into_keys());
                }
                if let Some((hub, asked)) = plan {
                    info!(hub = %hub.fmt_short(), watchers = asked.len(), "screen through a hub");
                    let s = sharing.insert(Sharing {
                        hub,
                        since: Instant::now(),
                        asked,
                        via: HashMap::new(),
                    });
                    send_relay_to(links, s, &watchers);
                }
            }
        }
        drop(sharing);
        self.send_direct_again(links, &reverted);
    }

    /// The hub said what its links to our watchers take.
    pub(super) fn on_relay_rates(&self, hub: &LinkShared, rates: Vec<(PublicKey, u32)>) {
        let links = self.links_now();
        let mut joined = vec![];
        let mut reverted = vec![];
        {
            let mut sharing = self.relay.sharing.lock().unwrap();
            let Some(s) = sharing.as_mut().filter(|s| s.hub == hub.id) else {
                return;
            };
            let reached: HashMap<PublicKey, u32> = rates
                .into_iter()
                .filter(|(w, bps)| *bps > 0 && s.asked.contains(w))
                .collect();
            s.via
                .retain(|w, _| reached.contains_key(w) || !reverted_push(&mut reverted, *w));
            for (w, bps) in reached {
                if s.via.insert(w, bps).is_none() {
                    joined.push(w);
                }
                // What the hub's link takes is this watcher's estimate now.
                if let Some(l) = links.iter().find(|l| l.id == w) {
                    l.tx[Track::Screen.idx()].lock().unwrap().est_bps = bps as f64;
                }
            }
        }
        for w in &joined {
            send(&links, *w, Control::RelayVia { hub: Some(hub.id) });
        }
        if !joined.is_empty() {
            // The watchers just moved start from a keyframe through the hub.
            self.request_keyframe(Track::Screen, Rendition::Full);
        }
        self.send_direct_again(&links, &reverted);
    }

    /// Watchers that stop getting our screen through the hub get it from us
    /// again, starting with a keyframe.
    fn send_direct_again(&self, links: &[Arc<LinkShared>], watchers: &[PublicKey]) {
        if watchers.is_empty() {
            return;
        }
        for w in watchers {
            send(links, *w, Control::RelayVia { hub: None });
            if let Some(l) = links.iter().find(|l| l.id == *w) {
                l.tx[Track::Screen.idx()].lock().unwrap().need_key = true;
            }
        }
        self.request_keyframe(Track::Screen, Rendition::Full);
    }

    // ---- as watcher ----

    /// The sharer behind `origin` says its screen now comes through `hub`
    /// (`None`: straight from it).
    pub(super) fn on_relay_via(&self, origin: &LinkShared, hub: Option<PublicKey>) {
        let hub = hub.filter(|h| *h != self.me && *h != origin.id);
        match hub {
            Some(h) => self.relay.via.lock().unwrap().insert(origin.id, h),
            None => self.relay.via.lock().unwrap().remove(&origin.id),
        };
        let wanted = self.wants_screen(origin.id);
        for l in self.links_now() {
            let mut rx = l.relay.rx.lock().unwrap();
            rx.remove(&origin.id);
            if Some(l.id) == hub {
                rx.insert(
                    origin.id,
                    TrackRx {
                        wanted,
                        ..Default::default()
                    },
                );
            }
        }
        // Either way the next frame we show is a keyframe.
        origin.rx[Track::Screen.idx()].lock().unwrap().reset();
        info!(origin = %origin.id.fmt_short(), hub = ?hub.map(|h| h.fmt_short().to_string()), "screen route");
    }

    pub(super) fn wants_screen(&self, peer: PublicKey) -> bool {
        let wants = self.wants.lock().unwrap();
        wants.get(&(peer, Track::Screen)).is_none_or(|w| w.on)
    }

    /// We stopped or started watching `origin`'s screen, or need it again
    /// from a keyframe: the same for frames forwarded to us.
    pub(super) fn reset_relayed(&self, origin: PublicKey, wanted: bool) {
        let Some(hub) = self.relay.via(origin) else {
            return;
        };
        let link = self
            .links
            .lock()
            .unwrap()
            .get(&hub)
            .map(|l| l.shared.clone());
        let Some(link) = link else { return };
        if let Some(rx) = link.relay.rx.lock().unwrap().get_mut(&origin) {
            rx.wanted = wanted;
            rx.reset();
        }
    }

    /// A peer left: whatever went through it, or came from it, stops.
    pub(super) fn relay_peer_left(&self, peer: PublicKey) {
        self.relay
            .via
            .lock()
            .unwrap()
            .retain(|origin, hub| *origin != peer && *hub != peer);
        self.relay.forwarding.lock().unwrap().remove(&peer);
        self.refresh_forwarding();
    }
}

/// How a link watches our screen, if it does.
fn screen_watcher(l: &LinkShared) -> Option<Watcher> {
    if !l.watching[Track::Screen.idx()].load(Ordering::Relaxed) {
        return None;
    }
    let caps = *l.relay.caps.lock().unwrap();
    let tx = l.tx[Track::Screen.idx()].lock().unwrap();
    Some(Watcher {
        id: l.id,
        caps,
        direct: !l.relayed.load(Ordering::Relaxed),
        full: !tx.hidden() && tx.rendition == Rendition::Full,
        est_bps: tx.est_bps,
    })
}

/// Asks the hub to forward to who we chose, each starting from what its
/// direct link from us takes.
fn send_relay_to(links: &[Arc<LinkShared>], s: &Sharing, watchers: &[Watcher]) {
    let peers = s
        .asked
        .iter()
        .map(|p| {
            let est = watchers
                .iter()
                .find(|w| w.id == *p)
                .map_or(0.0, |w| w.est_bps);
            (*p, est as u32)
        })
        .collect();
    send(links, s.hub, Control::RelayTo { peers });
}

fn send(links: &[Arc<LinkShared>], to: PublicKey, msg: Control) {
    if let Some(l) = links.iter().find(|l| l.id == to) {
        let _ = l.control.try_send(msg);
    }
}

/// For `retain`: notes a watcher leaving the hub, and says not to keep it.
fn reverted_push(reverted: &mut Vec<PublicKey>, w: PublicKey) -> bool {
    reverted.push(w);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> PublicKey {
        SecretKey::from_bytes(&[n; 32]).public()
    }

    fn watcher(n: u8, est: f64) -> Watcher {
        Watcher {
            id: key(n),
            caps: RelayCaps {
                receive: true,
                forward: true,
            },
            direct: true,
            full: true,
            est_bps: est,
        }
    }

    #[test]
    fn no_hub_for_two_watchers() {
        assert!(pick_hub(&[watcher(1, 5e6), watcher(2, 5e6)], None).is_none());
    }

    #[test]
    fn best_link_is_the_hub_and_the_rest_go_through_it() {
        let ws = [watcher(1, 3e6), watcher(2, 9e6), watcher(3, 4e6)];
        let (hub, through) = pick_hub(&ws, None).unwrap();
        assert_eq!(hub, key(2));
        assert_eq!(through, vec![key(1), key(3)]);
    }

    #[test]
    fn small_tiles_and_old_versions_stay_direct() {
        let mut ws = vec![
            watcher(1, 9e6),
            watcher(2, 5e6),
            watcher(3, 5e6),
            watcher(4, 5e6),
        ];
        ws[2].full = false;
        ws[3].caps = RelayCaps::default();
        // Only one watcher left to go through the hub: not worth a hop.
        assert!(pick_hub(&ws, None).is_none());
        ws.push(watcher(5, 5e6));
        let (hub, through) = pick_hub(&ws, None).unwrap();
        assert_eq!(hub, key(1));
        assert_eq!(through, vec![key(2), key(5)]);
    }

    #[test]
    fn hub_needs_the_setting_and_a_direct_path() {
        let mut ws = [watcher(1, 9e6), watcher(2, 8e6), watcher(3, 4e6)];
        ws[0].direct = false;
        ws[1].caps.forward = false;
        let (hub, through) = pick_hub(&ws, None).unwrap();
        assert_eq!(hub, key(3));
        assert_eq!(through, vec![key(1), key(2)]);
    }

    #[test]
    fn hub_is_kept_unless_clearly_worse() {
        let ws = [watcher(1, 7.5e6), watcher(2, 9e6), watcher(3, 4e6)];
        // Within the margin: kept.
        assert_eq!(pick_hub(&ws, Some((key(1), true))).unwrap().0, key(1));
        let ws = [watcher(1, 5e6), watcher(2, 9e6), watcher(3, 4e6)];
        // Clearly worse, but too soon to swap.
        assert_eq!(pick_hub(&ws, Some((key(1), false))).unwrap().0, key(1));
        assert_eq!(pick_hub(&ws, Some((key(1), true))).unwrap().0, key(2));
    }
}
