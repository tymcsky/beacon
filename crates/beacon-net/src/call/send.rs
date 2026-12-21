//! Sending video frames to one peer: each frame on its own stream with a
//! deadline, and the per-peer estimate of what the link can carry that the
//! encoders' bitrates follow.

use super::*;

/// Whose frame goes out on a link: one of our own tracks, or a friend's
/// screen that we forward (see `relay`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    Direct,
    Relayed { origin: PublicKey },
}

/// What becomes of a frame offered to one peer.
pub(super) enum Admit {
    /// Send it, with this id, cancelled when the receiver's generation moves.
    Send(u32, watch::Receiver<u64>),
    /// It can't be decoded there before a keyframe: ask for one.
    NeedKey,
    /// Leave it out: the link is backed up and nothing refers to it.
    Skip,
}

/// A frame on its way to one peer.
pub(super) struct Outgoing {
    pub(super) frame: Arc<VideoFrame>,
    pub(super) id: u32,
    pub(super) deadline: Duration,
    pub(super) route: Route,
}

/// Sending one track (ours, or one we forward) to one peer.
pub(super) struct TrackTx {
    pub(super) next_id: u32,
    pub(super) need_key: bool,
    /// Frames sent and not yet acknowledged, by id.
    pub(super) inflight: BTreeMap<u32, Instant>,
    /// What we think this link can carry for this track.
    pub(super) est_bps: f64,
    pub(super) min_ack: Option<Duration>,
    pub(super) min_ack_at: Instant,
    /// The shortest queueing delay in the current [`QUEUE_WINDOW`], when the
    /// window started, and how many acknowledgements it has.
    pub(super) window_queue: Duration,
    pub(super) window_at: Instant,
    pub(super) window_acks: u32,
    /// The standing queue the last full window showed.
    pub(super) queue: Duration,
    pub(super) last_decrease: Instant,
    pub(super) last_increase: Instant,
    /// The rendition this peer should get, and the one it is getting until
    /// the other's next keyframe.
    pub(super) rendition: Rendition,
    pub(super) active: Rendition,
    /// How tall the peer shows this track, if it said. 0: not at all.
    pub(super) height: Option<u16>,
    /// The estimate has come down since the full rendition was started.
    pub(super) backed_off: bool,
    /// Too weak for the full rendition until then, and for how long that is
    /// tried next time.
    pub(super) weak_until: Option<Instant>,
    pub(super) weak_hold: Duration,
    pub(super) promoted_at: Option<Instant>,
    /// Bumped to cancel every frame in flight.
    pub(super) cancel: watch::Sender<u64>,
}

impl Default for TrackTx {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            next_id: 0,
            need_key: true,
            inflight: BTreeMap::new(),
            est_bps: 0.0,
            min_ack: None,
            min_ack_at: now,
            window_queue: Duration::MAX,
            window_at: now,
            window_acks: 0,
            queue: Duration::ZERO,
            last_decrease: now,
            last_increase: now,
            rendition: Rendition::Full,
            active: Rendition::Full,
            height: None,
            backed_off: false,
            weak_until: None,
            weak_hold: WEAK_HOLD,
            promoted_at: None,
            cancel: watch::channel(0).0,
        }
    }
}

impl TrackTx {
    /// The peer isn't showing this track now.
    pub(super) fn hidden(&self) -> bool {
        self.height == Some(0)
    }

    /// The small rendition fills the peer's tile without upscaling.
    fn small(&self, low: &LowRendition) -> bool {
        self.height.is_some_and(|h| h as u32 <= low.height)
    }

    fn weak(&self, now: Instant) -> bool {
        self.weak_until.is_some_and(|t| now < t)
    }

