//! Thin safe wrappers around libopus (via `unsafe-libopus`), set up for
//! low-latency, high-fidelity voice: 48 kHz fullband mono, 20 ms frames,
//! in-band FEC sized to the loss listeners report.

use anyhow::{Result, bail};
use unsafe_libopus as unsafe_ffi;
use unsafe_libopus::{opus_decoder_ctl, opus_encoder_ctl};

/// Opus always runs at 48 kHz here.
pub const SAMPLE_RATE: u32 = 48_000;
/// 20 ms at 48 kHz.
pub const FRAME_SAMPLES: usize = 960;
/// Frame length in milliseconds.
pub const FRAME_MS: u32 = 20;
/// Largest encoded frame we accept from the encoder. Voice at our bitrates
/// is a few hundred bytes; this leaves room for VBR peaks plus FEC and stays
/// inside one QUIC datagram.
pub const MAX_PACKET: usize = 1000;
/// Largest packet handed to the decoder.
const MAX_DECODE_PACKET: usize = 1275;

/// Voice encoder.
pub struct Encoder(*mut unsafe_ffi::OpusEncoder);

// SAFETY: the encoder state is plain memory owned by this value and only used
// through `&mut self`.
unsafe impl Send for Encoder {}

impl Encoder {
    /// A fullband mono voice encoder at `bitrate` bits per second, with
    /// in-band FEC tuned for `loss_percent` expected loss.
    ///
    /// `OPUS_APPLICATION_AUDIO` rather than `VOIP`: VOIP adds its own
    /// high-pass and formant emphasis, made for narrow links; at our
    /// bitrates the aim is to sound like the microphone. The signal is still
    /// marked as voice, so Opus picks its speech-tuned modes.
    pub fn new(bitrate: i32, loss_percent: i32) -> Result<Self> {
        let mut err = 0;
        let st = unsafe {
            unsafe_ffi::opus_encoder_create(
                SAMPLE_RATE as i32,
                1,
                unsafe_ffi::OPUS_APPLICATION_AUDIO,
                &mut err,
            )
        };
        if st.is_null() || err != unsafe_ffi::OPUS_OK {
            bail!("opus encoder: error {err}");
        }
        let enc = Encoder(st);
        unsafe {
            opus_encoder_ctl!(st, unsafe_ffi::OPUS_SET_BITRATE_REQUEST, bitrate);
            opus_encoder_ctl!(st, unsafe_ffi::OPUS_SET_VBR_REQUEST, 1);
            opus_encoder_ctl!(st, unsafe_ffi::OPUS_SET_INBAND_FEC_REQUEST, 1);
            opus_encoder_ctl!(
                st,
                unsafe_ffi::OPUS_SET_PACKET_LOSS_PERC_REQUEST,
                loss_percent
            );
            opus_encoder_ctl!(st, unsafe_ffi::OPUS_SET_DTX_REQUEST, 1);
            opus_encoder_ctl!(
                st,
                unsafe_ffi::OPUS_SET_SIGNAL_REQUEST,
                unsafe_ffi::OPUS_SIGNAL_VOICE
            );
            // The whole 20 kHz band, not wideband (8 kHz) voice.
            opus_encoder_ctl!(
                st,
                unsafe_ffi::OPUS_SET_MAX_BANDWIDTH_REQUEST,
                unsafe_ffi::OPUS_BANDWIDTH_FULLBAND
            );
            // Our input is 16-bit; this lets Opus spend no bits below it.
            opus_encoder_ctl!(st, unsafe_ffi::OPUS_SET_LSB_DEPTH_REQUEST, 16);
            // Best quality; still well under 1 ms per 20 ms frame.
            opus_encoder_ctl!(st, unsafe_ffi::OPUS_SET_COMPLEXITY_REQUEST, 10);
        }
        Ok(enc)
    }

    /// Tunes the encoder for music and game sound rather than speech.
    pub fn set_music(&mut self) {
        unsafe {
            opus_encoder_ctl!(
                self.0,
                unsafe_ffi::OPUS_SET_SIGNAL_REQUEST,
                unsafe_ffi::OPUS_SIGNAL_MUSIC
            );
        }
    }

