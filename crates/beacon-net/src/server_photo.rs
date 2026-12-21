//! Server photos: the picture each server shows in place of its initials.
//!
//! Its creator picks a file, which is cleaned up like a profile photo (see
//! [`crate::avatar`]): decoded, cropped square, re-encoded as a small JPEG.
//! That JPEG is shared as a blob named in a signed [`ServerPhoto`] in the
//! server's feed, so it syncs like chat history and reaches friends who
//! were offline.
//!
//! Peers fetch the blob, check and re-encode it themselves, and only ever
//! show that local copy. Which copy is shown for which record is kept in
//! this device's settings, so a photo is fetched once, and one that fails
//! the checks isn't tried again until the creator sets another.

use std::{collections::HashSet, sync::Mutex};

use anyhow::{Result, anyhow, bail};
use beacon_core::{AvatarRef, BlobHash, MAX_AVATAR_BYTES, ServerId, ServerPhoto, now_ms};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::{
    Event, Node,
    avatar::{Source, sanitize},
};

/// What this device shows for a server's current photo record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Shown {
    /// The [`ServerPhoto::key`] of the record this is for.
    record: String,
    /// The blob the record named, which this device keeps to pass on;
    /// `None` when the record removed the photo.
    shared: Option<BlobHash>,
    /// Our checked copy, or `None` when there is no photo or it failed the
    /// checks.
    copy: Option<BlobHash>,
}

impl Shown {
    /// For a record that removed the photo, or found none to show.
    fn nothing(record: &ServerPhoto) -> Self {
        Self {
            record: record.key(),
            shared: None,
            copy: None,
        }
    }
}

fn setting(server: ServerId) -> String {
    format!("server-photo/{server}")
}

/// Photo records being fetched, so each is fetched once at a time.
#[derive(Default)]
pub(crate) struct Fetching(Mutex<HashSet<(ServerId, String)>>);

impl Node {
    /// Sets a server's photo from a picked file, for everyone. Only its
    /// creator may. Returns the photo's hash, to show it from the media
    /// store.
    pub async fn set_server_photo(&self, server: ServerId, picked: Bytes) -> Result<BlobHash> {
        self.check_may_set_photo(server)?;
        let clean = tokio::task::spawn_blocking(move || sanitize(&picked, Source::Picked))
            .await
            .map_err(|e| anyhow!("{e}"))??;
        if clean.len() as u64 > MAX_AVATAR_BYTES {
            bail!("the picture is too detailed to share; try another");
        }
        let (h, size) = self.add_media(server, clean.into()).await?;
        let photo = AvatarRef { hash: h, size };
        let record = self.publish_server_photo(server, Some(photo)).await?;
        self.show_server_photo(
            server,
            Shown {
                record: record.key(),
                shared: Some(h),
                copy: Some(h),
            },
        )
        .await;
        Ok(h)
    }

    /// Removes a server's photo for everyone, putting its initials back.
    pub async fn clear_server_photo(&self, server: ServerId) -> Result<()> {
        self.check_may_set_photo(server)?;
        let record = self.publish_server_photo(server, None).await?;
        self.show_server_photo(server, Shown::nothing(&record))
            .await;
        Ok(())
    }

    /// Every server photo this device has checked, as hashes in the media
    /// store.
    pub async fn server_photos(&self) -> Result<Vec<(ServerId, BlobHash)>> {
        let mut out = Vec::new();
        for server in self.servers()? {
            if let Some(h) = self.shown_photo(server.id).and_then(|s| s.copy)
                && self.media_size(h).await?.is_some()
            {
                out.push((server.id, h));
            }
        }
        Ok(out)
    }

    fn check_may_set_photo(&self, server: ServerId) -> Result<()> {
        let info = self
            .servers()?
            .into_iter()
            .find(|s| s.id == server)
            .ok_or_else(|| anyhow!("unknown server {server}"))?;
        if !self.can_delete(&info) {
            bail!("only the person who made this beacon can change its photo");
        }
        Ok(())
    }

