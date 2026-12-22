//! How an account's devices swap entries.
//!
//! A device connects straight to each of its account's others over
//! [`ACCOUNT_ALPN`]: when it starts, when an entry changes, and now and
//! then in case one was missed. Both send all their entries and keep what's
//! newer; there are a few hundred small ones at most, so there is no need
//! to work out differences first. The same meeting puts them on each
//! other's server topics, so history moves between your devices with no
//! friend online.
//!
//! Only a device of the account gets anything: the caller dials an endpoint
//! certified by the account key, and shows its own certificate before the
//! other side answers.

use std::{collections::HashSet, sync::Weak, time::Instant};

use tokio::sync::Notify;

use super::{removal::Taken, *};
use crate::{
    coalesce::Coalesce,
    dm::{read_frame, write_frame},
};

/// ALPN of the protocol between an account's own devices.
pub const ACCOUNT_ALPN: &[u8] = b"beacon/account/0";
/// How often devices compare entries even if nothing seems to have changed.
const SYNC_EVERY: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SYNC_TIMEOUT: Duration = Duration::from_secs(30);
/// How long quitting waits to send changes the other devices lack.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);
/// Largest hello (a device certificate) and set of entries accepted.
const MAX_HELLO: usize = 4 * 1024;
const MAX_STATE: usize = 16 * 1024 * 1024;
/// Peers named per server, for a device that just learned of it.
const PEERS_PER_SERVER: usize = 8;

/// What one device tells another.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct State {
    /// Certificates of the account's devices, so each learns of all.
    pub(super) devices: Vec<Vec<u8>>,
    pub(super) entries: Vec<AccountEntry>,
    /// Who to reach in each server, for a device that isn't in it yet.
    pub(super) peers: Vec<(ServerId, Vec<PublicKey>)>,
}

impl State {
    /// One entry and nothing else.
    pub(super) fn only(entry: AccountEntry) -> Self {
        Self {
            devices: Vec::new(),
            entries: vec![entry],
            peers: Vec::new(),
        }
    }
}

/// The work of keeping devices in step, while the node runs.
#[derive(Default)]
pub(crate) struct AccountSync {
    /// When something waiting to be sent should go.
    due: Mutex<Option<Instant>>,
    wake: Arc<Notify>,
    running: Coalesce<EndpointId>,
    task: Mutex<Option<AbortOnDropHandle<()>>>,
}

impl AccountSync {
    pub(crate) fn start(&self, inner: Weak<Inner>) {
        let task = tokio::spawn(sync_loop(inner, self.wake.clone()));
        *self.task.lock().unwrap() = Some(AbortOnDropHandle::new(task));
    }
}

impl Node {
    /// Something the account shares changed: tell the other devices, after
    /// at most `within`.
    pub(super) fn account_changed(&self, within: Duration) {
        let at = Instant::now() + within;
        {
            let mut due = self.inner.account_sync.due.lock().unwrap();
            *due = Some(due.map_or(at, |d| d.min(at)));
        }
        self.inner.account_sync.wake.notify_one();
    }

    pub(super) fn account_state(&self) -> Result<State> {
        let mut peers = Vec::new();
        for server in self.servers()? {
            peers.push((
                server.id,
                self.store(|s| s.peers(server.id, PEERS_PER_SERVER))?,
            ));
        }
        let mut certs = self.store(|s| s.own_certs())?;
        certs.retain(|c| !self.is_removed(&c.device));
        Ok(State {
            devices: certs.iter().map(DeviceCert::to_bytes).collect(),
            entries: self.store(|s| s.account_entries())?,
            peers,
        })
    }

    /// Our other devices, and removed ones that are yet to hear it.
    fn devices_to_tell(&self) -> Vec<EndpointId> {
        let mut devices = self.endpoints_of(&self.id());
        devices.extend(self.waiting_removals());
        devices
    }

    /// Syncs with each of our other devices, in the background. While one
    /// runs, asking again makes it run once more afterwards.
    pub(crate) fn sync_our_devices(&self) {
        for device in self.devices_to_tell() {
            if !self.inner.account_sync.running.start(device) {
                continue;
            }
            let node = self.clone();
            self.inner.rt.spawn(async move {
                loop {
                    if let Err(err) = node.sync_device(device).await {
                        debug!(device = %device.fmt_short(), "account sync failed: {err:#}");
                    }
                    if !node.inner.account_sync.running.finished(&device) {
                        return;
                    }
                }
            });
        }
    }

