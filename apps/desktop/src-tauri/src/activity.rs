//! Unread counts, desktop notifications and the taskbar badge, plus the
//! settings for them and for online status.
//!
//! Unread counts are kept here rather than in the UI so they survive
//! restarts and drive the taskbar badge. A message counts as unread when it
//! arrives while you aren't looking at its feed (the window is in the
//! background, or showing something else); it counts as a mention when it
//! names you ("@name", "@everyone", "@here") or is a direct message.
//!
//! Notifications show only while Beacon's window is in the background, and
//! never in Do Not Disturb. Everything in a message comes from a peer, who
//! may be hostile, so notifications are rate limited, show only recent
//! messages (not history that syncs in later), and carry display-safe text.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

use beacon_core::{ChatMessage, PublicKey, ServerId};
use beacon_net::{CallPeer, Node};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_notification::NotificationExt;

use crate::{CmdResult, err};

/// Messages older than this when they arrive are history catching up, not
/// news: they count as unread but don't notify.
const NOTIFY_MAX_AGE_MS: u64 = 10 * 60 * 1000;
/// At most one notification per feed in this long.
const PER_FEED_GAP: Duration = Duration::from_secs(5);
/// At most [`BURST`] notifications in [`BURST_WINDOW`], whoever sends them.
const BURST: usize = 5;
const BURST_WINDOW: Duration = Duration::from_secs(30);
/// Calls already going when Beacon starts are announced in this time; don't
/// mistake them for people joining.
const CALL_STARTUP_GRACE: Duration = Duration::from_secs(60);
/// The same person joining the same call again within this long (e.g. a
/// flaky connection) doesn't notify again.
const CALL_REJOIN_GAP: Duration = Duration::from_secs(5 * 60);
/// Longest notification body, in characters.
const MAX_TOAST_CHARS: usize = 140;

/// How you appear to others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StatusMode {
    /// Online, and idle on its own after a while away.
    #[default]
    Online,
    Idle,
    Dnd,
    Invisible,
}

/// Settings for status and notifications, saved on this device.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub status: StatusMode,
    /// Show friends the game you're playing.
    pub share_game: bool,
    pub notify_mentions: bool,
    /// Every message in every server, not just mentions.
    pub notify_messages: bool,
    pub notify_calls: bool,
    pub notify_dms: bool,
    /// Closing the window hides Beacon to the tray instead of quitting.
    pub close_to_tray: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            status: StatusMode::Online,
            share_game: true,
            notify_mentions: true,
            notify_messages: false,
            notify_calls: true,
            notify_dms: true,
            close_to_tray: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct Unread {
    count: u32,
    mentions: u32,
}

#[derive(Serialize, Clone)]
pub struct UnreadDto {
    id: String,
    count: u32,
    mentions: u32,
}

/// What the UI is showing: a server's (or conversation's) id and whether
/// its chat or call is open.
#[derive(Debug, Default)]
struct Viewing {
    id: Option<String>,
    chat: bool,
}

struct Inner {
    prefs: Prefs,
    viewing: Viewing,
    unread: HashMap<String, Unread>,
    save_pending: bool,
    toasts: VecDeque<Instant>,
    last_toast: HashMap<String, Instant>,
    call: HashMap<ServerId, HashSet<PublicKey>>,
    call_toasts: HashMap<(ServerId, PublicKey), Instant>,
    started: Instant,
    badge: u32,
}

/// Unread counts, notification settings and throttles. Managed by Tauri.
pub struct Activity {
    inner: Mutex<Inner>,
    /// Wakes the status loop when the settings change.
    wake: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

const PREFS_KEY: &str = "desktop.prefs";
const UNREAD_KEY: &str = "desktop.unread";

impl Activity {
    pub fn load(node: &Node) -> Self {
        fn read<T: serde::de::DeserializeOwned + Default>(node: &Node, key: &str) -> T {
            node.setting(key)
                .ok()
                .flatten()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default()
        }
        let prefs = read(node, PREFS_KEY);
        let unread = read(node, UNREAD_KEY);
        Self {
            inner: Mutex::new(Inner {
                prefs,
                viewing: Viewing::default(),
                unread,
                save_pending: false,
                toasts: VecDeque::new(),
                last_toast: HashMap::new(),
                call: HashMap::new(),
                call_toasts: HashMap::new(),
                started: Instant::now(),
                badge: 0,
            }),
            wake: Mutex::new(None),
        }
    }

