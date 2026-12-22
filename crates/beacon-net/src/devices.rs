//! One account on several PCs.
//!
//! Your account is a key that every one of your PCs holds: it signs your
//! messages, profile, membership and so on, so they read as you whichever
//! PC wrote them. Each PC also has an endpoint key of its own, because iroh
//! routes connections by endpoint id and two PCs sharing one would keep
//! knocking each other offline. A [`DeviceCert`], signed by both keys, says
//! which account an endpoint speaks for. A PC whose endpoint key is the
//! account key (every PC from before multi-device, and the first PC of an
//! account) has none and needs none.
//!
//! Certificates spread on every server topic (like profiles), and travel in
//! the hello of call and direct message connections, so
//! the other side knows who is calling before anything else happens.
//!
//! # Linking a PC
//!
//! On a PC that has the account, [`Node::link_code`] makes a one-time code
//! (valid for [`LINK_TTL`]) naming this PC's endpoint and a random secret.
//! The new PC calls [`Node::link_with`]: it connects over [`LINK_ALPN`]
//! (iroh encrypts the connection end to end and proves it reached the PC in
//! the code), sends the secret, and gets back an identity backup (see
//! [`beacon_store::backup`]), which it restores. After a restart it is the
//! account, on an endpoint of its own.

use std::{
    fmt,
    str::FromStr,
    sync::Weak,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use beacon_core::{DeviceCert, PublicKey, ServerId};
use bytes::Bytes;
use iroh::{
    EndpointAddr, EndpointId,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::{Inner, Node, Wire};

/// ALPN of the "link a PC" protocol.
pub const LINK_ALPN: &[u8] = b"beacon/link/0";
/// How long a link code works.
pub const LINK_TTL: Duration = Duration::from_secs(10 * 60);
/// Most link codes waiting at once.
const MAX_PENDING_LINKS: usize = 4;
const LINK_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LINK_REPLY: usize = 4 * 1024 * 1024;

/// A one-time code that lets a new PC join this account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkCode {
    pub addr: EndpointAddr,
    secret: [u8; 16],
}

#[derive(Serialize, Deserialize)]
struct LinkCodeWire {
    addr: EndpointAddr,
    secret: [u8; 16],
}

impl LinkCode {
    const PREFIX: &str = "beaconlink";
}

impl fmt::Display for LinkCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let wire = LinkCodeWire {
            addr: self.addr.clone(),
            secret: self.secret,
        };
        let bytes = postcard::to_stdvec(&wire).map_err(|_| fmt::Error)?;
        let mut text = data_encoding::BASE32_NOPAD.encode(&bytes);
        text.make_ascii_lowercase();
        write!(f, "{}{text}", Self::PREFIX)
    }
}

impl FromStr for LinkCode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        // A scanned code is in capitals, which make a smaller QR code.
        let text = s.trim().to_ascii_lowercase();
        let body = text
            .strip_prefix(Self::PREFIX)
            .ok_or_else(|| anyhow!("not a Beacon link code"))?;
        let bytes = data_encoding::BASE32_NOPAD
            .decode(body.to_ascii_uppercase().as_bytes())
            .context("link code is not valid base32")?;
        let wire: LinkCodeWire = postcard::from_bytes(&bytes).context("link code is damaged")?;
        Ok(Self {
            addr: wire.addr,
            secret: wire.secret,
        })
    }
}

impl Node {
    /// The account `endpoint` speaks for: itself, unless it has shown a
    /// certificate for another account.
    pub fn account_of(&self, endpoint: &EndpointId) -> PublicKey {
        if *endpoint == self.endpoint_id() {
            return self.id();
        }
        self.store(|s| s.account_of(endpoint)).unwrap_or(*endpoint)
    }

    /// The endpoints known to speak for `account`: its own key first, then
    /// its other PCs. Never this PC, nor one we removed from our account.
    pub fn endpoints_of(&self, account: &PublicKey) -> Vec<EndpointId> {
        let me = self.endpoint_id();
        let ours = *account == self.id();
        self.store(|s| s.devices_of(account))
            .unwrap_or_else(|_| vec![*account])
            .into_iter()
            .filter(|e| *e != me && !(ours && self.is_removed(e)))
            .collect()
    }

    /// This PC's certificate, encoded, when its endpoint isn't the account.
    pub(crate) fn my_cert(&self) -> Option<Vec<u8>> {
        self.inner.cert.as_ref().map(|c| c.to_bytes())
    }

    /// Takes in a certificate from anywhere. Returns the account it names
    /// if it is valid. When it is new, catches up on direct messages with
    /// that account, which may have been waiting for this PC.
    pub(crate) fn on_device(&self, bytes: &[u8]) -> Option<PublicKey> {
        let cert = DeviceCert::from_bytes(bytes).ok()?;
        if cert.account == self.id() && cert.device == self.endpoint_id() {
            return Some(cert.account);
        }
        match self.store(|s| s.save_device(&cert)) {
            Ok(true) => {
                debug!(
                    account = %cert.account.fmt_short(),
                    device = %cert.device.fmt_short(),
                    "learned a device"
                );
                // Someone's PC, or one of ours: catch up on conversations.
                self.on_peer_online(cert.account);
            }
            Ok(false) => {}
            Err(err) => warn!("could not save device: {err:#}"),
        }
        Some(cert.account)
    }

