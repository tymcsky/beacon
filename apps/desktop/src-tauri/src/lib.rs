//! Beacon desktop app: Tauri v2 shell around the Beacon core crates.
//!
//! The UI talks to a [`beacon_net::Node`] through the commands below, and
//! hears about new messages and peers through the `chat:message` and
//! `chat:peers` events, and about servers their owner deleted through
//! `server:deleted`. Calls are in [`call`], with `call:*` events.
//! Photos, GIFs, videos and link previews are in [`media`]. Profile photos
//! are set with [`set_avatar`] and change with `profile:photo` events.
//! Direct messages use the same `messages` and `send_message` commands with
//! a conversation's id in place of a server's; conversations are listed by
//! [`list_dms`], and `dm:delivered` says when the other person got ours.
//! Automatic updates are in [`updater`], with an `update:ready` event.
//! Replies, mentions, edits, reactions, pins and search are in [`chat`],
//! with `chat:update` (a message's new state) and `chat:mention` events.
//! Online status is in [`presence`] (`presence:me`, `presence:changed`),
//! and unread counts and notifications in [`activity`] (`unread:changed`).
//! Identity backup and restore are in [`identity`].

mod activity;
mod call;
mod chat;
mod identity;
mod logs;
mod media;
mod overlay;
mod presence;
mod ptt;
mod tray;
mod updater;

use beacon_core::{ChatMessage, Server, ServerId};
use beacon_net::{DEFAULT_HISTORY, Dm, Event, FeedMessage, NetMode, Node};
use serde::Serialize;
use tauri::{Emitter, Manager, State};

pub(crate) type CmdResult<T> = Result<T, String>;

pub(crate) fn err(e: impl std::fmt::Display) -> String {
    format!("{e:#}")
}

pub(crate) fn server_id(id: &str) -> CmdResult<ServerId> {
    id.parse().map_err(err)
}

#[derive(Serialize, Clone)]
struct Me {
    id: String,
    name: String,
    /// Our profile photo's hash in the media store, if set.
    avatar: Option<String>,
}

/// Someone's profile photo: a checked, re-encoded JPEG in the media store,
/// shown through the `beacon-media` scheme. `hash` is `None` once removed.
#[derive(Serialize, Clone)]
struct AvatarDto {
    id: String,
    hash: Option<String>,
}

#[derive(Serialize, Clone)]
struct ServerDto {
    id: String,
    name: String,
    online: usize,
    /// True when this device may delete the server for everyone: it made
    /// it, or for an older server, wrote its first message.
    owned: bool,
}

impl ServerDto {
    fn new(node: &Node, s: Server) -> Self {
        Self {
            id: s.id.to_string(),
            online: node.online_peers(s.id),
            owned: node.can_delete(&s),
            name: beacon_core::display_safe(&s.name, beacon_net::MAX_SERVER_NAME_CHARS),
        }
    }
}

#[derive(Serialize, Clone)]
struct RemovedDto {
    server_id: String,
    name: String,
    banned: bool,
}

#[derive(Serialize, Clone)]
struct DeletedDto {
    server_id: String,
    name: String,
}

#[derive(Serialize, Clone)]
struct MessageDto {
    id: String,
    server_id: String,
    author_id: String,
    author_name: String,
    /// The current text, edits included.
    body: String,
    sent_at_ms: u64,
    mine: bool,
    attachments: Vec<media::AttachmentDto>,
    previews: Vec<media::PreviewDto>,
    /// When it was last edited, if ever.
    edited_at_ms: Option<u64>,
    /// The message it replies to.
    reply_to: Option<chat::ReplyDto>,
    /// Ids of the people it mentions.
    mentions: Vec<String>,
    /// It mentions us, replies to us, or says @everyone or @here.
    mentions_me: bool,
    reactions: Vec<chat::ReactionDto>,
    /// Who pinned it and when, while it's pinned.
    pinned: Option<chat::PinDto>,
}

impl MessageDto {
    /// A message with its current state, as this device has it.
    fn new(node: &Node, m: ChatMessage) -> Self {
        let feed = node
            .message(m.server, m.id)
            .ok()
            .flatten()
            .unwrap_or_else(|| FeedMessage {
                state: beacon_net::MessageState {
                    body: m.body.clone(),
                    ..Default::default()
                },
                message: m,
            });
        Self::from_feed(node, feed)
    }

