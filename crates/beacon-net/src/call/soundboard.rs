//! Playing soundboard sounds in a call.
//!
//! Sounds never travel as audio. Playing one sends a [`Control::Sound`]
//! naming it to everyone in the call, and each app plays its own copy of
//! the clip, mixed with the call's voices. That costs a few bytes instead of
//! a stream, and every listener's own soundboard volume and mute apply.
//!
//! Each person may start a few sounds in a burst and then about one a
//! second, as each listener counts it, so nobody can flood the call.
//! Versions from before the soundboard skip the message.

use beacon_core::{Sound, SoundId};

use super::*;

/// Sounds one person may start back to back.
const SOUND_BURST: f32 = 4.0;
/// After a burst, one more sound is allowed this often.
const SOUND_REFILL: Duration = Duration::from_millis(1200);

/// Counts how fast one person starts sounds: a token bucket.
#[derive(Debug, Clone, Copy)]
pub(super) struct SoundLimiter {
    tokens: f32,
    last: Instant,
}

impl SoundLimiter {
    fn new(now: Instant) -> Self {
        SoundLimiter {
            tokens: SOUND_BURST,
            last: now,
        }
    }

    /// Takes one sound's worth, if there is one.
    fn allow(&mut self, now: Instant) -> bool {
        let earned =
            now.saturating_duration_since(self.last).as_secs_f32() / SOUND_REFILL.as_secs_f32();
        self.tokens = (self.tokens + earned).min(SOUND_BURST);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// How fast each person in the call, us included, starts sounds.
#[derive(Default)]
pub(super) struct CallSounds(Mutex<HashMap<PublicKey, SoundLimiter>>);

impl CallSounds {
    fn allow(&self, peer: PublicKey, now: Instant) -> bool {
        self.0
            .lock()
            .unwrap()
            .entry(peer)
            .or_insert_with(|| SoundLimiter::new(now))
            .allow(now)
    }
}

impl Call {
    /// Plays a sound from the call's server's board for everyone in the
    /// call. Returns it, so the app can play it for us too.
    pub fn play_sound(&self, id: SoundId) -> Result<Sound> {
        let call = &self.0;
        let sound = call
            .sound(id)
            .ok_or_else(|| anyhow!("that sound is no longer on the board"))?;
        if !call.sounds.allow(call.me, Instant::now()) {
            bail!("slow down: too many sounds at once");
        }
        for link in call.links.lock().unwrap().values() {
            let _ = link.shared.control.try_send(Control::Sound { id });
        }
        Ok(sound)
    }
}

impl CallState {
    /// A peer played a sound: tell the app, unless they are going too fast
    /// or it isn't on this server's board.
    pub(super) fn on_sound(&self, peer: PublicKey, id: SoundId) {
        if !self.sounds.allow(peer, Instant::now()) {
            debug!(peer = %peer.fmt_short(), "ignoring sound: too many too fast");
            return;
        }
        match self.sound(id) {
            Some(sound) => self.emit(CallEvent::Sound { peer, sound }),
            None => debug!(peer = %peer.fmt_short(), %id, "ignoring unknown sound"),
        }
    }

    fn sound(&self, id: SoundId) -> Option<Sound> {
        let node = self.inner.upgrade()?.node();
        node.store(|s| s.sound(self.server, id)).ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_is_allowed_then_about_one_a_second() {
        let t0 = Instant::now();
        let mut limiter = SoundLimiter::new(t0);
        for _ in 0..SOUND_BURST as u32 {
            assert!(limiter.allow(t0));
        }
        assert!(!limiter.allow(t0), "burst used up");
        assert!(!limiter.allow(t0 + SOUND_REFILL / 2));
        assert!(limiter.allow(t0 + SOUND_REFILL + SOUND_REFILL / 2));
        // A long pause refills the burst, but no further.
        let later = t0 + SOUND_REFILL * 100;
        for _ in 0..SOUND_BURST as u32 {
            assert!(limiter.allow(later));
        }
        assert!(!limiter.allow(later));
    }

    #[test]
    fn each_person_has_their_own_limit() {
        let sounds = CallSounds::default();
        let a = beacon_core::SecretKey::generate().public();
        let b = beacon_core::SecretKey::generate().public();
        let now = Instant::now();
        for _ in 0..SOUND_BURST as u32 {
            assert!(sounds.allow(a, now));
        }
        assert!(!sounds.allow(a, now));
        assert!(sounds.allow(b, now));
    }
}
