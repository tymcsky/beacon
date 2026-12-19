//! Adaptive jitter buffer for one remote speaker.
//!
//! Packets carry a frame counter that advances every 20 ms on the sender,
//! even through silence the sender didn't transmit (DTX). The buffer holds
//! just enough audio to ride out the network jitter it has measured, and no
//! more: it starts each talk spurt `target` frames behind the newest packet,
//! repairs single losses from the next packet's FEC data, conceals the rest,
//! and drops a frame when it finds itself holding too much, so latency stays
//! low even as the two sound cards' clocks drift apart.

use std::{collections::BTreeMap, time::Instant};

use crate::opus::{Decoder, FRAME_MS, FRAME_SAMPLES};

/// Fewest frames held before a talk spurt starts playing.
const MIN_TARGET: u32 = 1;
/// Most frames ever held (200 ms).
const MAX_TARGET: u32 = 10;
/// After this many frames with nothing to play, stop and re-buffer.
const STOP_AFTER_MISSING: u32 = 10;
/// A packet this far ahead of the play position restarts the stream.
const RESYNC_AHEAD: u32 = 50;
/// Packets older than this many frames behind are not worth keeping.
const MAX_HELD: usize = 64;

/// What [`JitterBuffer::pop`] produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame {
    /// Decoded from a packet that arrived in time.
    Audio,
    /// Rebuilt (FEC) or made up (concealment) for a missing packet.
    Concealed,
    /// Nothing is playing: the frame is silence.
    Silent,
}

pub struct JitterBuffer {
    decoder: Decoder,
    packets: BTreeMap<u32, Vec<u8>>,
    /// Next frame to play, while playing.
    next: Option<u32>,
    /// When the oldest buffered packet arrived, while not playing.
    first_arrival: Option<Instant>,
    missing_run: u32,
    /// Consecutive pops that found more audio held than needed.
    deep_run: u32,
    /// Smoothed interarrival jitter in ms (RFC 3550 style).
    jitter_ms: f32,
    last_transit: Option<f32>,
    epoch: Instant,
    /// Extra frames added after packets arrived too late to play.
    late_penalty: u32,
    last_penalty_decay: Instant,
}

impl JitterBuffer {
    pub fn new() -> anyhow::Result<Self> {
        let now = Instant::now();
        Ok(Self {
            decoder: Decoder::new()?,
            packets: BTreeMap::new(),
            next: None,
            first_arrival: None,
            missing_run: 0,
            deep_run: 0,
            jitter_ms: 0.0,
            last_transit: None,
            epoch: now,
            late_penalty: 0,
            last_penalty_decay: now,
        })
    }

    /// Frames to hold before playing, from the measured jitter.
    pub fn target(&self) -> u32 {
        let frames = ((self.jitter_ms * 2.5) / FRAME_MS as f32).ceil() as u32;
        (frames + self.late_penalty).clamp(MIN_TARGET, MAX_TARGET)
    }

    /// Adds a packet that arrived now.
    pub fn push(&mut self, seq: u32, packet: &[u8], now: Instant) {
        // Jitter: how much the transit time varies between packets.
        let arrival = now.duration_since(self.epoch).as_secs_f32() * 1000.0;
        let transit = arrival - seq as f32 * FRAME_MS as f32;
        if let Some(last) = self.last_transit {
            let d = (transit - last).abs();
            // A jump of seconds is a new talk spurt or a restart, not jitter.
            if d < 1000.0 {
                self.jitter_ms += (d - self.jitter_ms) / 16.0;
            }
        }
        self.last_transit = Some(transit);

        if let Some(next) = self.next {
            if seq < next {
                // Too late to play. Hold a little more audio from now on.
                if next - seq < RESYNC_AHEAD {
                    self.bump_penalty(now);
                    return;
                }
                // The sender restarted its counter.
                self.restart();
            } else if seq - next > RESYNC_AHEAD {
                self.restart();
            }
        }
        if self.next.is_none() && self.first_arrival.is_none() {
            self.first_arrival = Some(now);
        }
        self.packets.insert(seq, packet.to_vec());
        while self.packets.len() > MAX_HELD {
            self.packets.pop_first();
        }
    }

    fn bump_penalty(&mut self, now: Instant) {
        self.late_penalty = (self.late_penalty + 1).min(4);
        self.last_penalty_decay = now;
    }

    fn restart(&mut self) {
        self.packets.clear();
        self.next = None;
        self.first_arrival = None;
        self.missing_run = 0;
        self.deep_run = 0;
        self.decoder.reset();
    }

