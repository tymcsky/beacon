//! Servers: making, joining and leaving them, invites, who is in them, and
//! deleting them for everyone.

use super::*;

impl Node {
    /// Creates a new server with this peer as its only member.
    pub async fn create_server(&self, name: &str) -> Result<Server> {
        let name = beacon_core::display_safe(name, MAX_SERVER_NAME_CHARS);
        if name.is_empty() {
            bail!("beacon name can't be empty");
        }
        let name = name.as_str();
        let server = Server::create(self.id(), name);
        self.store(|s| s.add_server(&server))?;
        self.open_topic(server.id, vec![]).await?;
        self.record_membership(server.id, true).await?;
        self.share_joined(&server)?;
        Ok(server)
    }

    /// Joins a server from an invite. Returns at once; history arrives as
    /// peers connect.
    pub async fn join(&self, ticket: &str) -> Result<Server> {
        let ticket: Ticket = ticket.parse()?;
        if ticket.expired() {
            bail!(
                "this invite to {} has expired; ask for a new one",
                ticket.server.name
            );
        }
        let me = self.endpoint_id();
        let mut peers = Vec::new();
        for addr in ticket.peers {
            if addr.id == me {
                continue;
            }
            peers.push(addr.id);
            if !addr.is_empty() {
                self.inner.lookup.add_endpoint_info(addr);
            }
        }
        let server = ticket.server;
        if self.store(|s| s.is_deleted(server.id))? {
            bail!("{} was deleted by the person who made it", server.name);
        }
        if self.enter_server(&server, peers.clone()).await? {
            self.share_joined(&server)?;
        } else if let Some(topic) = self.inner.topics.lock().unwrap().get(&server.id) {
            // Already a member: just try the invite's peers too.
            let sender = topic.sender.clone();
            tokio::spawn(async move { sender.join_peers(peers).await.ok() });
        }
        self.record_membership(server.id, true).await?;
        self.share_joined(&server)?;
        Ok(server)
    }

    /// Adds a server here, looking for its history among `peers`. Returns
    /// false, and only notes the peers, if it was here already.
    pub(crate) async fn enter_server(
        &self,
        server: &Server,
        peers: Vec<EndpointId>,
    ) -> Result<bool> {
        let added = self.store(|s| {
            let added = s.add_server(server)?;
            for peer in &peers {
                s.add_peer(server.id, *peer)?;
            }
            Ok(added)
        })?;
        for peer in &peers {
            spawn_sync(self.clone(), server.id, *peer);
        }
        if added {
            self.open_topic(server.id, peers).await?;
        }
        Ok(added)
    }

    /// Drops a server and its history from this device.
    pub(crate) fn exit_server(&self, server: ServerId) -> Result<()> {
        self.forget_server(server, true);
        self.store(|s| s.remove_server(server))
    }

    /// Makes an invite for a server, listing this peer and a few others
    /// recently seen there.
    pub fn ticket(&self, server: ServerId) -> Result<Ticket> {
        let server = self
            .servers()?
            .into_iter()
            .find(|s| s.id == server)
            .ok_or_else(|| anyhow!("unknown server {server}"))?;
        let mut peers = vec![self.inner.endpoint.addr()];
        let others = self.store(|s| s.peers(server.id, 3))?;
        peers.extend(others.into_iter().map(EndpointAddr::from));
        Ok(Ticket {
            server,
            peers,
            expiry: None,
        })
    }

    /// Makes an invite that stops working after `valid_for`, or never with
    /// `None`. Newer versions refuse it once it expires; older ones ignore
    /// the expiry.
    pub fn ticket_expiring(&self, server: ServerId, valid_for: Option<Duration>) -> Result<Ticket> {
        let mut ticket = self.ticket(server)?;
        ticket.expiry = valid_for.map(|d| {
            InviteExpiry::new(
                &self.inner.account,
                server,
                beacon_core::now_ms().saturating_add(d.as_millis() as u64),
            )
        });
        Ok(ticket)
    }

    /// Leaves a server and deletes its history from all of our devices.
    ///
    /// Before going, it records the leave in the server's feed and sends it
    /// to whoever is online, so friends see you leave; friends who are
    /// offline get it when they next sync with any of them.
    pub async fn leave(&self, server: ServerId) -> Result<()> {
        if self.is_dm(server) {
            bail!("that is a conversation, not a server");
        }
        if let Err(err) = self.record_membership(server, false).await {
            warn!(%server, "could not record leaving: {err:#}");
        }
        self.exit_server(server)?;
        self.share_left(server);
        Ok(())
    }

    /// Everyone's newest join or leave record in a server.
    pub fn members(&self, server: ServerId) -> Result<Vec<Membership>> {
        self.store(|s| s.members(server))
    }

