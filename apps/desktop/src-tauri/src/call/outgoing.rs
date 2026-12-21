//! Our own encoded video, from the webview to the call.

use beacon_net::{Rendition, Track, VideoFrame};
use bytes::Bytes;
use tauri::{
    State,
    ipc::{InvokeBody, Request},
};

use super::{CallApp, with_call};
use crate::CmdResult;

/// Header of a video frame from the webview: track, flags, temporal layer,
/// timestamp (µs, little endian).
const OUT_HEADER: usize = 11;

/// One encoded frame from the webview, as a raw body.
#[tauri::command]
pub async fn video_frame(app: State<'_, CallApp>, request: Request<'_>) -> CmdResult<()> {
    let InvokeBody::Raw(body) = request.body() else {
        return Err("expected a binary body".into());
    };
    if body.len() <= OUT_HEADER {
        return Err("frame too short".into());
    }
    let track = match body[0] {
        0 => Track::Camera,
        1 => Track::Screen,
        _ => return Err("bad track".into()),
    };
    let frame = VideoFrame {
        track,
        rendition: if body[1] & 2 != 0 {
            Rendition::Low
        } else {
            Rendition::Full
        },
        keyframe: body[1] & 1 != 0,
        layer: body[2],
        timestamp_us: u64::from_le_bytes(body[3..11].try_into().unwrap()),
        data: Bytes::copy_from_slice(&body[OUT_HEADER..]),
    };
    let call = with_call(&app, |a| a.call.clone())?;
    call.send_video(frame);
    Ok(())
}
