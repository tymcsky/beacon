//! Hear yourself: captures the default microphone and plays it back through
//! the speakers via the full voice path (noise suppression, Opus, jitter
//! buffer, mixer). Useful for checking audio devices and latency.
//!
//! `cargo run -p beacon-media --example loopback --release`

use std::{sync::mpsc, time::Duration};

use beacon_media::AudioEngine;

fn main() -> anyhow::Result<()> {
    let (tx, rx) = mpsc::channel::<(u32, Vec<u8>)>();
    let (engine, devices) = AudioEngine::start(Box::new(move |seq, packet| {
        let _ = tx.send((seq, packet.to_vec()));
    }))?;
    println!("mic: {:?}, speakers: {:?}", devices.input, devices.output);
    println!("speak; you should hear yourself. Ctrl+C to stop.");
    let me = beacon_core::SecretKey::generate().public();
    let mut bytes = 0usize;
    let mut packets = 0usize;
    let mut last = std::time::Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok((seq, packet)) => {
                bytes += packet.len();
                packets += 1;
                engine.push(me, seq, &packet);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
        if last.elapsed() >= Duration::from_secs(5) {
            let kbps = bytes as f64 * 8.0 / 5.0 / 1000.0;
            println!("{packets} packets in 5 s, {kbps:.1} kbps of voice (silence is not sent)");
            bytes = 0;
            packets = 0;
            last = std::time::Instant::now();
        }
    }
    Ok(())
}