    fn from_feed(node: &Node, f: FeedMessage) -> Self {
        let me = node.id();
        let mentions_me = node.mentions_me(&f).is_some();
        let FeedMessage { message: m, state } = f;
        Self {
            id: m.id.to_string(),
            server_id: m.server.to_string(),
            author_id: m.author.to_string(),
            mine: m.author == me,
            author_name: beacon_core::display_safe(&m.author_name, beacon_core::MAX_NAME_CHARS),
            body: beacon_core::body_safe(&state.body),
            sent_at_ms: m.sent_at_ms,
            attachments: m.attachments.into_iter().map(Into::into).collect(),
            previews: m.previews.into_iter().map(Into::into).collect(),
            edited_at_ms: state.edited_at_ms,
            reply_to: state
                .reply_to
                .map(|id| chat::ReplyDto::new(node, m.server, id)),
            mentions: state.mentions.iter().map(|k| k.to_string()).collect(),
            mentions_me,
            reactions: state
                .reactions
                .into_iter()
                .map(|r| chat::ReactionDto::new(r, &me))
                .collect(),
            pinned: state.pinned.map(|(by, at_ms)| chat::PinDto {
                by_id: by.to_string(),
                at_ms,
            }),
        }
    }
}

/// A direct message conversation.
#[derive(Serialize, Clone)]
struct DmDto {
    id: String,
    peer_id: String,
    /// The name they last went by in anything we have from them.
    name: String,
    /// Send time of our newest message they have; ours after it are still
    /// on their way.
    delivered_ms: u64,
    /// Send time of the newest message in it, 0 if none.
    last_ms: u64,
    /// They started it and we haven't allowed their messages yet.
    request: bool,
}

impl DmDto {
    fn new(node: &Node, d: Dm) -> Self {
        Self {
            id: d.id.to_string(),
            peer_id: d.peer.to_string(),
            name: node.peer_name(&d.peer),
            delivered_ms: d.delivered_ms,
            last_ms: d.last_ms,
            request: !node.dm_allowed(&d.peer),
        }
    }
}

#[tauri::command]
fn list_dms(node: State<'_, Node>) -> CmdResult<Vec<DmDto>> {
    Ok(node
        .dms()
        .map_err(err)?
        .into_iter()
        .map(|d| DmDto::new(&node, d))
        .collect())
}

/// Opens the conversation with someone in a server with us, or a friend.
#[tauri::command]
fn open_dm(node: State<'_, Node>, peer_id: String) -> CmdResult<DmDto> {
    let peer: beacon_core::PublicKey = peer_id.parse().map_err(err)?;
    let dm = node.open_dm(peer).map_err(err)?;
    Ok(DmDto::new(&node, dm))
}

/// Deletes a conversation from this device.
#[tauri::command]
fn close_dm(app: tauri::AppHandle, node: State<'_, Node>, dm_id: String) -> CmdResult<()> {
    node.close_dm(server_id(&dm_id)?).map_err(err)?;
    app.state::<activity::Activity>().forget(&app, &dm_id);
    Ok(())
}

/// Allows messages from someone whose conversation is a request.
#[tauri::command]
fn allow_dm(node: State<'_, Node>, peer_id: String) -> CmdResult<()> {
    node.allow_dm(&peer_id.parse().map_err(err)?).map_err(err)
}

/// Declines someone's messages: deletes the conversation and refuses more.
#[tauri::command]
fn decline_dm(app: tauri::AppHandle, node: State<'_, Node>, peer_id: String) -> CmdResult<()> {
    let peer: beacon_core::PublicKey = peer_id.parse().map_err(err)?;
    node.decline_dm(&peer).map_err(err)?;
    let id = beacon_core::dm_id(&node.id(), &peer).to_string();
    app.state::<activity::Activity>().forget(&app, &id);
    Ok(())
}

#[derive(Serialize, Clone)]
struct FriendDto {
    id: String,
    name: String,
    added_at_ms: u64,
    /// We asked and they haven't accepted yet.
    pending: bool,
}

