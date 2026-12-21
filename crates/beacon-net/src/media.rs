//! Photos, GIFs and videos, shared peer to peer with iroh-blobs.
//!
//! Media never goes through gossip. A chat message only carries each
//! attachment's BLAKE3 hash, size and a few details (see
//! [`beacon_core::Attachment`]). The bytes stay in each peer's blob store,
//! and a peer that wants them fetches them over [`MEDIA_ALPN`] from whoever
//! has them: the author first, then the server's other online peers. Every
//! peer that fetched a blob serves it too, so popular media spreads across
//! the group instead of every friend pulling it from the author, and it
//! stays available after the author goes offline. Transfers are verified
//! against the hash as they stream, so a peer can't pass off other bytes.
//!
//! Senders attach a small thumbnail to photos and videos. Peers fetch
//! thumbnails as the feed shows them, and full-size media only when it is
//! opened (or, for small GIFs, played inline), which keeps a busy feed cheap
//! on bandwidth.
//!
//! Each blob is tagged `beacon/<server>/<hash>` for every server it was
//! shared in. Leaving a server drops its tags, and the store's garbage
//! collector then deletes media no other server still uses.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use beacon_core::{Attachment, BlobHash, LinkPreview, MAX_ATTACHMENT_BYTES, ServerId};
use bytes::Bytes;
use iroh::EndpointId;
use iroh_blobs::{
    Hash,
    api::{Store as BlobStore, blobs::BlobStatus, downloader::Downloader},
    store::{
        GcConfig,
        fs::{FsStore, options::Options},
        mem::MemStore,
    },
};
use n0_future::StreamExt;
use tokio::sync::watch;
use tracing::debug;

use crate::{Event, Node, preview};

/// ALPN of the media transfer protocol (iroh-blobs).
pub const MEDIA_ALPN: &[u8] = iroh_blobs::ALPN;
/// How often unused media is deleted from disk.
const GC_EVERY: Duration = Duration::from_secs(10 * 60);
/// How often download progress is reported to the UI.
const PROGRESS_EVERY: Duration = Duration::from_millis(150);
/// How many link previews are kept for the composer.
const PREVIEW_CACHE: usize = 64;

/// How far a download of a blob has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaProgress {
    pub hash: BlobHash,
    /// Bytes received so far.
    pub received: u64,
    /// Total size, as the message that named the blob said.
    pub size: u64,
}

#[derive(Debug, Clone)]
enum Download {
    Running,
    Done(Result<(), String>),
}

/// Downloads running, by blob, so fetches of one blob share a transfer.
#[derive(Default)]
struct Downloads(Mutex<HashMap<BlobHash, watch::Receiver<Download>>>);

/// A download this fetch started and must finish.
struct Started {
    h: BlobHash,
    tx: watch::Sender<Download>,
}

impl Downloads {
    /// Joins the running download of `h`, or starts one when there is
    /// none. Returns where its outcome arrives, and, when this call started
    /// it, the handle to finish it with.
    fn join(&self, h: BlobHash) -> (watch::Receiver<Download>, Option<Started>) {
        let mut running = self.0.lock().unwrap();
        if let Some(rx) = running.get(&h) {
            return (rx.clone(), None);
        }
        let (tx, rx) = watch::channel(Download::Running);
        running.insert(h, rx.clone());
        (rx, Some(Started { h, tx }))
    }

    /// Ends a download and tells everyone who joined it how it went.
    ///
    /// The entry goes in the same step as the outcome, and only if it is
    /// still this download's. Done apart, a fetch in between found the
    /// finished entry and started a second transfer, whose entry the first
    /// then removed, so a third fetch started yet another.
    fn finish(&self, started: Started, result: Result<(), String>) {
        let mut running = self.0.lock().unwrap();
        if running
            .get(&started.h)
            .is_some_and(|rx| rx.same_channel(&started.tx.subscribe()))
        {
            running.remove(&started.h);
        }
        let _ = started.tx.send(Download::Done(result));
    }
}

