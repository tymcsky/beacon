//! Friends: people who can message each other without sharing a server.
//!
//! Adding someone, from a friend code (their key, name and address, shared
//! out of band like a server invite) or from a server's member list, sends
//! them a friend request over [`FRIEND_ALPN`]. They get a notification and
//! accept or decline it. Accepting adds us back, which is the same as
//! sending us a request: we already added them, so we answer "accepted" and
//! both sides are friends.
//!
//! Only friends write to each other: a conversation is started, and written
//! in, only once both sides added each other (see [`Node::are_friends`]).
//! A conversation is only accepted from someone we added (or share a server
//! with, so each of our PCs gets it even before it knows our friends), so a
//! friend entry is one-sided on purpose: Alice adding Bob lets Bob reach
//! Alice, and once Bob accepts they can message each other both ways. A
//! leaked code alone gets a stranger nowhere.
//!
//! A request waits while they are offline, and goes out when either of us
//! next sees the other online, or on a timer. Each try is one connection:
//!
//! 1. The caller sends [`Ask`]: its name, address and device certificate.
//! 2. The other side answers [`Answer`]: accepted (it already added the
//!    caller), declined, or pending (it shows the request and waits for its
//!    person). An unanswered request is asked again later, which is how the
//!    caller learns the outcome.

use std::{fmt, str::FromStr, sync::Weak, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use beacon_core::PublicKey;
use beacon_store::{Friend, FriendRequest, RequestState};
use iroh::{
    EndpointAddr,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::{Event, Inner, Node};

/// ALPN of the friend request protocol.
pub const FRIEND_ALPN: &[u8] = b"beacon/friend/0";
/// Largest request we read.
const MAX_ASK: usize = 16 * 1024;
/// How long to try reaching them before giving up for now.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one exchange may take once connected.
const ASK_TIMEOUT: Duration = Duration::from_secs(20);
/// How often unanswered requests are asked again.
const RETRY_EVERY: Duration = Duration::from_secs(300);
/// Most unanswered requests we keep from others, so nobody can flood us.
const MAX_INCOMING: usize = 100;

/// A friend request, or our answer to theirs (which is the same thing).
#[derive(Debug, Serialize, Deserialize)]
struct Ask {
    name: String,
    /// Where to reach us, so they can answer from a code we gave them.
    addr: Option<EndpointAddr>,
    /// Our [`beacon_core::DeviceCert`], when we call from a PC whose
    /// endpoint isn't our account.
    cert: Option<Vec<u8>>,
}

/// What became of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum Answer {
    /// They haven't decided yet.
    Pending,
    /// They said no.
    Declined,
    /// They added us: we are friends.
    Accepted,
}

/// A friend code: who someone is and where to reach them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FriendCode {
    pub addr: EndpointAddr,
    pub name: String,
    /// Which account the endpoint in `addr` speaks for, when that isn't
    /// itself (a [`beacon_core::DeviceCert`], encoded).
    pub cert: Option<Vec<u8>>,
}

/// Older versions stop reading after the name, so the certificate comes
/// last.
#[derive(Serialize, Deserialize)]
struct FriendCodeWire {
    addr: EndpointAddr,
    name: String,
    cert: Option<Vec<u8>>,
}

#[derive(Deserialize)]
struct FriendCodeWireV1 {
    addr: EndpointAddr,
    name: String,
}

impl FriendCode {
    /// The account this code adds: the endpoint's, or the one its
    /// certificate names.
    pub fn account(&self) -> PublicKey {
        self.cert
            .as_deref()
            .and_then(|c| beacon_core::DeviceCert::from_bytes(c).ok())
            .filter(|c| c.device == self.addr.id)
            .map_or(self.addr.id, |c| c.account)
    }
}

impl FriendCode {
    const PREFIX: &str = "beaconfriend";
}

