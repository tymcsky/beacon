//! The audio engine: microphone to Opus packets, and Opus packets from every
//! other speaker to the speakers.
//!
//! Capture: device rate and channels → mono 48 kHz → 80 Hz high-pass (desk
//! thumps, fan rumble, DC) → echo cancellation (WebRTC's AEC3, which takes
//! the call audio we play back out of the mic, for people on speakers) →
//! RNNoise noise suppression (which also gives
//! voice activity) → automatic gain toward a steady speaking level → a gate
//! that fades out between words and then stops sending → 20 ms fullband
//! Opus frames at 64 kbps, with FEC sized to the loss listeners report.
//!
//! Playback: one [`JitterBuffer`] per remote speaker, mixed on demand in the
//! output device callback, so audio goes out the moment the device asks for
//! it, with no extra queue in between.
//!
//! cpal streams can't move between threads on every platform, so they live
//! on a dedicated thread for the life of the engine.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use beacon_core::PublicKey;
use cpal::{
    BufferSize, Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use nnnoiseless::DenoiseState;
use tracing::{info, warn};

use crate::{
    jitter::{Frame, JitterBuffer},
    opus::{Encoder, FRAME_SAMPLES, MAX_PACKET, SAMPLE_RATE},
    resample::Resampler,
};

/// Voice bitrate: fullband Opus at 64 kbps is a common voice chat rate and
/// is near transparent for speech. Only sent while talking, and tiny
/// next to video.
const VOICE_BITRATE: i32 = 64_000;
/// Loss FEC is tuned for until listeners report what they see.
const INITIAL_LOSS: i32 = 3;
/// Most loss FEC is ever tuned for: beyond this FEC costs too much quality.
const MAX_LOSS: i32 = 25;
/// Default push-to-talk release delay.
pub const DEFAULT_PTT_DELAY_MS: u32 = 200;
/// After a key press, this long counts as "typing".
const TYPING_WINDOW_MS: u64 = 150;
/// While typing, frames with less voice probability than this are taken as
/// key clicks.
const TYPING_VAD: f32 = 0.7;
/// Zero frames sent after the gate closes, so the decoder ends cleanly.
const TAIL_FRAMES: u32 = 3;
/// RNNoise voice probability above which a frame counts as speech.
const VAD_THRESHOLD: f32 = 0.5;
/// Level (RMS of i16 samples) below which a frame counts as quiet.
const QUIET_RMS: f32 = 120.0;
/// Keep sending this long after speech stops, so word endings aren't cut.
const HANGOVER: Duration = Duration::from_millis(400);
/// Samples over which the gate opens (5 ms).
const FADE_IN: usize = 240;
/// How long a remote speaker stays "speaking" after their last loud frame.
const SPEAKING_HOLD: Duration = Duration::from_millis(300);
/// 10 ms at 48 kHz: the frame size of both RNNoise and the echo canceller.
const ECHO_FRAME: usize = 480;
/// Rough time from handing audio to the speakers to the mic hearing it back:
/// the 20 ms mixer frame, the output and input device buffers and the
/// resamplers. AEC3 finds the exact delay itself; this is its starting point.
const ECHO_DELAY_MS: i32 = 60;

/// An encoded 20 ms frame of our voice, ready to send.
pub type PacketSink = Box<dyn FnMut(u32, &[u8]) + Send + 'static>;

struct Shared {
    mixer: Mutex<Mixer>,
    /// Echo canceller, shared by playback (what we play) and capture (what
    /// the mic hears). Both lock it briefly, once per 10 ms.
    echo: Arc<Mutex<EchoCanceller>>,
    echo_cancel: Arc<AtomicBool>,
    /// Loss listeners report, in percent, for FEC.
    expected_loss: AtomicI32,
    auto_gain: AtomicBool,
    muted: AtomicBool,
    deafened: AtomicBool,
    noise_suppression: AtomicBool,
    speaking: AtomicBool,
    /// Push-to-talk: the mic opens only while the key is held (plus the
    /// release delay), instead of on voice activity.
    ptt: AtomicBool,
    ptt_down: AtomicBool,
    /// When the key was let go, in ms since `epoch`.
    ptt_released_ms: AtomicU64,
    ptt_delay_ms: AtomicU32,
    /// When a keyboard key last went down, in ms since `epoch` (0: never).
    typed_ms: AtomicU64,
    epoch: Instant,
}

impl Shared {
    fn new() -> Self {
        let echo = Arc::new(Mutex::new(EchoCanceller::new()));
        let echo_cancel = Arc::new(AtomicBool::new(true));
        Shared {
            mixer: Mutex::new(Mixer {
                echo: Some((echo.clone(), echo_cancel.clone())),
                ..Mixer::default()
            }),
            echo,
            echo_cancel,
            expected_loss: AtomicI32::new(INITIAL_LOSS),
            auto_gain: AtomicBool::new(true),
            muted: AtomicBool::new(false),
            deafened: AtomicBool::new(false),
            noise_suppression: AtomicBool::new(true),
            speaking: AtomicBool::new(false),
            ptt: AtomicBool::new(false),
            ptt_down: AtomicBool::new(false),
            ptt_released_ms: AtomicU64::new(0),
            ptt_delay_ms: AtomicU32::new(DEFAULT_PTT_DELAY_MS),
            typed_ms: AtomicU64::new(0),
            epoch: Instant::now(),
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }
}

/// A running audio engine. Stops when dropped.
pub struct AudioEngine {
    shared: Arc<Shared>,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
    has_input: bool,
}

/// Which devices to use, by the ids [`list_devices`] returns. `None` (or an
/// id no longer present, e.g. an unplugged headset) means the system default.
#[derive(Debug, Clone, Default)]
pub struct DeviceChoice {
    pub input: Option<String>,
    pub output: Option<String>,
}

/// An audio device, for a settings menu.
#[derive(Debug, Clone)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Microphones and speakers present now.
pub fn list_devices() -> Result<(Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>)> {
    let host = cpal::default_host();
    let default_in = host.default_input_device().and_then(|d| d.id().ok());
    let default_out = host.default_output_device().and_then(|d| d.id().ok());
    let collect = |devices: Vec<Device>, default: &Option<cpal::DeviceId>| {
        devices
            .into_iter()
            .filter_map(|d| {
                let id = d.id().ok()?;
                Some(AudioDeviceInfo {
                    is_default: default.as_ref() == Some(&id),
                    id: id.to_string(),
                    name: name(&d),
                })
            })
            .collect::<Vec<_>>()
    };
    let inputs = host
        .input_devices()
        .map(|d| d.collect())
        .unwrap_or_default();
    let outputs = host
        .output_devices()
        .map(|d| d.collect())
        .unwrap_or_default();
    Ok((collect(inputs, &default_in), collect(outputs, &default_out)))
}

/// The chosen device, or the default when it's unset or gone.
fn pick_device(host: &cpal::Host, wanted: Option<&str>, input: bool) -> Option<Device> {
    if let Some(wanted) = wanted {
        let devices = if input {
            host.input_devices().map(|d| d.collect::<Vec<_>>())
        } else {
            host.output_devices().map(|d| d.collect::<Vec<_>>())
        };
        let found = devices
            .unwrap_or_default()
            .into_iter()
            .find(|d| d.id().is_ok_and(|id| id.to_string() == wanted));
        match found {
            Some(d) => return Some(d),
            None => warn!(wanted, "audio device not found, using the default"),
        }
    }
    if input {
        host.default_input_device()
    } else {
        host.default_output_device()
    }
}

/// What the engine could open.
#[derive(Debug, Clone)]
pub struct AudioDevices {
    pub input: Option<String>,
    pub output: Option<String>,
}

impl AudioEngine {
    /// Opens the default microphone and speakers. `on_packet` gets each
    /// encoded frame with its frame counter. Fails only if neither device
    /// can be opened; with just one, the call is listen-only or send-only.
    pub fn start(on_packet: PacketSink) -> Result<(Self, AudioDevices)> {
        Self::start_with(DeviceChoice::default(), on_packet)
    }

    /// Like [`AudioEngine::start`], with the given devices.
    pub fn start_with(choice: DeviceChoice, on_packet: PacketSink) -> Result<(Self, AudioDevices)> {
        let shared = Arc::new(Shared::new());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let thread_shared = shared.clone();
        let thread = thread::Builder::new()
            .name("beacon-audio".into())
            .spawn(move || {
                let host = cpal::default_host();
                let input = pick_device(&host, choice.input.as_deref(), true)
                    .ok_or_else(|| anyhow!("no microphone found"))
                    .and_then(|d| {
                        open_input(&d, thread_shared.clone(), on_packet).map(|s| (s, name(&d)))
                    });
                let output = pick_device(&host, choice.output.as_deref(), false)
                    .ok_or_else(|| anyhow!("no speakers found"))
                    .and_then(|d| open_output(&d, thread_shared.clone()).map(|s| (s, name(&d))));
                let devices = match (&input, &output) {
                    (Err(i), Err(o)) => Err(anyhow!("could not open audio: {i:#}; {o:#}")),
                    _ => {
                        if let Err(e) = &input {
                            warn!("microphone unavailable: {e:#}");
                        }
                        if let Err(e) = &output {
                            warn!("speakers unavailable: {e:#}");
                        }
                        Ok(AudioDevices {
                            input: input.as_ref().ok().map(|(_, n)| n.clone()),
                            output: output.as_ref().ok().map(|(_, n)| n.clone()),
                        })
                    }
                };
                let ok = devices.is_ok();
                let _ = ready_tx.send(devices);
                if ok {
                    // Keep the streams alive until stopped.
                    let _ = stop_rx.recv();
                }
                drop(input);
                drop(output);
            })?;
        let devices = ready_rx
            .recv()
            .map_err(|_| anyhow!("audio thread died"))??;
        info!(?devices, "audio started");
        Ok((
            Self {
                shared,
                stop: Some(stop_tx),
                thread: Some(thread),
                has_input: devices.input.is_some(),
            },
            devices,
        ))
    }

    /// Queues a remote speaker's packet for playback.
    pub fn push(&self, peer: PublicKey, seq: u32, packet: &[u8]) {
        self.shared.mixer.lock().unwrap().push(peer, seq, packet);
    }

    /// Queues a packet of a peer's screenshare audio for playback.
    pub fn push_screen(&self, peer: PublicKey, seq: u32, packet: &[u8]) {
        let mut mixer = self.shared.mixer.lock().unwrap();
        Mixer::push_to(&mut mixer.screens, peer, seq, packet);
    }

    /// Forgets a peer's screenshare audio (they stopped sharing, or we
    /// stopped watching).
    pub fn remove_screen(&self, peer: &PublicKey) {
        self.shared.mixer.lock().unwrap().screens.remove(peer);
    }

    /// Sets the volume of one peer's screenshare audio, 0.0 to 2.0.
    pub fn set_screen_volume(&self, peer: PublicKey, volume: f32) {
        let mut mixer = self.shared.mixer.lock().unwrap();
        mixer.screen_volumes.insert(peer, volume.clamp(0.0, 2.0));
    }

    /// Forgets a speaker who left.
    pub fn remove_peer(&self, peer: &PublicKey) {
        let mut mixer = self.shared.mixer.lock().unwrap();
        mixer.peers.remove(peer);
        mixer.screens.remove(peer);
    }

    /// Sets one speaker's volume, 0.0 to 2.0.
    pub fn set_volume(&self, peer: PublicKey, volume: f32) {
        let mut mixer = self.shared.mixer.lock().unwrap();
        mixer.volumes.insert(peer, volume.clamp(0.0, 2.0));
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_deafened(&self, deafened: bool) {
        self.shared.deafened.store(deafened, Ordering::Relaxed);
    }

    /// The packet loss listeners report (worst of them), in percent: FEC is
    /// retuned for it, and turned off at 0 so every bit goes to quality.
    pub fn set_expected_loss(&self, percent: u8) {
        let p = (percent as i32).min(MAX_LOSS);
        self.shared.expected_loss.store(p, Ordering::Relaxed);
    }

    /// Switches between push-to-talk (`true`) and voice activity.
    pub fn set_push_to_talk(&self, on: bool) {
        self.shared.ptt.store(on, Ordering::Relaxed);
        if !on {
            self.shared.ptt_down.store(false, Ordering::Relaxed);
        }
    }

    /// The push-to-talk key went down or up.
    pub fn set_ptt_pressed(&self, down: bool) {
        let was = self.shared.ptt_down.swap(down, Ordering::Relaxed);
        if was && !down {
            let now = self.shared.now_ms();
            self.shared.ptt_released_ms.store(now, Ordering::Relaxed);
        }
    }

    /// How long the mic stays open after the push-to-talk key is let go, so
    /// the end of a word isn't cut (0 to 2000 ms).
    pub fn set_ptt_release_delay(&self, ms: u32) {
        self.shared
            .ptt_delay_ms
            .store(ms.min(2000), Ordering::Relaxed);
    }

    /// A keyboard key was just pressed (not the push-to-talk key): for a
    /// moment, sound without clear speech in it is taken as typing and
    /// kept off the call.
    pub fn note_typing(&self) {
        let now = self.shared.now_ms().max(1);
        self.shared.typed_ms.store(now, Ordering::Relaxed);
    }

    /// Automatic gain control (on by default).
    pub fn set_auto_gain(&self, on: bool) {
        self.shared.auto_gain.store(on, Ordering::Relaxed);
    }

    /// Echo cancellation: removes our own speakers' sound from the mic.
    /// Not needed with headphones, but it notices that and backs off.
    pub fn set_echo_cancellation(&self, on: bool) {
        if !self.shared.echo_cancel.swap(on, Ordering::Relaxed) && on {
            // Start fresh: what it learned about the room may be stale.
            *self.shared.echo.lock().unwrap() = EchoCanceller::new();
        }
    }

    pub fn set_noise_suppression(&self, on: bool) {
        self.shared.noise_suppression.store(on, Ordering::Relaxed);
    }

    pub fn has_input(&self) -> bool {
        self.has_input
    }

    /// Whether we are speaking, and which remote peers are.
    pub fn speaking(&self) -> (bool, Vec<PublicKey>) {
        let now = Instant::now();
        let mixer = self.shared.mixer.lock().unwrap();
        let peers = mixer
            .peers
            .iter()
            .filter(|(_, p)| {
                p.loud_at
                    .is_some_and(|t| now.duration_since(t) < SPEAKING_HOLD)
            })
            .map(|(k, _)| *k)
            .collect();
        (self.shared.speaking.load(Ordering::Relaxed), peers)
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn name(device: &Device) -> String {
    device
        .description()
        .map(|d| d.to_string())
        .unwrap_or_else(|_| "default".into())
}

/// Asks for 10 ms device buffers, falling back to the device default.
fn configs(device_rate: u32, channels: u16) -> [StreamConfig; 2] {
    let small = StreamConfig {
        channels,
        sample_rate: device_rate,
        buffer_size: BufferSize::Fixed(device_rate / 100),
    };
    let default = StreamConfig {
        buffer_size: BufferSize::Default,
        ..small
    };
    [small, default]
}

// ---- capture ----

/// Turns device audio into Opus packets.
struct Capture {
    shared: Arc<Shared>,
    channels: usize,
    resampler: Resampler,
    highpass: Biquad,
    agc: Agc,
    /// FEC loss the encoder is tuned for now.
    loss: i32,
    /// Frames encoded since the gate closed.
    closed_frames: u32,
    denoise: Box<DenoiseState<'static>>,
    /// 48 kHz mono samples waiting for a full RNNoise frame (10 ms).
    pending: Vec<f32>,
    denoised: Vec<f32>,
    /// One 20 ms Opus frame being filled.
    frame: [i16; FRAME_SAMPLES],
    filled: usize,
    frame_vad: f32,
    encoder: Encoder,
    packet: [u8; MAX_PACKET],
    seq: u32,
    last_voice: Option<Instant>,
    /// Whether the gate was open for the previous frame.
    was_open: bool,
    /// Gain for key-click ducking at the end of the last frame.
    duck_gain: f32,
    on_packet: PacketSink,
    mono: Vec<f32>,
}

impl Capture {
    fn process<T>(&mut self, data: &[T])
    where
        f32: FromSample<T>,
        T: Sample,
    {
        self.mono.clear();
        let ch = self.channels.max(1);
        for chunk in data.chunks(ch) {
            let sum: f32 = chunk.iter().map(|&s| f32::from_sample(s)).sum();
            self.mono.push(sum / ch as f32);
        }
        let mut mono = std::mem::take(&mut self.mono);
        if self.resampler.is_passthrough() {
            for &s in &mono {
                self.sample(s);
            }
        } else {
            let mut resampled = Vec::with_capacity(mono.len() * 2);
            self.resampler.push(&mono, |s| resampled.push(s));
            for s in resampled {
                self.sample(s);
            }
        }
        mono.clear();
        self.mono = mono;
    }

    fn sample(&mut self, s: f32) {
        // RNNoise works on i16-scaled floats.
        let s = self.highpass.process(s);
        self.pending.push(s * 32767.0);
        if self.pending.len() < DenoiseState::FRAME_SIZE {
            return;
        }
        if self.shared.echo_cancel.load(Ordering::Relaxed) {
            self.shared.echo.lock().unwrap().capture(&mut self.pending);
        }
        let vad = if self.shared.noise_suppression.load(Ordering::Relaxed) {
            self.denoise
                .process_frame(&mut self.denoised, &self.pending)
        } else {
            self.denoised.copy_from_slice(&self.pending);
            // Without RNNoise there's no voice detector: let level decide.
            1.0
        };
        if self.shared.auto_gain.load(Ordering::Relaxed) {
            self.agc.process(&mut self.denoised, vad);
        }
        for i in 0..DenoiseState::FRAME_SIZE {
            self.frame[self.filled + i] = self.denoised[i].clamp(-32768.0, 32767.0) as i16;
        }
        self.pending.clear();
        self.frame_vad = self.frame_vad.max(vad);
        self.filled += DenoiseState::FRAME_SIZE;
        if self.filled == FRAME_SAMPLES {
            self.filled = 0;
            self.encode_frame();
            self.frame_vad = 0.0;
        }
    }

    fn encode_frame(&mut self) {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let now = Instant::now();
        let rms = rms(&self.frame);
        let muted = self.shared.muted.load(Ordering::Relaxed)
            || self.shared.deafened.load(Ordering::Relaxed);
        let now_ms = self.shared.now_ms();
        let typed = self.shared.typed_ms.load(Ordering::Relaxed);
        // Key clicks: right after a key press, a frame RNNoise isn't sure
        // is speech is taken as the click it most likely is.
        let clicky = typed != 0
            && now_ms.saturating_sub(typed) < TYPING_WINDOW_MS
            && self.frame_vad < TYPING_VAD;
        let open = if self.shared.ptt.load(Ordering::Relaxed) {
            let held = self.shared.ptt_down.load(Ordering::Relaxed);
            let released = self.shared.ptt_released_ms.load(Ordering::Relaxed);
            let delay = self.shared.ptt_delay_ms.load(Ordering::Relaxed) as u64;
            !muted && (held || (released != 0 && now_ms.saturating_sub(released) < delay))
        } else {
            if !muted && !clicky && self.frame_vad >= VAD_THRESHOLD && rms > QUIET_RMS {
                self.last_voice = Some(now);
            }
            !muted
                && self
                    .last_voice
                    .is_some_and(|t| now.duration_since(t) < HANGOVER)
        };
        // Keep clicks out even while the gate is held open by speech just
        // before (in voice-activity mode, with noise suppression's detector).
        let duck = clicky
            && !self.shared.ptt.load(Ordering::Relaxed)
            && self.shared.noise_suppression.load(Ordering::Relaxed);
        self.duck(duck);
        self.shared.speaking.store(open, Ordering::Relaxed);
        if open {
            self.closed_frames = 0;
        } else {
            self.closed_frames = self.closed_frames.saturating_add(1);
        }
        if !open && self.closed_frames > TAIL_FRAMES + 1 {
            // Between words: send nothing at all. (Opus DTX would still send
            // a comfort-noise update every 400 ms.) Listeners treat the gap
            // as the end of a talk spurt.
            self.was_open = false;
            return;
        }
        let loss = self.shared.expected_loss.load(Ordering::Relaxed);
        if loss != self.loss {
            self.loss = loss;
            self.encoder.set_packet_loss(loss);
        }
        if !open {
            if self.was_open {
                // Fade the gate shut over this frame: a hard cut to zero
                // mid-waveform is a click.
                let n = self.frame.len() as f32;
                for (i, s) in self.frame.iter_mut().enumerate() {
                    *s = (*s as f32 * (1.0 - i as f32 / n)) as i16;
                }
            } else {
                // Silence lets Opus DTX stop sending after a few frames.
                self.frame.fill(0);
            }
        } else if !self.was_open {
            // And fade it open over 5 ms.
            let n = FADE_IN.min(self.frame.len());
            for (i, s) in self.frame[..n].iter_mut().enumerate() {
                *s = (*s as f32 * i as f32 / n as f32) as i16;
            }
        }
        self.was_open = open;
        match self.encoder.encode(&self.frame, &mut self.packet) {
            Ok(Some(n)) => (self.on_packet)(seq, &self.packet[..n]),
            Ok(None) => {}
            Err(e) => warn!("encode failed: {e:#}"),
        }
    }
}

/// A second-order (Butterworth) filter section.
#[derive(Debug, Clone)]
struct Biquad {
    b: [f32; 3],
    a: [f32; 2],
    x: [f32; 2],
    y: [f32; 2],
}

impl Biquad {
    fn highpass(hz: f32, rate: f32) -> Self {
        let w = std::f32::consts::TAU * hz / rate;
        let alpha = w.sin() / std::f32::consts::SQRT_2;
        let cos = w.cos();
        let a0 = 1.0 + alpha;
        Self {
            b: [
                (1.0 + cos) / 2.0 / a0,
                -(1.0 + cos) / a0,
                (1.0 + cos) / 2.0 / a0,
            ],
            a: [-2.0 * cos / a0, (1.0 - alpha) / a0],
            x: [0.0; 2],
            y: [0.0; 2],
        }
    }

    fn process(&mut self, x: f32) -> f32 {
        let y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1]
            - self.a[0] * self.y[0]
            - self.a[1] * self.y[1];
        self.x = [x, self.x[0]];
        // Flush denormals, which are very slow on x86.
        let y = if y.abs() < 1e-20 { 0.0 } else { y };
        self.y = [y, self.y[0]];
        y
    }
}

/// Speaking level the gain control aims for (RMS of i16 samples, about
/// -20 dBFS): loud enough to hear over a game, with headroom for shouts.
const AGC_TARGET: f32 = 3300.0;
const AGC_MIN: f32 = 0.5;
/// Blocks quieter than this (about -38 dBFS) never teach the gain, so a
/// fan or a quiet room can't be turned up.
const AGC_FLOOR: f32 = 400.0;
const AGC_MAX: f32 = 6.0;
/// Peaks above this are softly limited (about -1.5 dBFS).
const LIMIT: f32 = 27_500.0;

/// Slow automatic gain: learns the level only from speech (never from
/// noise or silence, so it can't pump up the background), comes down fast
/// when you get loud, and goes up slowly. A soft limiter catches peaks.
#[derive(Debug, Clone)]
struct Agc {
    gain: f32,
}

impl Default for Agc {
    fn default() -> Self {
        Self { gain: 1.0 }
    }
}

impl Agc {
    /// One 10 ms block of i16-scaled samples, with RNNoise's voice
    /// probability for it.
    fn process(&mut self, block: &mut [f32], vad: f32) {
        let before = self.gain;
        let rms = (block.iter().map(|s| s * s).sum::<f32>() / block.len() as f32).sqrt();
        if vad >= 0.8 && rms > AGC_FLOOR {
            let want = (AGC_TARGET / rms).clamp(AGC_MIN, AGC_MAX);
            // Each block is 10 ms: a time constant of 100 ms going down,
            // 2 s going up.
            let rate = if want < self.gain { 0.1 } else { 0.005 };
            self.gain += (want - self.gain) * rate;
        }
        let n = block.len() as f32;
        for (i, s) in block.iter_mut().enumerate() {
            // Glide between blocks, so gain changes don't click.
            let g = before + (self.gain - before) * (i as f32 / n);
            let v = *s * g;
            *s = if v.abs() > LIMIT {
                let over = (v.abs() - LIMIT) / (32_767.0 - LIMIT);
                v.signum() * (LIMIT + (32_767.0 - LIMIT) * over.tanh())
            } else {
                v
            };
        }
    }
}

impl Capture {
    fn new(shared: Arc<Shared>, rate: u32, channels: usize, on_packet: PacketSink) -> Result<Self> {
        Ok(Capture {
            shared,
            channels,
            resampler: Resampler::new(rate, SAMPLE_RATE),
            highpass: Biquad::highpass(80.0, SAMPLE_RATE as f32),
            agc: Agc::default(),
            loss: INITIAL_LOSS,
            closed_frames: TAIL_FRAMES + 2,
            denoise: DenoiseState::new(),
            pending: Vec::with_capacity(DenoiseState::FRAME_SIZE),
            denoised: vec![0.0; DenoiseState::FRAME_SIZE],
            frame: [0; FRAME_SAMPLES],
            filled: 0,
            frame_vad: 0.0,
            encoder: Encoder::new(VOICE_BITRATE, INITIAL_LOSS)?,
            packet: [0; MAX_PACKET],
            // A fresh random start, so a restarted engine (new device) never
            // looks like late packets to the listeners' jitter buffers.
            seq: random_seq(),
            last_voice: None,
            was_open: false,
            duck_gain: 1.0,
            on_packet,
            mono: Vec::new(),
        })
    }

    /// Ramps the frame toward silence while `on` (key clicks), and back.
    fn duck(&mut self, on: bool) {
        let target = if on { 0.05 } else { 1.0 };
        if self.duck_gain == 1.0 && target == 1.0 {
            return;
        }
        let start = self.duck_gain;
        let n = self.frame.len() as f32;
        for (i, s) in self.frame.iter_mut().enumerate() {
            let g = start + (target - start) * (i as f32 / n);
            *s = (*s as f32 * g) as i16;
        }
        self.duck_gain = target;
    }
}

fn random_seq() -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32).rotate_left(16))
        .unwrap_or(0);
    // Lower half, so the counter won't wrap during a call.
    nanos & 0x7fff_ffff
}

fn rms(frame: &[i16]) -> f32 {
    let sum: f64 = frame.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum / frame.len() as f64).sqrt() as f32
}