    pub fn prefs(&self) -> Prefs {
        self.inner.lock().unwrap().prefs.clone()
    }

    pub(crate) fn set_wake(&self, tx: std::sync::mpsc::Sender<()>) {
        *self.wake.lock().unwrap() = Some(tx);
    }

    /// Saves unread counts now.
    pub fn save(&self, node: &Node) {
        let bytes = {
            let mut inner = self.inner.lock().unwrap();
            inner.save_pending = false;
            serde_json::to_vec(&inner.unread)
        };
        if let Ok(bytes) = bytes
            && let Err(e) = node.set_setting(UNREAD_KEY, &bytes)
        {
            tracing::warn!("could not save unread counts: {e:#}");
        }
    }

    /// Saves unread counts a few seconds from now, so a burst of messages
    /// is one write.
    fn save_soon(&self, app: &AppHandle) {
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.save_pending {
                return;
            }
            inner.save_pending = true;
        }
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            app.state::<Activity>().save(&app.state::<Node>());
        });
    }

    fn set_unread(&self, app: &AppHandle, id: &str, f: impl FnOnce(&mut Unread)) {
        let (now, total) = {
            let mut inner = self.inner.lock().unwrap();
            let entry = inner.unread.entry(id.to_string()).or_default();
            f(entry);
            let now = *entry;
            if now.count == 0 && now.mentions == 0 {
                inner.unread.remove(id);
            }
            (now, inner.unread.values().map(|u| u.mentions).sum::<u32>())
        };
        let _ = app.emit(
            "unread:changed",
            UnreadDto {
                id: id.to_string(),
                count: now.count,
                mentions: now.mentions,
            },
        );
        self.set_badge(app, total);
        self.save_soon(app);
    }

    /// Drops the counts of a server we left or that was deleted.
    pub fn forget(&self, app: &AppHandle, id: &str) {
        if self.inner.lock().unwrap().unread.contains_key(id) {
            self.set_unread(app, id, |u| *u = Unread::default());
        }
    }

    /// Shows the number of unread mentions on the taskbar or dock icon.
    fn set_badge(&self, app: &AppHandle, total: u32) {
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.badge == total {
                return;
            }
            inner.badge = total;
        }
        let Some(window) = app.get_webview_window("main") else {
            return;
        };
        #[cfg(windows)]
        let result = window.set_overlay_icon((total > 0).then(badge_icon));
        #[cfg(not(windows))]
        let result = window.set_badge_count((total > 0).then_some(total as i64));
        if let Err(e) = result {
            tracing::debug!("could not set the badge: {e}");
        }
    }

    /// True when you can see `id`'s chat right now.
    fn reading(&self, app: &AppHandle, id: &str) -> bool {
        {
            let inner = self.inner.lock().unwrap();
            if !inner.viewing.chat || inner.viewing.id.as_deref() != Some(id) {
                return false;
            }
        }
        window_in_front(app)
    }

    /// Takes in a new message: counts it as unread unless you are reading
    /// its feed, and notifies when your settings say so.
    pub fn on_message(&self, app: &AppHandle, node: &Node, m: &ChatMessage) {
        if m.author == node.id() {
            return;
        }
        let id = m.server.to_string();
        let server = node
            .servers()
            .ok()
            .and_then(|all| all.into_iter().find(|s| s.id == m.server));
        let me = node.display_name().unwrap_or_default();
        // Not a server: a direct message, which always counts as a mention.
        let mention = server.is_none() || beacon_core::mentions(&m.body, &me);
        if self.reading(app, &id) {
            return;
        }
        self.set_unread(app, &id, |u| {
            u.count = u.count.saturating_add(1);
            if mention {
                u.mentions = u.mentions.saturating_add(1);
            }
        });
        // Direct messages notify through on_direct_message.
        let Some(server) = server else { return };
        let prefs = self.prefs();
        let wanted = prefs.notify_messages || (mention && prefs.notify_mentions);
        if !wanted || prefs.status == StatusMode::Dnd || window_in_front(app) {
            return;
        }
        if beacon_core::now_ms().saturating_sub(m.sent_at_ms) > NOTIFY_MAX_AGE_MS {
            return;
        }
        let author = beacon_core::display_safe(&m.author_name, beacon_core::MAX_NAME_CHARS);
        let place = beacon_core::display_safe(&server.name, beacon_net::MAX_SERVER_NAME_CHARS);
        let title = format!("{author} in {place}");
        self.toast(app, &id, &title, &preview(m), mention);
    }

    /// Notifies of a direct message, unless you are reading that
    /// conversation, notifications for them are off, or you're in Do Not
    /// Disturb. Call it for each incoming direct message (not your own).
    /// Its unread count comes from [`Activity::on_message`].
    pub fn on_direct_message(&self, app: &AppHandle, m: &ChatMessage, conversation_id: &str) {
        let prefs = self.prefs();
        if !prefs.notify_dms || prefs.status == StatusMode::Dnd || window_in_front(app) {
            return;
        }
        if beacon_core::now_ms().saturating_sub(m.sent_at_ms) > NOTIFY_MAX_AGE_MS {
            return;
        }
        let author = beacon_core::display_safe(&m.author_name, beacon_core::MAX_NAME_CHARS);
        self.toast(app, conversation_id, &author, &preview(m), true);
    }

    /// Notifies of a friend request, unless you're in Do Not Disturb. It
    /// also shows in the app, so this only matters while you're away.
    pub fn on_friend_request(&self, app: &AppHandle, name: &str, peer: &str) {
        let prefs = self.prefs();
        if prefs.status == StatusMode::Dnd || window_in_front(app) {
            return;
        }
        let name = beacon_core::display_safe(name, beacon_core::MAX_NAME_CHARS);
        self.toast(
            app,
            &format!("friend:{peer}"),
            "Friend request",
            &format!("{name} wants to be friends"),
            true,
        );
    }

    /// Takes in who is in a server's call, to notify when friends join.
    pub fn on_call_presence(
        &self,
        app: &AppHandle,
        node: &Node,
        server: ServerId,
        peers: &[CallPeer],
    ) {
        let me = node.id();
        let now: HashSet<PublicKey> = peers.iter().map(|p| p.id).filter(|id| *id != me).collect();
        let (joined, was_empty) = {
            let mut inner = self.inner.lock().unwrap();
            let grace = inner.started.elapsed() < CALL_STARTUP_GRACE;
            let before = inner.call.insert(server, now.clone());
            if grace && before.is_none() {
                return;
            }
            let before = before.unwrap_or_default();
            let joined: Vec<PublicKey> = now.difference(&before).copied().collect();
            (joined, before.is_empty())
        };
        if joined.is_empty() {
            return;
        }
        let prefs = self.prefs();
        let in_this_call = node.call().is_some_and(|c| c.server() == server);
        if !prefs.notify_calls
            || prefs.status == StatusMode::Dnd
            || in_this_call
            || window_in_front(app)
        {
            return;
        }
        let fresh: Vec<&CallPeer> = {
            let mut inner = self.inner.lock().unwrap();
            inner
                .call_toasts
                .retain(|_, t| t.elapsed() < CALL_REJOIN_GAP);
            peers
                .iter()
                .filter(|p| joined.contains(&p.id))
                .filter(|p| {
                    inner
                        .call_toasts
                        .insert((server, p.id), Instant::now())
                        .is_none()
                })
                .collect()
        };
        let Some(first) = fresh.first() else { return };
        let Some(info) = node
            .servers()
            .ok()
            .and_then(|all| all.into_iter().find(|s| s.id == server))
        else {
            return;
        };
        let name = beacon_core::display_safe(&first.name, beacon_core::MAX_NAME_CHARS);
        let body = match (fresh.len(), was_empty) {
            (1, true) => format!("{name} started a call"),
            (1, false) => format!("{name} joined the call"),
            (n, _) => format!("{name} and {} more joined the call", n - 1),
        };
        let place = beacon_core::display_safe(&info.name, beacon_net::MAX_SERVER_NAME_CHARS);
        self.toast(app, &format!("call:{server}"), &place, &body, false);
    }

    /// Shows a notification, within the rate limits.
    fn toast(&self, app: &AppHandle, key: &str, title: &str, body: &str, urgent: bool) {
        {
            let mut inner = self.inner.lock().unwrap();
            if inner
                .last_toast
                .get(key)
                .is_some_and(|t| t.elapsed() < PER_FEED_GAP)
            {
                return;
            }
            while inner
                .toasts
                .front()
                .is_some_and(|t| t.elapsed() >= BURST_WINDOW)
            {
                inner.toasts.pop_front();
            }
            if inner.toasts.len() >= BURST {
                return;
            }
            inner.toasts.push_back(Instant::now());
            inner.last_toast.insert(key.to_string(), Instant::now());
            inner.last_toast.retain(|_, t| t.elapsed() < PER_FEED_GAP);
        }
        let result = app
            .notification()
            .builder()
            .title(markup_safe(title))
            .body(markup_safe(body))
            .show();
        if let Err(e) = result {
            tracing::warn!("could not show a notification: {e}");
        }
        if urgent && let Some(window) = app.get_webview_window("main") {
            let _ = window.request_user_attention(Some(tauri::UserAttentionType::Informational));
        }
    }
}