impl fmt::Display for FriendCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let wire = FriendCodeWire {
            addr: self.addr.clone(),
            name: self.name.clone(),
            cert: self.cert.clone(),
        };
        let bytes = postcard::to_stdvec(&wire).map_err(|_| fmt::Error)?;
        let mut text = data_encoding::BASE32_NOPAD.encode(&bytes);
        text.make_ascii_lowercase();
        write!(f, "{}{text}", Self::PREFIX)
    }
}

impl FromStr for FriendCode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let body = s
            .trim()
            .strip_prefix(Self::PREFIX)
            .ok_or_else(|| anyhow!("not a Beacon friend code"))?;
        let bytes = data_encoding::BASE32_NOPAD
            .decode(body.to_ascii_uppercase().as_bytes())
            .context("friend code is not valid base32")?;
        let wire = match postcard::from_bytes::<FriendCodeWire>(&bytes) {
            Ok(w) => w,
            Err(_) => {
                let old: FriendCodeWireV1 =
                    postcard::from_bytes(&bytes).context("friend code is damaged")?;
                FriendCodeWire {
                    addr: old.addr,
                    name: old.name,
                    cert: None,
                }
            }
        };
        Ok(Self {
            addr: wire.addr,
            name: beacon_core::display_safe(&wire.name, beacon_core::MAX_NAME_CHARS),
            cert: wire.cert,
        })
    }
}

impl Node {
    /// This device's friend code, to send to a friend.
    pub fn friend_code(&self) -> Result<FriendCode> {
        Ok(FriendCode {
            addr: self.inner.endpoint.addr(),
            name: beacon_core::display_safe(&self.display_name()?, beacon_core::MAX_NAME_CHARS),
            cert: self.my_cert(),
        })
    }

    /// Everyone we added, oldest first, including people who haven't
    /// accepted yet (see [`Node::friend_requests`]).
    pub fn friends(&self) -> Result<Vec<Friend>> {
        self.store(|s| s.friends())
    }

    /// True when we added `peer`, whether or not they accepted yet.
    pub fn is_friend(&self, peer: &PublicKey) -> bool {
        self.store(|s| s.is_friend(peer)).unwrap_or(false)
    }

    /// Requests waiting on us (incoming) or on them (outgoing), oldest
    /// first. Declined ones are left out.
    pub fn friend_requests(&self) -> Result<Vec<FriendRequest>> {
        Ok(self
            .store(|s| s.friend_requests())?
            .into_iter()
            .filter(|r| r.state != RequestState::Declined)
            .collect())
    }

    fn request_from(&self, peer: &PublicKey) -> bool {
        self.store(|s| s.friend_request(peer))
            .ok()
            .flatten()
            .is_some_and(|r| r.state == RequestState::Incoming)
    }

    /// Adds a friend from their code, and sends them a request. Returns
    /// their key.
    pub fn add_friend_code(&self, code: &str) -> Result<PublicKey> {
        let code: FriendCode = code.parse()?;
        let peer = code.account();
        if let Some(cert) = &code.cert {
            self.on_device(cert);
        }
        if peer == self.id() {
            bail!("that's your own friend code");
        }
        let addr = postcard::to_stdvec(&code.addr)?;
        if !code.addr.is_empty() {
            self.inner.lookup.add_endpoint_info(code.addr);
        }
        let name = if code.name.is_empty() {
            self.peer_name(&peer)
        } else {
            code.name
        };
        self.befriend(peer, &name, Some(&addr))?;
        Ok(peer)
    }

    /// Adds someone we know from a server as a friend and sends them a
    /// request, or accepts the request they sent us.
    pub fn add_friend(&self, peer: PublicKey) -> Result<()> {
        if peer == self.id() {
            bail!("you can't add yourself");
        }
        if !self.store(|s| s.shares_server(&peer))?
            && !self.is_friend(&peer)
            && !self.request_from(&peer)
        {
            bail!("add them with their friend code instead");
        }
        let name = self.peer_name(&peer);
        self.befriend(peer, &name, None)
    }