#[tauri::command]
fn list_friends(node: State<'_, Node>) -> CmdResult<Vec<FriendDto>> {
    let waiting: std::collections::HashSet<_> = node
        .friend_requests()
        .map_err(err)?
        .into_iter()
        .filter(|r| r.state == beacon_net::RequestState::Outgoing)
        .map(|r| r.peer)
        .collect();
    Ok(node
        .friends()
        .map_err(err)?
        .into_iter()
        .map(|f| FriendDto {
            id: f.peer.to_string(),
            name: node.peer_name(&f.peer),
            added_at_ms: f.added_at_ms,
            pending: waiting.contains(&f.peer),
        })
        .collect())
}

#[derive(Serialize, Clone)]
struct FriendRequestDto {
    id: String,
    name: String,
    at_ms: u64,
}

/// People who asked to be our friend and are waiting for an answer.
#[tauri::command]
fn friend_requests(node: State<'_, Node>) -> CmdResult<Vec<FriendRequestDto>> {
    Ok(node
        .friend_requests()
        .map_err(err)?
        .into_iter()
        .filter(|r| r.state == beacon_net::RequestState::Incoming)
        .map(|r| FriendRequestDto {
            id: r.peer.to_string(),
            name: beacon_core::display_safe(&r.name, beacon_core::MAX_NAME_CHARS),
            at_ms: r.at_ms,
        })
        .collect())
}

#[tauri::command]
fn accept_friend(node: State<'_, Node>, peer_id: String) -> CmdResult<()> {
    node.accept_friend(peer_id.parse().map_err(err)?)
        .map_err(err)
}

#[tauri::command]
fn decline_friend(node: State<'_, Node>, peer_id: String) -> CmdResult<()> {
    node.decline_friend(&peer_id.parse().map_err(err)?)
        .map_err(err)
}

/// Our friend code, once friends outside our network can reach us.
#[tauri::command]
async fn friend_code(node: State<'_, Node>) -> CmdResult<String> {
    node.online().await;
    Ok(node.friend_code().map_err(err)?.to_string())
}

/// Adds a friend from their code. Returns their id.
#[tauri::command]
fn add_friend_code(node: State<'_, Node>, code: String) -> CmdResult<String> {
    Ok(node.add_friend_code(&code).map_err(err)?.to_string())
}

/// Adds someone from a server we share as a friend.
#[tauri::command]
fn add_friend(node: State<'_, Node>, peer_id: String) -> CmdResult<()> {
    node.add_friend(peer_id.parse().map_err(err)?).map_err(err)
}

#[tauri::command]
fn remove_friend(node: State<'_, Node>, peer_id: String) -> CmdResult<()> {
    node.remove_friend(&peer_id.parse().map_err(err)?)
        .map_err(err)
}

#[derive(Serialize, Clone)]
struct PeersDto {
    server_id: String,
    online: usize,
}

#[tauri::command]
fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[tauri::command]
fn whoami(node: State<'_, Node>) -> CmdResult<Me> {
    Ok(Me {
        id: node.id().to_string(),
        name: node.display_name().map_err(err)?,
        avatar: node.my_avatar().map_err(err)?.map(|h| h.to_string()),
    })
}

/// Sets our profile photo from a picked file (the raw body). Returns the
/// hash of the cleaned-up copy everyone will see.
#[tauri::command]
async fn set_avatar(node: State<'_, Node>, request: tauri::ipc::Request<'_>) -> CmdResult<String> {
    let tauri::ipc::InvokeBody::Raw(body) = request.body() else {
        return Err("expected a binary body".into());
    };
    let h = node.set_avatar(body.clone().into()).await.map_err(err)?;
    Ok(h.to_string())
}

#[tauri::command]
async fn clear_avatar(node: State<'_, Node>) -> CmdResult<()> {
    node.clear_avatar().await.map_err(err)
}

/// Every profile photo this device has, ours included.
#[tauri::command]
fn avatars(node: State<'_, Node>) -> CmdResult<Vec<AvatarDto>> {
    Ok(node
        .avatars()
        .map_err(err)?
        .into_iter()
        .map(|(id, h)| AvatarDto {
            id: id.to_string(),
            hash: Some(h.to_string()),
        })
        .collect())
}

#[tauri::command]
fn set_name(node: State<'_, Node>, name: String) -> CmdResult<()> {
    node.set_display_name(&name).map_err(err)
}

#[tauri::command]
fn list_servers(node: State<'_, Node>) -> CmdResult<Vec<ServerDto>> {
    let servers = node.servers().map_err(err)?;
    Ok(servers
        .into_iter()
        .map(|s| ServerDto::new(&node, s))
        .collect())
}

