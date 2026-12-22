//! Forwards what the node tells the app about to the UI, as Tauri events.

use beacon_net::{Event, Node};
use serde::Serialize;
use tauri::{Emitter, Manager};

use crate::{MessageDto, PeersDto, StatusDto, activity, call, chat, devices, dms, media, photos};

#[derive(Serialize, Clone)]
struct DeletedDto {
    server_id: String,
    name: String,
}

#[derive(Serialize, Clone)]
struct RemovedDto {
    server_id: String,
    name: String,
    banned: bool,
}

#[derive(Serialize, Clone)]
struct StatusChangeDto {
    server_id: String,
    id: String,
    /// `None` once they went offline.
    status: Option<StatusDto>,
}

/// Forwards node events to the UI.
pub(crate) fn forward(app: tauri::AppHandle, node: Node) {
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
                Event::DmDelivered { dm } => match node.dm(dm) {
                    Ok(Some(d)) => app.emit("dm:delivered", dms::DmDto::new(&node, d)),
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
                Event::Sounds { server } => app.emit("soundboard:changed", server.to_string()),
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
                Event::Avatar { peer, photo } => photos::emit_avatar(&app, peer, photo),
                Event::ServerPhoto { server, photo } => {
                    photos::emit_server_photo(&app, server, photo)
                }
                Event::AccountChanged => {
                    app.state::<activity::Activity>()
                        .forget_missing(&app, &node);
                    app.emit("account:changed", ())
                }
                Event::SignedOut => {
                    devices::sign_out(&app, &node);
                    return;
                }
                Event::ReadElsewhere { feed } => {
                    app.state::<activity::Activity>()
                        .on_read_elsewhere(&app, &node, feed);
                    Ok(())
                }
                Event::AccountSetting { key } => {
                    app.state::<activity::Activity>()
                        .on_account_setting(&app, &node, &key);
                    Ok(())
                }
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
