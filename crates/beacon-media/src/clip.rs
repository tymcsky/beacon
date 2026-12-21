//! Soundboard clips: short mono sounds encoded as a run of 20 ms Opus
//! frames.
//!
//! The format is ours and tiny: the magic `BSC1`, a little-endian `u16`
//! frame count, then each frame as a `u16` length and its Opus packet. A
//! length of 0 is a silent frame. Clips come from peers, so decoding checks
//! every length against the bytes there are and against the limits in
//! `beacon-core` before anything reaches the decoder.

use anyhow::{Result, bail};
use beacon_core::{MAX_SOUND_BYTES, MAX_SOUND_MS};

use crate::opus::{Decoder, Encoder, FRAME_MS, FRAME_SAMPLES, MAX_PACKET, SAMPLE_RATE};

const MAGIC: &[u8; 4] = b"BSC1";
/// Most frames in a clip: [`MAX_SOUND_MS`], plus one to flush the decoder.
const MAX_FRAMES: usize = (MAX_SOUND_MS / FRAME_MS) as usize + 1;
/// Bitrates tried in turn until the clip fits in [`MAX_SOUND_BYTES`].
/// Fullband music-mode Opus is clean at all of them.
const BITRATES: [i32; 3] = [80_000, 64_000, 48_000];
/// Clips are scaled so their loudest sample sits here (about -6 dBFS):
/// loud enough to hear, quiet enough to leave room for voices.
const TARGET_PEAK: f32 = 0.5;
/// Most a quiet clip is turned up, so a near-silent one isn't blown up into
/// noise.
const MAX_GAIN: f32 = 8.0;
/// Samples quieter than this at either end are trimmed as silence.
const SILENCE: f32 = 0.004;

/// Encodes 48 kHz mono samples in [-1, 1] as a clip. Silence at either end is
/// trimmed and the level evened out. Returns the clip and its length in ms.
/// Fails when what is left is silent, longer than [`MAX_SOUND_MS`], or can't
/// be made small enough.
pub fn encode_clip(samples: &[f32]) -> Result<(Vec<u8>, u32)> {
    let Some(start) = samples.iter().position(|s| s.abs() > SILENCE) else {
        bail!("the sound is silent");
    };
    let end = samples
        .iter()
        .rposition(|s| s.abs() > SILENCE)
        .map_or(start, |e| e + 1);
    let sound = &samples[start..end];
    let max_samples = (MAX_SOUND_MS as usize) * (SAMPLE_RATE as usize) / 1000;
    let duration_ms = (sound.len() as u64 * 1000).div_ceil(SAMPLE_RATE as u64) as u32;
    if sound.len() > max_samples {
        bail!(
            "sounds can be at most {} seconds; this one is {:.1}",
            MAX_SOUND_MS / 1000,
            duration_ms as f32 / 1000.0
        );
    }
    let peak = sound.iter().fold(0f32, |m, s| m.max(s.abs()));
    let gain = (TARGET_PEAK / peak).min(MAX_GAIN);
    for bitrate in BITRATES {
        let clip = encode_at(sound, gain, bitrate)?;
        if clip.len() as u64 <= MAX_SOUND_BYTES {
            return Ok((clip, duration_ms.max(1)));
        }
    }
    bail!("the sound is too detailed to share; try a shorter one")
}

fn encode_at(sound: &[f32], gain: f32, bitrate: i32) -> Result<Vec<u8>> {
    let mut encoder = Encoder::new(bitrate, 0)?;
    encoder.set_music();
    // One extra frame, so the decoder's lookahead plays out the end.
    let frames = sound.len().div_ceil(FRAME_SAMPLES) + 1;
    let mut out = Vec::with_capacity(6 + frames * 200);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(frames as u16).to_le_bytes());
    let mut pcm = [0i16; FRAME_SAMPLES];
    let mut packet = [0u8; MAX_PACKET];
    for chunk in sound.chunks(FRAME_SAMPLES).chain(std::iter::once(&[][..])) {
        pcm.fill(0);
        for (o, &s) in pcm.iter_mut().zip(chunk) {
            *o = ((s * gain).clamp(-1.0, 1.0) * 32767.0) as i16;
        }
        let n = encoder.encode(&pcm, &mut packet)?.unwrap_or(0);
        out.extend_from_slice(&(n as u16).to_le_bytes());
        out.extend_from_slice(&packet[..n]);
    }
    Ok(out)
}