    pub(crate) async fn publish_server_photo(
        &self,
        server: ServerId,
        photo: Option<AvatarRef>,
    ) -> Result<ServerPhoto> {
        let old = self.store(|s| s.server_photo(server))?;
        // Strictly newer than the last one, even if the clock went back.
        let at = now_ms().max(old.map_or(0, |p| p.set_at_ms + 1));
        let record = ServerPhoto::new(&self.inner.account, server, photo, at)?;
        let update = self.store(|s| s.set_server_photo(&record))?;
        self.broadcast_update(server, update).await;
        Ok(record)
    }

    /// After history from a peer is imported: catches up with the server's
    /// photo record if it changed, or fetches its photo if that is still
    /// missing (e.g. because nobody who had it was online last time).
    pub(crate) fn check_server_photo(&self, server: ServerId) {
        let Ok(Some(record)) = self.store(|s| s.server_photo(server)) else {
            return;
        };
        if self
            .shown_photo(server)
            .is_some_and(|s| s.record == record.key())
        {
            return;
        }
        let Some(photo) = record.photo else {
            let node = self.clone();
            self.inner.rt.spawn(async move {
                node.show_server_photo(server, Shown::nothing(&record))
                    .await
            });
            return;
        };
        let key = (server, record.key());
        if !self
            .inner
            .server_photo_fetches
            .0
            .lock()
            .unwrap()
            .insert(key.clone())
        {
            return;
        }
        let node = self.clone();
        self.inner.rt.spawn(async move {
            if let Err(err) = node.fetch_server_photo(&record, photo).await {
                debug!(%server, "server photo not fetched: {err:#}");
            }
            node.inner
                .server_photo_fetches
                .0
                .lock()
                .unwrap()
                .remove(&key);
        });
    }

    async fn fetch_server_photo(&self, record: &ServerPhoto, photo: AvatarRef) -> Result<()> {
        let server = record.server;
        // Network trouble leaves the photo missing, to try again at the
        // next sync. Only bad content marks it bad.
        self.fetch_media(server, photo.hash, photo.size, Some(record.by))
            .await?;
        let checked = match self.media_size(photo.hash).await? {
            Some(size) if size == photo.size => {
                let (_, raw) = self.read_media(photo.hash, (0, size)).await?;
                tokio::task::spawn_blocking(move || sanitize(&raw, Source::Peer))
                    .await
                    .map_err(|e| anyhow!("{e}"))?
            }
            _ => Err(anyhow!("wrong size")),
        };
        let copy = match checked {
            Ok(clean) => Some(self.add_media(server, clean.into()).await?.0),
            Err(err) => {
                // Don't keep, or pass on, what failed the checks.
                self.drop_media(server, photo.hash).await;
                debug!(%server, "bad server photo: {err:#}");
                None
            }
        };
        let current = self.store(|s| s.server_photo(server))?;
        if current.is_some_and(|c| c.key() == record.key()) {
            let shown = Shown {
                record: record.key(),
                shared: Some(photo.hash),
                copy,
            };
            self.show_server_photo(server, shown).await;
        } else if let Some(h) = copy {
            // A newer record arrived meanwhile.
            self.drop_media(server, h).await;
        }
        Ok(())
    }

    fn shown_photo(&self, server: ServerId) -> Option<Shown> {
        let bytes = self.store(|s| s.setting(&setting(server))).ok()??;
        postcard::from_bytes(&bytes).ok()
    }

    /// Remembers `shown` as the server's photo, lets go of the one before
    /// and tells the app.
    async fn show_server_photo(&self, server: ServerId, shown: Shown) {
        let old = self.shown_photo(server);
        let Ok(bytes) = postcard::to_stdvec(&shown) else {
            return;
        };
        if let Err(err) = self.store(|s| s.set_setting(&setting(server), &bytes)) {
            debug!(%server, "could not save server photo: {err:#}");
            return;
        }
        let _ = self.inner.events.send(Event::ServerPhoto {
            server,
            photo: shown.copy,
        });
        let Some(old) = old else { return };
        let keep = [shown.shared, shown.copy];
        for h in [old.shared, old.copy].into_iter().flatten() {
            if !keep.contains(&Some(h)) {
                self.drop_media(server, h).await;
            }
        }
    }
}
