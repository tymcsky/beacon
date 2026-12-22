//! Link codes as QR codes: a computer shows one, a phone's camera reads it.

use qrcode::{Color, EcLevel, QrCode};
use serde::Serialize;
use tauri::ipc::Request;

use crate::{CmdResult, body, err};

/// Width and height of a picture from the webview (u16, little endian each).
const PICTURE_HEADER: usize = 4;

/// A QR code to draw: `width` squares across and down, row by row.
#[derive(Serialize)]
pub struct QrDto {
    width: usize,
    dark: Vec<bool>,
}

#[tauri::command]
pub fn qr_code(text: String) -> CmdResult<QrDto> {
    encode(&text)
}

/// Reads the QR code in a camera picture, if there is one. The body is the
/// picture's width and height, then one byte of brightness per pixel.
#[tauri::command]
pub async fn read_qr(request: Request<'_>) -> CmdResult<Option<String>> {
    let picture = body::bytes_of(&request)?.into_owned();
    tauri::async_runtime::spawn_blocking(move || decode(&picture))
        .await
        .map_err(err)?
}

fn encode(text: &str) -> CmdResult<QrDto> {
    // Low error correction: it's read off a clean screen, and fewer, larger
    // squares are easier on the camera.
    let code = QrCode::with_error_correction_level(text, EcLevel::L).map_err(err)?;
    Ok(QrDto {
        width: code.width(),
        dark: code
            .to_colors()
            .into_iter()
            .map(|c| c == Color::Dark)
            .collect(),
    })
}

fn decode(picture: &[u8]) -> CmdResult<Option<String>> {
    let Some(([w0, w1, h0, h1], pixels)) = picture.split_first_chunk::<PICTURE_HEADER>() else {
        return Err("picture cut short".into());
    };
    let width = usize::from(u16::from_le_bytes([*w0, *w1]));
    let height = usize::from(u16::from_le_bytes([*h0, *h1]));
    if width == 0 || height == 0 || pixels.len() != width * height {
        return Err("picture has the wrong size".into());
    }
    let mut image =
        rqrr::PreparedImage::prepare_from_greyscale(width, height, |x, y| pixels[y * width + x]);
    // A blurry frame often has a grid that doesn't decode: the next one may.
    Ok(image
        .detect_grids()
        .into_iter()
        .find_map(|grid| grid.decode().ok())
        .map(|(_, text)| text))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture of `code`, with `scale` pixels per square and a margin.
    fn picture_of(code: &QrDto, scale: usize) -> Vec<u8> {
        let margin = 4;
        let side = (code.width + 2 * margin) * scale;
        let mut out = Vec::new();
        out.extend((side as u16).to_le_bytes());
        out.extend((side as u16).to_le_bytes());
        for y in 0..side {
            for x in 0..side {
                let square = |at: usize| (at / scale).checked_sub(margin);
                let dark = match (square(x), square(y)) {
                    (Some(col), Some(row)) if col < code.width && row < code.width => {
                        code.dark[row * code.width + col]
                    }
                    _ => false,
                };
                out.push(if dark { 20 } else { 235 });
            }
        }
        out
    }

    #[test]
    fn a_shown_code_reads_back() {
        // As long as a real link code with a few addresses in it.
        let text = format!("BEACONLINK{}", "A7QZ2".repeat(70));
        let picture = picture_of(&encode(&text).unwrap(), 5);
        assert_eq!(decode(&picture).unwrap(), Some(text));
    }

    #[test]
    fn a_picture_without_a_code_reads_as_nothing() {
        let mut picture = vec![64, 0, 64, 0];
        picture.extend([128; 64 * 64]);
        assert_eq!(decode(&picture).unwrap(), None);
    }

    #[test]
    fn a_picture_of_the_wrong_size_is_refused() {
        assert!(decode(&[1, 0]).is_err());
        assert!(decode(&[0, 0, 0, 0]).is_err());
        assert!(decode(&[2, 0, 2, 0, 9, 9, 9]).is_err());
    }
}