fn open_input(device: &Device, shared: Arc<Shared>, on_packet: PacketSink) -> Result<Stream> {
    let supported = device.default_input_config().context("microphone config")?;
    let rate = supported.sample_rate();
    let channels = supported.channels();
    let format = supported.sample_format();
    let capture = Arc::new(Mutex::new(Capture::new(
        shared,
        rate,
        channels as usize,
        on_packet,
    )?));
    let mut last_err = None;
    for config in configs(rate, channels) {
        let stream = match format {
            SampleFormat::F32 => build_input::<f32>(device, &config, capture.clone()),
            SampleFormat::I16 => build_input::<i16>(device, &config, capture.clone()),
            SampleFormat::I32 => build_input::<i32>(device, &config, capture.clone()),
            SampleFormat::U16 => build_input::<u16>(device, &config, capture.clone()),
            other => return Err(anyhow!("unsupported microphone format {other:?}")),
        };
        match stream {
            Ok(stream) => {
                stream.play()?;
                info!(rate, channels, buffer = ?config.buffer_size, "microphone open");
                return Ok(stream);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("could not open microphone")))
}

fn build_input<T>(
    device: &Device,
    config: &StreamConfig,
    capture: Arc<Mutex<Capture>>,
) -> Result<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    Ok(device.build_input_stream::<T, _, _>(
        *config,
        move |data: &[T], _| capture.lock().unwrap().process(data),
        |e| warn!("microphone error: {e}"),
        None,
    )?)
}

