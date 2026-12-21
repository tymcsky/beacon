//! Receiving video frames from one peer: each frame arrives on its own
//! stream, and frames are handed on in order, waiting a moment for a gap to
//! fill and asking for a keyframe when it won't.

use std::collections::BTreeSet;

use super::*;

/// Whether other frames depend on a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Layer {
    /// A keyframe or a base-layer frame: the frames after it refer to it.
    Base,
    /// A frame of a higher temporal layer that no other frame refers to.
    Enhancement,
}

impl Layer {
    pub(super) fn of(keyframe: bool, temporal_layer: u8) -> Self {
        if keyframe || temporal_layer == 0 {
            Layer::Base
        } else {
            Layer::Enhancement
        }
    }
}

/// Receiving one track from one peer, in order.
pub(super) struct TrackRx {
    pub(super) wanted: bool,
    /// Frames whose stream has started arriving, by id, and whether each
    /// is a keyframe.
    pub(super) receiving: BTreeMap<u32, bool>,
    pub(super) next: Option<u32>,
    pub(super) held: BTreeMap<u32, VideoFrame>,
    /// Frames lost on the way that nothing depends on, which the frames
    /// after them don't wait for.
    pub(super) skipped: BTreeSet<u32>,
    pub(super) gap_since: Option<Instant>,
    pub(super) last_key_request: Option<Instant>,
}

impl Default for TrackRx {
    fn default() -> Self {
        Self {
            wanted: true,
            receiving: BTreeMap::new(),
            next: None,
            held: BTreeMap::new(),
            skipped: BTreeSet::new(),
            gap_since: None,
            last_key_request: None,
        }
    }
}

impl TrackRx {
    pub(super) fn reset(&mut self) {
        // `receiving` stays: those streams are still arriving.
        self.next = None;
        self.held.clear();
        self.skipped.clear();
        self.gap_since = None;
    }

    /// Takes a received frame and returns those now ready to decode, in
    /// order. Sets `want_key` if we need a keyframe to go on.
    pub(super) fn accept(
        &mut self,
        id: u32,
        frame: VideoFrame,
        reorder_wait: Duration,
        want_key: &mut bool,
    ) -> Vec<VideoFrame> {
        let mut out = vec![];
        if !self.wanted {
            return out;
        }
        match self.next {
            None if !frame.keyframe => {
                // Unless a keyframe is on its way already: asking again
                // would only make the sender start another big one.
                if !self.receiving.values().any(|&key| key) {
                    *want_key = true;
                }
                return out;
            }
            None => self.next = Some(id),
            Some(next) if id < next && next - id < u32::MAX / 2 => return out,
            Some(_) => {}
        }
        self.held.insert(id, frame);
        if self.held.len() > MAX_HELD_FRAMES {
            // The gap isn't filling: drop what we hold and wait for a
            // keyframe rather than buffer without end.
            self.reset();
            *want_key = true;
            return out;
        }
        self.drain(&mut out);
        if self.held.is_empty() {
            self.gap_since = None;
            return out;
        }
        // A gap. A keyframe after it lets us skip ahead at once.
        if let Some(&key) = self.held.iter().find(|(_, f)| f.keyframe).map(|(id, _)| id) {
            self.held = self.held.split_off(&key);
            self.next = Some(key);
            self.drain(&mut out);
            self.gap_since = (!self.held.is_empty()).then(Instant::now);
            return out;
        }
        // A frame still arriving (a big keyframe, or one waiting for a
        // resent packet) isn't missing: the sender resets it if it misses
        // its deadline, and then we hear about it.
        let next = self.next.unwrap_or(id);
        let first_held = self.held.keys().next().copied().unwrap_or(next);
        if next < first_held && self.receiving.range(next..first_held).next().is_some() {
            return out;
        }
        let since = *self.gap_since.get_or_insert_with(Instant::now);
        if since.elapsed() > reorder_wait {
            // The missing frame isn't coming: wait for a keyframe.
            self.reset();
            *want_key = true;
        }
        out
    }

    fn drain(&mut self, out: &mut Vec<VideoFrame>) {
        while let Some(next) = self.next {
            if let Some(f) = self.held.remove(&next) {
                out.push(f);
            } else if !self.skipped.remove(&next) {
                break;
            }
            self.next = Some(next.wrapping_add(1));
        }
    }

