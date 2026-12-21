//! History sync: how a peer catches up on a server's feed from one other
//! peer, over [`SYNC_ALPN`].
//!
//! The requester sends its feed version; the other side answers with the
//! history it lacks, or, for a server that was deleted or that the
//! requester is banned from, with why there is none.

use super::*;

/// ALPN of the history sync protocol.
pub const SYNC_ALPN: &[u8] = b"beacon/chat-sync/0";
/// Largest sync request (a version vector) we accept.
const MAX_SYNC_REQUEST: usize = 64 * 1024;
/// Largest sync response (history) we accept.
const MAX_SYNC_RESPONSE: usize = 64 * 1024 * 1024;
/// How long a sync answer waits for the requester to hang up.
const SYNC_LINGER: Duration = Duration::from_secs(60);
/// How long to try reaching a peer to sync with.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one sync may take once connected, either way. Generous, since
/// a newcomer may fetch a lot of history over a slow relay; it's there so a
/// peer that stops reading or answering can't hold a sync open for good.
const SYNC_TIMEOUT: Duration = Duration::from_secs(300);
/// Starts a sync response from a peer that knows about deleted servers.
/// Older peers send bare history, which never starts with these bytes.
const SYNC_RESPONSE_MAGIC: &[u8] = b"beacon-sync-v2\0";

/// A sync request. Older peers send only the server and version and ignore
/// the trailing `flags`, which postcard lets them do.
#[derive(Debug, Serialize, Deserialize)]
struct SyncRequest {
    server: ServerId,
    version: Vec<u8>,
    /// [`SYNC_V2`] when the requester understands [`SyncResponse`].
    flags: u8,
}

/// The part of a [`SyncRequest`] every version sends.
#[derive(Debug, Deserialize)]
struct SyncRequestV1 {
    server: ServerId,
    version: Vec<u8>,
}

const SYNC_V2: u8 = 1;

/// A sync response to a peer that set [`SYNC_V2`], after
/// [`SYNC_RESPONSE_MAGIC`].
#[derive(Debug, Serialize, Deserialize)]
enum SyncResponse {
    /// History the requester lacks (empty if none).
    History(Vec<u8>),
    /// The server was deleted (an encoded [`ServerDeletion`]).
    Deleted(Vec<u8>),
    /// The server, from before creators were recorded, was deleted (an
    /// encoded [`beacon_core::LegacyServerDeletion`]).
    DeletedLegacy(Vec<u8>),
    /// The requester is banned (an encoded [`beacon_core::ModAction`]).
    Banned(Vec<u8>),
}

impl Node {
    /// Fetches from `peer` the history of `server` that we lack.
    pub(crate) async fn sync_with(&self, server: ServerId, peer: EndpointId) -> Result<()> {
        let version = self.store(|s| s.version(server))?;
        let request = postcard::to_stdvec(&SyncRequest {
            server,
            version,
            flags: SYNC_V2,
        })?;
        let conn = tokio::time::timeout(
            CONNECT_TIMEOUT,
            self.inner.endpoint.connect(peer, SYNC_ALPN),
        )
        .await
        .map_err(|_| anyhow!("peer not reachable"))??;
        let response = tokio::time::timeout(SYNC_TIMEOUT, async {
            let (mut send, mut recv) = conn.open_bi().await?;
            send.write_all(&request).await?;
            send.finish()?;
            anyhow::Ok(recv.read_to_end(MAX_SYNC_RESPONSE).await?)
        })
        .await
        .map_err(|_| anyhow!("sync timed out"));
        conn.close(0u32.into(), b"done");
        let response = response??;
        let history = match response.strip_prefix(SYNC_RESPONSE_MAGIC) {
            Some(rest) => match postcard::from_bytes::<SyncResponse>(rest)? {
                SyncResponse::History(history) => history,
                SyncResponse::Deleted(deletion) => {
                    self.on_deletion(server, &deletion);
                    return Ok(());
                }
                SyncResponse::DeletedLegacy(deletion) => {
                    self.on_legacy_deletion(server, &deletion);
                    return Ok(());
                }
                SyncResponse::Banned(action) => {
                    self.on_banned(server, &action);
                    return Ok(());
                }
            },
            // An older peer: bare history.
            None => response,
        };
        if !history.is_empty() {
            self.import(server, &history)?;
        }
        Ok(())
    }
}

