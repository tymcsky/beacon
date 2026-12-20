//! A small streaming windowed-sinc resampler, for sound cards that don't run
//! at 48 kHz (44.1 kHz is common). Linear interpolation muffles the highs and
//! folds aliases back into the band; a 32-tap windowed sinc keeps voice
//! clean to about 20 kHz for a fraction of a millisecond of delay.

use std::collections::VecDeque;

/// Filter taps per output sample.
const TAPS: usize = 32;
/// Sub-sample positions in the filter table; between them we interpolate.
const PHASES: usize = 256;

#[derive(Debug, Clone)]
pub struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// Position of the next output sample, in input samples, relative to
    /// the first sample in `history`.
    pos: f64,
    history: VecDeque<f32>,
    /// `PHASES + 1` rows of `TAPS` coefficients.
    table: Vec<f32>,
}

impl Resampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        let step = from_rate as f64 / to_rate as f64;
        // Low-pass at the lower of the two Nyquists, a little under it.
        let cutoff = 0.92 * (1.0 / step).min(1.0);
        let half = TAPS as f64 / 2.0;
        let mut table = Vec::with_capacity((PHASES + 1) * TAPS);
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let mut row = [0f64; TAPS];
            let mut sum = 0.0;
            for (k, c) in row.iter_mut().enumerate() {
                // Distance from tap k to the output position.
                let x = k as f64 - (half - 1.0) - frac;
                let sinc = if x.abs() < 1e-9 {
                    1.0
                } else {
                    (std::f64::consts::PI * cutoff * x).sin() / (std::f64::consts::PI * cutoff * x)
                };
                // Blackman window over the taps.
                let w = x / half;
                let window = if w.abs() >= 1.0 {
                    0.0
                } else {
                    0.42 + 0.5 * (std::f64::consts::PI * w).cos()
                        + 0.08 * (2.0 * std::f64::consts::PI * w).cos()
                };
                *c = sinc * window;
                sum += *c;
            }
            // Unity gain at DC for every phase.
            table.extend(row.iter().map(|c| (c / sum) as f32));
        }
        Self {
            step,
            // Start with half a filter of silence behind us.
            pos: half - 1.0,
            history: std::iter::repeat_n(0.0, TAPS).collect(),
            table,
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.step == 1.0
    }

    /// One output sample at `pos`; needs `history` to reach `pos + TAPS/2`.
    fn sample_at(&self, pos: f64) -> f32 {
        let base = pos.floor();
        let frac = pos - base;
        let first = base as usize + 1 - TAPS / 2;
        let p = frac * PHASES as f64;
        let pi = p.floor() as usize;
        let t = (p - pi as f64) as f32;
        let a = &self.table[pi * TAPS..(pi + 1) * TAPS];
        let b = &self.table[(pi + 1) * TAPS..(pi + 2) * TAPS];
        let mut acc = 0f32;
        for k in 0..TAPS {
            let c = a[k] + (b[k] - a[k]) * t;
            acc += c * self.history[first + k];
        }
        acc
    }

    fn ready(&self) -> bool {
        (self.pos.floor() as usize) + TAPS / 2 < self.history.len()
    }

    /// Drops input we will never look at again.
    fn trim(&mut self) {
        let keep_from = (self.pos.floor() as usize + 1).saturating_sub(TAPS / 2);
        if keep_from > 0 {
            self.history.drain(..keep_from);
            self.pos -= keep_from as f64;
        }
    }

    /// Feeds input samples, calling `emit` for each output sample.
    pub fn push(&mut self, input: &[f32], mut emit: impl FnMut(f32)) {
        for &s in input {
            self.history.push_back(s);
            while self.ready() {
                emit(self.sample_at(self.pos));
                self.pos += self.step;
            }
            self.trim();
        }
    }

    /// Fills `out`, pulling input samples from `src` as needed.
    pub fn pull(&mut self, out: &mut [f32], mut src: impl FnMut() -> f32) {
        for o in out {
            while !self.ready() {
                self.history.push_back(src());
            }
            *o = self.sample_at(self.pos);
            self.pos += self.step;
            self.trim();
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
        assert!((n as i64 - 48_000).abs() <= 20, "{n}");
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
        assert!((pulled as i64 - 48_000).abs() <= 20, "{pulled}");
        assert!(out[100..].iter().all(|&s| (s - 0.25).abs() < 1e-3));
    }

    /// Amplitude of a tone after resampling, and of what leaks elsewhere.
    fn tone_through(from: u32, to: u32, hz: f64) -> (f64, f64) {
        let mut r = Resampler::new(from, to);
        let input: Vec<f32> = (0..from as usize)
            .map(|i| (i as f64 / from as f64 * hz * std::f64::consts::TAU).sin() as f32 * 0.5)
            .collect();
        let mut out = vec![];
        r.push(&input, |s| out.push(s as f64));
        let out = &out[to as usize / 10..to as usize * 9 / 10];
        // Project onto the tone to split signal from everything else.
        let (mut c, mut s) = (0.0, 0.0);
        let start = to as usize / 10;
        for (i, &y) in out.iter().enumerate() {
            let ph = (start + i) as f64 / to as f64 * hz * std::f64::consts::TAU;
            c += y * ph.cos();
            s += y * ph.sin();
        }
        let n = out.len() as f64;
        let amp = 2.0 * (c * c + s * s).sqrt() / n;
        let total: f64 = out.iter().map(|y| y * y).sum::<f64>() / n;
        let residual = (total - amp * amp / 2.0).max(0.0).sqrt();
        (amp, residual)
    }

    #[test]
    fn keeps_highs_and_stays_clean() {
        // Speech sibilance lives at 4-12 kHz: keep it, without aliases.
        for (from, to) in [(44_100, 48_000), (48_000, 44_100)] {
            for hz in [1_000.0, 6_000.0, 12_000.0] {
                let (amp, residual) = tone_through(from, to, hz);
                assert!(
                    (amp - 0.5).abs() < 0.02,
                    "{from}->{to} {hz} Hz: amplitude {amp}"
                );
                assert!(
                    residual < 0.005,
                    "{from}->{to} {hz} Hz: residual {residual}"
                );
            }
        }
    }
}