    /// For the log.
    pub(super) fn describe(&self) -> &'static str {
        match self.rendition {
            _ if self.hidden() => "hidden",
            Rendition::Full => "full",
            Rendition::Low => "low",
        }
    }

    /// Picks the rendition for this peer. `cap` is the most its path may
    /// carry, and `best` the most any peer that could use the full rendition
    /// takes (0 if there is none).
    fn choose(&mut self, now: Instant, cap: f64, best: f64, low: Option<&LowRendition>) {
        let Some(low) = low else {
            self.rendition = Rendition::Full;
            self.weak_until = None;
            return;
        };
        let full = self.rendition == Rendition::Full;
        if full && !self.small(low) && self.backed_off && self.est_bps.min(cap) < best * WEAK {
            // Trying the full one again failed soon after: wait longer.
            let failed = self
                .promoted_at
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(30));
            self.weak_hold = if failed {
                (self.weak_hold * 2).min(WEAK_HOLD_MAX)
            } else {
                WEAK_HOLD
            };
            self.weak_until = Some(now + self.weak_hold);
        }
        // With nobody better off there's nobody to slow down: the full
        // encoder then just follows this peer.
        let weak = best > 0.0 && (self.weak(now) || cap < best * WEAK);
        if self.small(low) || weak {
            self.rendition = Rendition::Low;
            return;
        }
        if !full && best > 0.0 {
            if self.est_bps < low.max_bps as f64 * 0.9 {
                // Struggles even with the small one.
                self.weak_until = Some(now + self.weak_hold);
                return;
            }
            // The estimate only grew as far as the small one needs. Try what
            // the others get, so they aren't slowed while we find out.
            self.est_bps = self.est_bps.max(best);
            self.backed_off = false;
            self.promoted_at = Some(now);
        }
        self.weak_until = None;
        self.rendition = Rendition::Full;
    }

    /// A frame was acknowledged `took` after it was sent. `min` and `max`
    /// bound the estimate.
    pub(super) fn on_ack(
        &mut self,
        now: Instant,
        took: Duration,
        min: f64,
        max: f64,
        keyframe: bool,
    ) {
        if keyframe {
            // A keyframe is several times bigger than the frames the
            // baseline comes from: its longer transfer isn't a queue.
            return;
        }
        // The fastest acknowledgement is the link with no queue. Let it
        // drift up slowly, in case the route changed.
        if self.min_ack.is_none_or(|m| took < m)
            || now.duration_since(self.min_ack_at) > Duration::from_secs(20)
        {
            self.min_ack = Some(took);
            self.min_ack_at = now;
        }
        let base = self.min_ack.unwrap_or(took);
        self.window_queue = self.window_queue.min(took.saturating_sub(base));
        self.window_acks += 1;
        if self.window_acks < QUEUE_MIN_ACKS || now.duration_since(self.window_at) < QUEUE_WINDOW {
            return;
        }
        // Even the fastest frame of the window waited this long: that's a
        // standing queue, not one late packet.
        self.queue = std::mem::replace(&mut self.window_queue, Duration::MAX);
        self.window_at = now;
        self.window_acks = 0;
        let calm = now.duration_since(self.last_decrease);
        if self.queue > QUEUE_DELAY.max(base / 2) {
            self.decrease(now, 0.85, min);
        } else if self.queue < QUEUE_DELAY / 2
            && now.duration_since(self.last_increase) > Duration::from_secs(1)
            && calm > Duration::from_secs(2)
        {
            // Probe faster once the link has been fine for a while, so one
            // bad moment doesn't cost a minute of blurry video.
            let step = if calm > Duration::from_secs(5) {
                1.2
            } else {
                1.08
            };
            self.est_bps = (self.est_bps * step).min(max);
            self.last_increase = now;
        }
    }

    /// Lowers the estimate, but not below what the encoder is asked for at
    /// the least: from further down it would take minutes to climb back.
    fn decrease(&mut self, now: Instant, factor: f64, min: f64) {
        self.est_bps = (self.est_bps * factor).max(min.min(self.est_bps));
        self.last_decrease = now;
        self.backed_off = true;
    }

    /// A frame missed its deadline.
    pub(super) fn on_loss(&mut self, now: Instant, min: f64) {
        self.back_off(now, min);
        self.need_key = true;
        self.inflight.clear();
        self.cancel.send_modify(|g| *g += 1);
    }

    /// Frame `id`, which no other frame refers to, missed its deadline. The
    /// link is still backed up, but the frames after it decode without it:
    /// no keyframe, and those in flight go on.
    pub(super) fn on_enhancement_loss(&mut self, now: Instant, id: u32, min: f64) {
        self.back_off(now, min);
        self.inflight.remove(&id);
    }

    /// Takes a frame to send, once this peer can decode it, and gives it an
    /// id.
    pub(super) fn admit(&mut self, frame: &VideoFrame) -> Admit {
        if self.need_key {
            if !frame.keyframe {
                return Admit::NeedKey;
            }
            self.need_key = false;
        }
        let backed_up = self
            .inflight
            .first_key_value()
            .is_some_and(|(_, sent)| sent.elapsed() > BACKLOG_AGE);
        if backed_up && Layer::of(frame.keyframe, frame.layer) == Layer::Enhancement {
            // Nothing depends on enhancement-layer frames: skip them.
            return Admit::Skip;
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.inflight.insert(id, Instant::now());
        Admit::Send(id, self.cancel.subscribe())
    }

    fn back_off(&mut self, now: Instant, min: f64) {
        if now.duration_since(self.last_decrease) > Duration::from_millis(200) {
            self.decrease(now, 0.6, min);
        }
    }
}