    /// Accepts `peer`'s friend request.
    pub fn accept_friend(&self, peer: PublicKey) -> Result<()> {
        if !self.request_from(&peer) {
            bail!("they haven't asked to be friends");
        }
        self.add_friend(peer)
    }

    /// Declines `peer`'s friend request. They aren't told straight away;
    /// they find out the next time they ask.
    pub fn decline_friend(&self, peer: &PublicKey) -> Result<()> {
        let Some(req) = self.store(|s| s.friend_request(peer))? else {
            return Ok(());
        };
        if req.state == RequestState::Incoming {
            self.store(|s| s.set_friend_request(*peer, &req.name, None, RequestState::Declined))?;
            let _ = self.inner.events.send(Event::Friends);
        }
        Ok(())
    }

    /// Adds `peer` and lets them know: a new request, or our acceptance of
    /// theirs.
    fn befriend(&self, peer: PublicKey, name: &str, addr: Option<&[u8]>) -> Result<()> {
        // Their request carried where to reach them.
        let theirs = self.store(|s| s.friend_request(&peer))?;
        let addr = addr
            .map(<[u8]>::to_vec)
            .or_else(|| theirs.as_ref().and_then(|r| r.addr.clone()));
        let accepting = theirs
            .as_ref()
            .is_some_and(|r| r.state == RequestState::Incoming);
        let asked = theirs.is_some_and(|r| r.state == RequestState::Outgoing);
        let already = self.are_friends(&peer);
        self.store(|s| s.add_friend(peer, name, addr.as_deref()))?;
        if accepting {
            // They already added us, so our "request" is an acceptance:
            // nothing is left to wait for on our side.
            self.store(|s| s.clear_friend_request(&peer))?;
        } else if !asked && !already {
            self.store(|s| s.set_friend_request(peer, name, None, RequestState::Outgoing))?;
        }
        let _ = self.inner.events.send(Event::Friends);
        self.spawn_ask(peer);
        // If they already wrote while we hadn't added them, catch up now.
        self.on_peer_online(peer);
        Ok(())
    }

    /// True when `peer` is a friend with nothing outstanding: either they
    /// accepted, or we were friends before requests existed. Only then can
    /// we message them.
    pub fn are_friends(&self, peer: &PublicKey) -> bool {
        self.is_friend(peer)
            && self
                .store(|s| s.friend_request(peer))
                .ok()
                .flatten()
                .is_none()
    }

    /// Removes a friend, or takes back a request we sent. We can't write to
    /// them after this, and unless we share a server they can't start a new
    /// conversation with us; the history we have stays.
    pub fn remove_friend(&self, peer: &PublicKey) -> Result<()> {
        self.store(|s| s.remove_friend(peer))?;
        if self
            .store(|s| s.friend_request(peer))?
            .is_some_and(|r| r.state == RequestState::Outgoing)
        {
            self.store(|s| s.clear_friend_request(peer))?;
        }
        let _ = self.inner.events.send(Event::Friends);
        Ok(())
    }

    /// Sends `peer` our request again if they haven't answered it, e.g.
    /// because they just came online.
    pub(crate) fn ask_again(&self, peer: PublicKey) {
        if self
            .store(|s| s.friend_request(&peer))
            .ok()
            .flatten()
            .is_some_and(|r| r.state == RequestState::Outgoing)
        {
            self.spawn_ask(peer);
        }
    }

    /// Sends `peer` our request (or acceptance) in the background, unless
    /// one is already on its way.
    fn spawn_ask(&self, peer: PublicKey) {
        if !self.inner.friend_asks.lock().unwrap().insert(peer) {
            return;
        }
        let node = self.clone();
        self.inner.rt.spawn(async move {
            if let Err(err) = node.ask(peer).await {
                debug!(peer = %peer.fmt_short(), "friend request not sent: {err:#}");
            }
            node.inner.friend_asks.lock().unwrap().remove(&peer);
        });
    }

