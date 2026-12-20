//! Friends: people who can message each other without sharing a server.
//!
//! Each person adds the other, either from a friend code (their key, name
//! and address, shared out of band like a server invite) or from a server's
//! member list. A conversation is only accepted from someone we added (or
//! share a server with), so adding is one-sided on purpose: Alice adding Bob
//! lets Bob reach Alice, and once Bob adds Alice too they can message each
//! other both ways. A leaked code alone gets a stranger nowhere.

use std::{fmt, str::FromStr};

use anyhow::{Context, Result, anyhow, bail};
use beacon_core::PublicKey;
use beacon_store::Friend;
use iroh::EndpointAddr;
use serde::{Deserialize, Serialize};

use crate::{Event, Node};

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

    /// Everyone we added, oldest first.
    pub fn friends(&self) -> Result<Vec<Friend>> {
        self.store(|s| s.friends())
    }

    pub fn is_friend(&self, peer: &PublicKey) -> bool {
        self.store(|s| s.is_friend(peer)).unwrap_or(false)
    }

    /// Adds a friend from their code. Returns their key.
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
        self.store(|s| s.add_friend(peer, &name, Some(&addr)))?;
        self.friends_changed(peer);
        Ok(peer)
    }

    /// Adds someone we know from a server as a friend.
    pub fn add_friend(&self, peer: PublicKey) -> Result<()> {
        if peer == self.id() {
            bail!("you can't add yourself");
        }
        if !self.store(|s| s.shares_server(&peer))? && !self.is_friend(&peer) {
            bail!("add them with their friend code instead");
        }
        let name = self.peer_name(&peer);
        self.store(|s| s.add_friend(peer, &name, None))?;
        self.friends_changed(peer);
        Ok(())
    }

    /// Removes a friend. Unless we share a server, they can't start a new
    /// conversation with us after this; one we already have stays.
    pub fn remove_friend(&self, peer: &PublicKey) -> Result<()> {
        self.store(|s| s.remove_friend(peer))?;
        let _ = self.inner.events.send(Event::Friends);
        Ok(())
    }

    fn friends_changed(&self, peer: PublicKey) {
        let _ = self.inner.events.send(Event::Friends);
        // If they already wrote while we hadn't added them, catch up now.
        self.on_peer_online(peer);
    }

    /// Tells iroh where saved friends were last reachable.
    pub(crate) fn remember_friend_addrs(&self) {
        for f in self.friends().unwrap_or_default() {
            if let Some(addr) = f
                .addr
                .and_then(|b| postcard::from_bytes::<EndpointAddr>(&b).ok())
                .filter(|a| (a.id == f.peer || self.account_of(&a.id) == f.peer) && !a.is_empty())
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