impl CallState {
    /// Sends a frame to one peer, if it is watching and can take it.
    pub(super) fn offer(self: &Arc<Self>, link: &Arc<LinkShared>, frame: &Arc<VideoFrame>) {
        let ti = frame.track.idx();
        if !link.watching[ti].load(Ordering::Relaxed) || self.relays_to(link.id, frame) {
            return;
        }
        let admit = {
            let mut tx = link.tx[ti].lock().unwrap();
            if tx.hidden() {
                return;
            }
            if frame.rendition == tx.rendition {
                if tx.active != tx.rendition {
                    // Moving to this rendition, from its next keyframe on.
                    if !frame.keyframe {
                        drop(tx);
                        self.request_keyframe(frame.track, frame.rendition);
                        return;
                    }
                    tx.active = tx.rendition;
                    // Its frames are of another size: learn anew how long
                    // they take.
                    tx.min_ack = None;
                }
            } else if frame.rendition != tx.active || tx.need_key {
                // Until then the old one goes on, unless it's broken off.
                return;
            }
            tx.admit(frame)
        };
        match admit {
            Admit::Send(id, cancel) => self.send_to(link, frame, id, Route::Direct, cancel),
            Admit::NeedKey => self.request_keyframe(frame.track, frame.rendition),
            Admit::Skip => {}
        }
    }

    /// Starts sending an admitted frame to one peer.
    pub(super) fn send_to(
        self: &Arc<Self>,
        link: &Arc<LinkShared>,
        frame: &Arc<VideoFrame>,
        id: u32,
        route: Route,
        cancel: watch::Receiver<u64>,
    ) {
        let rtt = Duration::from_millis(link.rtt_ms.load(Ordering::Relaxed) as u64);
        let est = with_tx(link, frame.track, route, |tx| tx.est_bps).unwrap_or(0.0);
        let out = Outgoing {
            frame: frame.clone(),
            id,
            deadline: frame_deadline(frame, est, rtt),
            route,
        };
        let task = send_frame(Arc::downgrade(self), link.clone(), out, cancel);
        self.rt.spawn(task);
    }
}

/// Gives each watcher of a track (and the most its path may carry) its
/// rendition. Returns, for each rendition, the bitrate its slowest watcher
/// can take, within `min` and its `max`, and how many watchers it has.
pub(super) fn plan_track(
    now: Instant,
    watchers: &[(&Mutex<TrackTx>, f64)],
    low: Option<&LowRendition>,
    min: u32,
    max: [u32; 2],
) -> [(u32, u32); 2] {
    let mut best = 0f64;
    for (tx, cap) in watchers {
        let tx = tx.lock().unwrap();
        if !tx.hidden() && !tx.weak(now) && !low.is_some_and(|l| tx.small(l)) {
            best = best.max(tx.est_bps.min(*cap));
        }
    }
    let mut slowest = [f64::MAX; 2];
    let mut plan = [(0, 0); 2];
    for (tx, cap) in watchers {
        let mut tx = tx.lock().unwrap();
        if tx.hidden() {
            continue;
        }
        tx.choose(now, *cap, best, low);
        let r = tx.rendition.idx();
        slowest[r] = slowest[r].min(tx.est_bps.min(*cap));
        plan[r].1 += 1;
    }
    for r in Rendition::ALL.map(Rendition::idx) {
        if plan[r].1 > 0 {
            plan[r].0 = (slowest[r] as u32).clamp(min, max[r].max(min));
        }
    }
    plan
}

/// How long a frame may take to be acknowledged. A keyframe is several
/// times larger than other frames; on a slow link give it the time it needs
/// to get through (twice its transfer time at the estimated rate), or it
/// would miss its deadline over and over and the picture never start.
///
/// Either way a frame needs at least one round trip to be acknowledged, and
/// a second one if a packet of it is lost and resent; over a relay or a long
/// route that alone can pass a fixed deadline, which would reset every frame
/// and keep asking for keyframes. So the deadline grows with the round trip.
pub(super) fn frame_deadline(frame: &VideoFrame, est_bps: f64, rtt: Duration) -> Duration {
    let rtt = rtt.min(Duration::from_secs(1));
    if !frame.keyframe {
        return DELTA_DEADLINE.max(rtt * 2 + Duration::from_millis(100));
    }
    let transfer = if est_bps > 0.0 {
        Duration::from_secs_f64(frame.data.len() as f64 * 8.0 / est_bps)
    } else {
        Duration::ZERO
    };
    (transfer * 2 + rtt * 2 + Duration::from_millis(200))
        .clamp(KEY_DEADLINE, Duration::from_secs(4))
}