    /// Asks each of `peer`'s PCs we can reach, and takes in the best answer.
    pub(crate) async fn ask(&self, peer: PublicKey) -> Result<()> {
        let ask = Ask {
            name: beacon_core::display_safe(&self.display_name()?, beacon_core::MAX_NAME_CHARS),
            addr: Some(self.inner.endpoint.addr()),
            cert: self.my_cert(),
        };
        let bytes = postcard::to_stdvec(&ask)?;
        let endpoints = self.endpoints_of(&peer);
        let results = n0_future::join_all(endpoints.iter().map(|e| self.ask_one(*e, &bytes))).await;
        let mut best = None;
        let mut last_err = None;
        for r in results {
            match r {
                Ok(a) => best = best.max(Some(a)),
                Err(e) => last_err = Some(e),
            }
        }
        let Some(answer) = best else {
            return Err(last_err.unwrap_or_else(|| anyhow!("they are not reachable right now")));
        };
        self.on_answer(peer, answer)
    }

    async fn ask_one(&self, endpoint: iroh::EndpointId, ask: &[u8]) -> Result<Answer> {
        let conn = tokio::time::timeout(
            CONNECT_TIMEOUT,
            self.inner.endpoint.connect(endpoint, FRIEND_ALPN),
        )
        .await
        .map_err(|_| anyhow!("they are not reachable right now"))??;
        let result = tokio::time::timeout(ASK_TIMEOUT, async {
            let (mut send, mut recv) = conn.open_bi().await?;
            send.write_all(ask).await?;
            send.finish()?;
            let reply = recv.read_to_end(64).await?;
            anyhow::Ok(postcard::from_bytes::<Answer>(&reply)?)
        })
        .await
        .map_err(|_| anyhow!("friend request timed out"));
        conn.close(0u32.into(), b"done");
        result?
    }

    /// What they said to our request.
    fn on_answer(&self, peer: PublicKey, answer: Answer) -> Result<()> {
        let waiting = self
            .store(|s| s.friend_request(&peer))?
            .is_some_and(|r| r.state == RequestState::Outgoing);
        if !waiting {
            return Ok(());
        }
        match answer {
            Answer::Pending => return Ok(()),
            Answer::Accepted => {
                info!(peer = %peer.fmt_short(), "friend request accepted");
                self.store(|s| s.clear_friend_request(&peer))?;
                // Now we can talk: catch up on any conversation.
                self.on_peer_online(peer);
            }
            Answer::Declined => {
                info!(peer = %peer.fmt_short(), "friend request declined");
                self.store(|s| s.clear_friend_request(&peer))?;
                self.store(|s| s.remove_friend(&peer))?;
            }
        }
        let _ = self.inner.events.send(Event::Friends);
        Ok(())
    }

    /// Answers a request: the other half of [`Node::ask`].
    async fn answer_ask(&self, conn: &Connection) -> Result<()> {
        let (mut send, mut recv) = conn.accept_bi().await?;
        let bytes = recv.read_to_end(MAX_ASK).await?;
        let ask: Ask = postcard::from_bytes(&bytes)?;
        let peer = self.account_of_conn(conn, ask.cert.as_deref());
        if peer == self.id() {
            bail!("that's us");
        }
        let answer = self.take_ask(peer, ask)?;
        send.write_all(&postcard::to_stdvec(&answer)?).await?;
        send.finish()?;
        // Wait for them to read the answer and hang up.
        let _ = tokio::time::timeout(Duration::from_secs(10), conn.closed()).await;
        Ok(())
    }