    /// Records that this peer joined or left a server, and broadcasts it.
    /// Does nothing when the newest record already says so.
    pub(crate) async fn record_membership(&self, server: ServerId, joined: bool) -> Result<()> {
        let me = self.id();
        let mine = self.members(server)?.into_iter().find(|m| m.member == me);
        if mine.as_ref().is_some_and(|m| m.joined == joined) {
            return Ok(());
        }
        // Newer than our last record even if the clock went backwards.
        let at = beacon_core::now_ms().max(mine.map_or(0, |m| m.at_ms + 1));
        let name = beacon_core::display_safe(&self.display_name()?, beacon_core::MAX_NAME_CHARS);
        let record = Membership::new(&self.inner.account, server, &name, joined, at)?;
        let update = self.store(|s| s.record_membership(&record))?;
        let _ = self.inner.events.send(Event::Members { server });
        let sender = self
            .inner
            .topics
            .lock()
            .unwrap()
            .get(&server)
            .map(|t| t.sender.clone());
        if let Some(sender) = sender {
            let wire = postcard::to_stdvec(&Wire::Update(update))?;
            // With no neighbors, it goes out with the next sync instead.
            if let Err(err) = sender.broadcast(Bytes::from(wire)).await {
                warn!(%server, "broadcast failed: {err}");
            }
        }
        Ok(())
    }

    /// True when this peer may delete `server` for everyone: it made the
    /// server or, for a server from before creators were recorded, wrote
    /// its first message.
    pub fn can_delete(&self, server: &Server) -> bool {
        let me = self.id();
        self.store(|s| s.can_delete(server, &me)).unwrap_or(false)
    }

    /// Deletes a server for every member. Only its creator can.
    pub async fn delete_server(&self, server: ServerId) -> Result<()> {
        let info = self
            .servers()?
            .into_iter()
            .find(|s| s.id == server)
            .ok_or_else(|| anyhow!("unknown server {server}"))?;
        if !self.can_delete(&info) {
            bail!("only the person who made {} can delete it", info.name);
        }
        let key = &self.inner.account;
        let now = beacon_core::now_ms();
        let (wire, deletion) = match info.owner {
            Some(owner) => {
                let d = ServerDeletion::new(key, owner, now)?;
                (Wire::Delete(d.to_bytes()), Ok(d))
            }
            None => {
                let d = LegacyServerDeletion::new(key, server, now);
                (Wire::DeleteLegacy(d.to_bytes()), Err(d))
            }
        };
        let sender = self
            .inner
            .topics
            .lock()
            .unwrap()
            .get(&server)
            .map(|t| t.sender.clone());
        if let Some(sender) = sender {
            let wire = postcard::to_stdvec(&wire)?;
            // Members who miss this hear it at their next sync with anyone
            // who did.
            if let Err(err) = sender.broadcast(Bytes::from(wire)).await {
                warn!(%server, "broadcast of deletion failed: {err}");
            }
        }
        self.forget_server(server, true);
        match deletion {
            Ok(d) => self.store(|s| s.delete_server(&d).map(|_| ()))?,
            Err(d) => self.store(|s| s.delete_legacy_server(&d))?,
        }
        self.share_gone(server);
        Ok(())
    }

    /// Applies the deletion of a server from before creators were
    /// recorded, heard from a peer. Ignored unless it is valid, for
    /// `server`, and by the author of the server's first message.
    pub(crate) fn on_legacy_deletion(&self, server: ServerId, bytes: &[u8]) {
        let deletion = match LegacyServerDeletion::from_bytes(bytes) {
            Ok(d) if d.server == server => d,
            _ => {
                debug!(%server, "ignoring invalid deletion");
                return;
            }
        };
        let Some(info) = self
            .servers()
            .ok()
            .and_then(|all| all.into_iter().find(|s| s.id == server))
        else {
            return;
        };
        if !self
            .store(|s| s.can_delete(&info, &deletion.by))
            .unwrap_or(false)
        {
            debug!(%server, "ignoring deletion by someone who didn't make the server");
            return;
        }
        self.forget_server(server, true);
        match self.store(|s| s.delete_legacy_server(&deletion)) {
            Ok(()) => {
                self.share_gone(server);
                let _ = self.inner.events.send(Event::ServerDeleted {
                    server,
                    name: info.name,
                });
            }
            Err(err) => warn!(%server, "could not delete server: {err:#}"),
        }
    }

    /// Applies an owner's deletion heard from a peer. Ignores it unless it
    /// is valid and for `server`.
    pub(crate) fn on_deletion(&self, server: ServerId, bytes: &[u8]) {
        let deletion = match ServerDeletion::from_bytes(bytes) {
            Ok(d) if d.server() == server => d,
            _ => {
                debug!(%server, "ignoring invalid deletion");
                return;
            }
        };
        let name = self
            .servers()
            .ok()
            .and_then(|all| all.into_iter().find(|s| s.id == server))
            .map(|s| s.name);
        self.forget_server(server, true);
        match self.store(|s| s.delete_server(&deletion)) {
            Ok(true) => {
                self.share_gone(server);
                let _ = self.inner.events.send(Event::ServerDeleted {
                    server,
                    name: name.unwrap_or_default(),
                });
            }
            Ok(false) => {}
            Err(err) => warn!(%server, "could not delete server: {err:#}"),
        }
    }

