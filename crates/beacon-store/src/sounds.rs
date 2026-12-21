//! Soundboard sounds in a server's feed: signed [`Sound`] records, and
//! [`SoundRemoval`]s beside them.

use std::collections::HashMap;

use beacon_core::{MAX_SOUNDS, Sound, SoundId, SoundRemoval};
use loro::{ExportMode, LoroValue};

use crate::{Error, Result, ServerId, Store};

/// Map of signed [`Sound`]s, by [`Sound::key`], and [`SoundRemoval`]s, by
/// [`SoundRemoval::key`]. Versions from before it sync it along untouched.
pub(crate) const SOUNDS: &str = "sounds";

impl Store {
    /// Adds a sound made on this device. Returns the CRDT update to
    /// broadcast to the other peers.
    pub fn add_sound(&mut self, sound: &Sound) -> Result<Vec<u8>> {
        sound.verify()?;
        if self.is_dm(sound.server) {
            return Err(Error::UnknownServer(sound.server));
        }
        if self.sounds(sound.server)?.len() >= MAX_SOUNDS {
            return Err(Error::SoundboardFull);
        }
        self.insert_sound_record(sound.server, &sound.key(), sound.to_bytes())
    }

    /// Takes a sound off the board, if the remover added it or may moderate
    /// the server. Returns the CRDT update to broadcast.
    pub fn remove_sound(&mut self, removal: &SoundRemoval) -> Result<Vec<u8>> {
        removal.verify()?;
        let sound = self
            .sound(removal.server, removal.sound)?
            .ok_or(Error::UnknownSound(removal.sound))?;
        if !self.may_remove(&sound, removal)? {
            return Err(Error::NotSoundOwner);
        }
        self.insert_sound_record(removal.server, &removal.key(), removal.to_bytes())
    }

    /// The sounds on a server's board, oldest first, at most [`MAX_SOUNDS`].
    pub fn sounds(&mut self, server: ServerId) -> Result<Vec<Sound>> {
        let (added, removals) = self.sound_records(server)?;
        let mut kept = Vec::with_capacity(added.len());
        for sound in added.into_values() {
            let removed = match removals.get(&sound.id) {
                Some(r) => self.may_remove(&sound, r)?,
                None => false,
            };
            if !removed {
                kept.push(sound);
            }
        }
        kept.sort_by_key(|s| (s.added_at_ms, s.id));
        kept.truncate(MAX_SOUNDS);
        Ok(kept)
    }

    /// One sound on a server's board.
    pub fn sound(&mut self, server: ServerId, id: SoundId) -> Result<Option<Sound>> {
        Ok(self.sounds(server)?.into_iter().find(|s| s.id == id))
    }

    /// True when `key` may take `sound` off the board.
    pub fn may_remove_sound(
        &mut self,
        sound: &Sound,
        key: &beacon_core::PublicKey,
    ) -> Result<bool> {
        Ok(sound.author == *key || self.is_moderator(sound.server, key)?)
    }

    fn may_remove(&mut self, sound: &Sound, removal: &SoundRemoval) -> Result<bool> {
        if removal.server != sound.server || removal.sound != sound.id {
            return Ok(false);
        }
        self.may_remove_sound(sound, &removal.by)
    }

    /// Every valid sound and removal in the feed, by sound id. Anyone can
    /// write to the doc: keep only records for this server, under their own
    /// key, with a valid signature.
    fn sound_records(
        &mut self,
        server: ServerId,
    ) -> Result<(HashMap<SoundId, Sound>, HashMap<SoundId, SoundRemoval>)> {
        let feed = self.feed(server)?;
        let mut added = HashMap::new();
        let mut removals = HashMap::new();
        let LoroValue::Map(map) = feed.doc.get_map(SOUNDS).get_value() else {
            return Ok((added, removals));
        };
        for (key, value) in map.iter() {
            let LoroValue::Binary(bytes) = value else {
                continue;
            };
            if key.ends_with("/removed") {
                if let Ok(r) = SoundRemoval::from_bytes(bytes)
                    && r.server == server
                    && r.key() == *key
                {
                    removals.insert(r.sound, r);
                }
            } else if let Ok(s) = Sound::from_bytes(bytes)
                && s.server == server
                && s.key() == *key
            {
                added.insert(s.id, s);
            }
        }
        Ok((added, removals))
    }

