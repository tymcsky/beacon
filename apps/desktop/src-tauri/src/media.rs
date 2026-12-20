//! Photos, GIFs, videos and link previews in the text chat.
//!
//! The webview hands picked files to [`add_media`] as raw bytes, then sends
//! the message with their hashes. It shows media through the
//! `beacon-media` URI scheme (`beacon-media://localhost/<hash>?t=<mime>`),
//! after [`fetch_media`] has brought the blob to this device. Download
//! progress arrives as `media:progress` events.

use beacon_core::{Attachment, BlobHash, LinkPreview, Thumbnail};
use beacon_net::{MediaProgress, Node, SharedGif};
use serde::{Deserialize, Serialize};
use tauri::{
    Manager, Runtime, State, UriSchemeContext, UriSchemeResponder,
    http::{Request as HttpRequest, Response, StatusCode, header},
    ipc::{InvokeBody, Request},
};
use tauri_plugin_opener::OpenerExt;

use crate::{CmdResult, err, server_id};

/// URI scheme the webview loads media from.
pub const SCHEME: &str = "beacon-media";
/// Most bytes served for one range request, so seeking in a long video
/// doesn't read the whole file.
const MAX_CHUNK: u64 = 4 * 1024 * 1024;

fn hash(s: &str) -> CmdResult<BlobHash> {
    s.parse().map_err(err)
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ThumbnailDto {
    hash: String,
    size: u64,
    mime: String,
    width: u32,
    height: u32,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct AttachmentDto {
    hash: String,
    size: u64,
    name: String,
    mime: String,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    thumbnail: Option<ThumbnailDto>,
}

impl From<Attachment> for AttachmentDto {
    fn from(a: Attachment) -> Self {
        Self {
            hash: a.hash.to_string(),
            size: a.size,
            name: beacon_core::display_safe(&a.name, 256),
            mime: a.mime,
            width: a.width,
            height: a.height,
            duration_ms: a.duration_ms,
            thumbnail: a.thumbnail.map(|t| ThumbnailDto {
                hash: t.hash.to_string(),
                size: t.size,
                mime: t.mime,
                width: t.width,
                height: t.height,
            }),
        }
    }
}

impl TryFrom<AttachmentDto> for Attachment {
    type Error = String;
    fn try_from(a: AttachmentDto) -> CmdResult<Self> {
        Ok(Self {
            hash: hash(&a.hash)?,
            size: a.size,
            name: a.name,
            mime: a.mime,
            width: a.width,
            height: a.height,
            duration_ms: a.duration_ms,
            thumbnail: a
                .thumbnail
                .map(|t| {
                    Ok::<_, String>(Thumbnail {
                        hash: hash(&t.hash)?,
                        size: t.size,
                        mime: t.mime,
                        width: t.width,
                        height: t.height,
                    })
                })
                .transpose()?,
        })
    }
}

#[derive(Serialize, Clone)]
pub struct PreviewDto {
    url: String,
    site_name: String,
    title: String,
    description: String,
    image: Option<AttachmentDto>,
    direct: bool,
    large_image: bool,
}

impl From<LinkPreview> for PreviewDto {
    fn from(p: LinkPreview) -> Self {
        Self {
            url: p.url,
            site_name: beacon_core::display_safe(&p.site_name, 300),
            title: beacon_core::display_safe(&p.title, 300),
            description: beacon_core::display_safe(&p.description, 300),
            image: p.image.map(Into::into),
            direct: p.direct,
            large_image: p.large_image,
        }
    }
}

/// A GIF in the picker's library. `mine` marks GIFs this device sent.
#[derive(Serialize, Clone)]
pub struct SharedGifDto {
    attachment: AttachmentDto,
    server_id: String,
    author_id: String,
    author_name: String,
    sent_at_ms: u64,
    times: u32,
    text: String,
    mine: bool,
}

impl SharedGifDto {
    fn new(node: &Node, g: SharedGif) -> Self {
        Self {
            mine: g.author == node.id(),
            attachment: g.attachment.into(),
            server_id: g.server.to_string(),
            author_id: g.author.to_string(),
            author_name: g.author_name,
            sent_at_ms: g.sent_at_ms,
            times: g.times,
            text: g.text,
        }
    }
}

#[derive(Serialize, Clone)]
pub struct AddedDto {
    hash: String,
    size: u64,
}

#[derive(Serialize, Clone)]
pub struct ProgressDto {
    hash: String,
    received: u64,
    size: u64,
}

impl From<MediaProgress> for ProgressDto {
    fn from(p: MediaProgress) -> Self {
        Self {
            hash: p.hash.to_string(),
            received: p.received,
            size: p.size,
        }
    }
}

/// Adds a picked, pasted or dropped file (the raw body) to the blob store,
/// for a message to the server in the `x-server-id` header.
#[tauri::command]
pub async fn add_media(node: State<'_, Node>, request: Request<'_>) -> CmdResult<AddedDto> {
    let InvokeBody::Raw(body) = request.body() else {
        return Err("expected a binary body".into());
    };
    let server = request
        .headers()
        .get("x-server-id")
        .and_then(|v| v.to_str().ok())
        .ok_or("missing x-server-id header")?;
    let server = server_id(server)?;
    let (h, size) = node
        .add_media(server, body.clone().into())
        .await
        .map_err(err)?;
    Ok(AddedDto {
        hash: h.to_string(),
        size,
    })
}

/// Brings a blob shared in a server to this device, from its author or
/// whichever peers in the server have it. Resolves once it is here.
#[tauri::command]
pub async fn fetch_media(
    node: State<'_, Node>,
    server_id: String,
    hash: String,
    size: u64,
    author_id: Option<String>,
) -> CmdResult<()> {
    let author = author_id
        .map(|a| a.parse::<beacon_core::PublicKey>().map_err(err))
        .transpose()?;
    node.fetch_media(
        self::server_id(&server_id)?,
        self::hash(&hash)?,
        size,
        author,
    )
    .await
    .map_err(err)
}

/// Whether a blob is already on this device, so it can show at once.
#[tauri::command]
pub async fn has_media(node: State<'_, Node>, hash: String) -> CmdResult<bool> {
    Ok(node
        .media_size(self::hash(&hash)?)
        .await
        .map_err(err)?
        .is_some())
}

/// Fetches a preview of a link typed in the composer.
#[tauri::command]
pub async fn link_preview(
    node: State<'_, Node>,
    server_id: String,
    url: String,
) -> CmdResult<PreviewDto> {
    let p = node
        .link_preview(self::server_id(&server_id)?, &url)
        .await
        .map_err(err)?;
    Ok(p.into())
}

/// Every GIF shared in this device's servers, newest first, for the GIF
/// picker. Reads local history only: no outside service is involved.
#[tauri::command]
pub async fn gif_library(node: State<'_, Node>) -> CmdResult<Vec<SharedGifDto>> {
    let node = node.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let gifs = node.gif_library().map_err(err)?;
        Ok(gifs
            .into_iter()
            .map(|g| SharedGifDto::new(&node, g))
            .collect())
    })
    .await
    .map_err(err)?
}