/// True when Beacon's window is in front and not minimized.
fn window_in_front(app: &AppHandle) -> bool {
    app.get_webview_window("main").is_some_and(|w| {
        w.is_visible().unwrap_or(true)
            && w.is_focused().unwrap_or(false)
            && !w.is_minimized().unwrap_or(false)
    })
}

/// A message's text for a notification: display-safe, on one line, cut
/// short.
fn preview(m: &ChatMessage) -> String {
    let body = beacon_core::display_safe(&m.body, MAX_TOAST_CHARS);
    if !body.is_empty() {
        let cut = body.chars().count() >= MAX_TOAST_CHARS;
        return if cut { format!("{body}…") } else { body };
    }
    match m.attachments.len() {
        0 => String::new(),
        1 => "Sent a photo or video".into(),
        n => format!("Sent {n} photos or videos"),
    }
}

/// Linux notification servers may read a little HTML in notifications
/// (links, images), so escape it there. Windows and macOS show plain text.
fn markup_safe(s: &str) -> String {
    if cfg!(target_os = "linux") {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    } else {
        s.to_string()
    }
}

/// A red dot for the Windows taskbar button.
#[cfg(windows)]
fn badge_icon() -> tauri::image::Image<'static> {
    const SIZE: u32 = 32;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    let c = (SIZE as f32 - 1.0) / 2.0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            // Antialiased edge, with a thin white ring so it reads on any
            // taskbar color.
            let alpha = (c + 0.5 - d).clamp(0.0, 1.0);
            let ring = d > c - 2.5;
            let (r, g, b) = if ring { (255, 255, 255) } else { (237, 66, 69) };
            rgba.extend_from_slice(&[r, g, b, (alpha * 255.0) as u8]);
        }
    }
    tauri::image::Image::new_owned(rgba, SIZE, SIZE)
}

