//! Our own encoded video, from the webview to the call.
//!
//! The webview hands frames over in batches: whatever its encoders made
//! while the previous hand-off was under way goes in one call. Each IPC call
//! takes a few milliseconds on Windows, and one call per frame capped a
//! 60 fps share (plus its small version and the camera) well below 60.

use beacon_net::{Rendition, Track, VideoFrame};
use bytes::Bytes;
use tauri::{
    State,
    ipc::{InvokeBody, Request},
};

use super::{CallApp, with_call};
use crate::CmdResult;

/// Length prefix of each frame in a batch (u32, little endian).
const LEN_PREFIX: usize = 4;

/// Header of a video frame from the webview: track, flags, temporal layer,
/// timestamp (µs, little endian).
const OUT_HEADER: usize = 11;

/// Encoded frames from the webview, in order, as a raw body: each one is a
/// length prefix, then the header, then the encoded bytes.
#[tauri::command]
pub async fn video_frames(app: State<'_, CallApp>, request: Request<'_>) -> CmdResult<()> {
    let InvokeBody::Raw(body) = request.body() else {
        return Err("expected a binary body".into());
    };
    let frames = parse_batch(body)?;
    let call = with_call(&app, |a| a.call.clone())?;
    for frame in frames {
        call.send_video(frame);
    }
    Ok(())
}

/// Splits a batch into frames. A malformed batch is refused whole, so a bad
/// frame can't shift the ones after it.
fn parse_batch(mut body: &[u8]) -> Result<Vec<VideoFrame>, String> {
    let mut frames = Vec::new();
    while !body.is_empty() {
        let Some((len, rest)) = body.split_first_chunk::<LEN_PREFIX>() else {
            return Err("frame length cut short".into());
        };
        let len = u32::from_le_bytes(*len) as usize;
        if len > rest.len() {
            return Err("frame cut short".into());
        }
        let (frame, rest) = rest.split_at(len);
        frames.push(parse_frame(frame)?);
        body = rest;
    }
    Ok(frames)
}

fn parse_frame(frame: &[u8]) -> Result<VideoFrame, String> {
    let Some((header, data)) = frame.split_first_chunk::<OUT_HEADER>() else {
        return Err("frame too short".into());
    };
    if data.is_empty() {
        return Err("frame too short".into());
    }
    let [track, flags, layer, ts @ ..] = *header;
    let track = match track {
        0 => Track::Camera,
        1 => Track::Screen,
        _ => return Err("bad track".into()),
    };
    Ok(VideoFrame {
        track,
        rendition: if flags & 2 != 0 {
            Rendition::Low
        } else {
            Rendition::Full
        },
        keyframe: flags & 1 != 0,
        layer,
        timestamp_us: u64::from_le_bytes(ts),
        data: Bytes::copy_from_slice(data),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(track: u8, flags: u8, ts: u64, data: &[u8]) -> Vec<u8> {
        let len = (OUT_HEADER + data.len()) as u32;
        let mut out = len.to_le_bytes().to_vec();
        out.extend([track, flags, 1]);
        out.extend(ts.to_le_bytes());
        out.extend(data);
        out
    }

    #[test]
    fn a_batch_keeps_its_frames_in_order() {
        let mut body = framed(1, 1, 10, b"key");
        body.extend(framed(1, 2, 20, b"low"));
        body.extend(framed(0, 0, 30, b"cam"));
        let frames = parse_batch(&body).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].track, Track::Screen);
        assert!(frames[0].keyframe);
        assert_eq!(frames[0].rendition, Rendition::Full);
        assert_eq!(frames[0].layer, 1);
        assert_eq!(&frames[0].data[..], b"key");
        assert_eq!(frames[1].rendition, Rendition::Low);
        assert!(!frames[1].keyframe);
        assert_eq!(frames[1].timestamp_us, 20);
        assert_eq!(frames[2].track, Track::Camera);
        assert_eq!(&frames[2].data[..], b"cam");
    }

    #[test]
    fn an_empty_batch_has_no_frames() {
        assert!(parse_batch(&[]).unwrap().is_empty());
    }

    #[test]
    fn a_cut_short_batch_is_refused() {
        let mut body = framed(1, 0, 10, b"frame");
        body.truncate(body.len() - 1);
        assert!(parse_batch(&body).is_err());
        assert!(parse_batch(&[1, 0]).is_err());
    }

    #[test]
    fn a_frame_without_data_or_a_known_track_is_refused() {
        assert!(parse_batch(&framed(1, 0, 10, b"")).is_err());
        assert!(parse_batch(&framed(7, 0, 10, b"x")).is_err());
        let mut short = 3u32.to_le_bytes().to_vec();
        short.extend([1, 0, 0]);
        assert!(parse_batch(&short).is_err());
    }
}