/// Opens a link from the chat in the default browser.
#[tauri::command]
pub fn open_link(app: tauri::AppHandle, url: String) -> CmdResult<()> {
    let url = web_link(&url).ok_or("only web links can be opened")?;
    app.opener().open_url(url, None::<&str>).map_err(err)
}

/// The link as the browser should get it, if it is a plain web link: http
/// or https, with a host and no user name or password (which can disguise
/// where a link really goes, e.g. `https://github.com@evil.example`).
fn web_link(url: &str) -> Option<String> {
    let url = tauri::Url::parse(url.trim()).ok()?;
    let ok = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|h| !h.is_empty())
        && url.username().is_empty()
        && url.password().is_none();
    ok.then(|| url.to_string())
}

pub(crate) fn attachments(list: Vec<AttachmentDto>) -> CmdResult<Vec<Attachment>> {
    list.into_iter().map(Attachment::try_from).collect()
}

/// Media types the scheme serves as themselves. Anything else is served
/// as plain bytes, so a blob can never run as a page or script.
fn safe_mime(m: &str) -> &'static str {
    match m {
        "image/png" => "image/png",
        "image/jpeg" => "image/jpeg",
        "image/gif" => "image/gif",
        "image/webp" => "image/webp",
        "image/avif" => "image/avif",
        "image/bmp" => "image/bmp",
        "video/mp4" => "video/mp4",
        "video/webm" => "video/webm",
        "video/ogg" => "video/ogg",
        "video/quicktime" => "video/quicktime",
        "video/x-matroska" => "video/x-matroska",
        _ => "application/octet-stream",
    }
}