// ---- echo cancellation ----

/// WebRTC's AEC3 echo canceller, as ported to Rust by `sonora`. Playback
/// feeds it what goes to the speakers, capture asks it to take that back out
/// of the mic. It adapts to the room and to the delay between the two, and
/// stays out of the way when there's no echo (headphones).
struct EchoCanceller {
    apm: sonora::AudioProcessing,
    /// Scratch for one 10 ms frame in sonora's [-1, 1] range.
    buf: [f32; ECHO_FRAME],
    out: [f32; ECHO_FRAME],
}

impl EchoCanceller {
    fn new() -> Self {
        use sonora::config::{EchoCanceller as Aec, TransparentModeType};
        let stream = sonora::StreamConfig::new(SAMPLE_RATE, 1);
        let mut apm = sonora::AudioProcessing::builder()
            .config(sonora::Config {
                echo_canceller: Some(Aec {
                    // We have our own 80 Hz high-pass ahead of it.
                    enforce_high_pass_filtering: false,
                    // Notices headphones (no echo) quickly and backs off.
                    transparent_mode: TransparentModeType::Hmm,
                }),
                ..Default::default()
            })
            .capture_config(stream)
            .render_config(stream)
            .build();
        let _ = apm.set_stream_delay_ms(ECHO_DELAY_MS);
        EchoCanceller {
            apm,
            buf: [0.0; ECHO_FRAME],
            out: [0.0; ECHO_FRAME],
        }
    }

