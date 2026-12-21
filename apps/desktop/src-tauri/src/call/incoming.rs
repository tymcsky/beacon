//! Friends' encoded video, from the call to the webview.
//!
//! The webview pulls frames in batches: one `video_pull` call returns every
//! frame that arrived while the previous one was under way, and waits for
//! the next if there is none. Pushing each frame through a channel cost two
//! IPC round trips per frame (Tauri sends anything over 1 KiB as a script
//! that fetches it back), which at 60 fps from several friends fell behind,
//! delivered frames in bursts and piled up while the webview was busy.

use std::{
    collections::{HashSet, VecDeque},
    sync::Mutex,
    time::Duration,
};

use beacon_core::PublicKey;
use beacon_net::{Track, VideoFrame};
use tauri::{State, ipc::Response};
use tokio::{sync::Notify, time::Instant};

use super::{CallApp, with_call};
use crate::CmdResult;

/// Header of a frame for the webview: peer id (32), track, flags, timestamp
/// (8, little endian). `video_recv.js` reads it.
const HEADER: usize = 42;
/// Length prefix of each frame in a batch (u32, little endian).
const LEN_PREFIX: usize = 4;
/// Most frames and bytes waiting for the webview. Past either it has stopped
/// keeping up: what waits is dropped and each stream starts over from a
/// keyframe, rather than playing seconds late.
const MAX_FRAMES: usize = 240;
const MAX_BYTES: usize = 24 * 1024 * 1024;
/// How long a pull waits for a frame before returning empty, so the webview
/// notices when the call is over.
const PULL_WAIT: Duration = Duration::from_millis(500);

type StreamKey = (PublicKey, Track);

struct Waiting {
    stream: StreamKey,
    bytes: Vec<u8>,
}

/// Frames waiting for the webview, and streams that lost some and need a
/// keyframe.
#[derive(Default)]
struct Queue {
    frames: VecDeque<Waiting>,
    bytes: usize,
    /// Streams whose frames were dropped: their next frames can't be
    /// decoded until a keyframe comes.
    broken: HashSet<StreamKey>,
    /// Streams to ask for a keyframe at the next pull.
    want_key: Vec<StreamKey>,
}

impl Queue {
    fn push(&mut self, from: PublicKey, frame: &VideoFrame) {
        let stream = (from, frame.track);
        let len = HEADER + frame.data.len();
        if self.frames.len() >= MAX_FRAMES || self.bytes + len > MAX_BYTES {
            self.drop_waiting();
            self.break_stream(stream);
        }
        if frame.keyframe {
            self.broken.remove(&stream);
        } else if self.broken.contains(&stream) {
            return;
        }
        let mut bytes = Vec::with_capacity(len);
        bytes.extend_from_slice(from.as_bytes());
        bytes.push(frame.track as u8);
        bytes.push(frame.keyframe as u8);
        bytes.extend_from_slice(&frame.timestamp_us.to_le_bytes());
        bytes.extend_from_slice(&frame.data);
        self.bytes += len;
        self.frames.push_back(Waiting { stream, bytes });
    }

    fn drop_waiting(&mut self) {
        let dropped: Vec<_> = self.frames.drain(..).map(|w| w.stream).collect();
        self.bytes = 0;
        for stream in dropped {
            self.break_stream(stream);
        }
    }

    fn break_stream(&mut self, stream: StreamKey) {
        if self.broken.insert(stream) {
            self.want_key.push(stream);
        }
    }

    fn is_empty(&self) -> bool {
        self.frames.is_empty() && self.want_key.is_empty()
    }

    /// Everything waiting, as one body of length-prefixed frames, and the
    /// streams to ask for a keyframe.
    fn take(&mut self) -> (Vec<u8>, Vec<StreamKey>) {
        let mut body = Vec::with_capacity(self.bytes + self.frames.len() * LEN_PREFIX);
        for w in self.frames.drain(..) {
            body.extend_from_slice(&(w.bytes.len() as u32).to_le_bytes());
            body.extend_from_slice(&w.bytes);
        }
        self.bytes = 0;
        (body, std::mem::take(&mut self.want_key))
    }
}

/// Received video waiting for the webview to pull it.
#[derive(Default)]
pub(super) struct Inbox {
    queue: Mutex<Queue>,
    ready: Notify,
}

impl Inbox {
    /// Takes a frame the call received, ready to decode.
    pub(super) fn push(&self, from: PublicKey, frame: &VideoFrame) {
        self.queue.lock().unwrap().push(from, frame);
        self.ready.notify_one();
    }

    /// Forgets everything, e.g. from a call we left.
    pub(super) fn clear(&self) {
        *self.queue.lock().unwrap() = Queue::default();
    }

