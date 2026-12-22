//! Link previews: fetches a page's OpenGraph / Twitter card tags, or the
//! media itself when a link points straight at an image or GIF.

use std::{sync::Once, time::Duration};

use anyhow::{Context, Result, bail};
use bytes::{Bytes, BytesMut};
use reqwest::{Url, header};

/// Most of a page that is read looking for its tags. They sit in `<head>`.
const MAX_HTML: usize = 768 * 1024;
/// Largest preview image (or directly linked image / GIF) that is fetched.
pub(crate) const MAX_PREVIEW_IMAGE: usize = 8 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(8);
const MAX_TEXT: usize = 300;

pub(crate) struct Image {
    pub bytes: Bytes,
    pub mime: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
}

pub(crate) struct Page {
    pub site_name: String,
    pub title: String,
    pub description: String,
    pub image: Option<Image>,
    pub direct: bool,
    pub large_image: bool,
}

/// Android has no list of trusted certificates that Rust can read, so there
/// Beacon brings its own. Elsewhere the system's is used.
#[cfg(target_os = "android")]
fn trusting_the_web(builder: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = rustls::crypto::CryptoProvider::get_default()
        .context("no TLS provider")?
        .clone();
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("setting up HTTPS")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(builder.tls_backend_preconfigured(config))
}

#[cfg(not(target_os = "android"))]
fn trusting_the_web(builder: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder> {
    Ok(builder)
}

pub(crate) fn client() -> Result<reqwest::Client> {
    // iroh already brings rustls with the ring provider: use it for HTTPS too.
    static PROVIDER: Once = Once::new();
    PROVIDER.call_once(|| {
        // The ring provider lacks post-quantum key exchange, which link
        // previews of public pages don't need.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    Ok(trusting_the_web(reqwest::Client::builder())?
        .user_agent(concat!(
            "Mozilla/5.0 (compatible; Beacon/",
            env!("CARGO_PKG_VERSION"),
            "; link preview)"
        ))
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()?)
}

/// Image types shown inline. SVG is left out: it can carry scripts.
pub(crate) fn is_inline_image(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/avif" | "image/bmp"
    )
}

pub(crate) async fn fetch(client: &reqwest::Client, url: &str) -> Result<Page> {
    let url = Url::parse(url.trim()).context("not a valid link")?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("only http and https links get previews");
    }
    let resp = client
        .get(url.clone())
        .header(
            header::ACCEPT,
            "text/html,application/xhtml+xml,image/*;q=0.9,*/*;q=0.5",
        )
        .send()
        .await?
        .error_for_status()?;
    let mime = mime_of(&resp);
    if is_inline_image(&mime) {
        let image = read_image(resp, &mime, resp_name(&url)).await?;
        return Ok(Page {
            site_name: url.host_str().unwrap_or_default().to_string(),
            title: String::new(),
            description: String::new(),
            image: Some(image),
            direct: true,
            large_image: true,
        });
    }
    if mime != "text/html" && mime != "application/xhtml+xml" {
        bail!("no preview for {mime}");
    }
    let final_url = resp.url().clone();
    let html = read_limited(resp, MAX_HTML, false).await?;
    let html = String::from_utf8_lossy(&html);
    let meta = parse_html(&html);
    let image = match meta.image.as_deref().and_then(|i| final_url.join(i).ok()) {
        Some(img) if matches!(img.scheme(), "http" | "https") => {
            match fetch_image(client, img).await {
                Ok(mut image) => {
                    if image.width == 0 {
                        (image.width, image.height) = (meta.image_width, meta.image_height);
                    }
                    Some(image)
                }
                Err(err) => {
                    tracing::debug!("no preview image: {err:#}");
                    None
                }
            }
        }
        _ => None,
    };
    Ok(Page {
        site_name: clip(meta.site_name.unwrap_or_else(|| {
            final_url
                .host_str()
                .unwrap_or_default()
                .trim_start_matches("www.")
                .to_string()
        })),
        title: clip(meta.title.unwrap_or_default()),
        description: clip(meta.description.unwrap_or_default()),
        image,
        direct: false,
        large_image: meta.large_image,
    })
}