    pub(crate) async fn sync_device(&self, device: EndpointId) -> Result<()> {
        let conn = tokio::time::timeout(
            CONNECT_TIMEOUT,
            self.inner.endpoint.connect(device, ACCOUNT_ALPN),
        )
        .await
        .map_err(|_| anyhow!("not reachable"))??;
        let result = tokio::time::timeout(SYNC_TIMEOUT, async {
            let (mut send, mut recv) = conn.open_bi().await?;
            write_frame(&mut send, &encode(&self.my_cert())).await?;
            write_frame(&mut send, &encode(&self.state_for(&device)?)).await?;
            send.finish()?;
            let state = read_frame(&mut recv, MAX_STATE).await?;
            anyhow::Ok(postcard::from_bytes::<State>(&state)?)
        })
        .await
        .map_err(|_| anyhow!("timed out"));
        conn.close(0u32.into(), b"done");
        let state = result??;
        if self.is_removed(&device) {
            self.on_removal_answer(&device, &state);
        }
        match self.take_state(device, state).await? {
            Taken::Merged => self.meet_on_topics(device),
            Taken::Ignored => {}
            Taken::SignedOut => self.signed_out(),
        }
        Ok(())
    }

    async fn answer_device(&self, conn: &Connection) -> Result<()> {
        let device = conn.remote_id();
        let (mut send, mut recv) = conn.accept_bi().await?;
        let cert: Option<Vec<u8>> = postcard::from_bytes(&read_frame(&mut recv, MAX_HELLO).await?)?;
        if self.account_of_conn(conn, cert.as_deref()) != self.id() {
            bail!("not a device of this account");
        }
        let state: State = postcard::from_bytes(&read_frame(&mut recv, MAX_STATE).await?)?;
        let refused = self.removes_us(&state);
        let taken = self.take_state(device, state).await?;
        let answer = match taken {
            // Repeating the removal says that we heed it.
            Taken::SignedOut => self.state_for(&self.endpoint_id())?,
            Taken::Merged | Taken::Ignored => self.state_for(&device)?,
        };
        write_frame(&mut send, &encode(&answer)).await?;
        send.finish()?;
        if taken == Taken::Merged {
            self.meet_on_topics(device);
        }
        // Give it time to read the answer and hang up.
        let end = tokio::time::timeout(CONNECT_TIMEOUT, conn.closed()).await;
        match (taken, end) {
            (Taken::SignedOut, _) => self.signed_out(),
            (Taken::Ignored, Ok(end)) => self.on_removal_heard(&device, refused, &end),
            _ => {}
        }
        Ok(())
    }

    /// Tells the app that this device is no longer on the account, once the
    /// other side knows that we know.
    fn signed_out(&self) {
        let _ = self.inner.events.send(Event::SignedOut);
    }

    /// Catches up with `device` on every server we aren't already connected
    /// to it in, and stays connected there.
    fn meet_on_topics(&self, device: EndpointId) {
        let met: HashSet<ServerId> = {
            let neighbors = self.inner.neighbors.lock().unwrap();
            neighbors
                .iter()
                .filter(|(_, n)| n.contains(&device))
                .map(|(server, _)| *server)
                .collect()
        };
        let topics: Vec<_> = {
            let topics = self.inner.topics.lock().unwrap();
            topics
                .iter()
                .filter(|(server, _)| !met.contains(server))
                .map(|(server, t)| (*server, t.sender.clone()))
                .collect()
        };
        for (server, sender) in topics {
            spawn_sync(self.clone(), server, device);
            self.inner.rt.spawn(async move {
                if let Err(err) = sender.join_peers(vec![device]).await {
                    debug!(%server, "could not join our other device: {err}");
                }
            });
        }
    }

    /// Sends changes still waiting, before quitting.
    pub(crate) async fn stop_account_sync(&self) {
        self.inner.account_sync.task.lock().unwrap().take();
        if self.inner.account_sync.due.lock().unwrap().take().is_none() {
            return;
        }
        let devices = self.devices_to_tell();
        let syncs = devices.iter().map(|d| self.sync_device(*d));
        let _ = tokio::time::timeout(FLUSH_TIMEOUT, n0_future::join_all(syncs)).await;
    }
}

/// Meets our other devices at the start, when something changes, and now
/// and then.
async fn sync_loop(inner: Weak<Inner>, wake: Arc<Notify>) {
    let mut next = Instant::now();
    loop {
        let Some(strong) = inner.upgrade() else {
            return;
        };
        let due = *strong.account_sync.due.lock().unwrap();
        drop(strong);
        let at = due.map_or(next, |due| due.min(next));
        tokio::select! {
            () = tokio::time::sleep_until(at.into()) => {}
            () = wake.notified() => continue,
        }
        let Some(strong) = inner.upgrade() else {
            return;
        };
        strong.account_sync.due.lock().unwrap().take();
        strong.node().sync_our_devices();
        next = Instant::now() + SYNC_EVERY;
    }
}

/// Answers our other devices.
#[derive(Debug, Clone)]
pub(crate) struct AccountHandler(pub(crate) Weak<Inner>);

impl ProtocolHandler for AccountHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(());
        };
        let node = inner.node();
        drop(inner);
        match tokio::time::timeout(SYNC_TIMEOUT, node.answer_device(&conn)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                debug!(device = %conn.remote_id().fmt_short(), "refusing account sync: {err:#}");
                conn.close(1u32.into(), b"refused");
            }
            Err(_) => conn.close(2u32.into(), b"timed out"),
        }
        Ok(())
    }
}
