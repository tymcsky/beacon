//! Keeping settings and unread counts the same on all of the account's
//! devices.

use beacon_core::{ChatMessage, ServerId};
use beacon_net::{DEFAULT_HISTORY, Node};
use tauri::{AppHandle, Emitter};

use super::{Activity, PREFS_KEY, Prefs, Unread};

/// Name of the account's shared copy of [`Prefs`].
const SHARED_PREFS: &str = "prefs";

impl Prefs {
    /// These settings with the account's shared ones, keeping what is only
    /// about this device.
    fn with_shared(&self, shared: Prefs) -> Prefs {
        Prefs {
            close_to_tray: self.close_to_tray,
            ..shared
        }
    }
}

/// The settings to start with: the account's, over this device's. A device
/// that had its own from before they were shared offers them.
pub(super) fn load_prefs(node: &Node, local: Option<Prefs>) -> Prefs {
    if let Some(prefs) = &local
        && let Ok(bytes) = serde_json::to_vec(prefs)
        && let Err(e) = node.seed_account_setting(SHARED_PREFS, &bytes)
    {
        tracing::warn!("could not share settings: {e:#}");
    }
    let local = local.unwrap_or_default();
    match shared_prefs(node) {
        Some(shared) => local.with_shared(shared),
        None => local,
    }
}

fn shared_prefs(node: &Node) -> Option<Prefs> {
    let bytes = node.account_setting(SHARED_PREFS).ok()??;
    serde_json::from_slice(&bytes).ok()
}

/// Saves the settings here and for the account's other devices.
pub(super) fn save_prefs(node: &Node, prefs: &Prefs) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(prefs)?;
    node.set_setting(PREFS_KEY, &bytes)?;
    node.set_account_setting(SHARED_PREFS, &bytes)
}

/// Whether another device of ours already showed this message.
pub(super) fn seen_elsewhere(node: &Node, m: &ChatMessage) -> bool {
    node.read_elsewhere(m.server)
        .is_some_and(|upto| m.sent_at_ms <= upto)
}

impl Activity {
    /// Takes in a setting changed on another device.
    pub fn on_account_setting(&self, app: &AppHandle, node: &Node, key: &str) {
        if key != SHARED_PREFS {
            return;
        }
        let Some(shared) = shared_prefs(node) else {
            return;
        };
        let prefs = {
            let mut inner = self.inner.lock().unwrap();
            inner.prefs = inner.prefs.with_shared(shared);
            inner.prefs.clone()
        };
        self.wake_status();
        if let Err(e) = app.emit("prefs:changed", prefs) {
            tracing::warn!("could not show changed settings: {e}");
        }
    }

    /// Another device read a feed: what it showed isn't unread here either.
    pub fn on_read_elsewhere(&self, app: &AppHandle, node: &Node, feed: ServerId) {
        let id = feed.to_string();
        if !self.inner.lock().unwrap().unread.contains_key(&id) {
            return;
        }
        let Some(upto) = node.read_elsewhere(feed) else {
            return;
        };
        let newer: Vec<_> = node
            .messages(feed, DEFAULT_HISTORY)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.author != node.id() && m.sent_at_ms > upto)
            .collect();
        let me = node.display_name().unwrap_or_default();
        let direct = node.is_dm(feed);
        let mentions = newer
            .iter()
            .filter(|m| direct || beacon_core::mentions(&m.body, &me))
            .count();
        self.set_unread(app, &id, |u| *u = u.at_most(newer.len(), mentions));
    }

    /// Drops the counts of servers and conversations that are gone, e.g.
    /// left on another device.
    pub fn forget_missing(&self, app: &AppHandle, node: &Node) {
        let ids: Vec<String> = self.inner.lock().unwrap().unread.keys().cloned().collect();
        let servers = node.servers().unwrap_or_default();
        for id in ids {
            let Ok(feed) = id.parse::<ServerId>() else {
                continue;
            };
            if !node.is_dm(feed) && !servers.iter().any(|s| s.id == feed) {
                self.forget(app, &id);
            }
        }
    }
}

impl Unread {
    /// These counts, lowered to what is left unread.
    fn at_most(self, count: usize, mentions: usize) -> Self {
        let cap = |have: u32, left: usize| have.min(u32::try_from(left).unwrap_or(u32::MAX));
        Self {
            count: cap(self.count, count),
            mentions: cap(self.mentions, mentions),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::StatusMode;

    #[test]
    fn shared_settings_leave_the_tray_choice_alone() {
        let here = Prefs {
            close_to_tray: false,
            ..Prefs::default()
        };
        let shared = Prefs {
            status: StatusMode::Dnd,
            notify_calls: false,
            close_to_tray: true,
            ..Prefs::default()
        };
        let now = here.with_shared(shared);
        assert_eq!(now.status, StatusMode::Dnd);
        assert!(!now.notify_calls);
        assert!(!now.close_to_tray);
    }

    #[test]
    fn reading_elsewhere_only_lowers_counts() {
        let here = Unread {
            count: 5,
            mentions: 1,
        };
        let left = here.at_most(2, 3);
        assert_eq!((left.count, left.mentions), (2, 1));
    }
}
