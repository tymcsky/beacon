//! Sound to go with a screenshare: what the computer plays (a game, a video),
//! minus Beacon's own output, so watchers never hear the call echoed back.
//!
//! On Windows (10 version 2004 and later) this uses WASAPI process loopback
//! in "exclude" mode with Beacon's own process tree, which captures every
//! other app's audio. It's sent as mono fullband Opus tuned for music, only
//! to the people watching the screen, and only while something is playing.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};

use anyhow::Result;
use tracing::warn;

use crate::{
    audio::PacketSink,
    opus::{Encoder, FRAME_MS, FRAME_SAMPLES, MAX_PACKET},
};

/// Screen audio bitrate: fullband mono music at this rate is clean for
/// games and video without costing each watcher much.
pub const SCREEN_AUDIO_BITRATE: i32 = 80_000;
/// A pause in captured audio this long or longer counts as a gap: sequence
/// numbers jump ahead by it, so listeners see a gap rather than late audio.
const GAP_MS: u128 = 100;

/// Turns 48 kHz mono samples into Opus packets.
pub struct ScreenAudioEncoder {
    encoder: Encoder,
    frame: [i16; FRAME_SAMPLES],
    filled: usize,
    packet: [u8; MAX_PACKET],
    seq: u32,
    last_frame: Option<Instant>,
    on_packet: PacketSink,
}

impl ScreenAudioEncoder {
    pub fn new(on_packet: PacketSink) -> Result<Self> {
        let mut encoder = Encoder::new(SCREEN_AUDIO_BITRATE, 0)?;
        encoder.set_music();
        Ok(ScreenAudioEncoder {
            encoder,
            frame: [0; FRAME_SAMPLES],
            filled: 0,
            packet: [0; MAX_PACKET],
            seq: 0,
            last_frame: None,
            on_packet,
        })
    }

    /// Adds samples in [-1, 1], at 48 kHz.
    pub fn push(&mut self, samples: &[f32]) {
        for &s in samples {
            self.frame[self.filled] = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            self.filled += 1;
            if self.filled == FRAME_SAMPLES {
                self.filled = 0;
                self.encode(Instant::now());
            }
        }
    }

    fn encode(&mut self, now: Instant) {
        if let Some(last) = self.last_frame {
            let gap = now.duration_since(last).as_millis();
            if gap >= GAP_MS {
                // Nothing was playing for a while: skip the numbers of the
                // frames that would have been, so this isn't taken as late.
                self.seq = self.seq.wrapping_add((gap / FRAME_MS as u128) as u32);
            }
        }
        self.last_frame = Some(now);
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        match self.encoder.encode(&self.frame, &mut self.packet) {
            Ok(Some(n)) => (self.on_packet)(seq, &self.packet[..n]),
            Ok(None) => {}
            Err(e) => warn!("screen audio encode failed: {e:#}"),
        }
    }
}

/// Captures and sends the computer's audio until dropped.
pub struct GameAudio {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl GameAudio {
    /// Whether this system can capture other apps' audio.
    pub fn supported() -> bool {
        cfg!(windows)
    }

    /// Starts capturing. Fails if the system can't (not Windows, or Windows
    /// older than 10 version 2004).
    pub fn start(on_packet: PacketSink) -> Result<Self> {
        let encoder = ScreenAudioEncoder::new(on_packet)?;
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let flag = stop.clone();
        let thread = thread::Builder::new()
            .name("beacon-screen-audio".into())
            .spawn(move || capture_thread(encoder, flag, ready_tx))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(GameAudio {
                stop,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow::anyhow!("screen audio capture stopped"))
            }
        }
    }
}

impl Drop for GameAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

type Ready = std::sync::mpsc::SyncSender<Result<()>>;

#[cfg(not(windows))]
fn capture_thread(_encoder: ScreenAudioEncoder, _stop: Arc<AtomicBool>, ready: Ready) {
    let _ = ready.send(Err(anyhow::anyhow!(
        "sharing computer audio is only supported on Windows"
    )));
}

#[cfg(windows)]
fn capture_thread(encoder: ScreenAudioEncoder, stop: Arc<AtomicBool>, ready: Ready) {
    // COM for this thread, around everything that uses it.
    let com = win::Com::init();
    if let Err(e) = com {
        let _ = ready.send(Err(e));
        return;
    }
    capture(encoder, stop, ready);
    drop(com);
}

