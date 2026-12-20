//! Profile photos.
//!
//! A photo is never shared as picked. The picker's file is decoded here,
//! turned upright, cropped to a square, scaled to [`AVATAR_PX`] and saved as
//! a fresh JPEG, which drops anything else the file carried (EXIF and GPS
//! data, comments, extra frames, or bytes crafted to exploit a decoder
//! somewhere else). Only that JPEG goes out, as a blob named in a signed
//! [`Profile`] that is announced on each server's gossip topic.
//!
//! Peers treat what they fetch as untrusted, whoever signed it: at most
//! [`MAX_AVATAR_BYTES`], JPEG only, at most [`MAX_REMOTE_PX`] a side. They
//! decode it with allocation limits and re-encode it themselves, and the UI
//! only ever shows that local copy. A photo that fails any check is dropped
//! and not tried again until its owner sets a new one.

use std::{collections::HashSet, io::Cursor, sync::Mutex};

use anyhow::{Context, Result, anyhow, bail};
use beacon_core::{AvatarRef, BlobHash, MAX_AVATAR_BYTES, Profile, PublicKey, ServerId};
use bytes::Bytes;
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbImage,
    codecs::jpeg::JpegEncoder, imageops::FilterType,
};
use tracing::debug;

use crate::{Event, Node, Wire};

/// Width and height of every profile photo, in pixels.
pub const AVATAR_PX: u32 = 256;
/// Largest file the photo picker accepts.
pub const MAX_PICKED_BYTES: usize = 40 * 1024 * 1024;
/// Largest side of a photo fetched from a peer. Ours are [`AVATAR_PX`];
/// a little slack lets a later version send bigger ones.
pub const MAX_REMOTE_PX: u32 = 1024;
/// JPEG quality of re-encoded photos.
const QUALITY: u8 = 85;
/// Background for transparent pictures, which JPEG can't keep.
const BACKDROP: [u8; 3] = [0x2a, 0x2a, 0x30];

/// Where the bytes being decoded came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A file the user picked on this device: common photo formats, large
    /// camera photos allowed.
    Picked,
    /// A peer's photo: small JPEGs only.
    Peer,
}

/// Decodes a picture and re-encodes it as a clean square JPEG of
/// [`AVATAR_PX`] a side. Fails on anything that isn't a plain picture
/// within the limits for `source`.
pub fn sanitize(bytes: &[u8], source: Source) -> Result<Vec<u8>> {
    let (max_bytes, max_px, max_alloc) = match source {
        Source::Picked => (MAX_PICKED_BYTES, 16_384, 512 * 1024 * 1024),
        Source::Peer => (MAX_AVATAR_BYTES as usize, MAX_REMOTE_PX, 16 * 1024 * 1024),
    };
    if bytes.is_empty() {
        bail!("the picture is empty");
    }
    if bytes.len() > max_bytes {
        bail!("the picture is too large");
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("could not read the picture")?;
    let allowed: &[ImageFormat] = match source {
        Source::Picked => &[
            ImageFormat::Jpeg,
            ImageFormat::Png,
            ImageFormat::WebP,
            ImageFormat::Gif,
        ],
        Source::Peer => &[ImageFormat::Jpeg],
    };
    match reader.format() {
        Some(f) if allowed.contains(&f) => {}
        _ => bail!("pick a JPEG, PNG, WebP or GIF picture"),
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(max_px);
    limits.max_image_height = Some(max_px);
    limits.max_alloc = Some(max_alloc);
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .context("could not read the picture")?;
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).context("could not read the picture")?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    if img.width() == 0 || img.height() == 0 {
        bail!("the picture is empty");
    }
    let square = img.resize_to_fill(AVATAR_PX, AVATAR_PX, FilterType::Lanczos3);
    let rgb = flatten(square);
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, QUALITY)
        .encode_image(&rgb)
        .context("could not save the picture")?;
    Ok(out)
}

/// Drops alpha, blending transparent parts onto [`BACKDROP`].
fn flatten(img: DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.into_rgb8();
    }
    let rgba = img.into_rgba8();
    let mut rgb = RgbImage::new(rgba.width(), rgba.height());
    for (dst, src) in rgb.pixels_mut().zip(rgba.pixels()) {
        let a = src[3] as u32;
        for c in 0..3 {
            dst[c] = ((src[c] as u32 * a + BACKDROP[c] as u32 * (255 - a) + 127) / 255) as u8;
        }
    }
    rgb
}

fn tag(h: BlobHash) -> String {
    format!("beacon/profile/{h}")
}

/// Profiles whose photo is being fetched, so each is fetched once.
#[derive(Default)]
pub(crate) struct Fetching(Mutex<HashSet<(PublicKey, u64)>>);

