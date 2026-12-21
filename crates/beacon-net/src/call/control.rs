//! The control stream of a call connection: the hello, then mute, camera
//! and screen state, which tracks each side wants, keyframe requests,
//! voice loss reports and video sizes.

use iroh::endpoint::{RecvStream, SendStream};

use super::relay::RelayCaps;
use super::*;

/// Largest control message accepted from a peer.
const MAX_CONTROL: usize = 64 * 1024;

/// Messages on a call's control stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) enum Control {
    Hello {
        server: ServerId,
        name: String,
    },
    State(MediaState),
    Watch {
        track: Track,
        on: bool,
    },
    Keyframe {
        track: Track,
    },
    /// How much of the sender's voice is lost on the way to us, in percent,
    /// so its encoder can size FEC for it.
    AudioLoss {
        percent: u8,
    },
    /// [`Control::Hello`] with the caller's device certificate, when its
    /// endpoint isn't its account. Only sent on [`CALL_ALPN_V1`].
    HelloV1 {
        server: ServerId,
        name: String,
        cert: Option<Vec<u8>>,
    },
    /// How tall, in pixels, the sender shows our track, so we needn't send
    /// more than that. 0: it isn't visible now, so send no video, though a
    /// screen's sound goes on. Versions from before this skip it.
    Size {
        track: Track,
        height: u16,
    },
    /// The sender played this sound from the server's board. Versions from
    /// before the soundboard skip it.
    Sound {
        id: beacon_core::SoundId,
    },
    /// Video codec families the sender decodes (e.g. `av01`, `hvc1`,
    /// `avc1`). Versions from before this skip it and are taken to decode
    /// H.264 and VP8.
    Decoders {
        families: Vec<String>,
    },
    /// What the sender does with forwarded screenshares (see `relay`).
    /// Versions from before this skip it, and never get forwarded frames.
    Relay(RelayCaps),
    /// From a sharer to its hub: forward our screen to these watchers, each
    /// starting from what its direct link took (none: stop).
    RelayTo {
        peers: Vec<(PublicKey, u32)>,
    },
    /// From a sharer to a watcher: our screen now comes through this hub
    /// (`None`: straight from us).
    RelayVia {
        hub: Option<PublicKey>,
    },
    /// From a hub to the sharer: what each of its links to the sharer's
    /// watchers takes, in bits per second.
    RelayRates {
        rates: Vec<(PublicKey, u32)>,
    },
}

pub(super) async fn write_control(send: &mut SendStream, msg: &Control) -> Result<()> {
    let body = postcard::to_stdvec(msg)?;
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&body);
    send.write_all(&buf).await?;
    Ok(())
}

pub(super) async fn read_control(recv: &mut RecvStream) -> Result<Control> {
    Ok(postcard::from_bytes(&read_control_body(recv).await?)?)
}

async fn read_control_body(recv: &mut RecvStream) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_CONTROL {
        bail!("control message too large");
    }
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body).await?;
    Ok(body)
}

pub(super) async fn control_writer(mut send: SendStream, mut rx: mpsc::Receiver<Control>) {
    while let Some(msg) = rx.recv().await {
        if write_control(&mut send, &msg).await.is_err() {
            return;
        }
    }
}

pub(super) async fn control_reader(
    call: Weak<CallState>,
    link: Arc<LinkShared>,
    mut recv: RecvStream,
) {
    loop {
        let Ok(body) = read_control_body(&mut recv).await else {
            return;
        };
        // A message from a newer version we don't know: skip it, rather
        // than stop listening to this peer.
        let Ok(msg) = postcard::from_bytes::<Control>(&body) else {
            continue;
        };
        let Some(call) = call.upgrade() else { return };
        match msg {
            Control::Hello { name, .. } | Control::HelloV1 { name, .. } => {
                *link.name.lock().unwrap() = safe_name(&name)
            }
            Control::State(state) => {
                let Some(state) = state.checked() else {
                    debug!(peer = %link.id.fmt_short(), "ignoring invalid media state");
                    continue;
                };
                let old = std::mem::replace(&mut *link.remote.lock().unwrap(), state.clone());
                for track in Track::ALL {
                    // A new or re-encoded track: watch it (unless the app
                    // said not to) and start from a keyframe.
                    if state.track(track).is_some() && old.track(track) != state.track(track) {
                        let mut rx = link.rx[track.idx()].lock().unwrap();
                        rx.reset();
                        if rx.wanted {
                            // Size first, so it starts with the right one.
                            let want = call.wants.lock().unwrap().get(&(link.id, track)).copied();
                            if let Some(height) = want.and_then(|w| w.height) {
                                let _ = link.control.try_send(Control::Size { track, height });
                            }
                            let _ = link.control.try_send(Control::Watch { track, on: true });
                        }
                    }
                }
                call.emit(CallEvent::PeerState {
                    peer: link.id,
                    state,
                });
            }
            Control::Watch { track, on } => {
                link.watching[track.idx()].store(on, Ordering::Relaxed);
                // Read before taking the link's lock: never hold both.
                let (max, others) = {
                    let t = call.tracks[track.idx()].lock().unwrap();
                    (t.max_bps as f64, t.encoders[0].target as f64)
                };
                let watchers = call.links.lock().unwrap().len().max(1) as f64;
                let rendition = {
                    let mut tx = link.tx[track.idx()].lock().unwrap();
                    tx.need_key = true;
                    tx.inflight.clear();
                    tx.cancel.send_modify(|g| *g += 1);
                    if on && tx.est_bps == 0.0 {
                        // Start at half the chosen cap (at least the
                        // default start), then probe up from there. In a
                        // big call start with a share of a modest total, but
                        // not below what the others get already.
                        tx.est_bps = track
                            .start_bps()
                            .max(max / 2.0)
                            .min(START_TOTAL_BPS / watchers)
                            .max(others);
                        if max > 0.0 {
                            tx.est_bps = tx.est_bps.min(max);
                        }
                    }
                    tx.rendition
                };
                if on {
                    call.request_keyframe(track, rendition);
                }
                call.update_bitrates();
            }
            Control::Keyframe { track } => {
                let rendition = {
                    let mut tx = link.tx[track.idx()].lock().unwrap();
                    tx.need_key = true;
                    tx.rendition
                };
                call.request_keyframe(track, rendition);
            }
            Control::Size { track, height } => {
                {
                    let mut tx = link.tx[track.idx()].lock().unwrap();
                    if tx.hidden() {
                        // Frames were left out meanwhile.
                        tx.need_key = true;
                    }
                    tx.height = Some(height);
                }
                call.update_bitrates();
            }
            Control::AudioLoss { percent } => {
                link.remote_loss.store(percent as u32, Ordering::Relaxed);
                call.update_audio_loss();
            }
            Control::Sound { id } => call.on_sound(link.id, id),
            Control::Decoders { families } => {
                *link.decoders.lock().unwrap() = Some(codecs::checked(families));
                call.decoders_changed();
            }
            Control::Relay(caps) => {
                *link.relay.caps.lock().unwrap() = caps;
                call.update_bitrates();
            }
            Control::RelayTo { peers } => call.on_relay_to(&link, peers),
            Control::RelayVia { hub } => call.on_relay_via(&link, hub),
            Control::RelayRates { rates } => call.on_relay_rates(&link, rates),
        }
    }
}
