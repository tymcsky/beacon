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
    last_transit: Option<f64>,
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
        // In f64: counters start at a random number, and f32 would round one
        // in the billions to the nearest second or two.
        let arrival = now.duration_since(self.epoch).as_secs_f64() * 1000.0;
        let transit = arrival - seq as f64 * FRAME_MS as f64;
        if let Some(last) = self.last_transit {
            let d = (transit - last).abs() as f32;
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

        let mut advance = true;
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
            // Nothing newer has arrived either: the packet is late, not
            // lost. Wait for it instead of skipping it, which deepens the
            // buffer by one frame exactly when the network shows it needs
            // more (packets that came later would only be thrown away).
            if self.packets.is_empty() {
                advance = false;
            }
            Frame::Concealed
        };
        let mut next = if advance { next.wrapping_add(1) } else { next };

        // Holding more than we need adds latency: skip a frame now and then
        // until we are back at the target. Skip quiet frames where we can,
        // which can't be heard; decoding the skipped frame keeps the
        // decoder's state continuous.
        let held = self
            .packets
            .last_key_value()
            .map(|(&last, _)| last.saturating_sub(next) + 1)
            .unwrap_or(0);
        if advance && held > target + 2 {
            self.deep_run += 1;
            let far = held > target * 2 + 4;
            let quiet = is_quiet(out);
            // Far too much (after a burst): catch up now. A little too
            // much: wait for a quiet frame, or drop one in 25.
            if (far || quiet || self.deep_run >= 25)
                && let Some(packet) = self.packets.remove(&next)
            {
                let mut skipped = [0i16; FRAME_SAMPLES];
                if self.decoder.decode(&packet, &mut skipped).is_ok() && !quiet {
                    // Play the frame after instead: the decoder's state
                    // stays continuous, and only the output jumps.
                    *out = skipped;
                }
                self.deep_run = 0;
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

/// Whether a decoded frame is near silence (RMS under about -50 dBFS).
fn is_quiet(pcm: &[i16; FRAME_SAMPLES]) -> bool {
    let sum: i64 = pcm.iter().map(|&s| (s as i64) * (s as i64)).sum();
    sum < 100 * 100 * FRAME_SAMPLES as i64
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
        // The loss is noticed when nothing newer has arrived yet, so the
        // buffer first waits one frame for it, then repairs it from FEC.
        assert_eq!(concealed, 2, "{kinds:?}");
        assert!(audio >= 37, "{kinds:?}");
    }

    /// Voice counters start at a random number, often in the billions, and
    /// calls last for hours: neither may look like jitter, or everyone is
    /// heard later than needed.
    #[test]
    fn steady_packets_need_no_extra_delay() {
        for (start, hours) in [(0u32, 0u64), (1_234_567_890, 0), (2_000_000_000, 10)] {
            let mut jb = JitterBuffer::new().unwrap();
            let t0 = Instant::now() + Duration::from_secs(hours * 3600);
            for i in 0..500u32 {
                jb.push(
                    start + i,
                    &[0; 10],
                    t0 + Duration::from_millis(i as u64 * 20),
                );
            }
            assert_eq!(
                jb.target(),
                MIN_TARGET,
                "counter from {start}, {hours} h in"
            );
        }
    }

    /// And real jitter is still seen with such a counter.
    #[test]
    fn jitter_is_measured_with_a_large_counter() {
        let mut jb = JitterBuffer::new().unwrap();
        let t0 = Instant::now();
        for i in 0..500u32 {
            let late = if i % 2 == 0 { 0 } else { 30 };
            let at = t0 + Duration::from_millis(i as u64 * 20 + late);
            jb.push(1_234_567_890 + i, &[0; 10], at);
        }
        assert!((3..=5).contains(&jb.target()), "{}", jb.target());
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
        let pk = packets(200);
        let mut jb = JitterBuffer::new().unwrap();
        let t0 = Instant::now();
        let mut out = [0i16; FRAME_SAMPLES];
        // A burst: 20 frames arrive at once, then one per tick. The sound
        // never pauses, so the last bit of excess goes one frame in 25.
        for i in 0..20u32 {
            jb.push(i, &pk[i as usize], t0);
        }
        for i in 20..200u32 {
            let now = t0 + Duration::from_millis((i - 19) as u64 * 20);
            jb.push(i, &pk[i as usize], now);
            jb.pop(&mut out, now);
        }
        let held = jb.packets.len() as u32;
        assert!(held <= jb.target() + 3, "still holding {held} frames");
    }
}

#[cfg(test)]
mod sim {
    use std::time::Duration;

    use super::*;
    use crate::opus::{Encoder, MAX_PACKET};

    /// Plays `secs` of speech through a jittery network into a sound card
    /// that asks for `callback_ms` at a time; returns (glitches, avg delay ms).
    pub(super) fn run(
        secs: u32,
        callback_ms: u32,
        jitter_ms: u32,
        drift_ppm: i64,
        seed: u64,
    ) -> (u32, u32) {
        let mut rng = seed;
        let mut rand = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng % 10_000) as f64 / 10_000.0
        };
        let mut enc = Encoder::new(32_000, 10).unwrap();
        let mut buf = [0u8; MAX_PACKET];
        let frames = secs * 50;
        let t0 = Instant::now();
        // Sender: frame i captured at i*20ms on its own clock, then delayed.
        let mut arrivals = vec![];
        let mut last_arrival = 0f64;
        for i in 0..frames {
            let mut pcm = [0i16; FRAME_SAMPLES];
            for (k, s) in pcm.iter_mut().enumerate() {
                let t = (i as usize * FRAME_SAMPLES + k) as f32 / 48_000.0;
                *s = ((t * 300.0 * std::f32::consts::TAU).sin() * 6000.0) as i16;
            }
            let n = enc.encode(&pcm, &mut buf).unwrap().unwrap();
            let sent = i as f64 * 20.0 * (1.0 + drift_ppm as f64 / 1e6);
            let mut delay = 30.0 + rand() * jitter_ms as f64;
            if rand() < 0.02 {
                delay += jitter_ms as f64 * 2.0; // wifi spike
            }
            // In order, like one network path.
            let at = (sent + delay).max(last_arrival);
            last_arrival = at;
            arrivals.push((at, i, buf[..n].to_vec()));
        }
        let mut jb = JitterBuffer::new().unwrap();
        let mut out = [0i16; FRAME_SAMPLES];
        let mut next_pkt = 0;
        let mut glitches = 0;
        let mut started = false;
        let mut samples_left = 0usize;
        let mut played = 0u32;
        let mut delay_sum = 0f64;
        let mut t = 0f64;
        let end = frames as f64 * 20.0 + 200.0;
        while t < end {
            while next_pkt < arrivals.len() && arrivals[next_pkt].0 <= t {
                let (at, seq, ref p) = arrivals[next_pkt];
                jb.push(seq, p, t0 + Duration::from_micros((at * 1000.0) as u64));
                next_pkt += 1;
            }
            let now = t0 + Duration::from_micros((t * 1000.0) as u64);
            let mut need = (callback_ms * 48) as usize;
            while need > 0 {
                if samples_left == 0 {
                    let before = jb.next;
                    let k = jb.pop(&mut out, now);
                    if k != Frame::Silent {
                        started = true;
                        if let Some(seq) = before {
                            played += 1;
                            delay_sum += t - seq as f64 * 20.0;
                        }
                    }
                    if started && k == Frame::Concealed {
                        glitches += 1;
                    }
                    if let (Some(b), Some(a)) = (before, jb.next)
                        && a > b + 1
                    {
                        glitches += 1; // dropped a frame
                    }
                    samples_left = FRAME_SAMPLES;
                }
                let take = need.min(samples_left);
                samples_left -= take;
                need -= take;
            }
            t += callback_ms as f64;
        }
        (glitches, (delay_sum / played.max(1) as f64) as u32)
    }

    /// Before the buffer could grow mid-stream, this was 400-1200 a minute.
    #[test]
    fn few_glitches_on_a_jittery_network() {
        for (cb, j) in [(10, 20), (30, 20), (40, 40)] {
            let (glitches, delay) = run(20, cb, j, 200, 0x2545f4914f6cdd1d);
            assert!(
                glitches <= 10,
                "callback {cb}ms jitter {j}ms: {glitches} glitches"
            );
            assert!(delay < 250, "callback {cb}ms jitter {j}ms: {delay}ms delay");
        }
    }

    #[test]
    #[ignore = "prints a table: cargo test -p beacon-media --release report -- --ignored --nocapture"]
    fn report() {
        for (cb, j) in [(10, 5), (10, 20), (10, 40), (20, 20), (30, 20), (40, 40)] {
            let (g, d) = run(60, cb, j, 200, 0x9e3779b97f4a7c15);
            println!("callback {cb}ms jitter {j}ms: {g} glitches/min, delay {d}ms");
        }
    }
}

#[cfg(test)]
mod muted {
    use std::time::Duration;

    use super::*;
    use crate::opus::{Encoder, MAX_PACKET};

    /// A muted friend sends silence, then DTX updates: the listener must
    /// hear silence, not concealment noise between them.
    #[test]
    fn muted_sender_is_silent() {
        let mut enc = Encoder::new(32_000, 10).unwrap();
        let mut jb = JitterBuffer::new().unwrap();
        let mut buf = [0u8; MAX_PACKET];
        let t0 = Instant::now();
        let mut out = [0i16; FRAME_SAMPLES];
        let pcm = [0i16; FRAME_SAMPLES];
        for i in 0..250u32 {
            let now = t0 + Duration::from_millis(i as u64 * 20);
            if let Some(n) = enc.encode(&pcm, &mut buf).unwrap() {
                jb.push(i, &buf[..n], now);
            }
            jb.pop(&mut out, now);
            let peak = out.iter().map(|s| s.unsigned_abs()).max().unwrap();
            assert!(peak < 50, "frame {i}: peak {peak}");
        }
    }
}