impl Node {
    /// Sets this device's profile photo from a picked file, and tells every
    /// server. Returns the photo's hash, to show it from the media store.
    pub async fn set_avatar(&self, picked: Bytes) -> Result<BlobHash> {
        let clean = tokio::task::spawn_blocking(move || sanitize(&picked, Source::Picked))
            .await
            .map_err(|e| anyhow!("{e}"))??;
        let size = clean.len() as u64;
        if size > MAX_AVATAR_BYTES {
            bail!("the picture is too detailed to share; try another");
        }
        let store = &self.inner.media.store;
        let added = store.add_bytes(clean).temp_tag().await?;
        let h = BlobHash(*added.hash().as_bytes());
        store.tags().set(tag(h), added.hash()).await?;
        self.publish_profile(Some(AvatarRef { hash: h, size }))
            .await?;
        Ok(h)
    }

    /// Removes this device's profile photo for everyone.
    pub async fn clear_avatar(&self) -> Result<()> {
        self.publish_profile(None).await
    }

    pub(crate) async fn publish_profile(&self, avatar: Option<AvatarRef>) -> Result<()> {
        let me = self.id();
        let old = self.store(|s| s.profile(&me))?;
        // Strictly newer than the last one, even if the clock went back.
        let at = beacon_core::now_ms().max(old.as_ref().map_or(0, |p| p.profile.updated_at_ms + 1));
        let profile = Profile::new(self.inner.endpoint.secret_key(), avatar, at)?;
        self.store(|s| {
            s.save_profile(&profile)?;
            s.set_profile_photo(&me, at, avatar.map(|a| a.hash))
        })?;
        if let Some(old) = old.and_then(|p| p.photo)
            && Some(old) != avatar.map(|a| a.hash)
        {
            self.untag_photo(old).await;
        }
        let _ = self.inner.events.send(Event::Avatar {
            peer: me,
            photo: avatar.map(|a| a.hash),
        });
        for server in self.servers()? {
            self.announce_profile(server.id).await;
        }
        Ok(())
    }

    /// Everyone's profile photo this device has checked, ours included, as
    /// hashes in the media store.
    pub fn avatars(&self) -> Result<Vec<(PublicKey, BlobHash)>> {
        let profiles = self.store(|s| s.profiles())?;
        Ok(profiles
            .into_iter()
            .filter_map(|p| Some((p.profile.peer, p.photo?)))
            .collect())
    }

    /// Our own profile photo, if set.
    pub fn my_avatar(&self) -> Result<Option<BlobHash>> {
        let me = self.id();
        Ok(self.store(|s| s.profile(&me))?.and_then(|p| p.photo))
    }

    /// Sends our profile on `server`'s topic, if we have one. Profiles are
    /// small, so this repeats whenever a neighbor appears and at each
    /// resync, which is how people who join later learn them.
    pub(crate) async fn announce_profile(&self, server: ServerId) {
        let me = self.id();
        let Ok(Some(p)) = self.store(|s| s.profile(&me)) else {
            return;
        };
        let sender = self
            .inner
            .topics
            .lock()
            .unwrap()
            .get(&server)
            .map(|t| t.sender.clone());
        let Some(sender) = sender else { return };
        let Ok(wire) = postcard::to_stdvec(&Wire::Profile(p.profile.to_bytes())) else {
            return;
        };
        if let Err(err) = sender.broadcast(Bytes::from(wire)).await {
            debug!(%server, "profile broadcast failed: {err}");
        }
    }

    /// Takes in a profile heard on `server`'s topic: keeps it if it is valid
    /// and newer, and fetches and checks its photo.
    pub(crate) fn on_profile(&self, server: ServerId, bytes: &[u8]) {
        let Ok(profile) = Profile::from_bytes(bytes) else {
            debug!(%server, "ignoring invalid profile");
            return;
        };
        if profile.peer == self.id() {
            return;
        }
        let peer = profile.peer;
        let old = self.store(|s| s.profile(&peer)).ok().flatten();
        let newer = match self.store(|s| s.save_profile(&profile)) {
            Ok(newer) => newer,
            Err(err) => {
                debug!("could not save profile: {err:#}");
                return;
            }
        };
        if newer {
            if let Some(old) = old.and_then(|p| p.photo) {
                let node = self.clone();
                self.inner
                    .rt
                    .spawn(async move { node.untag_photo(old).await });
            }
            if profile.avatar.is_none() {
                let _ = self.inner.events.send(Event::Avatar { peer, photo: None });
                return;
            }
        } else {
            // Already known: only go on if its photo is still missing, e.g.
            // because nobody who had it was online last time.
            match old {
                Some(p) if p.profile == profile && p.photo.is_none() && !p.bad => {}
                _ => return,
            }
        }
        let Some(avatar) = profile.avatar else { return };
        let key = (peer, profile.updated_at_ms);
        if !self.inner.avatar_fetches.0.lock().unwrap().insert(key) {
            return;
        }
        let node = self.clone();
        self.inner.rt.spawn(async move {
            let result = node
                .fetch_avatar(server, peer, profile.updated_at_ms, avatar)
                .await;
            if let Err(err) = result {
                debug!(peer = %peer.fmt_short(), "profile photo not fetched: {err:#}");
            }
            node.inner.avatar_fetches.0.lock().unwrap().remove(&key);
        });
    }