    /// What we're about to play: 48 kHz mono in [-1, 1], any whole number
    /// of 10 ms frames.
    fn render(&mut self, played: &[f32]) {
        for chunk in played.chunks_exact(ECHO_FRAME) {
            if let Err(e) = self.apm.process_render_f32(&[chunk], &mut [&mut self.out]) {
                warn!("echo render: {e:?}");
            }
        }
    }

    /// Removes echo from one 10 ms mic frame, in place (i16-scaled floats,
    /// as RNNoise wants them).
    fn capture(&mut self, frame: &mut [f32]) {
        debug_assert_eq!(frame.len(), ECHO_FRAME);
        for (b, &s) in self.buf.iter_mut().zip(frame.iter()) {
            *b = s / 32768.0;
        }
        // The delay must be given before every capture frame.
        let _ = self.apm.set_stream_delay_ms(ECHO_DELAY_MS);
        match self
            .apm
            .process_capture_f32(&[&self.buf], &mut [&mut self.out])
        {
            Ok(()) => {
                for (f, &o) in frame.iter_mut().zip(self.out.iter()) {
                    *f = o * 32768.0;
                }
            }
            Err(e) => warn!("echo capture: {e:?}"),
        }
    }
}

// ---- playback ----

struct PeerAudio {
    jitter: JitterBuffer,
    loud_at: Option<Instant>,
}

