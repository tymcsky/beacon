//! Playback: one [`JitterBuffer`] per remote speaker (and per screenshare
//! being watched), mixed on demand in the output device callback, so audio
//! goes out the moment the device asks for it, with no extra queue between.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use anyhow::{Context, Result, anyhow};
use beacon_core::PublicKey;
use cpal::{
    Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, StreamTrait},
};
use tracing::{info, warn};

use super::{EchoCanceller, QUIET_RMS, Shared, configs, rms};
use crate::{
    jitter::{Frame, JitterBuffer},
    opus::{FRAME_SAMPLES, SAMPLE_RATE},
    resample::Resampler,
};

pub(super) struct PeerAudio {
    jitter: JitterBuffer,
    pub(super) loud_at: Option<Instant>,
}

/// Mixes every remote speaker into one 48 kHz mono signal, 20 ms at a time.
#[derive(Default)]
pub(super) struct Mixer {
    /// The echo canceller and its on switch, fed everything we play.
    pub(super) echo: Option<(Arc<Mutex<EchoCanceller>>, Arc<AtomicBool>)>,
    pub(super) peers: HashMap<PublicKey, PeerAudio>,
    pub(super) volumes: HashMap<PublicKey, f32>,
    /// Screenshare audio, apart from voice: its own jitter buffers and
    /// volumes, and it never counts as speaking.
    pub(super) screens: HashMap<PublicKey, PeerAudio>,
    pub(super) screen_volumes: HashMap<PublicKey, f32>,
    /// Soundboard clips playing now.
    pub(super) clips: Clips,
    frame: Vec<f32>,
    pos: usize,
}

impl Mixer {
    /// A mixer that feeds everything it plays to `echo` while `on` is set.
    pub(super) fn with_echo(echo: Arc<Mutex<EchoCanceller>>, on: Arc<AtomicBool>) -> Self {
        Mixer {
            echo: Some((echo, on)),
            ..Mixer::default()
        }
    }

    pub(super) fn push(&mut self, peer: PublicKey, seq: u32, packet: &[u8]) {
        Self::push_to(&mut self.peers, peer, seq, packet);
    }

    pub(super) fn push_to(
        streams: &mut HashMap<PublicKey, PeerAudio>,
        peer: PublicKey,
        seq: u32,
        packet: &[u8],
    ) {
        let now = Instant::now();
        let entry = match streams.entry(peer) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => match JitterBuffer::new() {
                Ok(jitter) => e.insert(PeerAudio {
                    jitter,
                    loud_at: None,
                }),
                Err(err) => {
                    warn!("no decoder: {err:#}");
                    return;
                }
            },
        };
        entry.jitter.push(seq, packet, now);
    }

    fn mix_frame(&mut self) {
        let now = Instant::now();
        self.frame.clear();
        self.frame.resize(FRAME_SAMPLES, 0.0);
        let mut pcm = [0i16; FRAME_SAMPLES];
        for (peer, p) in self.peers.iter_mut() {
            let kind = p.jitter.pop(&mut pcm, now);
            if kind == Frame::Silent {
                continue;
            }
            if kind == Frame::Audio && rms(&pcm) > QUIET_RMS * 2.0 {
                p.loud_at = Some(now);
            }
            let gain = self.volumes.get(peer).copied().unwrap_or(1.0) / 32768.0;
            for (o, &s) in self.frame.iter_mut().zip(pcm.iter()) {
                *o += s as f32 * gain;
            }
        }
        for (peer, p) in self.screens.iter_mut() {
            if p.jitter.pop(&mut pcm, now) == Frame::Silent {
                continue;
            }
            let gain = self.screen_volumes.get(peer).copied().unwrap_or(1.0) / 32768.0;
            for (o, &s) in self.frame.iter_mut().zip(pcm.iter()) {
                *o += s as f32 * gain;
            }
        }
        self.clips.mix_into(&mut self.frame);
        // Soft clip, so several loud friends at once don't crackle.
        for s in self.frame.iter_mut() {
            if s.abs() > 0.8 {
                *s = s.signum() * (0.8 + 0.2 * ((s.abs() - 0.8) / 0.2).tanh());
            }
        }
        if let Some((echo, on)) = &self.echo
            && on.load(Ordering::Relaxed)
        {
            echo.lock().unwrap().render(&self.frame);
        }
        self.pos = 0;
    }

    fn next_sample(&mut self) -> f32 {
        if self.pos >= self.frame.len() {
            self.mix_frame();
        }
        let s = self.frame[self.pos];
        self.pos += 1;
        s
    }
}