#[tauri::command]
async fn create_server(node: State<'_, Node>, name: String) -> CmdResult<ServerDto> {
    let server = node.create_server(&name).await.map_err(err)?;
    Ok(ServerDto::new(&node, server))
}

#[tauri::command]
async fn join_server(node: State<'_, Node>, ticket: String) -> CmdResult<ServerDto> {
    let server = node.join(&ticket).await.map_err(err)?;
    Ok(ServerDto::new(&node, server))
}

#[tauri::command]
async fn invite(
    node: State<'_, Node>,
    server_id: String,
    expires_in_secs: Option<u64>,
) -> CmdResult<String> {
    // Wait for a home relay so friends outside our network can reach us.
    node.online().await;
    let ticket = node
        .ticket_expiring(
            self::server_id(&server_id)?,
            expires_in_secs.map(std::time::Duration::from_secs),
        )
        .map_err(err)?;
    Ok(ticket.to_string())
}

/// Kicks, bans or unbans someone. Only the server's creator can.
#[tauri::command]
async fn moderate(
    node: State<'_, Node>,
    server_id: String,
    member_id: String,
    action: String,
) -> CmdResult<()> {
    let kind = match action.as_str() {
        "kick" => beacon_core::ModKind::Kick,
        "ban" => beacon_core::ModKind::Ban,
        "unban" => beacon_core::ModKind::Unban,
        _ => return Err(format!("unknown action {action}")),
    };
    let target: beacon_core::PublicKey = member_id.parse().map_err(err)?;
    node.moderate(self::server_id(&server_id)?, target, kind)
        .await
        .map_err(err)
}

#[tauri::command]
async fn leave_server(
    app: tauri::AppHandle,
    node: State<'_, Node>,
    server_id: String,
) -> CmdResult<()> {
    node.leave(self::server_id(&server_id)?)
        .await
        .map_err(err)?;
    app.state::<activity::Activity>().forget(&app, &server_id);
    Ok(())
}

#[derive(Serialize, Clone)]
struct MemberDto {
    id: String,
    name: String,
    /// True while they're in the server.
    joined: bool,
    /// "joined", "left", "kicked" or "banned".
    standing: &'static str,
    at_ms: u64,
}

/// What the server settings page shows.
#[derive(Serialize, Clone)]
struct ServerInfoDto {
    id: String,
    name: String,
    /// Who made it, when known: servers from before creators were recorded
    /// have none.
    creator_id: Option<String>,
    /// This device made it (or, for an older server, posted first).
    can_delete: bool,
    /// The server is from before creators were recorded.
    legacy: bool,
    members: Vec<MemberDto>,
}

#[tauri::command]
fn server_info(node: State<'_, Node>, server_id: String) -> CmdResult<ServerInfoDto> {
    let id = self::server_id(&server_id)?;
    let server = node
        .servers()
        .map_err(err)?
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| "unknown server".to_string())?;
    let members = node
        .roster(id)
        .map_err(err)?
        .into_iter()
        .map(|m| {
            use beacon_net::Standing;
            MemberDto {
                id: m.member.to_string(),
                name: beacon_core::display_safe(&m.name, beacon_core::MAX_NAME_CHARS),
                joined: m.standing == Standing::Joined,
                standing: match m.standing {
                    Standing::Joined => "joined",
                    Standing::Left => "left",
                    Standing::Kicked => "kicked",
                    Standing::Banned => "banned",
                },
                at_ms: m.at_ms,
            }
        })
        .collect();
    Ok(ServerInfoDto {
        id: server.id.to_string(),
        name: beacon_core::display_safe(&server.name, beacon_net::MAX_SERVER_NAME_CHARS),
        creator_id: server.owner.map(|o| o.key.to_string()),
        can_delete: node.can_delete(&server),
        legacy: server.owner.is_none(),
        members,
    })
}

/// Whether this device may delete the server for everyone. Asked when the
/// server menu opens, since for older servers it depends on the history.
#[tauri::command]
fn can_delete_server(node: State<'_, Node>, server_id: String) -> CmdResult<bool> {
    let id = self::server_id(&server_id)?;
    let server = node
        .servers()
        .map_err(err)?
        .into_iter()
        .find(|s| s.id == id);
    Ok(server.is_some_and(|s| node.can_delete(&s)))
}