/// Mixes every remote speaker into one 48 kHz mono signal, 20 ms at a time.
#[derive(Default)]
struct Mixer {
    /// The echo canceller and its on switch, fed everything we play.
    echo: Option<(Arc<Mutex<EchoCanceller>>, Arc<AtomicBool>)>,
    peers: HashMap<PublicKey, PeerAudio>,
    volumes: HashMap<PublicKey, f32>,
    /// Screenshare audio, apart from voice: its own jitter buffers and
    /// volumes, and it never counts as speaking.
    screens: HashMap<PublicKey, PeerAudio>,
    screen_volumes: HashMap<PublicKey, f32>,
    frame: Vec<f32>,
    pos: usize,
}

impl Mixer {
    fn push(&mut self, peer: PublicKey, seq: u32, packet: &[u8]) {
        Self::push_to(&mut self.peers, peer, seq, packet);
    }

    fn push_to(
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

fn open_output(device: &Device, shared: Arc<Shared>) -> Result<Stream> {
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
    use crate::opus::Encoder;

    fn block(amp: f32, phase: &mut f32) -> Vec<f32> {
        (0..480)
            .map(|_| {
                *phase += 440.0 / 48_000.0 * std::f32::consts::TAU;
                phase.sin() * amp
            })
            .collect()
    }

    fn rms_of(b: &[f32]) -> f32 {
        (b.iter().map(|s| s * s).sum::<f32>() / b.len() as f32).sqrt()
    }

    #[test]
    fn agc_levels_quiet_speech_and_ignores_noise() {
        let mut agc = Agc::default();
        let mut ph = 0.0;
        // A quiet talker (RMS ~700): brought up toward the target in a few s.
        let mut out = 0.0;
        for _ in 0..400 {
            let mut b = block(1000.0, &mut ph);
            agc.process(&mut b, 0.95);
            out = rms_of(&b);
        }
        assert!(out > AGC_TARGET * 0.8 && out < AGC_TARGET * 1.2, "{out}");
        // Noise (low voice probability) doesn't move it.
        let g = agc.gain;
        for _ in 0..400 {
            let mut b = block(3000.0, &mut ph);
            agc.process(&mut b, 0.1);
        }
        assert_eq!(agc.gain, g);
        // A shout is brought down fast and never clips.
        let mut peak = 0f32;
        for _ in 0..50 {
            let mut b = block(30_000.0, &mut ph);
            agc.process(&mut b, 0.95);
            peak = peak.max(b.iter().fold(0.0, |a, s| a.max(s.abs())));
        }
        assert!(peak <= 32_767.0, "{peak}");
        assert!(agc.gain < 0.6, "{}", agc.gain);
    }

    fn capture_counting() -> (Arc<Shared>, Capture, Arc<Mutex<u32>>) {
        let shared = Arc::new(Shared::new());
        // No RNNoise: every loud frame counts as voice, so the test is about
        // the gate alone.
        shared.noise_suppression.store(false, Ordering::Relaxed);
        let sent = Arc::new(Mutex::new(0u32));
        let counter = sent.clone();
        let capture = Capture::new(
            shared.clone(),
            48_000,
            1,
            Box::new(move |_, _| *counter.lock().unwrap() += 1),
        )
        .unwrap();
        (shared, capture, sent)
    }

    fn talk(capture: &mut Capture, ms: usize) {
        let samples: Vec<f32> = (0..48 * ms)
            .map(|i| (i as f32 / 48_000.0 * 220.0 * std::f32::consts::TAU).sin() * 0.3)
            .collect();
        capture.process(&samples);
    }

    #[test]
    fn push_to_talk_sends_only_while_held() {
        let (shared, mut capture, sent) = capture_counting();
        shared.ptt.store(true, Ordering::Relaxed);
        shared.ptt_delay_ms.store(0, Ordering::Relaxed);
        talk(&mut capture, 500);
        assert_eq!(*sent.lock().unwrap(), 0, "sent without the key");
        shared.ptt_down.store(true, Ordering::Relaxed);
        talk(&mut capture, 500);
        let held = *sent.lock().unwrap();
        assert!((24..=26).contains(&held), "{held} frames while held");
        shared.ptt_down.store(false, Ordering::Relaxed);
        shared
            .ptt_released_ms
            .store(shared.now_ms(), Ordering::Relaxed);
        talk(&mut capture, 500);
        let after = *sent.lock().unwrap() - held;
        // Only the fade and the silent tail after release.
        assert!(after <= TAIL_FRAMES + 1, "{after} frames after release");
    }

    #[test]
    fn push_to_talk_release_delay_keeps_word_endings() {
        let (shared, mut capture, sent) = capture_counting();
        shared.ptt.store(true, Ordering::Relaxed);
        shared.ptt_delay_ms.store(60_000, Ordering::Relaxed);
        shared.ptt_down.store(true, Ordering::Relaxed);
        talk(&mut capture, 100);
        shared.ptt_down.store(false, Ordering::Relaxed);
        shared
            .ptt_released_ms
            .store(shared.now_ms().max(1), Ordering::Relaxed);
        let before = *sent.lock().unwrap();
        talk(&mut capture, 200);
        assert_eq!(
            *sent.lock().unwrap() - before,
            10,
            "still open in the delay"
        );
    }

    #[test]
    fn key_clicks_are_ducked() {
        let (_, mut capture, _) = capture_counting();
        capture.frame.fill(10_000);
        capture.duck(true);
        assert!(
            capture.frame[FRAME_SAMPLES - 1].abs() < 700,
            "{}",
            capture.frame[FRAME_SAMPLES - 1]
        );
        capture.frame.fill(10_000);
        capture.duck(true);
        assert!(capture.frame.iter().all(|s| s.abs() <= 500));
        capture.frame.fill(10_000);
        capture.duck(false);
        assert!(capture.frame[0].abs() <= 500 && capture.frame[FRAME_SAMPLES - 1] > 9_900);
    }

    /// Speech-like test signal: noise shaped into syllables.
    fn babble(n: usize, seed: u32) -> Vec<f32> {
        let mut x = seed;
        let mut lp = 0.0f32;
        (0..n)
            .map(|i| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let white = (x >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0;
                lp += 0.3 * (white - lp);
                let syllable = ((i as f32 / 48_000.0 * 4.0 * std::f32::consts::TAU).sin()).max(0.0);
                lp * syllable * 0.5
            })
            .collect()
    }

    fn energy(x: &[f32]) -> f32 {
        x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32
    }

    #[test]
    fn echo_canceller_removes_speaker_echo_keeps_near_voice() {
        let mut aec = EchoCanceller::new();
        let secs = 8;
        let far = babble(48_000 * secs, 1);
        let near = babble(48_000 * secs, 7);
        // The room: what the speakers play reaches the mic 50 ms later at a
        // third of the level.
        let delay = 2_400;
        let echo_at = |i: usize| {
            if i >= delay {
                far[i - delay] * 0.33
            } else {
                0.0
            }
        };
        let (mut echo_in, mut echo_out) = (0.0, 0.0);
        let (mut near_in, mut near_out) = (0.0, 0.0);
        for (f, start) in (0..far.len()).step_by(ECHO_FRAME).enumerate() {
            let end = start + ECHO_FRAME;
            aec.render(&far[start..end]);
            // Last two seconds: we talk too (double talk).
            let talking = start >= 48_000 * (secs - 2);
            let mut mic: Vec<f32> = (start..end)
                .map(|i| (echo_at(i) + if talking { near[i] } else { 0.0 }) * 32768.0)
                .collect();
            let before = energy(&mic);
            aec.capture(&mut mic);
            let after = energy(&mic);
            if f * ECHO_FRAME >= 48_000 * 3 && !talking {
                echo_in += before;
                echo_out += after;
            }
            if talking {
                let n: Vec<f32> = near[start..end].iter().map(|s| s * 32768.0).collect();
                near_in += energy(&n);
                near_out += after;
            }
        }
        let echo_db = 10.0 * (echo_out / echo_in).log10();
        let near_db = 10.0 * (near_out / near_in).log10();
        println!("echo {echo_db:.1} dB, near voice during double talk {near_db:.1} dB");
        assert!(echo_db < -20.0, "echo only down {echo_db:.1} dB");
        assert!(near_db > -10.0, "near voice lost {near_db:.1} dB");
    }

    #[test]
    fn echo_canceller_leaves_mic_alone_without_echo() {
        let mut aec = EchoCanceller::new();
        let near = babble(48_000 * 3, 3);
        let silence = [0.0f32; ECHO_FRAME];
        let (mut a, mut b) = (0.0, 0.0);
        for start in (0..near.len()).step_by(ECHO_FRAME) {
            aec.render(&silence);
            let mut mic: Vec<f32> = near[start..start + ECHO_FRAME]
                .iter()
                .map(|s| s * 32768.0)
                .collect();
            a += energy(&mic);
            aec.capture(&mut mic);
            b += energy(&mic);
        }
        let db = 10.0 * (b / a).log10();
        assert!(db > -3.0, "mic changed by {db:.1} dB with nothing playing");
    }

    #[test]
    fn highpass_cuts_rumble_keeps_voice() {
        for (hz, lo, hi) in [(30.0, 0.0, 0.2), (1000.0, 0.95, 1.05)] {
            let mut f = Biquad::highpass(80.0, 48_000.0);
            let mut peak = 0f32;
            for i in 0..48_000 {
                let x = (i as f32 / 48_000.0 * hz * std::f32::consts::TAU).sin();
                let y = f.process(x);
                if i > 24_000 {
                    peak = peak.max(y.abs());
                }
            }
            assert!(peak >= lo && peak <= hi, "{hz} Hz: {peak}");
        }
    }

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
}