/// Most soundboard clips that play at once; another one replaces the oldest.
const MAX_PLAYING_CLIPS: usize = 4;

/// Soundboard clips being played, with one volume for all of them.
pub(super) struct Clips {
    /// Each clip and how far into it playback is. Finished ones are only
    /// dropped when the next one starts, off the audio thread, so the
    /// output callback never frees memory.
    playing: Vec<(Arc<[f32]>, usize)>,
    pub(super) volume: f32,
}

impl Default for Clips {
    fn default() -> Self {
        Clips {
            playing: Vec::with_capacity(MAX_PLAYING_CLIPS + 1),
            volume: 1.0,
        }
    }
}

impl Clips {
    /// Starts a clip of 48 kHz mono samples.
    pub(super) fn start(&mut self, pcm: Arc<[f32]>) {
        self.playing.retain(|(pcm, pos)| *pos < pcm.len());
        if self.playing.len() >= MAX_PLAYING_CLIPS {
            self.playing.remove(0);
        }
        self.playing.push((pcm, 0));
    }

    pub(super) fn stop(&mut self) {
        self.playing.clear();
    }

    fn mix_into(&mut self, frame: &mut [f32]) {
        if self.volume <= 0.0 {
            // Muted: skip ahead, so unmuting doesn't replay old clips.
            for (pcm, pos) in &mut self.playing {
                *pos = (*pos + frame.len()).min(pcm.len());
            }
            return;
        }
        for (pcm, pos) in &mut self.playing {
            let end = (*pos + frame.len()).min(pcm.len());
            for (o, &s) in frame.iter_mut().zip(&pcm[*pos..end]) {
                *o += s * self.volume;
            }
            *pos = end;
        }
    }
}

struct Playback {
    shared: Arc<Shared>,
    channels: usize,
    resampler: Resampler,
    mono: Vec<f32>,
}

impl Playback {
    fn fill<T>(&mut self, out: &mut [T])
    where
        T: Sample + FromSample<f32>,
    {
        let ch = self.channels.max(1);
        let frames = out.len() / ch;
        self.mono.resize(frames, 0.0);
        {
            let mut mixer = self.shared.mixer.lock().unwrap();
            if self.resampler.is_passthrough() {
                for s in self.mono.iter_mut() {
                    *s = mixer.next_sample();
                }
            } else {
                self.resampler.pull(&mut self.mono, || mixer.next_sample());
            }
        }
        let deaf = self.shared.deafened.load(Ordering::Relaxed);
        for (frame, &s) in out.chunks_mut(ch).zip(self.mono.iter()) {
            let v = if deaf { 0.0 } else { s };
            for o in frame {
                *o = T::from_sample(v);
            }
        }
    }
}