#[tauri::command]
async fn delete_server(
    app: tauri::AppHandle,
    node: State<'_, Node>,
    server_id: String,
) -> CmdResult<()> {
    node.delete_server(self::server_id(&server_id)?)
        .await
        .map_err(err)?;
    app.state::<activity::Activity>().forget(&app, &server_id);
    Ok(())
}

#[tauri::command]
fn messages(node: State<'_, Node>, server_id: String) -> CmdResult<Vec<MessageDto>> {
    let msgs = node
        .history(self::server_id(&server_id)?, DEFAULT_HISTORY)
        .map_err(err)?;
    Ok(msgs
        .into_iter()
        .map(|m| MessageDto::from_feed(&node, m))
        .collect())
}

#[tauri::command]
async fn send_message(
    node: State<'_, Node>,
    server_id: String,
    body: String,
    attachments: Option<Vec<media::AttachmentDto>>,
    previews: Option<Vec<String>>,
    reply_to: Option<String>,
    mentions: Option<Vec<String>>,
) -> CmdResult<MessageDto> {
    let attachments = media::attachments(attachments.unwrap_or_default())?;
    let reply_to = reply_to.map(|id| chat::message_id(&id)).transpose()?;
    let msg = node
        .send_message(
            self::server_id(&server_id)?,
            &body,
            attachments,
            &previews.unwrap_or_default(),
            reply_to,
            chat::keys(mentions.unwrap_or_default()),
        )
        .await
        .map_err(err)?;
    Ok(MessageDto::new(&node, msg))
}

/// Someone's online status, for the members list.
#[derive(Serialize, Clone)]
struct StatusDto {
    id: String,
    /// "online", "idle" or "dnd".
    availability: &'static str,
    game: Option<String>,
    game_since_ms: u64,
}

impl StatusDto {
    fn new(peer: beacon_core::PublicKey, s: beacon_net::PeerStatus) -> Self {
        Self {
            id: peer.to_string(),
            availability: presence::availability_name(s.availability),
            game_since_ms: s.game.as_ref().map_or(0, |g| g.since_ms),
            game: s.game.map(|g| g.name),
        }
    }
}

#[derive(Serialize, Clone)]
struct StatusChangeDto {
    server_id: String,
    id: String,
    /// `None` once they went offline.
    status: Option<StatusDto>,
}

/// Everyone in a server whose status we know (so who is online).
#[tauri::command]
fn statuses(node: State<'_, Node>, server_id: String) -> CmdResult<Vec<StatusDto>> {
    Ok(node
        .statuses(self::server_id(&server_id)?)
        .into_iter()
        .map(|(peer, s)| StatusDto::new(peer, s))
        .collect())
}