async fn fetch_image(client: &reqwest::Client, url: Url) -> Result<Image> {
    let resp = client
        .get(url.clone())
        .header(header::ACCEPT, "image/*")
        .send()
        .await?
        .error_for_status()?;
    let mime = mime_of(&resp);
    read_image(resp, &mime, resp_name(&url)).await
}

async fn read_image(resp: reqwest::Response, mime: &str, name: String) -> Result<Image> {
    if !is_inline_image(mime) {
        bail!("{mime} is not an image that can be shown");
    }
    let bytes = read_limited(resp, MAX_PREVIEW_IMAGE, true).await?.freeze();
    let (width, height) = image_size(&bytes).unwrap_or((0, 0));
    Ok(Image {
        bytes,
        mime: mime.to_string(),
        name,
        width,
        height,
    })
}

fn mime_of(resp: &reqwest::Response) -> String {
    resp.headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn resp_name(url: &Url) -> String {
    url.path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
        .unwrap_or("image")
        .chars()
        .take(128)
        .collect()
}

/// Reads up to `max` bytes of the body. With `strict`, a longer body is an
/// error; otherwise it is cut off.
async fn read_limited(mut resp: reqwest::Response, max: usize, strict: bool) -> Result<BytesMut> {
    if strict && resp.content_length().is_some_and(|n| n as usize > max) {
        bail!("too large to preview");
    }
    let mut out = BytesMut::new();
    while let Some(chunk) = resp.chunk().await? {
        if out.len() + chunk.len() > max {
            if strict {
                bail!("too large to preview");
            }
            out.extend_from_slice(&chunk[..max - out.len()]);
            break;
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn clip(s: String) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= MAX_TEXT {
        return s;
    }
    let mut out: String = s.chars().take(MAX_TEXT - 1).collect();
    out.push('…');
    out
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Meta {
    pub site_name: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub image: Option<String>,
    pub image_width: u32,
    pub image_height: u32,
    pub large_image: bool,
}

/// Pulls the preview tags out of a page: OpenGraph first, then Twitter
/// cards, then the plain `<title>` and description.
pub(crate) fn parse_html(html: &str) -> Meta {
    let mut og: Vec<(String, String)> = Vec::new();
    let mut title = None;
    let lower = html.to_ascii_lowercase();
    let mut pos = 0;
    while let Some(start) = lower[pos..].find('<').map(|i| pos + i) {
        let rest = &lower[start + 1..];
        if rest.starts_with("/head") || rest.starts_with("body") {
            break;
        }
        let Some(end) = lower[start..].find('>').map(|i| start + i) else {
            break;
        };
        if rest.starts_with("meta") {
            let attrs = parse_attrs(&html[start + 5..end]);
            let key = attrs
                .iter()
                .find(|(k, _)| k == "property" || k == "name")
                .map(|(_, v)| v.to_ascii_lowercase());
            let content = attrs.iter().find(|(k, _)| k == "content").map(|(_, v)| v);
            if let (Some(key), Some(content)) = (key, content) {
                og.push((key, decode_entities(content)));
            }
        } else if rest.starts_with("title") && title.is_none() {
            let text_start = end + 1;
            if let Some(close) = lower[text_start..].find("</title") {
                title = Some(decode_entities(&html[text_start..text_start + close]));
            }
        }
        pos = end + 1;
    }
    let get = |keys: &[&str]| {
        keys.iter().find_map(|k| {
            og.iter()
                .find(|(key, v)| key == k && !v.trim().is_empty())
                .map(|(_, v)| v.trim().to_string())
        })
    };
    let num = |k: &str| get(&[k]).and_then(|v| v.parse().ok()).unwrap_or(0);
    Meta {
        site_name: get(&["og:site_name", "application-name"]),
        title: get(&["og:title", "twitter:title"]).or(title.map(|t| t.trim().to_string())),
        description: get(&["og:description", "twitter:description", "description"]),
        image: get(&[
            "og:image:secure_url",
            "og:image",
            "og:image:url",
            "twitter:image",
            "twitter:image:src",
        ]),
        image_width: num("og:image:width"),
        image_height: num("og:image:height"),
        large_image: get(&["twitter:card"]).is_some_and(|c| c == "summary_large_image")
            || num("og:image:width") >= 600,
    }
}

/// Parses `name="value"` pairs. Names come back lowercase.
fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' {
            i += 1;
        }
        let name = s[start..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                i += 1;
                let vs = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                value = s[vs..i].to_string();
                i += 1;
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = s[vs..i].to_string();
            }
        }
        if !name.is_empty() {
            out.push((name, value));
        } else {
            i += 1;
        }
    }
    out
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let Some(semi) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..semi];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ => ent
                .strip_prefix("#x")
                .or_else(|| ent.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Width and height of a PNG, GIF, JPEG or WebP, read from its header.
pub(crate) fn image_size(b: &[u8]) -> Option<(u32, u32)> {
    let be32 = |i: usize| Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let le16 = |i: usize| Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?) as u32);
    let be16 = |i: usize| Some(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?) as u32);
    let le24 = |i: usize| {
        let s = b.get(i..i + 3)?;
        Some(s[0] as u32 | (s[1] as u32) << 8 | (s[2] as u32) << 16)
    };
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((be32(16)?, be32(20)?));
    }
    if b.starts_with(b"GIF8") {
        return Some((le16(6)?, le16(8)?));
    }
    if b.len() > 30 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return match &b[12..16] {
            b"VP8X" => Some((le24(24)? + 1, le24(27)? + 1)),
            b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            b"VP8L" => {
                let v = u32::from_le_bytes(b.get(21..25)?.try_into().ok()?);
                Some(((v & 0x3fff) + 1, ((v >> 14) & 0x3fff) + 1))
            }
            _ => None,
        };
    }
    if b.starts_with(&[0xff, 0xd8]) {
        let mut i = 2;
        while i + 9 < b.len() {
            if b[i] != 0xff {
                i += 1;
                continue;
            }
            let marker = b[i + 1];
            if marker == 0xff {
                i += 1;
                continue;
            }
            let len = be16(i + 2)? as usize;
            // Start-of-frame markers carry the size (not DHT/JPG/DAC).
            if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                return Some((be16(i + 7)?, be16(i + 5)?));
            }
            i += 2 + len;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_open_graph_and_falls_back() {
        let html = r#"<!doctype html><html><head>
            <title>Plain &amp; simple</title>
            <meta name="description" content="fallback">
            <meta property="og:title" content="Patch 1.2 &#8211; what&#39;s new" />
            <meta property='og:site_name' content='Game News'>
            <meta property="og:image" content="/img/hero.png">
            <meta name="twitter:card" content="summary_large_image">
            </head><body><meta property="og:title" content="ignored"></body>"#;
        let m = parse_html(html);
        assert_eq!(m.title.as_deref(), Some("Patch 1.2 – what's new"));
        assert_eq!(m.site_name.as_deref(), Some("Game News"));
        assert_eq!(m.description.as_deref(), Some("fallback"));
        assert_eq!(m.image.as_deref(), Some("/img/hero.png"));
        assert!(m.large_image);

        let m = parse_html("<head><title> Just a title </title></head>");
        assert_eq!(m.title.as_deref(), Some("Just a title"));
        assert_eq!(m.image, None);
    }

    #[test]
    fn reads_image_sizes() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend(640u32.to_be_bytes());
        png.extend(480u32.to_be_bytes());
        assert_eq!(image_size(&png), Some((640, 480)));
        let gif = b"GIF89a\x40\x01\xf0\x00rest";
        assert_eq!(image_size(gif), Some((320, 240)));
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0];
        jpeg.extend([0xff, 0xc0, 0, 17, 8, 0x01, 0x68, 0x02, 0x80, 3, 0, 0, 0, 0]);
        assert_eq!(image_size(&jpeg), Some((640, 360)));
        assert_eq!(image_size(b"nope"), None);
    }
}
