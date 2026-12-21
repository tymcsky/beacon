//! What all of an account's devices share: which servers it is in, its
//! name, its settings, and how far it has read.
//!
//! Each fact is an entry: a key, a value and when it was set. Two devices
//! agree by swapping entries and keeping the newer of each, so any device
//! can change anything while the others are off. Entries go only to the
//! account's own devices, never to friends.
//!
//! The store doesn't know what the entries mean, so an older version keeps
//! and passes on the ones a newer version added.

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{Result, Store};

/// Longest key and value kept, so a damaged device can't fill the others.
const MAX_KEY: usize = 256;
const MAX_VALUE: usize = 16 * 1024;
/// Most entries kept.
const MAX_ENTRIES: usize = 20_000;
/// When entries made from what a device had before entries existed were set:
/// before anything set since. The account's first device wins over others.
const SEEDED_BY_FIRST_DEVICE: u64 = 2;
const SEEDED_BY_LINKED_DEVICE: u64 = 1;
/// Settings that moved here from the per-device ones.
const MOVED_SETTINGS: &str = "dm.";

/// One fact the account's devices share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountEntry {
    pub key: String,
    pub value: Vec<u8>,
    /// When it was set. The newest value of a key wins.
    pub at_ms: u64,
}

impl AccountEntry {
    /// Whether this one replaces `old`. The same everywhere, whichever
    /// arrives first.
    fn beats(&self, old: &Self) -> bool {
        (self.at_ms, &self.value) > (old.at_ms, &old.value)
    }

    fn fits(&self) -> bool {
        self.key.len() <= MAX_KEY && self.value.len() <= MAX_VALUE
    }
}

/// Makes the table, and moves over settings that used to stay on one
/// device.
pub(crate) fn init(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS account_entries (
             key    TEXT PRIMARY KEY,
             value  BLOB NOT NULL,
             at_ms  INTEGER NOT NULL
         );",
    )?;
    let old = format!("setting.{MOVED_SETTINGS}");
    conn.execute(
        "INSERT OR IGNORE INTO account_entries (key, value, at_ms)
         SELECT substr(key, length('setting.') + 1), value, ?2 FROM kv
         WHERE substr(key, 1, length(?1)) = ?1",
        params![old, SEEDED_BY_LINKED_DEVICE as i64],
    )?;
    conn.execute(
        "DELETE FROM kv WHERE substr(key, 1, length(?1)) = ?1",
        [&old],
    )?;
    Ok(())
}

fn entry(r: &rusqlite::Row<'_>) -> rusqlite::Result<AccountEntry> {
    Ok(AccountEntry {
        key: r.get(0)?,
        value: r.get(1)?,
        at_ms: r.get::<_, i64>(2)?.max(0) as u64,
    })
}

impl Store {
    /// The entry of `key`, if set.
    pub fn account_entry(&self, key: &str) -> Result<Option<AccountEntry>> {
        Ok(self
            .conn
            .query_row(
                "SELECT key, value, at_ms FROM account_entries WHERE key = ?1",
                [key],
                entry,
            )
            .optional()?)
    }

    /// Every entry, for another device of the account.
    pub fn account_entries(&self) -> Result<Vec<AccountEntry>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, value, at_ms FROM account_entries ORDER BY key")?;
        let rows = stmt.query_map([], entry)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Sets an entry on this device, now.
    pub fn set_account_entry(&self, key: &str, value: &[u8]) -> Result<()> {
        // Newer than the last one even if the clock went back.
        let last = self.account_entry(key)?.map_or(0, |e| e.at_ms + 1);
        self.save_account_entry(&AccountEntry {
            key: key.into(),
            value: value.into(),
            at_ms: beacon_core::now_ms().max(last),
        })
    }

    /// Sets an entry from what this device had before entries existed,
    /// unless it has one. Anything set since wins over it.
    pub fn seed_account_entry(&self, key: &str, value: &[u8]) -> Result<()> {
        if self.account_entry(key)?.is_some() {
            return Ok(());
        }
        let first = self.device_key()?.public() == self.secret_key()?.public();
        self.save_account_entry(&AccountEntry {
            key: key.into(),
            value: value.into(),
            at_ms: if first {
                SEEDED_BY_FIRST_DEVICE
            } else {
                SEEDED_BY_LINKED_DEVICE
            },
        })
    }