    /// Waits up to `wait` for frames, then takes all there are.
    async fn next_batch(&self, wait: Duration) -> (Vec<u8>, Vec<StreamKey>) {
        let deadline = Instant::now() + wait;
        loop {
            let ready = self.ready.notified();
            {
                let mut queue = self.queue.lock().unwrap();
                if !queue.is_empty() {
                    return queue.take();
                }
            }
            if tokio::time::timeout_at(deadline, ready).await.is_err() {
                return self.queue.lock().unwrap().take();
            }
        }
    }
}

/// Friends' video frames that arrived since the last call, as a raw body of
/// length-prefixed frames; waits briefly if there are none yet.
#[tauri::command]
pub async fn video_pull(app: State<'_, CallApp>) -> CmdResult<Response> {
    let (body, want_key) = app.video_in.next_batch(PULL_WAIT).await;
    for (peer, track) in want_key {
        // Also makes the call hold back that stream's frames until the
        // keyframe, so nothing undecodable reaches the webview.
        let _ = with_call(&app, |a| a.call.request_keyframe(peer, track));
    }
    Ok(Response::new(body))
}

#[cfg(test)]
mod tests {
    use beacon_net::Rendition;
    use bytes::Bytes;

    use super::*;

    fn peer(n: u8) -> PublicKey {
        beacon_core::SecretKey::from_bytes(&[n; 32]).public()
    }

    fn frame(track: Track, keyframe: bool, len: usize) -> VideoFrame {
        VideoFrame {
            track,
            rendition: Rendition::Full,
            keyframe,
            layer: 0,
            timestamp_us: 7,
            data: Bytes::from(vec![9; len]),
        }
    }

    fn lengths(body: &[u8]) -> Vec<usize> {
        let mut out = vec![];
        let mut rest = body;
        while let Some((len, tail)) = rest.split_first_chunk::<LEN_PREFIX>() {
            let len = u32::from_le_bytes(*len) as usize;
            out.push(len);
            rest = &tail[len..];
        }
        out
    }

    #[test]
    fn a_batch_has_every_waiting_frame_in_order() {
        let mut q = Queue::default();
        q.push(peer(1), &frame(Track::Screen, true, 10));
        q.push(peer(1), &frame(Track::Screen, false, 3));
        q.push(peer(2), &frame(Track::Camera, false, 5));
        let (body, want_key) = q.take();
        assert_eq!(lengths(&body), [HEADER + 10, HEADER + 3, HEADER + 5]);
        assert_eq!(&body[LEN_PREFIX..LEN_PREFIX + 32], peer(1).as_bytes());
        assert_eq!(body[LEN_PREFIX + 32], Track::Screen as u8);
        assert_eq!(body[LEN_PREFIX + 33], 1);
        assert!(want_key.is_empty());
        assert!(q.is_empty());
    }

    #[test]
    fn falling_behind_starts_each_stream_over_from_a_keyframe() {
        let mut q = Queue::default();
        for _ in 0..MAX_FRAMES {
            q.push(peer(1), &frame(Track::Screen, false, 1));
        }
        q.push(peer(2), &frame(Track::Camera, false, 1));
        let (body, want_key) = q.take();
        // All dropped: none of them can be decoded without what went before.
        assert!(body.is_empty());
        assert_eq!(want_key.len(), 2);
        assert!(want_key.contains(&(peer(1), Track::Screen)));
        assert!(want_key.contains(&(peer(2), Track::Camera)));
        // Until its keyframe, a dropped stream's frames are held back.
        q.push(peer(1), &frame(Track::Screen, false, 1));
        assert!(q.take().0.is_empty());
        q.push(peer(1), &frame(Track::Screen, true, 1));
        q.push(peer(1), &frame(Track::Screen, false, 1));
        let (body, want_key) = q.take();
        assert_eq!(lengths(&body).len(), 2);
        assert!(want_key.is_empty());
    }

    #[test]
    fn too_many_bytes_waiting_drops_them_too() {
        let mut q = Queue::default();
        q.push(peer(1), &frame(Track::Screen, true, MAX_BYTES - HEADER));
        q.push(peer(1), &frame(Track::Screen, true, 10));
        let (body, want_key) = q.take();
        // The new keyframe is good on its own.
        assert_eq!(lengths(&body), [HEADER + 10]);
        assert_eq!(want_key, [(peer(1), Track::Screen)]);
    }

    #[test]
    fn a_pull_returns_waiting_frames_or_nothing_after_its_wait() {
        let inbox = Inbox::default();
        let (body, _) = tauri::async_runtime::block_on(inbox.next_batch(Duration::ZERO));
        assert!(body.is_empty());
        inbox.push(peer(1), &frame(Track::Camera, true, 4));
        let (body, _) = tauri::async_runtime::block_on(inbox.next_batch(PULL_WAIT));
        assert_eq!(lengths(&body), [HEADER + 4]);
    }
}
