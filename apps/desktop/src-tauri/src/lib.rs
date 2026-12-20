//! Beacon desktop app: Tauri v2 shell around the Beacon core crates.
//!
//! The UI talks to a [`beacon_net::Node`] through the commands below, and
//! hears about new messages and peers through the `chat:message` and
//! `chat:peers` events, and about servers their owner deleted through
//! `server:deleted`. Calls are in [`call`], with `call:*` events.
//! Photos, GIFs, videos and link previews are in [`media`]. Profile photos
//! are set with [`set_avatar`] and change with `profile:photo` events.
//! Automatic updates are in [`updater`], with an `update:ready` event.
//! Online status is in [`presence`] (`presence:me`, `presence:changed`),
//! and unread counts and notifications in [`activity`] (`unread:changed`).

mod activity;
mod call;
mod logs;
mod media;
mod presence;
mod updater;

use beacon_core::{ChatMessage, Server, ServerId};
use beacon_net::{DEFAULT_HISTORY, Event, NetMode, Node};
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
    body: String,
    sent_at_ms: u64,
    mine: bool,
    attachments: Vec<media::AttachmentDto>,
    previews: Vec<media::PreviewDto>,
    /// The message names us ("@name", "@everyone" or "@here").
    mentions_me: bool,
}

impl MessageDto {
    fn new(node: &Node, m: ChatMessage) -> Self {
        Self {
            id: m.id.to_string(),
            server_id: m.server.to_string(),
            author_id: m.author.to_string(),
            mine: m.author == node.id(),
            mentions_me: m.author != node.id()
                && beacon_core::mentions(&m.body, &node.display_name().unwrap_or_default()),
            author_name: beacon_core::display_safe(&m.author_name, beacon_core::MAX_NAME_CHARS),
            body: beacon_core::body_safe(&m.body),
            sent_at_ms: m.sent_at_ms,
            attachments: m.attachments.into_iter().map(Into::into).collect(),
            previews: m.previews.into_iter().map(Into::into).collect(),
        }
    }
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
async fn invite(node: State<'_, Node>, server_id: String) -> CmdResult<String> {
    // Wait for a home relay so friends outside our network can reach us.
    node.online().await;
    let ticket = node.ticket(self::server_id(&server_id)?).map_err(err)?;
    Ok(ticket.to_string())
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
    /// False once they left (until they rejoin).
    joined: bool,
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
        .members(id)
        .map_err(err)?
        .into_iter()
        .map(|m| MemberDto {
            id: m.member.to_string(),
            name: beacon_core::display_safe(&m.name, beacon_core::MAX_NAME_CHARS),
            joined: m.joined,
            at_ms: m.at_ms,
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
        .messages(self::server_id(&server_id)?, DEFAULT_HISTORY)
        .map_err(err)?;
    Ok(msgs
        .into_iter()
        .map(|m| MessageDto::new(&node, m))
        .collect())
}

#[tauri::command]
async fn send_message(
    node: State<'_, Node>,
    server_id: String,
    body: String,
    attachments: Option<Vec<media::AttachmentDto>>,
    previews: Option<Vec<String>>,
) -> CmdResult<MessageDto> {
    let attachments = media::attachments(attachments.unwrap_or_default())?;
    let msg = node
        .send_with_media(
            self::server_id(&server_id)?,
            &body,
            attachments,
            &previews.unwrap_or_default(),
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
                    app.state::<activity::Activity>()
                        .on_message(&app, &node, &m);
                    app.emit("chat:message", MessageDto::new(&node, m))
                }
                Event::Call(e) => {
                    if let beacon_net::CallEvent::Presence { server, peers } = &e {
                        app.state::<activity::Activity>()
                            .on_call_presence(&app, &node, *server, peers);
                    }
                    call::emit_event(&app, &app.state::<call::CallApp>(), e)
                }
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
fn is_app_url(url: &tauri::Url) -> bool {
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

    tauri::Builder::default()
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
            app.manage(activity::Activity::load(&node));
            app.manage(presence::Presence::default());
            forward_events(app.handle().clone(), node.clone());
            presence::spawn(app.handle().clone(), node.clone());
            app.manage(node);
            updater::spawn(app.handle().clone());
            Ok(())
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
            messages,
            send_message,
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
            call::set_peer_volume,
            call::audio_devices,
            call::set_audio_devices,
            call::start_video,
            call::stop_video,
            call::video_frame,
            call::watch,
            call::request_keyframe,
            call::ui_log,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Beacon")
        .run(|app, event| {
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
