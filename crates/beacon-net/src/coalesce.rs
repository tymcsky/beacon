//! Background work that runs at most once at a time per key.
//!
//! Syncs are asked for far more often than they need to run: every gossip
//! neighbor, update and timer can ask for one with the same peer. Running
//! each would open a connection apiece and send the same history over and
//! over. Instead, asking while one runs makes it run once more afterwards,
//! so whatever changed meanwhile is still picked up.

use std::{collections::HashMap, hash::Hash, sync::Mutex};

/// Keys with work running, and whether to run it again after.
pub(crate) struct Coalesce<K>(Mutex<HashMap<K, bool>>);

impl<K> Default for Coalesce<K> {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}

impl<K: Eq + Hash> Coalesce<K> {
    /// Asks for the work of `key`. True when the caller should start it;
    /// false when it is already running, which then runs it once more.
    pub(crate) fn start(&self, key: K) -> bool {
        let mut running = self.0.lock().unwrap();
        match running.get_mut(&key) {
            Some(again) => {
                *again = true;
                false
            }
            None => {
                running.insert(key, false);
                true
            }
        }
    }

    /// The work of `key` finished one run. True when it was asked for
    /// meanwhile and should run again; otherwise it is no longer running.
    pub(crate) fn finished(&self, key: &K) -> bool {
        let mut running = self.0.lock().unwrap();
        match running.get_mut(key) {
            Some(again) if *again => {
                *again = false;
                true
            }
            _ => {
                running.remove(key);
                false
            }
        }
    }

    /// True when nothing is running.
    #[cfg(test)]
    pub(crate) fn idle(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_while_running_make_one_more_run() {
        let work = Coalesce::default();
        assert!(work.start("bob"));
        // Many asks while it runs, and one for someone else.
        assert!(!work.start("bob"));
        assert!(!work.start("bob"));
        assert!(work.start("carol"));
        // Exactly one more run, then it's done.
        assert!(work.finished(&"bob"));
        assert!(!work.finished(&"bob"));
        assert!(work.start("bob"));
        assert!(!work.finished(&"bob"));
        assert!(!work.finished(&"carol"));
    }
}