    /// The account behind a connection: its endpoint's, or the one named
    /// by a certificate it sent, if that certificate is for this endpoint.
    pub(crate) fn account_of_conn(&self, conn: &Connection, cert: Option<&[u8]>) -> PublicKey {
        let remote = conn.remote_id();
        if let Some(bytes) = cert
            && let Ok(c) = DeviceCert::from_bytes(bytes)
            && c.device == remote
        {
            self.on_device(bytes);
            return c.account;
        }
        self.account_of(&remote)
    }

    /// Tells a server's topic which account this PC speaks for.
    pub(crate) async fn announce_device(&self, server: ServerId) {
        let Some(cert) = self.my_cert() else { return };
        let sender = self
            .inner
            .topics
            .lock()
            .unwrap()
            .get(&server)
            .map(|t| t.sender.clone());
        let Some(sender) = sender else { return };
        let Ok(wire) = postcard::to_stdvec(&Wire::Device(cert)) else {
            return;
        };
        if let Err(err) = sender.broadcast(Bytes::from(wire)).await {
            debug!(%server, "device broadcast failed: {err}");
        }
    }

    /// Makes a one-time code that lets another PC join this account. Works
    /// for [`LINK_TTL`], and only while this PC is running.
    pub async fn link_code(&self) -> Result<LinkCode> {
        // Wait for a home relay so the other PC can reach us from anywhere.
        self.online().await;
        let mut secret = [0u8; 16];
        getrandom::fill(&mut secret).map_err(|e| anyhow!("no randomness: {e}"))?;
        {
            let mut links = self.inner.links.lock().unwrap();
            links.retain(|(_, until)| *until > Instant::now());
            if links.len() >= MAX_PENDING_LINKS {
                links.remove(0);
            }
            links.push((secret, Instant::now() + LINK_TTL));
        }
        Ok(LinkCode {
            addr: self.inner.endpoint.addr(),
            secret,
        })
    }

    /// Joins the account of the PC that made `code`. Like restoring a
    /// backup, it takes effect when the node restarts, so restart right
    /// after.
    pub async fn link_with(&self, code: &str) -> Result<beacon_store::Identity> {
        let code: LinkCode = code.parse()?;
        if code.addr.id == self.endpoint_id() {
            bail!("that code is from this device: enter it on the other one");
        }
        if !code.addr.is_empty() {
            self.inner.lookup.add_endpoint_info(code.addr.clone());
        }
        let text = tokio::time::timeout(LINK_TIMEOUT, async {
            let conn = self
                .inner
                .endpoint
                .connect(code.addr.id, LINK_ALPN)
                .await
                .context("couldn't reach the other device: is Beacon open there?")?;
            let (mut send, mut recv) = conn.open_bi().await?;
            send.write_all(&code.secret).await?;
            send.finish()?;
            let reply = recv.read_to_end(MAX_LINK_REPLY).await;
            conn.close(0u32.into(), b"done");
            let reply = reply.context("the other device refused: the code may have expired")?;
            anyhow::Ok(String::from_utf8(reply)?)
        })
        .await
        .map_err(|_| anyhow!("the other device didn't answer in time"))??;
        let identity = self.restore_identity(&text, "")?;
        info!(account = %identity.id().fmt_short(), "linked to an account");
        Ok(identity)
    }

    /// Checks a secret from a PC that wants to link. Each code works once.
    fn take_link(&self, secret: &[u8]) -> bool {
        let mut links = self.inner.links.lock().unwrap();
        let now = Instant::now();
        links.retain(|(_, until)| *until > now);
        let Some(i) = links.iter().position(|(s, _)| {
            // Compare every byte, so timing says nothing about the secret.
            s.len() == secret.len()
                && s.iter().zip(secret).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
        }) else {
            return false;
        };
        links.remove(i);
        true
    }
}

/// Serves link requests from new PCs.
#[derive(Debug, Clone)]
pub(crate) struct LinkHandler(pub(crate) Weak<Inner>);

impl ProtocolHandler for LinkHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(());
        };
        let node = inner.node();
        drop(inner);
        let (mut send, mut recv) = conn.accept_bi().await?;
        let secret = recv.read_to_end(64).await.map_err(AcceptError::from_err)?;
        if !node.take_link(&secret) {
            debug!(peer = %conn.remote_id().fmt_short(), "refusing link: wrong or expired code");
            conn.close(1u32.into(), b"refused");
            return Ok(());
        }
        // The connection is end-to-end encrypted, so no password is needed
        // on the backup itself.
        let text = node
            .backup_identity("")
            .map_err(|e| AcceptError::from_err(std::io::Error::other(e)))?;
        send.write_all(text.as_bytes())
            .await
            .map_err(AcceptError::from_err)?;
        send.finish()?;
        info!(device = %conn.remote_id().fmt_short(), "linked another PC to this account");
        let _ = tokio::time::timeout(Duration::from_secs(10), conn.closed()).await;
        Ok(())
    }
}