    async fn fetch_avatar(
        &self,
        server: ServerId,
        peer: PublicKey,
        updated_at_ms: u64,
        avatar: AvatarRef,
    ) -> Result<()> {
        // Network trouble leaves the photo missing, to try again at the
        // next announcement. Only bad content marks it bad.
        self.fetch_media(server, avatar.hash, avatar.size, Some(peer))
            .await?;
        let checked = match self.media_size(avatar.hash).await? {
            Some(size) if size == avatar.size && size <= MAX_AVATAR_BYTES => {
                let (_, raw) = self.read_media(avatar.hash, (0, size)).await?;
                tokio::task::spawn_blocking(move || sanitize(&raw, Source::Peer))
                    .await
                    .map_err(|e| anyhow!("{e}"))?
            }
            _ => Err(anyhow!("wrong size")),
        };
        let clean = match checked {
            Ok(clean) => clean,
            Err(err) => {
                self.store(|s| s.set_profile_photo(&peer, updated_at_ms, None))?;
                // Don't keep, or pass on, what failed the checks.
                let _ = self
                    .inner
                    .media
                    .store
                    .tags()
                    .delete(format!("beacon/{server}/{}", avatar.hash))
                    .await;
                return Err(err.context("bad profile photo"));
            }
        };
        let store = &self.inner.media.store;
        let added = store.add_bytes(clean).temp_tag().await?;
        let h = BlobHash(*added.hash().as_bytes());
        store.tags().set(tag(h), added.hash()).await?;
        if self.store(|s| s.set_profile_photo(&peer, updated_at_ms, Some(h)))? {
            let _ = self.inner.events.send(Event::Avatar {
                peer,
                photo: Some(h),
            });
        } else {
            // A newer profile arrived meanwhile.
            self.untag_photo(h).await;
        }
        Ok(())
    }

    /// Lets the media store delete a photo nobody uses any more, unless
    /// another profile still shows the same picture.
    async fn untag_photo(&self, h: BlobHash) {
        let in_use = self
            .store(|s| s.profiles())
            .map(|all| all.iter().any(|p| p.photo == Some(h)))
            .unwrap_or(true);
        if !in_use {
            let _ = self.inner.media.store.tags().delete(tag(h)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, Rgba, RgbaImage, codecs::png::PngEncoder};

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_fn(w, h, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, 90, 200])
        });
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    #[test]
    fn picked_photos_become_small_square_jpegs() {
        let clean = sanitize(&png(640, 360), Source::Picked).unwrap();
        assert!(clean.starts_with(&[0xff, 0xd8]));
        assert!((clean.len() as u64) < MAX_AVATAR_BYTES);
        let img = image::load_from_memory(&clean).unwrap();
        assert_eq!((img.width(), img.height()), (AVATAR_PX, AVATAR_PX));
        // And what we send passes the checks peers run.
        let again = sanitize(&clean, Source::Peer).unwrap();
        assert!(again.starts_with(&[0xff, 0xd8]));
    }

    #[test]
    fn peers_photos_must_be_small_jpegs() {
        // Not JPEG.
        assert!(sanitize(&png(64, 64), Source::Peer).is_err());
        // Not a picture at all.
        assert!(sanitize(b"MZ\x90\x00 definitely an exe", Source::Peer).is_err());
        assert!(sanitize(b"<svg onload=alert(1)>", Source::Picked).is_err());
        assert!(sanitize(&[], Source::Picked).is_err());
        // A JPEG with a polyglot tail: decoding drops the tail.
        let mut jpeg = sanitize(&png(64, 64), Source::Picked).unwrap();
        jpeg.extend_from_slice(b"PK\x03\x04 zip payload");
        let clean = sanitize(&jpeg, Source::Peer).unwrap();
        assert!(!clean.windows(4).any(|w| w == b"PK\x03\x04"));
        // Too big to be a profile photo.
        let big = vec![0u8; MAX_AVATAR_BYTES as usize + 1];
        assert!(sanitize(&big, Source::Peer).is_err());
    }

    #[test]
    fn huge_dimensions_are_refused_before_decoding() {
        // A tiny file that claims to be enormous (a "decompression bomb").
        let mut img = RgbImage::new(2000, 8);
        img.fill(7);
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 50)
            .encode_image(&img)
            .unwrap();
        let err = sanitize(&jpeg, Source::Peer).unwrap_err();
        assert!(format!("{err:#}").contains("could not read"), "{err:#}");
    }
}
