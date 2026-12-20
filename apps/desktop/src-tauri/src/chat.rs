//! Replies, @mentions, edits, reactions, pins and search for the UI.

use beacon_core::{MessageId, PublicKey, ServerId};
use beacon_net::{FeedMessage, MentionReason, Node, Reaction};
use serde::Serialize;
use tauri::State;

use crate::{CmdResult, MessageDto, err, server_id};

/// Longest quote of a replied-to message shown above a reply.
const QUOTE_CHARS: usize = 200;

pub(crate) fn message_id(id: &str) -> CmdResult<MessageId> {
    id.parse().map_err(err)
}

/// People's ids from the UI. Ones that don't parse are dropped.
pub(crate) fn keys(ids: Vec<String>) -> Vec<PublicKey> {
    ids.iter().filter_map(|id| id.parse().ok()).collect()
}

/// The message a reply answers, as quoted above the reply.
#[derive(Serialize, Clone)]
pub(crate) struct ReplyDto {
    id: String,
    /// False when this device doesn't have it (yet).
    found: bool,
    author_id: Option<String>,
    author_name: Option<String>,
    /// The start of its current text.
    quote: String,
    /// It has photos, GIFs or videos.
    media: bool,
}

impl ReplyDto {
    pub(crate) fn new(node: &Node, server: ServerId, id: MessageId) -> Self {
        match node.message(server, id).ok().flatten() {
            Some(FeedMessage { message, state }) => Self {
                id: id.to_string(),
                found: true,
                author_id: Some(message.author.to_string()),
                author_name: Some(beacon_core::display_safe(
                    &message.author_name,
                    beacon_core::MAX_NAME_CHARS,
                )),
                quote: beacon_core::display_safe(&state.body, QUOTE_CHARS),
                media: !message.attachments.is_empty(),
            },
            None => Self {
                id: id.to_string(),
                found: false,
                author_id: None,
                author_name: None,
                quote: String::new(),
                media: false,
            },
        }
    }
}

#[derive(Serialize, Clone)]
pub(crate) struct ReactionDto {
    emoji: String,
    /// Who reacted, earliest first.
    by: Vec<String>,
    /// We reacted with it.
    mine: bool,
}

impl ReactionDto {
    pub(crate) fn new(r: Reaction, me: &PublicKey) -> Self {
        Self {
            mine: r.by.contains(me),
            by: r.by.iter().map(|k| k.to_string()).collect(),
            emoji: r.emoji,
        }
    }
}

#[derive(Serialize, Clone)]
pub(crate) struct PinDto {
    pub(crate) by_id: String,
    pub(crate) at_ms: u64,
}

/// The `chat:mention` event: a message that mentions us, and why.
#[derive(Serialize, Clone)]
pub(crate) struct MentionDto {
    pub(crate) message: MessageDto,
    /// "direct", "reply" or "everyone".
    pub(crate) reason: &'static str,
}

pub(crate) fn reason(r: MentionReason) -> &'static str {
    match r {
        MentionReason::Direct => "direct",
        MentionReason::Reply => "reply",
        MentionReason::Everyone => "everyone",
    }
}

/// Changes the text of one of our messages.
#[tauri::command]
pub(crate) async fn edit_message(
    node: State<'_, Node>,
    server_id: String,
    message_id: String,
    body: String,
    mentions: Option<Vec<String>>,
) -> CmdResult<MessageDto> {
    let m = node
        .edit_message(
            self::server_id(&server_id)?,
            self::message_id(&message_id)?,
            &body,
            keys(mentions.unwrap_or_default()),
        )
        .await
        .map_err(err)?;
    Ok(MessageDto::from_feed(&node, m))
}

/// Adds (`on`) or takes back our reaction.
#[tauri::command]
pub(crate) async fn react(
    node: State<'_, Node>,
    server_id: String,
    message_id: String,
    emoji: String,
    on: bool,
) -> CmdResult<MessageDto> {
    let m = node
        .react(
            self::server_id(&server_id)?,
            self::message_id(&message_id)?,
            &emoji,
            on,
        )
        .await
        .map_err(err)?;
    Ok(MessageDto::from_feed(&node, m))
}

#[tauri::command]
pub(crate) async fn set_pinned(
    node: State<'_, Node>,
    server_id: String,
    message_id: String,
    pinned: bool,
) -> CmdResult<MessageDto> {
    let m = node
        .set_pinned(
            self::server_id(&server_id)?,
            self::message_id(&message_id)?,
            pinned,
        )
        .await
        .map_err(err)?;
    Ok(MessageDto::from_feed(&node, m))
}

/// A server's pinned messages, most recently pinned first.
#[tauri::command]
pub(crate) fn pinned_messages(
    node: State<'_, Node>,
    server_id: String,
) -> CmdResult<Vec<MessageDto>> {
    let pinned = node.pinned(self::server_id(&server_id)?).map_err(err)?;
    Ok(pinned
        .into_iter()
        .map(|m| MessageDto::from_feed(&node, m))
        .collect())
}

/// Searches this device's history: one server, or all when `server_id` is
/// missing. Newest first.
#[tauri::command]
pub(crate) fn search_messages(
    node: State<'_, Node>,
    server_id: Option<String>,
    query: String,
) -> CmdResult<Vec<MessageDto>> {
    let server = server_id.map(|id| self::server_id(&id)).transpose()?;
    let hits = node.search(server, &query).map_err(err)?;
    Ok(hits
        .into_iter()
        .map(|m| MessageDto::from_feed(&node, m))
        .collect())
}