/// Syncs `server` with `peer` in the background. While one runs with them,
/// further requests make it run once more afterwards rather than open more
/// connections that would each fetch the same history.
pub(crate) fn spawn_sync(node: Node, server: ServerId, peer: EndpointId) {
    let key = (server, peer);
    if !node.inner.syncs.start(key) {
        return;
    }
    node.inner.rt.clone().spawn(async move {
        loop {
            if let Err(err) = node.sync_with(server, peer).await {
                debug!(%server, peer = %peer.fmt_short(), "sync failed: {err:#}");
            }
            if !node.inner.syncs.finished(&key) {
                return;
            }
        }
    });
}

impl Node {
    /// Answers a sync request: the history the requester lacks, or, for a
    /// requester that understands it, the server's deletion.
    fn sync_response(&self, request: &[u8], requester: &PublicKey) -> Result<Vec<u8>> {
        let (v2, server, version) = match postcard::from_bytes::<SyncRequest>(request) {
            Ok(req) => (req.flags & SYNC_V2 != 0, req.server, req.version),
            Err(_) => {
                let req: SyncRequestV1 = postcard::from_bytes(request)?;
                (false, req.server, req.version)
            }
        };
        // Only answer for servers we are in, or that we saw deleted. Knowing
        // the server id is what makes someone a member. Conversations' ids
        // can be worked out by anyone, so they are only ever synced with
        // their other person, over the direct message protocol.
        if self.is_dm(server) {
            bail!("not a server");
        }
        let response = if v2 && let Some(deletion) = self.store(|s| s.deletion(server))? {
            SyncResponse::Deleted(deletion.to_bytes())
        } else if v2 && let Some(deletion) = self.store(|s| s.legacy_deletion(server))? {
            SyncResponse::DeletedLegacy(deletion.to_bytes())
        } else if let Some(ban) = {
            let requester = self.account_of(requester);
            self.store(|s| s.ban_of(server, &requester))?
        } {
            // Banned people get no history, whatever invite they used. Newer
            // versions are told why.
            if !v2 {
                bail!("requester is banned");
            }
            SyncResponse::Banned(ban.to_bytes())
        } else {
            let history = self.store(|s| s.export_since(server, &version))?;
            if !v2 {
                return Ok(history);
            }
            SyncResponse::History(history)
        };
        let mut out = SYNC_RESPONSE_MAGIC.to_vec();
        out.extend(postcard::to_stdvec(&response)?);
        Ok(out)
    }
}

/// Serves sync requests: replies with the history the requester lacks.
#[derive(Debug, Clone)]
pub(crate) struct SyncHandler(pub(crate) std::sync::Weak<Inner>);

impl ProtocolHandler for SyncHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(());
        };
        let node = inner.node();
        drop(inner);
        let (mut send, mut recv) = conn.accept_bi().await?;
        let request = recv
            .read_to_end(MAX_SYNC_REQUEST)
            .await
            .map_err(AcceptError::from_err)?;
        let response = node.sync_response(&request, &conn.remote_id());
        match response {
            Ok(bytes) => {
                // A requester that stops reading can't keep this, and the
                // history it holds, around for good.
                tokio::time::timeout(SYNC_TIMEOUT, send.write_all(&bytes))
                    .await
                    .map_err(AcceptError::from_err)?
                    .map_err(AcceptError::from_err)?;
                send.finish()?;
                // Give the peer time to read it, but don't wait forever on
                // one that never hangs up.
                let _ = tokio::time::timeout(SYNC_LINGER, conn.closed()).await;
            }
            Err(err) => {
                debug!("refusing sync: {err:#}");
                conn.close(1u32.into(), b"refused");
            }
        }
        Ok(())
    }
}
