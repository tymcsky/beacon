//! Voice for Beacon calls: microphone capture with noise suppression, Opus
//! encoding, adaptive jitter buffering and mixing for playback.
//!
//! Also the computer's own audio for a screenshare ([`screen_audio`]), and
//! soundboard clips ([`clip`]).
//!
//! Video and screenshare are captured and coded by the desktop app's webview
//! (hardware encoders through WebCodecs); this crate only handles audio. The
//! network side lives in `beacon-net`.

pub mod audio;
pub mod clip;
pub mod jitter;
pub mod opus;
pub mod resample;
pub mod screen_audio;

pub use audio::{AudioDeviceInfo, AudioDevices, AudioEngine, DeviceChoice, list_devices};
pub use screen_audio::GameAudio;