// ---- commands ----

#[derive(Serialize, Clone)]
pub struct ActivityDto {
    prefs: Prefs,
    unread: Vec<UnreadDto>,
    me: crate::presence::MeDto,
}

/// Settings, unread counts and our own status, for the UI to start with.
#[tauri::command]
pub fn activity(
    app: AppHandle,
    activity: State<'_, Activity>,
    presence: State<'_, crate::presence::Presence>,
) -> ActivityDto {
    let (prefs, unread, total) = {
        let inner = activity.inner.lock().unwrap();
        let unread = inner
            .unread
            .iter()
            .map(|(id, u)| UnreadDto {
                id: id.clone(),
                count: u.count,
                mentions: u.mentions,
            })
            .collect();
        let total = inner.unread.values().map(|u| u.mentions).sum();
        (inner.prefs.clone(), unread, total)
    };
    // The window exists by now: show the badge saved from last time.
    activity.set_badge(&app, total);
    ActivityDto {
        prefs,
        unread,
        me: presence.me(),
    }
}

#[tauri::command]
pub fn set_prefs(
    node: State<'_, Node>,
    activity: State<'_, Activity>,
    prefs: Prefs,
) -> CmdResult<()> {
    let bytes = serde_json::to_vec(&prefs).map_err(err)?;
    node.set_setting(PREFS_KEY, &bytes).map_err(err)?;
    activity.inner.lock().unwrap().prefs = prefs;
    if let Some(tx) = activity.wake.lock().unwrap().as_ref() {
        let _ = tx.send(());
    }
    Ok(())
}

/// What the UI shows: `id` is a server or conversation, `view` is "chat" or
/// "call".
#[tauri::command]
pub fn set_viewing(
    app: AppHandle,
    activity: State<'_, Activity>,
    id: Option<String>,
    view: String,
) {
    let chat = view == "chat";
    {
        let mut inner = activity.inner.lock().unwrap();
        inner.viewing = Viewing {
            id: id.clone(),
            chat,
        };
    }
    if chat && let Some(id) = id {
        activity.forget(&app, &id);
    }
}

/// Marks a server's or conversation's messages read.
#[tauri::command]
pub fn mark_read(app: AppHandle, activity: State<'_, Activity>, id: String) {
    activity.forget(&app, &id);
}