    /// Frame `id` was lost in transit (the sender gave up on it), and
    /// returns the frames now ready to decode.
    ///
    /// A lost frame of an enhancement temporal layer is just skipped:
    /// nothing refers to it, and the sender goes on without a keyframe.
    /// After any other loss the sender's next frame is a keyframe, so we
    /// drop what we hold and wait for it.
    pub(super) fn lost(&mut self, id: u32, layer: Layer) -> Vec<VideoFrame> {
        let mut out = vec![];
        let Some(next) = self.next else {
            return out;
        };
        // One we had already skipped past doesn't matter.
        if id < next && next - id < u32::MAX / 2 {
            return out;
        }
        match layer {
            Layer::Enhancement if self.skipped.len() < MAX_HELD_FRAMES => {
                self.skipped.insert(id);
                self.drain(&mut out);
                if self.held.is_empty() {
                    self.gap_since = None;
                }
            }
            _ => self.reset(),
        }
        out
    }
}

pub(super) async fn frame_acceptor(call: Weak<CallState>, link: Arc<LinkShared>) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_FRAMES_RECEIVING));
    loop {
        // Wait for a free slot before taking the next stream; meanwhile QUIC
        // flow control holds the sender back.
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let Ok(recv) = link.conn.accept_uni().await else {
            return;
        };
        let (call, link) = (call.clone(), link.clone());
        tokio::spawn(async move {
            recv_frame(call, link, recv).await;
            drop(slot);
        });
    }
}

pub(super) async fn recv_frame(call: Weak<CallState>, link: Arc<LinkShared>, mut recv: RecvStream) {
    let mut header = [0u8; FRAME_HEADER];
    if recv.read_exact(&mut header).await.is_err() {
        return;
    }
    let Some(track) = Track::from_u8(header[0]) else {
        return;
    };
    let flags = header[1];
    let layer = header[2];
    let id = u32::from_le_bytes(header[3..7].try_into().unwrap());
    let timestamp_us = u64::from_le_bytes(header[7..15].try_into().unwrap());
    let keyframe = flags & 1 != 0;
    link.rx[track.idx()]
        .lock()
        .unwrap()
        .receiving
        .insert(id, keyframe);
    let data = recv.read_to_end(MAX_FRAME).await;
    let rtt = Duration::from_millis(link.rtt_ms.load(Ordering::Relaxed).min(1000) as u64);
    let mut want_key = false;
    let Some(call) = call.upgrade() else { return };
    {
        let mut rx = link.rx[track.idx()].lock().unwrap();
        rx.receiving.remove(&id);
        // Forget streams that never finished (they were reset, or the
        // connection is going away) once they are far behind.
        while rx.receiving.len() > 256 {
            rx.receiving.pop_first();
        }
        let ready = match data {
            Ok(data) => {
                link.stats.frames_rx.fetch_add(1, Ordering::Relaxed);
                rx.accept(
                    id,
                    VideoFrame {
                        track,
                        rendition: Rendition::Full,
                        keyframe,
                        layer,
                        timestamp_us,
                        data: Bytes::from(data),
                    },
                    REORDER_WAIT + rtt,
                    &mut want_key,
                )
            }
            Err(_) => {
                link.stats.frames_rx_lost.fetch_add(1, Ordering::Relaxed);
                link.meter.lock().unwrap().frames_lost += 1;
                rx.lost(id, Layer::of(keyframe, layer))
            }
        };
        // Still under the lock: each frame has its own task, and after it two
        // of them could hand their frames over in the wrong order.
        for frame in ready {
            link.frames_shown[frame.track.idx()].fetch_add(1, Ordering::Relaxed);
            call.sink.video(link.id, frame);
        }
    }
    if want_key {
        let mut rx = link.rx[track.idx()].lock().unwrap();
        let due = rx
            .last_key_request
            .is_none_or(|t| t.elapsed() > Duration::from_millis(300));
        if due {
            rx.last_key_request = Some(Instant::now());
            link.stats.keyframes_asked.fetch_add(1, Ordering::Relaxed);
            let _ = link.control.try_send(Control::Keyframe { track });
        }
    }
}