    /// Keeps each entry that is newer than ours, and returns those.
    pub fn merge_account_entries(&self, entries: Vec<AccountEntry>) -> Result<Vec<AccountEntry>> {
        let mut known = self.account_entries()?.len();
        let mut taken = Vec::new();
        for e in entries.into_iter().filter(AccountEntry::fits) {
            match self.account_entry(&e.key)? {
                Some(old) if !e.beats(&old) => continue,
                Some(_) => {}
                None if known >= MAX_ENTRIES => continue,
                None => known += 1,
            }
            self.save_account_entry(&e)?;
            taken.push(e);
        }
        Ok(taken)
    }

    /// Forgets every entry, when this device becomes another account.
    pub(crate) fn clear_account_entries(&self) -> Result<()> {
        self.conn.execute("DELETE FROM account_entries", [])?;
        Ok(())
    }

    fn save_account_entry(&self, e: &AccountEntry) -> Result<()> {
        self.conn.execute(
            "INSERT INTO account_entries (key, value, at_ms) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, at_ms = excluded.at_ms",
            params![e.key, e.value, i64::try_from(e.at_ms).unwrap_or(i64::MAX)],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(key: &str, value: &str, at_ms: u64) -> AccountEntry {
        AccountEntry {
            key: key.into(),
            value: value.into(),
            at_ms,
        }
    }

    #[test]
    fn devices_agree_whatever_order_entries_arrive_in() {
        let entries = [
            at("name", "ann", 5),
            at("name", "anne", 9),
            at("name", "an", 9),
        ];
        let mut seen = Vec::new();
        for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
            let store = Store::open_in_memory().unwrap();
            for i in order {
                store
                    .merge_account_entries(vec![entries[i].clone()])
                    .unwrap();
            }
            seen.push(store.account_entries().unwrap());
        }
        assert_eq!(seen[0], vec![entries[1].clone()]);
        assert!(seen.iter().all(|s| *s == seen[0]));
    }

    #[test]
    fn merging_returns_only_what_changed() {
        let store = Store::open_in_memory().unwrap();
        store.set_account_entry("a", b"1").unwrap();
        let mine = store.account_entry("a").unwrap().unwrap();
        let new = at("b", "2", 1);
        let taken = store
            .merge_account_entries(vec![mine, at("a", "0", 1), new.clone()])
            .unwrap();
        assert_eq!(taken, vec![new]);
        assert_eq!(store.account_entry("a").unwrap().unwrap().value, b"1");
    }

    #[test]
    fn setting_wins_over_a_clock_that_ran_ahead_and_over_seeds() {
        let store = Store::open_in_memory().unwrap();
        store.seed_account_entry("name", b"old").unwrap();
        store.set_account_entry("name", b"new").unwrap();
        store.seed_account_entry("name", b"old").unwrap();
        assert_eq!(store.account_entry("name").unwrap().unwrap().value, b"new");

        let ahead = beacon_core::now_ms() + 1_000_000;
        store
            .merge_account_entries(vec![at("name", "future", ahead)])
            .unwrap();
        store.set_account_entry("name", b"mine").unwrap();
        let now = store.account_entry("name").unwrap().unwrap();
        assert_eq!((now.value.as_slice(), now.at_ms), (&b"mine"[..], ahead + 1));
    }

    #[test]
    fn oversized_entries_are_dropped() {
        let store = Store::open_in_memory().unwrap();
        let taken = store
            .merge_account_entries(vec![
                at(&"k".repeat(MAX_KEY + 1), "", 1),
                at("v", &"v".repeat(MAX_VALUE + 1), 1),
            ])
            .unwrap();
        assert!(taken.is_empty());
    }

    #[test]
    fn message_choices_from_older_versions_move_over() {
        let store = Store::open_in_memory().unwrap();
        store.set_setting("dm.allowed.someone", b"1").unwrap();
        store.set_setting("desktop.prefs", b"{}").unwrap();
        init(&store.conn).unwrap();
        let moved = store.account_entry("dm.allowed.someone").unwrap().unwrap();
        assert_eq!(moved.value, b"1");
        assert_eq!(store.setting("dm.allowed.someone").unwrap(), None);
        assert_eq!(store.account_entries().unwrap().len(), 1);
        assert!(store.setting("desktop.prefs").unwrap().is_some());
    }
}