#[cfg(windows)]
fn capture(mut encoder: ScreenAudioEncoder, stop: Arc<AtomicBool>, ready: Ready) {
    let client = match win::open() {
        Ok(c) => {
            let _ = ready.send(Ok(()));
            c
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    tracing::info!("screen audio capture started");
    let mut mono = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        if let Err(e) = client.read(&mut mono) {
            warn!("screen audio capture failed: {e:#}");
            break;
        }
        if !mono.is_empty() {
            encoder.push(&mono);
        }
    }
    tracing::info!("screen audio capture stopped");
}

#[cfg(windows)]
mod win {
    //! WASAPI process loopback, excluding our own process tree.

    use std::{mem::ManuallyDrop, sync::mpsc, time::Duration};

    use anyhow::{Context, Result, anyhow, bail};
    use windows::{
        Win32::{
            Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
            Media::Audio::{
                AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
                AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
                ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
                IActivateAudioInterfaceCompletionHandler,
                IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
                PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVE_FORMAT_PCM, WAVEFORMATEX,
            },
            System::{
                Com::{
                    BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, IAgileObject,
                    IAgileObject_Impl, StructuredStorage::PROPVARIANT,
                },
                Threading::{CreateEventW, GetCurrentProcessId, WaitForSingleObject},
                Variant::VT_BLOB,
            },
        },
        core::{HRESULT, IUnknown, Interface, Ref, implement},
    };

    const RATE: u32 = 48_000;
    const CHANNELS: u16 = 2;

    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    struct Activated(mpsc::SyncSender<()>);

    impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
        fn ActivateCompleted(
            &self,
            _op: Ref<IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let _ = self.0.try_send(());
            Ok(())
        }
    }

    impl IAgileObject_Impl for Activated_Impl {}

    pub struct Loopback {
        client: IAudioClient,
        capture: IAudioCaptureClient,
        event: HANDLE,
    }

    // SAFETY: the COM objects are free-threaded (MTA) and used from one
    // thread at a time; the event handle is a plain kernel handle.
    unsafe impl Send for Loopback {}

    /// COM, initialized for the current thread while this lives.
    pub struct Com;

    impl Com {
        pub fn init() -> Result<Com> {
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }.context("COM")?;
            Ok(Com)
        }
    }

    impl Drop for Com {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }

    pub fn open() -> Result<Loopback> {
        unsafe {
            let params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: GetCurrentProcessId(),
                        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                    },
                },
            };
            // Dropping a PROPVARIANT frees the blob it points to, as if it came
            // from CoTaskMemAlloc. This one points at `params` on our stack, so
            // that free corrupts the heap and kills the app: never drop it.
            // Nothing leaks, as it owns nothing.
            let mut prop = ManuallyDrop::new(PROPVARIANT::default());
            {
                let inner = &mut prop.Anonymous.Anonymous;
                inner.vt = VT_BLOB;
                inner.Anonymous.blob = BLOB {
                    cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                    pBlobData: &params as *const _ as *mut u8,
                };
            }
            let (tx, rx) = mpsc::sync_channel(1);
            let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
            let op = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*prop),
                &handler,
            )
            .context("process loopback needs Windows 10 version 2004 or later")?;
            rx.recv_timeout(Duration::from_secs(5))
                .map_err(|_| anyhow!("audio capture didn't start"))?;
            let mut hr = HRESULT(0);
            let mut unknown: Option<IUnknown> = None;
            op.GetActivateResult(&mut hr, &mut unknown)?;
            hr.ok().context("process loopback")?;
            let client: IAudioClient = unknown.ok_or_else(|| anyhow!("no audio client"))?.cast()?;

            let block = CHANNELS * 2;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: CHANNELS,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * block as u32,
                nBlockAlign: block,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    // 20 ms buffer, in 100 ns units.
                    200_000,
                    0,
                    &format,
                    None,
                )
                .context("audio client")?;
            let event = CreateEventW(None, false, false, None)?;
            client.SetEventHandle(event)?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Loopback {
                client,
                capture,
                event,
            })
        }
    }

    impl Loopback {
        /// Waits up to 100 ms for audio and returns it as 48 kHz mono in
        /// `out` (empty if nothing came).
        pub fn read(&self, out: &mut Vec<f32>) -> Result<()> {
            out.clear();
            unsafe {
                if WaitForSingleObject(self.event, 100) != WAIT_OBJECT_0 {
                    return Ok(());
                }
                loop {
                    let n = self.capture.GetNextPacketSize()?;
                    if n == 0 {
                        return Ok(());
                    }
                    let mut data = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    self.capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    if frames > 0 {
                        if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                            out.extend(std::iter::repeat_n(0.0, frames as usize));
                        } else {
                            let pcm = std::slice::from_raw_parts(
                                data as *const i16,
                                frames as usize * CHANNELS as usize,
                            );
                            out.extend(
                                pcm.chunks_exact(CHANNELS as usize)
                                    .map(|lr| (lr[0] as f32 + lr[1] as f32) / 65536.0),
                            );
                        }
                    }
                    self.capture.ReleaseBuffer(frames)?;
                    if out.len() > RATE as usize {
                        bail!("screen audio backlog");
                    }
                }
            }
        }
    }

    impl Drop for Loopback {
        fn drop(&mut self) {
            unsafe {
                let _ = self.client.Stop();
                let _ = CloseHandle(self.event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Starting capture once corrupted the heap and took the whole app down.
    /// It may fail here (no audio service on a build machine), but must
    /// never crash.
    #[cfg(windows)]
    #[test]
    fn capture_starts_and_stops_without_corrupting_memory() {
        for _ in 0..3 {
            match GameAudio::start(Box::new(|_, _| {})) {
                Ok(capture) => {
                    thread::sleep(std::time::Duration::from_millis(50));
                    drop(capture);
                }
                Err(e) => eprintln!("no capture here: {e:#}"),
            }
        }
    }

    #[test]
    fn encodes_frames_and_skips_numbers_over_gaps() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let s = sent.clone();
        let mut enc = ScreenAudioEncoder::new(Box::new(move |seq, p| {
            s.lock().unwrap().push((seq, p.len()))
        }))
        .unwrap();
        let tone: Vec<f32> = (0..FRAME_SAMPLES * 5)
            .map(|i| (i as f32 / 48_000.0 * 440.0 * std::f32::consts::TAU).sin() * 0.3)
            .collect();
        enc.push(&tone);
        let n = sent.lock().unwrap().len();
        assert!(n >= 4, "only {n} packets");
        let seqs: Vec<u32> = sent.lock().unwrap().iter().map(|p| p.0).collect();
        assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "{seqs:?}");
        // A pause, then more sound: numbers jump by the pause.
        enc.last_frame = Some(Instant::now() - std::time::Duration::from_millis(500));
        enc.push(&tone[..FRAME_SAMPLES]);
        let last = sent.lock().unwrap().last().unwrap().0;
        assert!(last >= seqs.last().unwrap() + 20, "{last}");
    }
}