    /// Produces the next 20 ms of this speaker's audio.
    pub fn pop(&mut self, out: &mut [i16; FRAME_SAMPLES], now: Instant) -> Frame {
        if self.late_penalty > 0 && now.duration_since(self.last_penalty_decay).as_secs() >= 10 {
            self.late_penalty -= 1;
            self.last_penalty_decay = now;
        }
        let target = self.target();
        let next = match self.next {
            Some(next) => next,
            None => {
                let Some((&first, _)) = self.packets.first_key_value() else {
                    out.fill(0);
                    return Frame::Silent;
                };
                let last = *self.packets.last_key_value().unwrap().0;
                let waited = self
                    .first_arrival
                    .map(|t| now.duration_since(t).as_millis() as u32)
                    .unwrap_or(0);
                // Start once enough audio is buffered, or once the first
                // packet has waited as long as the target delay.
                if last - first + 1 < target && waited < target * FRAME_MS {
                    out.fill(0);
                    return Frame::Silent;
                }
                self.first_arrival = None;
                self.missing_run = 0;
                first
            }
        };

        let kind = if let Some(packet) = self.packets.remove(&next) {
            self.missing_run = 0;
            match self.decoder.decode(&packet, out) {
                Ok(()) => Frame::Audio,
                Err(_) => {
                    let _ = self.decoder.conceal(out);
                    Frame::Concealed
                }
            }
        } else {
            self.missing_run += 1;
            if self.packets.is_empty() && self.missing_run > STOP_AFTER_MISSING {
                // The talk spurt ended (or the link died): stop, and buffer
                // afresh when audio comes back.
                self.next = None;
                self.missing_run = 0;
                out.fill(0);
                return Frame::Silent;
            }
            let repaired = match self.packets.get(&next.wrapping_add(1)) {
                Some(following) => self.decoder.decode_fec(following, out).is_ok(),
                None => false,
            };
            if !repaired && self.decoder.conceal(out).is_err() {
                out.fill(0);
            }
            Frame::Concealed
        };
        let mut next = next.wrapping_add(1);

        // Holding more than we need adds latency: skip a frame now and then
        // until we are back at the target.
        let held = self
            .packets
            .last_key_value()
            .map(|(&last, _)| last.saturating_sub(next) + 1)
            .unwrap_or(0);
        if held > target + 2 {
            self.deep_run += 1;
            // Far too much (after a burst): catch up quickly. A little too
            // much: drop one frame in five, which is barely audible.
            let every = if held > target * 2 + 4 { 1 } else { 5 };
            if self.deep_run >= every {
                self.deep_run = 0;
                self.packets.remove(&next);
                next = next.wrapping_add(1);
            }
        } else {
            self.deep_run = 0;
        }
        self.packets.retain(|&seq, _| seq >= next);
        self.next = Some(next);
        kind
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::opus::{Encoder, MAX_PACKET};

    fn packets(n: usize) -> Vec<Vec<u8>> {
        let mut enc = Encoder::new(32_000, 10).unwrap();
        let mut buf = [0u8; MAX_PACKET];
        (0..n)
            .map(|f| {
                let mut pcm = [0i16; FRAME_SAMPLES];
                for (i, s) in pcm.iter_mut().enumerate() {
                    let t = (f * FRAME_SAMPLES + i) as f32 / 48_000.0;
                    *s = ((t * 300.0 * std::f32::consts::TAU).sin() * 6000.0) as i16;
                }
                let n = enc.encode(&pcm, &mut buf).unwrap().unwrap();
                buf[..n].to_vec()
            })
            .collect()
    }

    #[test]
    fn plays_in_order_and_repairs_a_loss() {
        let pk = packets(40);
        let mut jb = JitterBuffer::new().unwrap();
        let t0 = Instant::now();
        let mut out = [0i16; FRAME_SAMPLES];
        let mut kinds = vec![];
        for (i, p) in pk.iter().enumerate() {
            let now = t0 + Duration::from_millis(i as u64 * 20);
            if i != 10 {
                jb.push(i as u32, p, now);
            }
            kinds.push(jb.pop(&mut out, now));
        }
        let audio = kinds.iter().filter(|k| **k == Frame::Audio).count();
        let concealed = kinds.iter().filter(|k| **k == Frame::Concealed).count();
        assert_eq!(concealed, 1, "{kinds:?}");
        assert!(audio >= 37, "{kinds:?}");
    }

    #[test]
    fn stops_after_talk_spurt_and_restarts() {
        let pk = packets(60);
        let mut jb = JitterBuffer::new().unwrap();
        let t0 = Instant::now();
        let mut out = [0i16; FRAME_SAMPLES];
        // Frames 0..10, then silence (DTX) until 40, then 40..60.
        let mut silent_mid = 0;
        for i in 0..60u32 {
            let now = t0 + Duration::from_millis(i as u64 * 20);
            if !(10..40).contains(&i) {
                jb.push(i, &pk[i as usize], now);
            }
            let k = jb.pop(&mut out, now);
            if (25..40).contains(&i) && k == Frame::Silent {
                silent_mid += 1;
            }
        }
        assert!(silent_mid > 10, "should go quiet during the gap");
        assert_eq!(
            jb.pop(&mut out, t0 + Duration::from_millis(1200)),
            Frame::Concealed
        );
    }

    #[test]
    fn trims_excess_latency() {
        let pk = packets(60);
        let mut jb = JitterBuffer::new().unwrap();
        let t0 = Instant::now();
        let mut out = [0i16; FRAME_SAMPLES];
        // A burst: 20 frames arrive at once, then one per tick.
        for i in 0..20u32 {
            jb.push(i, &pk[i as usize], t0);
        }
        for i in 20..60u32 {
            let now = t0 + Duration::from_millis((i - 19) as u64 * 20);
            jb.push(i, &pk[i as usize], now);
            jb.pop(&mut out, now);
        }
        let held = jb.packets.len() as u32;
        assert!(held <= jb.target() + 3, "still holding {held} frames");
    }
}