    /// Retunes in-band FEC for this much expected packet loss (0-100). At 0
    /// no FEC is sent and every bit goes to quality.
    pub fn set_packet_loss(&mut self, percent: i32) {
        unsafe {
            opus_encoder_ctl!(
                self.0,
                unsafe_ffi::OPUS_SET_PACKET_LOSS_PERC_REQUEST,
                percent.clamp(0, 100)
            );
        }
    }

    /// Changes the target bitrate.
    pub fn set_bitrate(&mut self, bitrate: i32) {
        unsafe {
            opus_encoder_ctl!(self.0, unsafe_ffi::OPUS_SET_BITRATE_REQUEST, bitrate);
        }
    }

    /// Encodes one 20 ms frame. Returns `None` when DTX says the frame is
    /// silence and need not be sent.
    pub fn encode(
        &mut self,
        pcm: &[i16; FRAME_SAMPLES],
        out: &mut [u8; MAX_PACKET],
    ) -> Result<Option<usize>> {
        let n = unsafe {
            unsafe_ffi::opus_encode(
                self.0,
                pcm.as_ptr(),
                FRAME_SAMPLES as i32,
                out.as_mut_ptr(),
                MAX_PACKET as i32,
            )
        };
        if n < 0 {
            bail!("opus encode: error {n}");
        }
        // libopus returns 1-2 bytes for frames DTX can drop.
        Ok((n > 2).then_some(n as usize))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { unsafe_ffi::opus_encoder_destroy(self.0) }
    }
}

/// Voice decoder, one per remote speaker.
pub struct Decoder(*mut unsafe_ffi::OpusDecoder);