pub(super) fn open_output(device: &Device, shared: Arc<Shared>) -> Result<Stream> {
    let supported = device.default_output_config().context("speaker config")?;
    let rate = supported.sample_rate();
    let channels = supported.channels();
    let format = supported.sample_format();
    let playback = Arc::new(Mutex::new(Playback {
        shared,
        channels: channels as usize,
        resampler: Resampler::new(SAMPLE_RATE, rate),
        mono: Vec::new(),
    }));
    let mut last_err = None;
    for config in configs(rate, channels) {
        let stream = match format {
            SampleFormat::F32 => build_output::<f32>(device, &config, playback.clone()),
            SampleFormat::I16 => build_output::<i16>(device, &config, playback.clone()),
            SampleFormat::I32 => build_output::<i32>(device, &config, playback.clone()),
            SampleFormat::U16 => build_output::<u16>(device, &config, playback.clone()),
            other => return Err(anyhow!("unsupported speaker format {other:?}")),
        };
        match stream {
            Ok(stream) => {
                stream.play()?;
                info!(rate, channels, buffer = ?config.buffer_size, "speakers open");
                return Ok(stream);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("could not open speakers")))
}

fn build_output<T>(
    device: &Device,
    config: &StreamConfig,
    playback: Arc<Mutex<Playback>>,
) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    Ok(device.build_output_stream::<T, _, _>(
        *config,
        move |data: &mut [T], _| playback.lock().unwrap().fill(data),
        |e| warn!("speaker error: {e}"),
        None,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opus::{Encoder, MAX_PACKET};

    #[test]
    fn mixer_plays_two_speakers() {
        let a = beacon_core::SecretKey::generate().public();
        let b = beacon_core::SecretKey::generate().public();
        let mut enc_a = Encoder::new(32_000, 10).unwrap();
        let mut enc_b = Encoder::new(32_000, 10).unwrap();
        let mut mixer = Mixer::default();
        let mut buf = [0u8; MAX_PACKET];
        let mut peak = 0f32;
        for f in 0..30u32 {
            let mut pcm = [0i16; FRAME_SAMPLES];
            for (i, s) in pcm.iter_mut().enumerate() {
                let t = (f as usize * FRAME_SAMPLES + i) as f32 / 48_000.0;
                *s = ((t * 220.0 * std::f32::consts::TAU).sin() * 9000.0) as i16;
            }
            let n = enc_a.encode(&pcm, &mut buf).unwrap().unwrap();
            mixer.push(a, f, &buf[..n]);
            let n = enc_b.encode(&pcm, &mut buf).unwrap().unwrap();
            mixer.push(b, f, &buf[..n]);
            for _ in 0..FRAME_SAMPLES {
                peak = peak.max(mixer.next_sample().abs());
            }
        }
        assert!(peak > 0.3, "peak {peak}");
        assert!(peak <= 1.0);
    }

    #[test]
    fn screen_audio_plays_but_isnt_speaking_and_has_its_own_volume() {
        let a = beacon_core::SecretKey::generate().public();
        let mut enc = Encoder::new(64_000, 0).unwrap();
        enc.set_music();
        let mut mixer = Mixer::default();
        let mut buf = [0u8; MAX_PACKET];
        let mut run = |mixer: &mut Mixer, from: u32| {
            let mut peak = 0f32;
            for f in from..from + 30 {
                let mut pcm = [0i16; FRAME_SAMPLES];
                for (i, s) in pcm.iter_mut().enumerate() {
                    let t = (f as usize * FRAME_SAMPLES + i) as f32 / 48_000.0;
                    *s = ((t * 330.0 * std::f32::consts::TAU).sin() * 9000.0) as i16;
                }
                let n = enc.encode(&pcm, &mut buf).unwrap().unwrap();
                Mixer::push_to(&mut mixer.screens, a, f, &buf[..n]);
                for _ in 0..FRAME_SAMPLES {
                    peak = peak.max(mixer.next_sample().abs());
                }
            }
            peak
        };
        let peak = run(&mut mixer, 0);
        assert!(peak > 0.15, "peak {peak}");
        assert!(mixer.peers.is_empty(), "screen audio isn't a speaker");
        mixer.screen_volumes.insert(a, 0.0);
        let muted = run(&mut mixer, 30);
        assert!(muted < 0.01, "muted peak {muted}");
    }

    #[test]
    fn clips_play_at_their_volume_and_end() {
        let mut mixer = Mixer::default();
        let clip: Arc<[f32]> = vec![0.25; FRAME_SAMPLES + 100].into();
        mixer.clips.start(clip.clone());
        mixer.clips.volume = 2.0;
        let first: Vec<f32> = (0..FRAME_SAMPLES).map(|_| mixer.next_sample()).collect();
        assert!(first.iter().all(|&s| (s - 0.5).abs() < 1e-6));
        let second: Vec<f32> = (0..FRAME_SAMPLES).map(|_| mixer.next_sample()).collect();
        assert!(second[..100].iter().all(|&s| (s - 0.5).abs() < 1e-6));
        assert!(second[100..].iter().all(|&s| s == 0.0), "clip ended");
        // At most a few at once: the oldest gives way.
        for _ in 0..MAX_PLAYING_CLIPS + 2 {
            mixer.clips.start(clip.clone());
        }
        assert_eq!(mixer.clips.playing.len(), MAX_PLAYING_CLIPS);
    }

    #[test]
    fn muted_clips_are_silent_and_skipped() {
        let mut mixer = Mixer::default();
        mixer.clips.volume = 0.0;
        mixer.clips.start(vec![0.25; FRAME_SAMPLES * 2].into());
        let peak = (0..FRAME_SAMPLES)
            .map(|_| mixer.next_sample().abs())
            .fold(0f32, f32::max);
        assert_eq!(peak, 0.0);
        mixer.clips.volume = 1.0;
        let after: Vec<f32> = (0..FRAME_SAMPLES).map(|_| mixer.next_sample()).collect();
        assert!(after.iter().all(|&s| s > 0.2), "picks up where it would be");
    }
}
