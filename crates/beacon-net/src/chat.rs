//! Replies, @mentions, edits, reactions, pins and search.
//!
//! None of these change a sent message. Each is a signed
//! [`MessageAction`] added to the server's feed beside the messages, so it
//! syncs the same way, merges without conflicts when friends were offline,
//! and is ignored by versions from before it (they still show the message
//! itself). See [`beacon_store::MessageState`] for how a message's current
//! look is worked out from its actions.
//!
//! When a message from someone else mentions this peer, replies to one of
//! its messages, or says @everyone or @here, the node sends
//! [`Event::Mention`], for notifications.

use std::collections::HashSet;

use anyhow::{Result, anyhow, bail};
use beacon_core::{
    ActionKind, Attachment, ChatMessage, MessageAction, MessageId, PublicKey, ServerId,
};
use beacon_store::{FeedMessage, Imported};
use bytes::Bytes;
use tracing::warn;

use crate::{Event, Node, Wire};

/// Most search results returned at once.
pub const MAX_SEARCH_RESULTS: usize = 200;

/// Why a message counts as mentioning this peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MentionReason {
    /// It names this peer: picked from the @ list, or typed as
    /// `@display name`.
    Direct,
    /// It replies to one of this peer's messages.
    Reply,
    /// It says `@everyone` or `@here`.
    Everyone,
}