pub(crate) struct Media {
    pub(crate) store: BlobStore,
    /// Keeps the on-disk store's actor alive.
    _fs: Option<FsStore>,
    downloader: Downloader,
    downloads: Downloads,
    previews: Mutex<Vec<LinkPreview>>,
    http: reqwest::Client,
}

impl Media {
    /// Opens the blob store in `dir`, or in memory when `dir` is `None`.
    pub(crate) async fn open(dir: Option<&Path>, endpoint: &iroh::Endpoint) -> Result<Self> {
        let (store, fs) = match dir {
            Some(dir) => {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("could not create {}", dir.display()))?;
                let mut opts = Options::new(dir);
                opts.gc = Some(GcConfig {
                    interval: GC_EVERY,
                    add_protected: None,
                });
                let fs = FsStore::load_with_opts(dir.join("blobs.db"), opts)
                    .await
                    .context("could not open the media store")?;
                ((*fs).clone(), Some(fs))
            }
            None => (MemStore::new().into(), None),
        };
        let downloader = store.downloader(endpoint);
        Ok(Self {
            store,
            _fs: fs,
            downloader,
            downloads: Downloads::default(),
            previews: Mutex::new(Vec::new()),
            http: preview::client()?,
        })
    }

    pub(crate) fn protocol(&self) -> iroh_blobs::BlobsProtocol {
        iroh_blobs::BlobsProtocol::new(&self.store, None)
    }

    pub(crate) async fn shutdown(&self) {
        let _ = self.store.shutdown().await;
    }
}

fn hash(h: BlobHash) -> Hash {
    Hash::from_bytes(h.0)
}

fn tag(server: ServerId, h: BlobHash) -> String {
    format!("beacon/{server}/{h}")
}

impl Node {
    fn media(&self) -> &Media {
        &self.inner.media
    }

    /// Adds media picked on this device to the blob store, for a message to
    /// `server`. Returns its hash and size, to put in an [`Attachment`].
    pub async fn add_media(&self, server: ServerId, bytes: Bytes) -> Result<(BlobHash, u64)> {
        let size = bytes.len() as u64;
        if size == 0 {
            bail!("the file is empty");
        }
        if size > MAX_ATTACHMENT_BYTES {
            bail!(
                "files can be at most {} MB",
                MAX_ATTACHMENT_BYTES / (1024 * 1024)
            );
        }
        self.check_server(server)?;
        let added = self.media().store.add_bytes(bytes).temp_tag().await?;
        let h = BlobHash(*added.hash().as_bytes());
        self.media()
            .store
            .tags()
            .set(tag(server, h), added.hash())
            .await?;
        Ok((h, size))
    }

    /// The size of a blob if this device has all of it.
    pub async fn media_size(&self, h: BlobHash) -> Result<Option<u64>> {
        Ok(match self.media().store.status(hash(h)).await? {
            BlobStatus::Complete { size } => Some(size),
            _ => None,
        })
    }

    /// Reads `range` (start inclusive, end exclusive) of a blob this device
    /// has, clipped to its size. Returns the blob's size and the bytes.
    pub async fn read_media(&self, h: BlobHash, range: (u64, u64)) -> Result<(u64, Vec<u8>)> {
        let size = self
            .media_size(h)
            .await?
            .ok_or_else(|| anyhow!("media {h} is not on this device"))?;
        let end = range.1.min(size);
        if range.0 >= end {
            return Ok((size, Vec::new()));
        }
        let data = self
            .media()
            .store
            .export_ranges(hash(h), range.0..end)
            .concatenate()
            .await?;
        Ok((size, data))
    }