/// Forwards node events to the UI.
fn forward_events(app: tauri::AppHandle, node: Node) {
    use tauri::Manager as _;
    let mut rx = node.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            let event = match rx.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!("UI missed {n} events, asking it to reload");
                    let _ = app.emit("chat:reload", ());
                    continue;
                }
                Err(_) => return,
            };
            let sent = match event {
                Event::Message(m) => {
                    let activity = app.state::<activity::Activity>();
                    activity.on_message(&app, &node, &m);
                    if node.is_dm(m.server) && m.author != node.id() {
                        activity.on_direct_message(&app, &m, &m.server.to_string());
                    }
                    app.emit("chat:message", MessageDto::new(&node, m))
                }
                Event::Call(e) => {
                    if let beacon_net::CallEvent::Presence { server, peers } = &e {
                        app.state::<activity::Activity>()
                            .on_call_presence(&app, &node, *server, peers);
                    }
                    call::emit_event(&app, &app.state::<call::CallApp>(), e)
                }
                Event::Friends => app.emit("friends:changed", ()),
                Event::FriendRequest { peer, name } => {
                    let id = peer.to_string();
                    app.state::<activity::Activity>()
                        .on_friend_request(&app, &name, &id);
                    app.emit(
                        "friends:request",
                        FriendRequestDto {
                            id,
                            name: beacon_core::display_safe(&name, beacon_core::MAX_NAME_CHARS),
                            at_ms: beacon_core::now_ms(),
                        },
                    )
                }
                Event::DmDelivered { dm } => match node.dm(dm) {
                    Ok(Some(d)) => app.emit("dm:delivered", DmDto::new(&node, d)),
                    _ => Ok(()),
                },
                Event::MessageChanged(m) => {
                    app.emit("chat:update", MessageDto::from_feed(&node, m))
                }
                Event::Mention { message, reason } => app.emit(
                    "chat:mention",
                    chat::MentionDto {
                        message: MessageDto::new(&node, message),
                        reason: chat::reason(reason),
                    },
                ),
                Event::Status {
                    server,
                    peer,
                    status,
                } => app.emit(
                    "presence:changed",
                    StatusChangeDto {
                        server_id: server.to_string(),
                        id: peer.to_string(),
                        status: status.map(|s| StatusDto::new(peer, s)),
                    },
                ),
                Event::MediaProgress(p) => app.emit("media:progress", media::ProgressDto::from(p)),
                Event::Members { server } => app.emit(
                    "server:members",
                    PeersDto {
                        server_id: server.to_string(),
                        online: node.online_peers(server),
                    },
                ),
                Event::Removed {
                    server,
                    name,
                    banned,
                } => {
                    app.state::<activity::Activity>()
                        .forget(&app, &server.to_string());
                    app.emit(
                        "server:removed",
                        RemovedDto {
                            server_id: server.to_string(),
                            name: beacon_core::display_safe(
                                &name,
                                beacon_net::MAX_SERVER_NAME_CHARS,
                            ),
                            banned,
                        },
                    )
                }
                Event::ServerDeleted { server, name } => {
                    app.state::<activity::Activity>()
                        .forget(&app, &server.to_string());
                    app.emit(
                        "server:deleted",
                        DeletedDto {
                            server_id: server.to_string(),
                            name: beacon_core::display_safe(
                                &name,
                                beacon_net::MAX_SERVER_NAME_CHARS,
                            ),
                        },
                    )
                }
                Event::Avatar { peer, photo } => app.emit(
                    "profile:photo",
                    AvatarDto {
                        id: peer.to_string(),
                        hash: photo.map(|h| h.to_string()),
                    },
                ),
                Event::Peers { server, online } => app.emit(
                    "chat:peers",
                    PeersDto {
                        server_id: server.to_string(),
                        online,
                    },
                ),
            };
            if let Err(e) = sent {
                tracing::warn!("could not emit event: {e}");
            }
        }
    });
}

