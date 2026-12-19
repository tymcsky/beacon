//! A small streaming linear resampler, for sound cards that don't run at
//! 48 kHz. Linear interpolation is plenty for voice.

#[derive(Debug, Clone)]
pub struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// Position of the next output sample between `prev` and `cur`.
    pos: f64,
    prev: f32,
    cur: f32,
}

impl Resampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        Self {
            step: from_rate as f64 / to_rate as f64,
            pos: 1.0,
            prev: 0.0,
            cur: 0.0,
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.step == 1.0
    }

    /// Feeds input samples, calling `emit` for each output sample.
    pub fn push(&mut self, input: &[f32], mut emit: impl FnMut(f32)) {
        for &s in input {
            self.prev = self.cur;
            self.cur = s;
            self.pos -= 1.0;
            while self.pos < 1.0 {
                emit(self.prev + (self.cur - self.prev) * self.pos.max(0.0) as f32);
                self.pos += self.step;
            }
        }
    }

    /// Fills `out`, pulling input samples from `src` as needed.
    pub fn pull(&mut self, out: &mut [f32], mut src: impl FnMut() -> f32) {
        for o in out {
            while self.pos >= 1.0 {
                self.prev = self.cur;
                self.cur = src();
                self.pos -= 1.0;
            }
            *o = self.prev + (self.cur - self.prev) * self.pos as f32;
            self.pos += self.step;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_rate_conversion_counts() {
        let mut r = Resampler::new(44_100, 48_000);
        let mut n = 0;
        r.push(&vec![0.5; 44_100], |_| n += 1);
        assert!((n as i64 - 48_000).abs() <= 2, "{n}");
    }

    #[test]
    fn pull_rate_conversion_counts() {
        let mut r = Resampler::new(48_000, 44_100);
        let mut pulled = 0;
        let mut out = vec![0.0; 44_100];
        r.pull(&mut out, || {
            pulled += 1;
            0.25
        });
        assert!((pulled as i64 - 48_000).abs() <= 2, "{pulled}");
        assert!(out[100..].iter().all(|&s| (s - 0.25).abs() < 1e-6));
    }

    #[test]
    fn same_rate_is_identity_after_one_sample() {
        let mut r = Resampler::new(48_000, 48_000);
        let mut out = vec![];
        r.push(&[1.0, 2.0, 3.0], |s| out.push(s));
        assert_eq!(out, vec![0.0, 1.0, 2.0]);
    }
}