    /// Fetches a blob shared in `server` from the peers that may have it:
    /// `author` (who sent it) first, then the server's online peers, then
    /// peers seen there recently. `size` is the size the message gave; a
    /// transfer that runs past it is stopped. Returns when this device has
    /// the whole blob. Fetches of the same blob share one transfer.
    pub async fn fetch_media(
        &self,
        server: ServerId,
        h: BlobHash,
        size: u64,
        author: Option<EndpointId>,
    ) -> Result<()> {
        self.check_server(server)?;
        // Tag it first, so it is kept once it arrives.
        self.media()
            .store
            .tags()
            .set(tag(server, h), hash(h))
            .await?;
        if self.media_size(h).await?.is_some() {
            return Ok(());
        }
        let (mut rx, start) = self.media().downloads.join(h);
        if let Some(started) = start {
            let node = self.clone();
            let providers = self.providers(server, author);
            tokio::spawn(async move {
                let result = node.download(h, size, providers).await;
                if let Err(err) = &result {
                    debug!(%h, "media download failed: {err:#}");
                }
                let result = result.map_err(|e| format!("{e:#}"));
                node.media().downloads.finish(started, result);
            });
        }
        let state = rx
            .wait_for(|d| matches!(d, Download::Done(_)))
            .await
            .map_err(|_| anyhow!("download stopped"))?
            .clone();
        match state {
            Download::Done(Ok(())) => Ok(()),
            Download::Done(Err(e)) => Err(anyhow!(e)),
            Download::Running => unreachable!(),
        }
    }

    fn providers(&self, server: ServerId, author: Option<EndpointId>) -> Vec<EndpointId> {
        let me = self.id();
        let mut seen = HashSet::new();
        let neighbors = self
            .inner
            .neighbors
            .lock()
            .unwrap()
            .get(&server)
            .cloned()
            .unwrap_or_default();
        let known = self.store(|s| s.peers(server, 16)).unwrap_or_default();
        // In a conversation, the other person is the only one to ask.
        let other = self.dm(server).ok().flatten().map(|d| d.peer);
        // The author and the other person are accounts: ask each of their
        // PCs.
        let accounts: Vec<_> = author
            .into_iter()
            .chain(other)
            .flat_map(|a| self.endpoints_of(&a))
            .collect();
        let my_pc = self.endpoint_id();
        accounts
            .into_iter()
            .chain(neighbors)
            .chain(known)
            .filter(|p| *p != me && *p != my_pc && seen.insert(*p))
            .collect()
    }

    async fn download(&self, h: BlobHash, size: u64, providers: Vec<EndpointId>) -> Result<()> {
        if providers.is_empty() {
            bail!("nobody who has this is online");
        }
        let mut stream = self
            .media()
            .downloader
            .download(hash(h), providers)
            .stream()
            .await?;
        let mut last = Instant::now() - PROGRESS_EVERY;
        // Allow for the hash tree's overhead on top of the data itself.
        let limit = size.saturating_add(size / 8).saturating_add(64 * 1024);
        while let Some(item) = stream.next().await {
            use iroh_blobs::api::downloader::DownloadProgressItem as P;
            match item {
                P::Progress(received) => {
                    if received > limit {
                        bail!("peer sent more than the message said");
                    }
                    if last.elapsed() >= PROGRESS_EVERY {
                        last = Instant::now();
                        let progress = MediaProgress {
                            hash: h,
                            received: received.min(size),
                            size,
                        };
                        let _ = self.inner.events.send(Event::MediaProgress(progress));
                    }
                }
                P::Error(e) => return Err(anyhow!("{e}")),
                P::DownloadError => bail!("nobody who has this could send it"),
                _ => {}
            }
        }
        match self.media_size(h).await? {
            Some(_) => Ok(()),
            None => bail!("nobody who has this could send it"),
        }
    }

    /// Checks that the media of a message being sent is on this device, and
    /// tags it for `server`.
    pub(crate) async fn keep_attachments(
        &self,
        server: ServerId,
        attachments: &[Attachment],
    ) -> Result<()> {
        for a in attachments {
            let blobs = std::iter::once((a.hash, a.size))
                .chain(a.thumbnail.iter().map(|t| (t.hash, t.size)));
            for (h, size) in blobs {
                match self.media_size(h).await? {
                    Some(have) if have == size => {}
                    Some(_) => bail!("{} has the wrong size", a.name),
                    None => bail!("{} is not ready yet", a.name),
                }
                self.media()
                    .store
                    .tags()
                    .set(tag(server, h), hash(h))
                    .await?;
            }
        }
        Ok(())
    }