/// True for Beacon's own pages (and the dev server in `cargo tauri dev`).
/// Everything else is refused: chat content must never be able to move the
/// window, which can call Beacon's commands, to another site.
pub(crate) fn is_app_url(url: &tauri::Url) -> bool {
    let ok = match url.scheme() {
        "tauri" => url.host_str() == Some("localhost"),
        "http" | "https" => {
            url.host_str() == Some("tauri.localhost")
                || (cfg!(dev) && matches!(url.host_str(), Some("localhost" | "127.0.0.1")))
        }
        "about" => url.as_str() == "about:blank",
        _ => false,
    };
    if !ok {
        tracing::warn!(%url, "blocked navigation away from Beacon");
    }
    ok
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let log_file = logs::LogFile::default();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,beacon=info".into()),
        )
        .with_ansi(false)
        .with_writer(log_file.clone())
        .init();
    // A release build has no console: without this a panic leaves no trace.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        default_hook(info);
    }));

    let mut builder = tauri::Builder::default();
    // First, so a second launch hands over before doing anything else. A
    // copy run with its own BEACON_DB (for testing) is let through.
    if std::env::var_os("BEACON_DB").is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            tray::show(app);
        }));
    }
    builder
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .register_asynchronous_uri_scheme_protocol(media::SCHEME, media::protocol)
        .setup(move |app| {
            // The window is made here rather than from the config alone, to
            // lock it down: it never leaves Beacon's own pages and never
            // opens other windows. Links open in the default browser.
            let config = app
                .config()
                .app
                .windows
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("no window in the config"))?;
            tauri::WebviewWindowBuilder::from_config(app.handle(), &config)?
                .on_navigation(is_app_url)
                .on_new_window(|url, _| {
                    tracing::warn!(%url, "blocked a new window");
                    tauri::webview::NewWindowResponse::Deny
                })
                .build()?;
            let dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&dir)?;
            match log_file.open(&dir) {
                Ok(path) => tracing::info!(
                    version = env!("CARGO_PKG_VERSION"),
                    log = %path.display(),
                    "Beacon starting"
                ),
                Err(e) => tracing::warn!("no log file: {e}"),
            }
            // BEACON_DB lets you run two copies side by side for testing.
            let db = std::env::var_os("BEACON_DB")
                .map(Into::into)
                .unwrap_or_else(|| dir.join("beacon.db"));
            let mode = if std::env::var_os("BEACON_LOCAL_ONLY").is_some() {
                NetMode::LocalOnly
            } else if let Ok(urls) = std::env::var("BEACON_RELAY_URL") {
                // Comma-separated relay URLs, e.g. a self-hosted iroh-relay.
                let urls = urls
                    .split(',')
                    .filter(|u| !u.trim().is_empty())
                    .map(|u| u.trim().parse())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| anyhow::anyhow!("bad BEACON_RELAY_URL: {e}"))?;
                NetMode::CustomRelays(urls)
            } else {
                NetMode::Internet
            };
            let node = tauri::async_runtime::block_on(Node::spawn(db, mode))?;
            app.manage(call::CallApp::default());
            app.manage(overlay::Overlay::default());
            app.manage(activity::Activity::load(&node));
            app.manage(presence::Presence::default());
            forward_events(app.handle().clone(), node.clone());
            presence::spawn(app.handle().clone(), node.clone());
            app.manage(node);
            updater::spawn(app.handle().clone());
            ptt::spawn(app.handle().clone());
            // Without a tray (e.g. a Linux desktop with none), closing the
            // window quits as before.
            if let Err(e) = tray::setup(app.handle()) {
                tracing::warn!("no tray icon: {e}");
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps Beacon, and any call, running in the
            // tray. Quit is in the tray menu.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event
                && window.label() == "main"
                && tray::close_to_tray(window.app_handle())
            {
                api.prevent_close();
                tray::hide(window.app_handle());
            }
        })
        .invoke_handler(tauri::generate_handler![
            app_version,
            updater::update_ready,
            updater::check_for_update,
            updater::install_update,
            whoami,
            set_name,
            set_avatar,
            clear_avatar,
            avatars,
            list_servers,
            create_server,
            join_server,
            invite,
            leave_server,
            delete_server,
            can_delete_server,
            server_info,
            moderate,
            messages,
            send_message,
            list_dms,
            open_dm,
            close_dm,
            allow_dm,
            decline_dm,
            list_friends,
            friend_code,
            add_friend_code,
            add_friend,
            remove_friend,
            friend_requests,
            accept_friend,
            decline_friend,
            chat::edit_message,
            chat::react,
            chat::set_pinned,
            chat::pinned_messages,
            chat::search_messages,
            statuses,
            activity::activity,
            activity::set_prefs,
            activity::set_viewing,
            activity::mark_read,
            media::add_media,
            media::fetch_media,
            media::has_media,
            media::link_preview,
            media::open_link,
            call::call_media,
            call::join_call,
            call::leave_call,
            call::current_call,
            call::call_presence,
            call::set_muted,
            call::set_deafened,
            call::set_noise_suppression,
            call::set_screen_volume,
            call::screen_audio_supported,
            call::set_screen_audio,
            call::set_echo_cancellation,
            call::set_peer_volume,
            call::audio_devices,
            call::set_audio_devices,
            call::start_video,
            call::stop_video,
            call::video_frame,
            call::set_low_rendition,
            call::set_upload_limit,
            call::set_video_size,
            call::watch,
            call::request_keyframe,
            call::ui_log,
            ptt::set_push_to_talk,
            overlay::set_overlay,
            overlay::overlay_update,
            overlay::overlay_state,
            ptt::ptt_local_key,
            identity::backup_identity,
            identity::reveal_backup,
            identity::inspect_backup,
            identity::restore_identity,
            identity::link_code,
            identity::link_device,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Beacon")
        .run(|app, event| {
            // The overlay alone mustn't keep Beacon running once the main
            // window closes.
            if let tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::Destroyed,
                ..
            } = &event
                && label == "main"
            {
                overlay::close(app);
            }
            // macOS: clicking the Dock icon brings a hidden window back.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                tray::show(app);
            }
            if let tauri::RunEvent::Exit = event {
                app.state::<call::CallApp>().inner().leave();
                let node = app.state::<Node>().inner().clone();
                app.state::<activity::Activity>().save(&node);
                tauri::async_runtime::block_on(async move {
                    let _ = node.shutdown().await;
                });
            }
        });
}