/// True when `body` has `@word` with `word` at a word boundary on both
/// sides, ignoring case.
fn has_at(body: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let body = body.to_lowercase();
    let needle = format!("@{}", word.to_lowercase());
    let mut from = 0;
    while let Some(i) = body[from..].find(&needle) {
        let start = from + i;
        let end = start + needle.len();
        let before_ok = body[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let after_ok = body[end..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
        while !body.is_char_boundary(from) {
            from += 1;
        }
    }
    false
}

/// Why `m` mentions `me` (whose display name is `my_name`), if it does.
/// `parent_author` is the author of the message it replies to, if known.
pub fn mention_reason(
    m: &FeedMessage,
    me: &PublicKey,
    my_name: &str,
    parent_author: Option<&PublicKey>,
) -> Option<MentionReason> {
    if m.message.author == *me {
        return None;
    }
    let body = &m.state.body;
    if m.state.mentions.contains(me) || has_at(body, my_name) {
        Some(MentionReason::Direct)
    } else if parent_author == Some(me) {
        Some(MentionReason::Reply)
    } else if has_at(body, "everyone") || has_at(body, "here") {
        Some(MentionReason::Everyone)
    } else {
        None
    }
}

impl Node {
    /// Signs, stores and broadcasts a message, optionally as a reply to
    /// another message in the same server and mentioning people. Like
    /// [`Node::send_with_media`] otherwise.
    pub async fn send_message(
        &self,
        server: ServerId,
        body: &str,
        attachments: Vec<Attachment>,
        preview_urls: &[String],
        reply_to: Option<MessageId>,
        mentions: Vec<PublicKey>,
    ) -> Result<ChatMessage> {
        if let Some(parent) = reply_to
            && self.message(server, parent)?.is_none()
        {
            bail!("the message you're replying to isn't here");
        }
        let msg = self
            .build_message(server, body, attachments, preview_urls)
            .await?;
        let extras = (reply_to.is_some() || !mentions.is_empty())
            .then(|| {
                MessageAction::new(
                    self.inner.endpoint.secret_key(),
                    server,
                    msg.id,
                    ActionKind::Extras {
                        reply_to,
                        mentions: trim_mentions(mentions),
                    },
                    msg.sent_at_ms,
                )
            })
            .transpose()?;
        let update = self.store(|s| s.append_with(&msg, extras.as_ref()))?;
        self.broadcast_update(server, update).await;
        let _ = self.inner.events.send(Event::Message(msg.clone()));
        Ok(msg)
    }

    /// Changes the text of one of this peer's messages. Attachments stay.
    pub async fn edit_message(
        &self,
        server: ServerId,
        id: MessageId,
        body: &str,
        mentions: Vec<PublicKey>,
    ) -> Result<FeedMessage> {
        let kind = ActionKind::Edit {
            body: body.to_string(),
            mentions: trim_mentions(mentions),
        };
        self.act(server, id, kind).await
    }

    /// Adds (`on`) or takes back this peer's reaction to a message.
    pub async fn react(
        &self,
        server: ServerId,
        id: MessageId,
        emoji: &str,
        on: bool,
    ) -> Result<FeedMessage> {
        let kind = ActionKind::React {
            emoji: emoji.trim().to_string(),
            on,
        };
        self.act(server, id, kind).await
    }

    /// Pins or unpins a message for everyone in the server.
    pub async fn set_pinned(
        &self,
        server: ServerId,
        id: MessageId,
        pinned: bool,
    ) -> Result<FeedMessage> {
        self.act(server, id, ActionKind::Pin { pinned }).await
    }

    async fn act(&self, server: ServerId, id: MessageId, kind: ActionKind) -> Result<FeedMessage> {
        // Newer than anything done to this message that we've seen.
        let at = self.store(|s| s.next_action_time(server, id, beacon_core::now_ms()))?;
        let action = MessageAction::new(self.inner.endpoint.secret_key(), server, id, kind, at)?;
        let update = self.store(|s| s.act(&action))?;
        self.broadcast_update(server, update).await;
        let m = self
            .message(server, id)?
            .ok_or_else(|| anyhow!("unknown message {id}"))?;
        let _ = self.inner.events.send(Event::MessageChanged(m.clone()));
        Ok(m)
    }

    /// A message and its current state, if this device has it.
    pub fn message(&self, server: ServerId, id: MessageId) -> Result<Option<FeedMessage>> {
        self.store(|s| s.message(server, id))
    }

    /// The newest `limit` messages of a server with their current state,
    /// oldest first.
    pub fn history(&self, server: ServerId, limit: usize) -> Result<Vec<FeedMessage>> {
        self.store(|s| s.history(server, limit))
    }

    /// A server's pinned messages, most recently pinned first.
    pub fn pinned(&self, server: ServerId) -> Result<Vec<FeedMessage>> {
        self.store(|s| s.pinned(server))
    }

    /// Searches the history on this device, in one server or all of them,
    /// newest first. See [`beacon_store::SearchQuery`] for the syntax.
    pub fn search(&self, server: Option<ServerId>, query: &str) -> Result<Vec<FeedMessage>> {
        self.store(|s| s.search(server, query, MAX_SEARCH_RESULTS))
    }

    /// Why `m` mentions this peer, if it does.
    pub fn mentions_me(&self, m: &FeedMessage) -> Option<MentionReason> {
        let name = self.display_name().ok()?;
        let parent = m
            .state
            .reply_to
            .and_then(|p| self.message(m.message.server, p).ok().flatten())
            .map(|p| p.message.author);
        mention_reason(m, &self.id(), &name, parent.as_ref())
    }

    /// Sends the events for what an import brought: changed messages, and
    /// mentions of this peer. Called after [`Event::Message`] went out for
    /// the new messages.
    pub(crate) fn announce_imported(&self, server: ServerId, imported: &Imported) {
        let new: HashSet<MessageId> = imported.new_messages.iter().map(|m| m.id).collect();
        for msg in &imported.new_messages {
            let Ok(Some(m)) = self.message(server, msg.id) else {
                continue;
            };
            if let Some(reason) = self.mentions_me(&m) {
                let _ = self.inner.events.send(Event::Mention {
                    message: m.message,
                    reason,
                });
            }
        }
        let mut changed = HashSet::new();
        for action in &imported.new_actions {
            if new.contains(&action.target) || !changed.insert(action.target) {
                continue;
            }
            let Ok(Some(m)) = self.message(server, action.target) else {
                continue;
            };
            // Extras that came after their message: a mention or reply the
            // message's text alone didn't show.
            let late_extras = imported.new_actions.iter().any(|a| {
                a.target == action.target
                    && a.by == m.message.author
                    && matches!(a.kind, ActionKind::Extras { .. })
            });
            if late_extras
                && let Some(reason) = self.mentions_me(&m)
                && reason != MentionReason::Everyone
                && !self
                    .display_name()
                    .is_ok_and(|n| has_at(&m.message.body, &n))
            {
                let _ = self.inner.events.send(Event::Mention {
                    message: m.message.clone(),
                    reason,
                });
            }
            let _ = self.inner.events.send(Event::MessageChanged(m));
        }
    }

    /// Sends a CRDT update to whoever is online in `server`. Peers that
    /// miss it get it with their next sync. In a direct message
    /// conversation, pushes it to the other person instead.
    pub(crate) async fn broadcast_update(&self, server: ServerId, update: Vec<u8>) {
        if self.is_dm(server) {
            // Straight to the other person, or as soon as they are online.
            self.spawn_dm_sync(server);
            return;
        }
        let sender = self
            .inner
            .topics
            .lock()
            .unwrap()
            .get(&server)
            .map(|t| t.sender.clone());
        let Some(sender) = sender else {
            return;
        };
        match postcard::to_stdvec(&Wire::Update(update)) {
            Ok(wire) => {
                if let Err(err) = sender.broadcast(Bytes::from(wire)).await {
                    warn!(%server, "broadcast failed: {err}");
                }
            }
            Err(err) => warn!(%server, "could not encode update: {err}"),
        }
    }
}

fn trim_mentions(mut mentions: Vec<PublicKey>) -> Vec<PublicKey> {
    let mut seen = HashSet::new();
    mentions.retain(|k| seen.insert(*k));
    mentions.truncate(beacon_core::MAX_MENTIONS);
    mentions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_words_need_boundaries() {
        assert!(has_at("hey @Tyler you on?", "tyler"));
        assert!(has_at("@tyler", "Tyler"));
        assert!(has_at("gg @tyler!", "tyler"));
        assert!(has_at("@big tom get on", "Big Tom"));
        assert!(!has_at("@tylerr", "tyler"));
        assert!(!has_at("mail@tyler.dev", "tyler"));
        assert!(!has_at("tyler", "tyler"));
        assert!(!has_at("@", ""));
        assert!(has_at("ok @everyone", "everyone"));
        assert!(has_at("ünï @ü ok", "ü"));
    }
}
