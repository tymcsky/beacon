//! The account's devices, and removing one that was lost or sold.
//!
//! Each device names itself in an entry. Removing one is an entry too: the
//! others stop sharing anything with it and tell it as soon as it can be
//! reached, whichever side calls. Beacon on that device then erases
//! itself: its copy of the account key, messages and media go before it
//! next opens.
//!
//! That is a sign-out, not a lock. Every device holds the account key, so
//! someone who copied it off the device first, or runs a changed Beacon,
//! can still act as the account.

use std::path::{Path, PathBuf};

use iroh::endpoint::ConnectionError;

use super::{sync::State, *};

const DEVICE: &str = "device.";
const REMOVED: &str = "removed.";
/// Set on a device that was removed, until it has erased itself.
const SIGNED_OUT: &str = "signed_out";
/// When this device last met another, kept per device.
const SEEN: &str = "device_seen.";
/// Longest device name, in characters.
const MAX_DEVICE_NAME_CHARS: usize = 64;

/// How far a removal got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Removal {
    /// The device hasn't heard yet.
    Waiting,
    /// It heard, and signed out.
    Done,
}

/// One of the account's devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OurDevice {
    pub id: EndpointId,
    /// What it calls itself; empty when it never said.
    pub name: String,
    /// It's the one this runs on.
    pub this: bool,
    /// When this device last met it.
    pub seen_ms: Option<u64>,
    /// It was removed, but hasn't been online since to hear it.
    pub leaving: bool,
}

/// What came of another device's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Taken {
    /// Kept what was new.
    Merged,
    /// It comes from a device we removed, so it doesn't count.
    Ignored,
    /// It says this device was removed.
    SignedOut,
}

fn removal_key(device: &EndpointId) -> String {
    format!("{REMOVED}{device}")
}

/// The entry in `state` that removes `device`.
fn removal_in(state: &State, device: &EndpointId) -> Option<AccountEntry> {
    let key = removal_key(device);
    state.entries.iter().find(|e| e.key == key).cloned()
}

// ---- the list ----

impl Node {
    /// Tells the account's other devices what to call this one.
    pub fn name_device(&self, name: &str) -> Result<()> {
        let name = beacon_core::display_safe(name, MAX_DEVICE_NAME_CHARS);
        let key = format!("{DEVICE}{}", self.endpoint_id());
        if self.device_name(&self.endpoint_id()) == name {
            return Ok(());
        }
        self.set_account_entry(&key, name.as_bytes())
    }

    fn device_name(&self, device: &EndpointId) -> String {
        self.store(|s| s.account_entry(&format!("{DEVICE}{device}")))
            .ok()
            .flatten()
            .and_then(|e| String::from_utf8(e.value).ok())
            .map(|n| beacon_core::display_safe(&n, MAX_DEVICE_NAME_CHARS))
            .unwrap_or_default()
    }

    /// The account's devices, this one first.
    pub fn our_devices(&self) -> Result<Vec<OurDevice>> {
        let me = self.endpoint_id();
        let leaving = self.waiting_removals();
        let mut devices = Vec::new();
        for id in std::iter::once(me)
            .chain(self.endpoints_of(&self.id()))
            .chain(leaving.iter().copied())
        {
            let device = OurDevice {
                id,
                name: self.device_name(&id),
                this: id == me,
                seen_ms: self.device_seen(&id)?,
                leaving: leaving.contains(&id),
            };
            // The account's own key is always tried as an address, but there
            // may be no such device any more, e.g. after restoring a backup.
            let real = id != self.id() || device.seen_ms.is_some() || !device.name.is_empty();
            if device.this || device.leaving || real {
                devices.push(device);
            }
        }
        Ok(devices)
    }

    fn device_seen(&self, device: &EndpointId) -> Result<Option<u64>> {
        let bytes = self.setting(&format!("{SEEN}{device}"))?;
        Ok(bytes.and_then(|b| Some(u64::from_le_bytes(b.try_into().ok()?))))
    }

    pub(super) fn note_device_seen(&self, device: &EndpointId) {
        let now = beacon_core::now_ms().to_le_bytes();
        if let Err(err) = self.set_setting(&format!("{SEEN}{device}"), &now) {
            debug!("could not note when a device was seen: {err:#}");
        }
    }
}

// ---- removing ----

impl Node {
    /// Removes one of the account's other devices. It signs out once it can
    /// be reached; see the module docs for what that does and doesn't do.
    pub fn remove_device(&self, device: EndpointId) -> Result<()> {
        if device == self.endpoint_id() {
            bail!("That's the device you're using. Remove it from another one.");
        }
        if !self.endpoints_of(&self.id()).contains(&device) {
            bail!("That device isn't on your account.");
        }
        self.set_account_entry(&removal_key(&device), &encode(&Removal::Waiting))
    }