/// Decodes a clip, from anyone, to 48 kHz mono samples in [-1, 1].
pub fn decode_clip(bytes: &[u8]) -> Result<Vec<f32>> {
    if bytes.len() as u64 > MAX_SOUND_BYTES {
        bail!("clip is too large");
    }
    let Some(rest) = bytes.strip_prefix(MAGIC) else {
        bail!("not a Beacon sound");
    };
    let (count, mut rest) = take_u16(rest)?;
    let count = count as usize;
    if count == 0 || count > MAX_FRAMES {
        bail!("clip has {count} frames");
    }
    let mut decoder = Decoder::new()?;
    let mut out = Vec::with_capacity(count * FRAME_SAMPLES);
    let mut pcm = [0i16; FRAME_SAMPLES];
    for _ in 0..count {
        let (len, after) = take_u16(rest)?;
        let len = len as usize;
        if len > MAX_PACKET || len > after.len() {
            bail!("clip frame is cut short or too large");
        }
        let (packet, after) = after.split_at(len);
        rest = after;
        if len == 0 {
            pcm.fill(0);
        } else {
            decoder.decode(packet, &mut pcm)?;
        }
        out.extend(pcm.iter().map(|&s| s as f32 / 32768.0));
    }
    if !rest.is_empty() {
        bail!("clip has trailing bytes");
    }
    Ok(out)
}

fn take_u16(bytes: &[u8]) -> Result<(u16, &[u8])> {
    match bytes {
        [a, b, rest @ ..] => Ok((u16::from_le_bytes([*a, *b]), rest)),
        _ => bail!("clip is cut short"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(seconds: f32, amp: f32) -> Vec<f32> {
        let n = (seconds * SAMPLE_RATE as f32) as usize;
        (0..n)
            .map(|i| (i as f32 / SAMPLE_RATE as f32 * 440.0 * std::f32::consts::TAU).sin() * amp)
            .collect()
    }

    #[test]
    fn clips_round_trip_trimmed_and_levelled() {
        let mut samples = vec![0.0; 24_000];
        samples.extend(tone(1.0, 0.05));
        samples.extend(vec![0.0; 24_000]);
        let (clip, ms) = encode_clip(&samples).unwrap();
        assert!((990..=1010).contains(&ms), "{ms} ms");
        assert!(clip.len() as u64 <= MAX_SOUND_BYTES);
        let pcm = decode_clip(&clip).unwrap();
        // Leading and trailing silence are gone.
        assert!(pcm.len() <= 50 * FRAME_SAMPLES + 2 * FRAME_SAMPLES);
        let peak = pcm.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!((0.35..0.65).contains(&peak), "peak {peak}");
    }

    #[test]
    fn the_longest_noisiest_clip_still_fits() {
        // White-ish noise is the hardest thing to compress.
        let mut x = 1u32;
        let noise: Vec<f32> = (0..(MAX_SOUND_MS as usize * 48))
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x as f32 / u32::MAX as f32) * 2.0 - 1.0
            })
            .collect();
        let (clip, ms) = encode_clip(&noise).unwrap();
        assert!(clip.len() as u64 <= MAX_SOUND_BYTES, "{} bytes", clip.len());
        assert_eq!(ms, MAX_SOUND_MS);
        decode_clip(&clip).unwrap();
    }

    #[test]
    fn silent_or_long_sounds_are_refused() {
        assert!(encode_clip(&vec![0.0; 48_000]).is_err());
        assert!(encode_clip(&[]).is_err());
        let err = encode_clip(&tone(6.0, 0.5)).unwrap_err();
        assert!(format!("{err}").contains("at most 5 seconds"), "{err}");
    }

    #[test]
    fn bad_clips_from_peers_are_refused() {
        let (clip, _) = encode_clip(&tone(0.5, 0.5)).unwrap();
        assert!(decode_clip(&clip[..clip.len() - 3]).is_err(), "cut short");
        let mut trailing = clip.clone();
        trailing.push(0);
        assert!(decode_clip(&trailing).is_err(), "trailing bytes");
        assert!(decode_clip(b"RIFF\0\0\0\0WAVE").is_err(), "not ours");
        let mut huge_count = clip.clone();
        huge_count[4..6].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(decode_clip(&huge_count).is_err(), "too many frames");
        let mut huge_frame = MAGIC.to_vec();
        huge_frame.extend_from_slice(&1u16.to_le_bytes());
        huge_frame.extend_from_slice(&5000u16.to_le_bytes());
        huge_frame.extend(vec![0u8; 5000]);
        assert!(decode_clip(&huge_frame).is_err(), "oversized frame");
        assert!(decode_clip(&vec![0u8; MAX_SOUND_BYTES as usize + 1]).is_err());
    }
}