// SAFETY: as for `Encoder`.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Result<Self> {
        let mut err = 0;
        let st = unsafe { unsafe_ffi::opus_decoder_create(SAMPLE_RATE as i32, 1, &mut err) };
        if st.is_null() || err != unsafe_ffi::OPUS_OK {
            bail!("opus decoder: error {err}");
        }
        Ok(Decoder(st))
    }

    /// Decodes a packet into one 20 ms frame.
    pub fn decode(&mut self, packet: &[u8], out: &mut [i16; FRAME_SAMPLES]) -> Result<()> {
        self.run(packet, out, false)
    }

    /// Rebuilds a lost frame from the FEC data in the packet that follows it.
    pub fn decode_fec(&mut self, next_packet: &[u8], out: &mut [i16; FRAME_SAMPLES]) -> Result<()> {
        self.run(next_packet, out, true)
    }

    /// Conceals a missing frame (packet loss concealment, or comfort noise
    /// during the sender's DTX silence).
    pub fn conceal(&mut self, out: &mut [i16; FRAME_SAMPLES]) -> Result<()> {
        self.run(&[], out, false)
    }

    /// Forgets decoder history, after a long gap.
    pub fn reset(&mut self) {
        unsafe {
            opus_decoder_ctl!(self.0, unsafe_ffi::OPUS_RESET_STATE);
        }
    }

    fn run(&mut self, packet: &[u8], out: &mut [i16; FRAME_SAMPLES], fec: bool) -> Result<()> {
        // Packets come from the network: never hand libopus more than a
        // valid Opus packet can be (RFC 6716, 3.4: 1275 bytes per frame).
        if packet.len() > MAX_DECODE_PACKET {
            bail!("opus packet too large: {} bytes", packet.len());
        }
        let (ptr, len) = if packet.is_empty() {
            (std::ptr::null(), 0)
        } else {
            (packet.as_ptr(), packet.len() as i32)
        };
        let n = unsafe {
            unsafe_ffi::opus_decode(
                self.0,
                ptr,
                len,
                out.as_mut_ptr(),
                FRAME_SAMPLES as i32,
                fec as i32,
            )
        };
        if n < 0 {
            bail!("opus decode: error {n}");
        }
        if (n as usize) < FRAME_SAMPLES {
            out[n as usize..].fill(0);
        }
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { unsafe_ffi::opus_decoder_destroy(self.0) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frame: usize) -> [i16; FRAME_SAMPLES] {
        let mut pcm = [0i16; FRAME_SAMPLES];
        for (i, s) in pcm.iter_mut().enumerate() {
            let t = (frame * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
            *s = ((t * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16;
        }
        pcm
    }

    #[test]
    fn roundtrip_tone_and_dtx() {
        let mut enc = Encoder::new(32_000, 10).unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut buf = [0u8; MAX_PACKET];
        let mut out = [0i16; FRAME_SAMPLES];
        let mut energy = 0f64;
        for f in 0..50 {
            let n = enc
                .encode(&tone(f), &mut buf)
                .unwrap()
                .expect("tone is not silence");
            assert!(n < 200, "packet of {n} bytes is too big for 32 kbps");
            dec.decode(&buf[..n], &mut out).unwrap();
            if f > 10 {
                energy += out.iter().map(|&s| (s as f64).powi(2)).sum::<f64>();
            }
        }
        assert!(energy > 1e9, "decoded tone is too quiet: {energy}");
        // A long run of silence becomes DTX frames that are not sent.
        let silence = [0i16; FRAME_SAMPLES];
        let sent = (0..100)
            .filter(|_| enc.encode(&silence, &mut buf).unwrap().is_some())
            .count();
        assert!(sent < 30, "{sent} of 100 silent frames were sent");
        dec.conceal(&mut out).unwrap();
    }
}

#[cfg(test)]
mod plc {
    use super::*;

    /// unsafe-libopus 0.2.0 concealed every lost frame as full-scale noise
    /// (the constant clicking in calls). Concealment must stay quiet after
    /// silence and fade out after speech.
    #[test]
    fn concealment_is_quiet_and_fades() {
        for amp in [0.0f32, 6000.0] {
            let mut enc = Encoder::new(32_000, 10).unwrap();
            let mut dec = Decoder::new().unwrap();
            let mut buf = [0u8; MAX_PACKET];
            let mut out = [0i16; FRAME_SAMPLES];
            for f in 0..20 {
                let mut pcm = [0i16; FRAME_SAMPLES];
                for (i, s) in pcm.iter_mut().enumerate() {
                    let t = (f * FRAME_SAMPLES + i) as f32 / 48_000.0;
                    *s = ((t * 300.0 * std::f32::consts::TAU).sin() * amp) as i16;
                }
                if let Some(n) = enc.encode(&pcm, &mut buf).unwrap() {
                    dec.decode(&buf[..n], &mut out).unwrap();
                }
            }
            let mut peaks = vec![];
            for _ in 0..6 {
                dec.conceal(&mut out).unwrap();
                peaks.push(out.iter().map(|s| s.unsigned_abs()).max().unwrap());
            }
            let limit = (amp * 1.3) as u16 + 50;
            assert!(peaks.iter().all(|&p| p <= limit), "amp {amp}: {peaks:?}");
            assert!(
                peaks[5] <= 50,
                "amp {amp}: concealment doesn't fade: {peaks:?}"
            );
        }
    }
}

#[cfg(test)]
mod quality {
    use super::*;

    /// Something voice-like: a gliding 120-220 Hz pulse train (glottal
    /// harmonics up past 10 kHz) with a breathy noise floor.
    pub(crate) fn voiceish(frame: usize) -> [i16; FRAME_SAMPLES] {
        let mut pcm = [0i16; FRAME_SAMPLES];
        let mut seed = 0x1234_5678u32.wrapping_add(frame as u32 * 7919);
        for (i, s) in pcm.iter_mut().enumerate() {
            let n = frame * FRAME_SAMPLES + i;
            let t = n as f32 / 48_000.0;
            let f0 = 170.0 + 50.0 * (t * 1.3).sin();
            let mut v = 0.0;
            for h in 1..60 {
                let fh = f0 * h as f32;
                if fh > 16_000.0 {
                    break;
                }
                // Formant-ish envelope.
                let env = 1.0 / h as f32
                    * (1.0
                        + 2.0 * (-((fh - 700.0) / 300.0).powi(2)).exp()
                        + 1.5 * (-((fh - 1800.0) / 400.0).powi(2)).exp()
                        + 0.8 * (-((fh - 3000.0) / 600.0).powi(2)).exp());
                v += env * (t * fh * std::f32::consts::TAU).sin();
            }
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let noise = (seed as f32 / u32::MAX as f32 - 0.5) * 0.05;
            *s = ((v * 0.25 + noise) * 12_000.0).clamp(-32_000.0, 32_000.0) as i16;
        }
        pcm
    }

    #[test]
    fn voice_is_fullband_at_our_bitrate() {
        let mut enc = Encoder::new(64_000, 0).unwrap();
        let mut buf = [0u8; MAX_PACKET];
        let mut bytes = 0;
        let mut fullband = 0;
        for f in 0..100 {
            let n = enc.encode(&voiceish(f), &mut buf).unwrap().unwrap();
            bytes += n;
            let bw = unsafe { unsafe_ffi::opus_packet_get_bandwidth(buf.as_ptr()) };
            if bw == unsafe_ffi::OPUS_BANDWIDTH_FULLBAND {
                fullband += 1;
            }
        }
        let kbps = bytes * 8 / 2 / 1000;
        assert!(fullband >= 90, "only {fullband}/100 frames fullband");
        assert!((40..=80).contains(&kbps), "{kbps} kbps");
    }
}

#[cfg(test)]
mod compare {
    use super::quality::voiceish;
    use super::*;

    fn old_encoder() -> Encoder {
        let enc = Encoder::new(32_000, 10).unwrap();
        unsafe {
            // What we shipped before: VOIP-style defaults.
            opus_encoder_ctl!(enc.0, unsafe_ffi::OPUS_SET_COMPLEXITY_REQUEST, 8);
            opus_encoder_ctl!(
                enc.0,
                unsafe_ffi::OPUS_SET_APPLICATION_REQUEST,
                unsafe_ffi::OPUS_APPLICATION_VOIP
            );
        }
        enc
    }

    fn snr(mut enc: Encoder) -> (f64, f64) {
        let mut dec = Decoder::new().unwrap();
        let mut buf = [0u8; MAX_PACKET];
        let mut input = vec![];
        let mut output = vec![];
        for f in 0..150 {
            let pcm = voiceish(f);
            input.extend_from_slice(&pcm);
            let mut out = [0i16; FRAME_SAMPLES];
            let n = enc.encode(&pcm, &mut buf).unwrap().unwrap();
            dec.decode(&buf[..n], &mut out).unwrap();
            output.extend_from_slice(&out);
        }
        // Align for codec delay.
        let mut best = (f64::MIN, 0);
        for lag in 0..1000 {
            let (mut sig, mut err) = (0f64, 0f64);
            for i in 4800..input.len() - 1000 {
                let x = input[i] as f64;
                let y = output[i + lag] as f64;
                sig += x * x;
                err += (x - y) * (x - y);
            }
            let snr = 10.0 * (sig / err).log10();
            if snr > best.0 {
                best = (snr, lag);
            }
        }
        // Energy above 8 kHz kept: a crude first difference squared ratio.
        let hf = |v: &[i16]| {
            v.windows(3)
                .map(|w| {
                    let d = w[0] as f64 - 2.0 * w[1] as f64 + w[2] as f64;
                    d * d
                })
                .sum::<f64>()
        };
        (best.0, hf(&output[4800..]) / hf(&input[4800..]))
    }

    #[test]
    #[ignore = "prints a comparison"]
    fn old_vs_new() {
        let (a, ah) = snr(old_encoder());
        let (b, bh) = snr(Encoder::new(64_000, 0).unwrap());
        let (c, ch) = snr(Encoder::new(64_000, 5).unwrap());
        println!("old 32k voip: snr {a:.1} dB, highs kept {ah:.2}");
        println!("new 64k fb:   snr {b:.1} dB, highs kept {bh:.2}");
        println!("new 64k 5%fec: snr {c:.1} dB, highs kept {ch:.2}");
    }
}