    /// Drops this device's claim on the media of a server it left.
    pub(crate) fn forget_media(&self, server: ServerId) {
        let store = self.media().store.clone();
        self.inner.rt.spawn(async move {
            if let Err(err) = store
                .tags()
                .delete_prefix(format!("beacon/{server}/"))
                .await
            {
                debug!(%server, "could not drop media tags: {err}");
            }
        });
    }

    /// Fetches a preview of `url` for a message to `server`: the page's
    /// title, description and image, or the media itself when the link
    /// points straight at an image or GIF. Only this device visits the site;
    /// the preview, image included, travels with the message.
    pub async fn link_preview(&self, server: ServerId, url: &str) -> Result<LinkPreview> {
        self.check_server(server)?;
        if let Some(p) = self.cached_preview(url) {
            if let Some(img) = &p.image {
                // Make sure it is still kept for this server.
                self.keep_attachments(server, std::slice::from_ref(img))
                    .await?;
            }
            return Ok(p);
        }
        let page = preview::fetch(&self.media().http, url).await?;
        let image = match page.image {
            Some(img) => {
                let (h, size) = self.add_media(server, img.bytes).await?;
                Some(Attachment {
                    hash: h,
                    size,
                    name: img.name,
                    mime: img.mime,
                    width: img.width,
                    height: img.height,
                    duration_ms: 0,
                    thumbnail: None,
                })
            }
            None => None,
        };
        if image.is_none() && page.title.is_empty() && page.description.is_empty() {
            bail!("nothing to preview at {url}");
        }
        let preview = LinkPreview {
            url: url.to_string(),
            site_name: page.site_name,
            title: page.title,
            description: page.description,
            image,
            direct: page.direct,
            large_image: page.large_image,
        };
        let mut cache = self.media().previews.lock().unwrap();
        cache.retain(|p| p.url != preview.url);
        if cache.len() >= PREVIEW_CACHE {
            cache.remove(0);
        }
        cache.push(preview.clone());
        Ok(preview)
    }

    pub(crate) fn cached_preview(&self, url: &str) -> Option<LinkPreview> {
        let cache = self.media().previews.lock().unwrap();
        cache.iter().find(|p| p.url == url).cloned()
    }

    /// Lets go of a blob kept for `server`, so the media store can delete
    /// it if nothing else keeps it.
    pub(crate) async fn drop_media(&self, server: ServerId, h: BlobHash) {
        if let Err(err) = self.media().store.tags().delete(tag(server, h)).await {
            debug!(%server, "could not drop a media tag: {err}");
        }
    }

    /// Checks that `server` is a server we are in or one of our
    /// conversations.
    fn check_server(&self, server: ServerId) -> Result<()> {
        if !self.is_dm(server) && !self.servers()?.iter().any(|s| s.id == server) {
            bail!("unknown server {server}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done(rx: &watch::Receiver<Download>) -> bool {
        matches!(*rx.borrow(), Download::Done(Ok(())))
    }

    #[test]
    fn fetches_of_one_blob_share_one_download_at_a_time() {
        let downloads = Downloads::default();
        let h = BlobHash([7; 32]);
        let (first_rx, first) = downloads.join(h);
        let (joined_rx, again) = downloads.join(h);
        assert!(first.is_some() && again.is_none());

        downloads.finish(first.unwrap(), Ok(()));
        assert!(done(&first_rx) && done(&joined_rx));

        // Once it's over, the next fetch starts anew, and the one after
        // shares that: never a finished entry joined, nor a third transfer.
        let (second_rx, second) = downloads.join(h);
        assert!(!done(&second_rx));
        let (_, third) = downloads.join(h);
        assert!(second.is_some() && third.is_none());
    }

    #[test]
    fn a_stale_finish_leaves_the_newer_download() {
        let downloads = Downloads::default();
        let h = BlobHash([7; 32]);
        let (_, first) = downloads.join(h);
        let first = first.unwrap();
        // Another download took the entry over (as a fetch could, when the
        // finished one was still listed).
        let (tx, rx) = watch::channel(Download::Running);
        downloads.0.lock().unwrap().insert(h, rx);
        downloads.finish(first, Ok(()));
        let (_, started) = downloads.join(h);
        assert!(started.is_none(), "the newer download was forgotten");
        drop(tx);
    }
}