    /// Whether `device` was removed from our account.
    pub(crate) fn is_removed(&self, device: &EndpointId) -> bool {
        self.store(|s| s.account_entry(&removal_key(device)))
            .ok()
            .flatten()
            .is_some()
    }

    /// Removed devices that haven't heard about it.
    pub(super) fn waiting_removals(&self) -> Vec<EndpointId> {
        self.store(|s| s.account_entries())
            .unwrap_or_default()
            .iter()
            .filter(|e| decode(&e.value) == Some(Removal::Waiting))
            .filter_map(|e| e.key.strip_prefix(REMOVED)?.parse().ok())
            .collect()
    }

    /// What to tell a device: everything, or only that it was removed.
    pub(super) fn state_for(&self, device: &EndpointId) -> Result<State> {
        match self.store(|s| s.account_entry(&removal_key(device)))? {
            Some(removal) => Ok(State::only(removal)),
            None => self.account_state(),
        }
    }

    /// Whether `state` counts, or tells this device that it was removed. A
    /// device we removed can't remove us.
    pub(super) fn check_removal(&self, from: &EndpointId, state: &State) -> Result<Taken> {
        if self.is_removed(from) {
            return Ok(Taken::Ignored);
        }
        let Some(removal) = removal_in(state, &self.endpoint_id()) else {
            return Ok(Taken::Merged);
        };
        warn!(by = %from.fmt_short(), "this device was removed from the account");
        self.store(|s| s.merge_account_entries(vec![removal]))?;
        self.set_setting(SIGNED_OUT, b"1")?;
        Ok(Taken::SignedOut)
    }

    /// A device we called answered: it repeats its removal if it heeds it.
    pub(super) fn on_removal_answer(&self, device: &EndpointId, answer: &State) {
        if removal_in(answer, device).is_some() {
            self.removal_done(device);
        }
    }

    /// A device that called us, having sent `state`, hung up with `end`
    /// after our answer.
    pub(super) fn on_removal_heard(
        &self,
        device: &EndpointId,
        refused: bool,
        end: &ConnectionError,
    ) {
        let read =
            matches!(end, ConnectionError::ApplicationClosed(c) if c.error_code == 0u32.into());
        if read && !refused {
            self.removal_done(device);
        }
    }

    fn removal_done(&self, device: &EndpointId) {
        if !self.waiting_removals().contains(device) {
            return;
        }
        match self.set_account_entry(&removal_key(device), &encode(&Removal::Done)) {
            Ok(()) => {
                let _ = self.inner.events.send(Event::AccountChanged);
            }
            Err(err) => warn!("could not note that a device signed out: {err:#}"),
        }
    }

    /// Whether `state` removes this device.
    pub(super) fn removes_us(&self, state: &State) -> bool {
        removal_in(state, &self.endpoint_id()).is_some()
    }
}

/// Whether an entry is about the account's devices.
pub(super) fn is_device_entry(key: &str) -> bool {
    key.starts_with(DEVICE) || key.starts_with(REMOVED)
}

/// Whether an entry removes a device.
pub(super) fn is_removal(key: &str) -> bool {
    key.starts_with(REMOVED)
}

// ---- erasing ----

/// Opens the store at `path`, and says which folder beside it holds its
/// media. If this device was removed from its account, everything it had is
/// erased first, and it starts over as a new one.
pub(crate) fn open_store(path: &Path) -> Result<(Store, PathBuf)> {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "beacon".into());
    let media_dir = path.with_file_name(format!("{stem}-media"));
    let store = Store::open(path)?;
    if store.setting(SIGNED_OUT)?.is_none() {
        return Ok((store, media_dir));
    }
    // Files can't be deleted on Windows while they are open.
    drop(store);
    warn!("this device was removed from its account: erasing what it had");
    erase(path, &media_dir)?;
    Ok((Store::open(path)?, media_dir))
}

/// The database goes last: until then, the next start tries again.
fn erase(path: &Path, media_dir: &Path) -> Result<()> {
    gone(std::fs::remove_dir_all(media_dir)).context("erasing media")?;
    for suffix in ["-wal", "-shm", "-journal", ""] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        gone(std::fs::remove_file(PathBuf::from(file))).context("erasing the database")?;
    }
    Ok(())
}

/// Nothing to delete is fine.
fn gone(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}