    /// Drops everything this node holds in memory for a server: its call,
    /// presence, topic and media. With `linger`, the topic stays up a few
    /// more seconds so gossip can pass on a deletion.
    pub(crate) fn forget_server(&self, server: ServerId, linger: bool) {
        if self.call().is_some_and(|c| c.server() == server) {
            self.leave_call();
            let _ = self
                .inner
                .events
                .send(Event::Call(CallEvent::Ended { server }));
        }
        self.inner.presence.lock().unwrap().remove(&server);
        self.forget_statuses(server);
        let topic = self.inner.topics.lock().unwrap().remove(&server);
        if linger && let Some(topic) = topic {
            self.inner.rt.spawn(async move {
                tokio::time::sleep(DELETE_LINGER).await;
                drop(topic);
            });
        }
        self.inner.online.lock().unwrap().remove(&server);
        self.inner.neighbors.lock().unwrap().remove(&server);
        self.forget_media(server);
    }

    /// Where everyone stands in a server: joined, left, kicked or banned.
    pub fn roster(&self, server: ServerId) -> Result<Vec<beacon_store::RosterEntry>> {
        self.store(|s| s.roster(server))
    }

    /// True when `peer` (an account, or an endpoint of one) is banned from
    /// `server`.
    pub fn is_banned(&self, server: ServerId, peer: &PublicKey) -> bool {
        let account = self.account_of(peer);
        self.store(|s| s.is_banned(server, &account))
            .unwrap_or(false)
    }

    /// Kicks, bans or unbans someone. Only the server's creator can.
    /// Everyone online hears it at once, and the rest at their next sync.
    pub async fn moderate(&self, server: ServerId, target: PublicKey, kind: ModKind) -> Result<()> {
        if target == self.id() {
            bail!("you can't do that to yourself");
        }
        let info = self
            .servers()?
            .into_iter()
            .find(|s| s.id == server)
            .ok_or_else(|| anyhow!("unknown server {server}"))?;
        if !self.can_delete(&info) {
            bail!("only the person who made {} can do that", info.name);
        }
        let name = self
            .roster(server)?
            .into_iter()
            .find(|e| e.member == target)
            .map(|e| e.name)
            .unwrap_or_default();
        // Newer than any earlier action on them, even if the clock went back.
        let last = self
            .store(|s| s.mod_actions(server))?
            .into_iter()
            .filter(|a| a.target == target)
            .map(|a| a.at_ms + 1)
            .max()
            .unwrap_or(0);
        let at = beacon_core::now_ms().max(last);
        let action = ModAction::new(&self.inner.account, server, target, &name, kind, at)?;
        let update = self.store(|s| s.record_mod_action(&action))?;
        let _ = self.inner.events.send(Event::Members { server });
        self.broadcast_update(server, update).await;
        Ok(())
    }

    /// Applies a ban on this peer that a member answered a sync with. Ignored
    /// unless it is valid: signed by someone who may moderate the server,
    /// as far as this device can tell.
    pub(crate) fn on_banned(&self, server: ServerId, bytes: &[u8]) {
        let action = match ModAction::from_bytes(bytes) {
            Ok(a) if a.server == server && a.target == self.id() && a.kind == ModKind::Ban => a,
            _ => {
                debug!(%server, "ignoring invalid ban");
                return;
            }
        };
        if let Err(err) = self.store(|s| s.record_mod_action(&action)) {
            debug!(%server, "ignoring ban we can't check: {err:#}");
            return;
        }
        self.check_standing(server);
    }

    /// Removes a server from this device if its creator kicked or banned
    /// this peer.
    pub(crate) fn check_standing(&self, server: ServerId) {
        let me = self.id();
        let Ok(roster) = self.roster(server) else {
            return;
        };
        let Some(entry) = roster.into_iter().find(|e| e.member == me) else {
            return;
        };
        let banned = match entry.standing {
            beacon_store::Standing::Kicked => false,
            beacon_store::Standing::Banned => true,
            _ => return,
        };
        let name = self
            .servers()
            .ok()
            .and_then(|all| all.into_iter().find(|s| s.id == server))
            .map(|s| s.name)
            .unwrap_or_default();
        if let Err(err) = self.exit_server(server) {
            warn!(%server, "could not remove server: {err:#}");
            return;
        }
        self.share_gone(server);
        let _ = self.inner.events.send(Event::Removed {
            server,
            name,
            banned,
        });
    }
}
