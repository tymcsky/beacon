//! Congestion control for calls: BBR3, kept from mistaking a quiet link for
//! a slow one.
//!
//! BBR sends at the rate it has seen delivered. A link that carried only
//! voice, or a small picture, has delivered little, and `noq`'s BBR can take
//! that for all it can carry: packets its own pacing holds back count as
//! proof that the link is full, so it stays there. Measured on a local link,
//! it paced at 13 kbps after a few seconds of voice, and a camera turned on
//! then showed nothing.
//!
//! [`CallBbr`] runs that BBR with a floor under its pacing rate and window,
//! enough for a picture to start and for BBR to see what the link really
//! does. The floor gives way when the link shows it is too much: it halves
//! on loss or when a queue builds, and comes back slowly after.

use std::{
    any::Any,
    sync::Arc,
    time::{Duration, Instant},
};

use noq_proto::{
    RttEstimator,
    congestion::{Bbr3Config, Controller, ControllerFactory, ControllerMetrics},
};

/// The floor on a link that shows no trouble, in bytes per second: 2.5 Mbps,
/// what a 1080p60 share starts at.
const FLOOR_MAX: f64 = 2_500_000.0 / 8.0;
/// The floor is never below this (200 kbps): voice and a minimal picture.
const FLOOR_MIN: f64 = 200_000.0 / 8.0;
/// The longest an acknowledgement may be held back by the other side.
const ACK_DELAY: Duration = Duration::from_millis(25);
/// A round trip this much over the fastest one means a queue.
const QUEUE: Duration = Duration::from_millis(60);
/// How long after the floor was lowered it is lowered again, or raised.
const LOWER_EVERY: Duration = Duration::from_millis(200);
const RAISE_EVERY: Duration = Duration::from_secs(2);

/// Makes [`CallBbr`] controllers.
#[derive(Debug, Default)]
pub(crate) struct CallBbrConfig(Arc<Bbr3Config>);

impl ControllerFactory for CallBbrConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(CallBbr {
            bbr: self.0.clone().build(now, current_mtu),
            floor: Floor::new(now),
        })
    }
}

#[derive(Debug, Clone)]
struct Floor {
    rate: f64,
    min_rtt: Option<Duration>,
    changed_at: Instant,
}

impl Floor {
    fn new(now: Instant) -> Self {
        Self {
            rate: FLOOR_MAX,
            min_rtt: None,
            changed_at: now,
        }
    }

    fn on_rtt(&mut self, now: Instant, latest: Duration, min: Duration) {
        self.min_rtt = Some(min);
        if latest > min + QUEUE.max(min / 2) {
            self.lower(now);
        } else if self.rate < FLOOR_MAX && now.duration_since(self.changed_at) > RAISE_EVERY {
            self.rate = (self.rate * 1.25).min(FLOOR_MAX);
            self.changed_at = now;
        }
    }

    fn lower(&mut self, now: Instant) {
        if now.duration_since(self.changed_at) > LOWER_EVERY {
            self.rate = (self.rate / 2.0).max(FLOOR_MIN);
            self.changed_at = now;
        }
    }

    /// What must be allowed in flight to send at the floor's rate.
    fn window(&self) -> u64 {
        // Before the first round trip BBR's initial window stands.
        self.min_rtt.map_or(0, |rtt| {
            (self.rate * (rtt + ACK_DELAY).as_secs_f64()) as u64
        })
    }
}

#[derive(Debug)]
struct CallBbr {
    bbr: Box<dyn Controller>,
    floor: Floor,
}

impl Controller for CallBbr {
    fn on_sent(&mut self, now: Instant, bytes: u64, largest_pn: u64) {
        self.bbr.on_sent(now, bytes, largest_pn);
    }

    fn on_packet_sent(&mut self, now: Instant, bytes: u16, pn: u64) {
        self.bbr.on_packet_sent(now, bytes, pn);
    }

    fn on_cwnd_limited(&mut self) {
        self.bbr.on_cwnd_limited();
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        pn: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.floor.on_rtt(now, rtt.get(), rtt.min());
        self.bbr.on_ack(now, sent, bytes, pn, app_limited, rtt);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        // While the floor sets the pace, the rate BBR sees says nothing about
        // the most the link can do: it must not take it for a full link.
        let floored = self
            .bbr
            .metrics()
            .pacing_rate
            .is_some_and(|r| r < self.floor.rate as u64);
        self.bbr.on_end_acks(
            now,
            in_flight,
            app_limited || floored,
            largest_packet_num_acked,
        );
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        is_ecn: bool,
        lost_bytes: u64,
        largest_lost_pn: u64,
    ) {
        self.floor.lower(now);
        self.bbr.on_congestion_event(
            now,
            sent,
            is_persistent_congestion,
            is_ecn,
            lost_bytes,
            largest_lost_pn,
        );
    }

    fn on_packet_lost(&mut self, lost_bytes: u16, pn: u64, now: Instant) {
        self.bbr.on_packet_lost(lost_bytes, pn, now);
    }

    fn on_spurious_congestion_event(&mut self) {
        self.bbr.on_spurious_congestion_event();
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.bbr.on_mtu_update(new_mtu);
    }

    fn on_ack_frequency_update(&mut self, threshold: u64, max_ack_delay: Duration) {
        self.bbr.on_ack_frequency_update(threshold, max_ack_delay);
    }

    fn window(&self) -> u64 {
        self.bbr.window().max(self.floor.window())
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut m = self.bbr.metrics();
        m.congestion_window = self.window();
        m.pacing_rate = m.pacing_rate.map(|r| r.max(self.floor.rate as u64));
        m
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Self {
            bbr: self.bbr.clone_box(),
            floor: self.floor.clone(),
        })
    }

    fn initial_window(&self) -> u64 {
        self.bbr.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn floor_gives_way_to_a_slow_link_and_comes_back() {
        let start = Instant::now();
        let mut f = Floor::new(start);
        // A healthy link keeps it, jitter and all.
        for i in 0..100 {
            f.on_rtt(start + 20 * i * MS, (30 + i % 40) * MS, 30 * MS);
        }
        assert_eq!(f.rate, FLOOR_MAX);
        // A queue takes it down within a second or so, but not to nothing.
        let slow = start + 2000 * MS;
        for i in 0..100 {
            f.on_rtt(slow + 20 * i * MS, 300 * MS, 30 * MS);
        }
        assert_eq!(f.rate, FLOOR_MIN);
        // One bad moment is made up for, gradually.
        let calm = slow + 2000 * MS;
        f.on_rtt(calm + 100 * MS, 30 * MS, 30 * MS);
        assert_eq!(f.rate, FLOOR_MIN);
        for i in 0..2000 {
            f.on_rtt(calm + 20 * i * MS, 30 * MS, 30 * MS);
        }
        assert_eq!(f.rate, FLOOR_MAX);
    }
}