/// A frame's header on the wire. A relayed one says whose it is after the
/// usual fields; versions from before relaying drop it unread.
fn frame_header(out: &Outgoing) -> Vec<u8> {
    let frame = &out.frame;
    let mut header = Vec::with_capacity(FRAME_HEADER + ORIGIN_LEN);
    header.push(match out.route {
        Route::Direct => frame.track as u8,
        Route::Relayed { .. } => RELAYED_SCREEN,
    });
    header.push(frame.keyframe as u8);
    header.push(frame.layer);
    header.extend_from_slice(&out.id.to_le_bytes());
    header.extend_from_slice(&frame.timestamp_us.to_le_bytes());
    if let Route::Relayed { origin } = out.route {
        header.extend_from_slice(origin.as_bytes());
    }
    header
}

pub(super) async fn send_frame(
    call: Weak<CallState>,
    link: Arc<LinkShared>,
    out: Outgoing,
    mut cancel: watch::Receiver<u64>,
) {
    let (frame, id) = (out.frame.clone(), out.id);
    let track = frame.track;
    let start = Instant::now();
    let deadline = start + out.deadline;
    let generation = *cancel.borrow_and_update();
    let header = frame_header(&out);

    enum Outcome {
        Acked,
        Failed,
        Late,
        Cancelled,
    }
    let opened = tokio::time::timeout_at(deadline.into(), link.conn.open_uni()).await;
    let outcome = match opened {
        Ok(Ok(mut send)) => {
            // Older frames first; screen ahead of camera.
            let _ = send.set_priority(track.priority_base() - (id % (1 << 20)) as i32);
            let outcome = {
                let work = async {
                    send.write_all(&header).await?;
                    send.write_chunk(frame.data.clone()).await?;
                    send.finish()?;
                    match send.stopped().await? {
                        None => anyhow::Ok(()),
                        Some(code) => bail!("stopped by peer: {code}"),
                    }
                };
                tokio::select! {
                    r = work => if r.is_ok() { Outcome::Acked } else { Outcome::Failed },
                    _ = tokio::time::sleep_until(deadline.into()) => Outcome::Late,
                    _ = cancel.wait_for(|g| *g != generation) => Outcome::Cancelled,
                }
            };
            if matches!(outcome, Outcome::Late | Outcome::Cancelled) {
                let _ = send.reset(VarInt::from_u32(0));
            }
            outcome
        }
        Ok(Err(_)) => Outcome::Failed,
        Err(_) => Outcome::Late,
    };
    let Some(call) = call.upgrade() else { return };
    let max = match out.route {
        Route::Direct => call.tracks[track.idx()]
            .lock()
            .unwrap()
            .max_bps(frame.rendition) as f64,
        Route::Relayed { .. } => MAX_TRACK_BPS as f64,
    };
    let min = track.min_bps() as f64;
    let ask_key = with_tx(&link, track, out.route, |tx| match outcome {
        Outcome::Acked => {
            link.stats.frames_sent.fetch_add(1, Ordering::Relaxed);
            tx.inflight.remove(&id);
            let now = Instant::now();
            tx.on_ack(now, now - start, min, max, frame.keyframe);
            None
        }
        Outcome::Late => {
            link.stats.frames_late.fetch_add(1, Ordering::Relaxed);
            debug!(peer = %link.id.fmt_short(), ?track, id, "frame missed its deadline");
            if Layer::of(frame.keyframe, frame.layer) == Layer::Enhancement {
                tx.on_enhancement_loss(Instant::now(), id, min);
                return None;
            }
            tx.on_loss(Instant::now(), min);
            Some(tx.rendition)
        }
        Outcome::Failed | Outcome::Cancelled => {
            tx.inflight.remove(&id);
            None
        }
    });
    // With the link's lock let go: asking takes others.
    if let Some(Some(rendition)) = ask_key {
        match out.route {
            Route::Direct => call.request_keyframe(track, rendition),
            Route::Relayed { origin } => call.ask_relayed_keyframe(origin),
        }
    }
}

/// Runs `f` on the state of sending `track` by `route` to this peer, if it
/// is still being sent.
pub(super) fn with_tx<R>(
    link: &LinkShared,
    track: Track,
    route: Route,
    f: impl FnOnce(&mut TrackTx) -> R,
) -> Option<R> {
    match route {
        Route::Direct => Some(f(&mut link.tx[track.idx()].lock().unwrap())),
        // None once the share stopped being forwarded.
        Route::Relayed { origin } => link.relay.tx.lock().unwrap().get_mut(&origin).map(f),
    }
}