/// Parses a `Range: bytes=start-end` header into start and end (exclusive).
fn parse_range(v: &str, size: u64) -> Option<(u64, u64)> {
    let spec = v.trim().strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = spec.split_once('-')?;
    let (start, end) = if a.is_empty() {
        // Suffix: the last `b` bytes.
        let n: u64 = b.parse().ok()?;
        (size.saturating_sub(n), size)
    } else {
        let start: u64 = a.parse().ok()?;
        let end = if b.is_empty() {
            size
        } else {
            b.parse::<u64>().ok()?.saturating_add(1).min(size)
        };
        (start, end)
    };
    (start < end && start < size).then_some((start, end))
}

/// Serves `beacon-media://localhost/<hash>?t=<mime>` from the blob store,
/// with range requests so videos can seek.
pub fn protocol<R: Runtime>(
    ctx: UriSchemeContext<'_, R>,
    request: HttpRequest<Vec<u8>>,
    responder: UriSchemeResponder,
) {
    let node = ctx.app_handle().state::<Node>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let response = serve(&node, &request).await.unwrap_or_else(|status| {
            Response::builder()
                .status(status)
                .body(Vec::new())
                .expect("static response is valid")
        });
        responder.respond(response);
    });
}

async fn serve(
    node: &Node,
    request: &HttpRequest<Vec<u8>>,
) -> Result<Response<Vec<u8>>, StatusCode> {
    let uri = request.uri();
    let h: BlobHash = uri
        .path()
        .trim_start_matches('/')
        .parse()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let mime = uri
        .query()
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("t=")))
        .map(|m| m.replace("%2F", "/").replace("%2f", "/"))
        .unwrap_or_default();
    let size = node
        .media_size(h)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let range = request
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok());
    let (status, start, end) = match range {
        Some(r) => {
            let (start, end) = parse_range(r, size).ok_or(StatusCode::RANGE_NOT_SATISFIABLE)?;
            (
                StatusCode::PARTIAL_CONTENT,
                start,
                end.min(start + MAX_CHUNK),
            )
        }
        None => (StatusCode::OK, 0, size),
    };
    let (_, data) = node
        .read_media(h, (start, end))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut resp = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, safe_mime(&mime))
        .header(header::CONTENT_LENGTH, data.len())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "max-age=31536000, immutable")
        .header("X-Content-Type-Options", "nosniff")
        .header(header::CONTENT_SECURITY_POLICY, "default-src 'none'")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
    if status == StatusCode::PARTIAL_CONTENT {
        resp = resp.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{size}", start + data.len() as u64 - 1),
        );
    }
    resp.body(data)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-", 100), Some((0, 100)));
        assert_eq!(parse_range("bytes=10-19", 100), Some((10, 20)));
        assert_eq!(parse_range("bytes=90-200", 100), Some((90, 100)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 100)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("items=0-1", 100), None);
    }

    #[test]
    fn only_plain_web_links_open() {
        assert_eq!(
            web_link("https://example.com/a?b=1").as_deref(),
            Some("https://example.com/a?b=1")
        );
        assert!(web_link("file:///C:/Windows/System32/calc.exe").is_none());
        assert!(web_link("javascript:alert(1)").is_none());
        assert!(web_link("ms-msdt:/id PCWDiagnostic").is_none());
        assert!(web_link("https://github.com@evil.example/").is_none());
        assert!(web_link("http://").is_none());
    }

    #[test]
    fn only_media_types_are_served_as_such() {
        assert_eq!(safe_mime("image/gif"), "image/gif");
        assert_eq!(safe_mime("image/svg+xml"), "application/octet-stream");
        assert_eq!(safe_mime("text/html"), "application/octet-stream");
    }
}