    fn insert_sound_record(
        &mut self,
        server: ServerId,
        key: &str,
        bytes: Vec<u8>,
    ) -> Result<Vec<u8>> {
        let feed = self.feed(server)?;
        let before = feed.doc.oplog_vv();
        feed.doc.get_map(SOUNDS).insert(key, bytes)?;
        feed.doc.commit();
        let update = feed.doc.export(ExportMode::updates(&before))?;
        self.persist(server)?;
        Ok(update)
    }
}

#[cfg(test)]
mod tests {
    use beacon_core::{BlobHash, NewSound, SecretKey, Server};

    use super::*;

    fn setup() -> (Store, Server, SecretKey) {
        let mut store = Store::open_in_memory().unwrap();
        let owner = SecretKey::generate();
        let server = Server::create(owner.public(), "lan party");
        store.add_server(&server).unwrap();
        (store, server, owner)
    }

    fn sound(key: &SecretKey, server: ServerId, name: &str, at: u64) -> Sound {
        let new = NewSound {
            server,
            name,
            clip: BlobHash([at as u8; 32]),
            size: 1000,
            duration_ms: 800,
            added_at_ms: at,
        };
        Sound::new(key, new).unwrap()
    }

    #[test]
    fn sounds_sync_to_another_peer() {
        let (mut a, server, owner) = setup();
        let mut b = Store::open_in_memory().unwrap();
        b.add_server(&server).unwrap();
        let s = sound(&owner, server.id, "airhorn", 1);
        let update = a.add_sound(&s).unwrap();
        let imported = b.import(server.id, &update).unwrap();
        assert!(imported.sounds_changed);
        assert_eq!(b.sounds(server.id).unwrap(), vec![s]);
    }

    #[test]
    fn only_the_author_or_owner_can_remove_a_sound() {
        let (mut store, server, owner) = setup();
        let alice = SecretKey::generate();
        let mallory = SecretKey::generate();
        let s = sound(&alice, server.id, "boing", 1);
        store.add_sound(&s).unwrap();
        let theirs = SoundRemoval::new(&mallory, server.id, s.id, 2);
        assert!(matches!(
            store.remove_sound(&theirs),
            Err(Error::NotSoundOwner)
        ));
        assert_eq!(store.sounds(server.id).unwrap().len(), 1);

        // A forged removal written straight into the doc is ignored too.
        store
            .insert_sound_record(server.id, &theirs.key(), theirs.to_bytes())
            .unwrap();
        assert_eq!(store.sounds(server.id).unwrap().len(), 1);

        let by_owner = SoundRemoval::new(&owner, server.id, s.id, 3);
        store.remove_sound(&by_owner).unwrap();
        assert!(store.sounds(server.id).unwrap().is_empty());

        let t = sound(&alice, server.id, "ding", 4);
        store.add_sound(&t).unwrap();
        store
            .remove_sound(&SoundRemoval::new(&alice, server.id, t.id, 5))
            .unwrap();
        assert!(store.sounds(server.id).unwrap().is_empty());
    }

    #[test]
    fn records_under_the_wrong_key_or_server_are_ignored() {
        let (mut store, server, owner) = setup();
        let s = sound(&owner, server.id, "airhorn", 1);
        store
            .insert_sound_record(server.id, "not-its-key", s.to_bytes())
            .unwrap();
        let elsewhere = sound(&owner, ServerId([9; 32]), "elsewhere", 2);
        store
            .insert_sound_record(server.id, &elsewhere.key(), elsewhere.to_bytes())
            .unwrap();
        assert!(store.sounds(server.id).unwrap().is_empty());
    }

    #[test]
    fn the_board_holds_at_most_max_sounds() {
        let (mut store, server, owner) = setup();
        for i in 0..MAX_SOUNDS as u64 {
            store
                .add_sound(&sound(&owner, server.id, "s", i + 1))
                .unwrap();
        }
        let extra = sound(&owner, server.id, "one too many", 1000);
        assert!(matches!(
            store.add_sound(&extra),
            Err(Error::SoundboardFull)
        ));
        // Written anyway by a peer: the oldest ones still make the board.
        store
            .insert_sound_record(server.id, &extra.key(), extra.to_bytes())
            .unwrap();
        let board = store.sounds(server.id).unwrap();
        assert_eq!(board.len(), MAX_SOUNDS);
        assert!(!board.contains(&extra));
    }
}