    fn take_ask(&self, peer: PublicKey, ask: Ask) -> Result<Answer> {
        let name = beacon_core::display_safe(&ask.name, beacon_core::MAX_NAME_CHARS);
        let addr = ask
            .addr
            .filter(|a| !a.is_empty() && (a.id == peer || self.account_of(&a.id) == peer));
        let addr_bytes = addr.as_ref().map(postcard::to_stdvec).transpose()?;
        if let Some(addr) = addr {
            self.inner.lookup.add_endpoint_info(addr);
        }
        let req = self.store(|s| s.friend_request(&peer))?;
        if self.is_friend(&peer) {
            // We added them too: that's a yes, and if we were waiting on
            // them, this is their answer.
            if req.is_some_and(|r| r.state == RequestState::Outgoing) {
                info!(peer = %peer.fmt_short(), "friend request accepted");
                self.store(|s| s.clear_friend_request(&peer))?;
                self.on_peer_online(peer);
            }
            if !name.is_empty() {
                self.store(|s| s.add_friend(peer, &name, addr_bytes.as_deref()))?;
            }
            let _ = self.inner.events.send(Event::Friends);
            return Ok(Answer::Accepted);
        }
        match req.map(|r| r.state) {
            Some(RequestState::Declined) => return Ok(Answer::Declined),
            Some(RequestState::Incoming) => {}
            Some(RequestState::Outgoing) | None => {
                let waiting = self
                    .friend_requests()?
                    .iter()
                    .filter(|r| r.state == RequestState::Incoming)
                    .count();
                if waiting >= MAX_INCOMING {
                    bail!("too many friend requests waiting");
                }
            }
        }
        let name = if name.is_empty() {
            self.peer_name(&peer)
        } else {
            name
        };
        let new = self.store(|s| {
            s.set_friend_request(peer, &name, addr_bytes.as_deref(), RequestState::Incoming)
        })?;
        if new {
            info!(peer = %peer.fmt_short(), "friend request");
            let _ = self.inner.events.send(Event::Friends);
            let _ = self.inner.events.send(Event::FriendRequest { peer, name });
        }
        Ok(Answer::Pending)
    }

    /// Tells iroh where saved friends were last reachable.
    pub(crate) fn remember_friend_addrs(&self) {
        let friends = self
            .friends()
            .unwrap_or_default()
            .into_iter()
            .map(|f| (f.peer, f.addr));
        let asking = self
            .friend_requests()
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.peer, r.addr));
        for (peer, addr) in friends.chain(asking) {
            if let Some(addr) = addr
                .and_then(|b| postcard::from_bytes::<EndpointAddr>(&b).ok())
                .filter(|a| (a.id == peer || self.account_of(&a.id) == peer) && !a.is_empty())
            {
                self.inner.lookup.add_endpoint_info(addr);
            }
        }
    }

    /// True when `peer` may start a conversation with us: a friend we
    /// added, or someone in a server with us.
    pub(crate) fn may_message_us(&self, peer: &PublicKey) -> Result<bool> {
        Ok(
            *peer != self.id()
                && (self.is_friend(peer) || self.store(|s| s.shares_server(peer))?),
        )
    }
}

/// Asks again, now and then, everyone who hasn't answered our request.
pub(crate) async fn retry_loop(inner: Weak<Inner>) {
    let mut every = tokio::time::interval(RETRY_EVERY);
    loop {
        every.tick().await;
        let Some(inner) = inner.upgrade() else { return };
        let node = inner.node();
        drop(inner);
        for r in node.friend_requests().unwrap_or_default() {
            if r.state == RequestState::Outgoing {
                node.spawn_ask(r.peer);
            }
        }
    }
}

/// Serves friend requests.
#[derive(Debug, Clone)]
pub(crate) struct FriendHandler(pub(crate) Weak<Inner>);

impl ProtocolHandler for FriendHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(());
        };
        let node = inner.node();
        drop(inner);
        let peer = conn.remote_id();
        match tokio::time::timeout(ASK_TIMEOUT, node.answer_ask(&conn)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                debug!(peer = %peer.fmt_short(), "refusing friend request: {err:#}");
                conn.close(1u32.into(), b"refused");
            }
            Err(_) => conn.close(2u32.into(), b"timed out"),
        }
        Ok(())
    }
}
