//! A server's photo in its feed: signed [`ServerPhoto`] records, of which
//! the newest one by someone who may moderate the server counts.

use beacon_core::ServerPhoto;
use loro::{ExportMode, LoroValue};

use crate::{Result, ServerId, Store};

/// Map of signed [`ServerPhoto`]s, by [`ServerPhoto::key`]. Versions from
/// before it sync it along untouched.
const PHOTOS: &str = "photo";

impl Store {
    /// Sets or removes a server's photo, if the signer may moderate the
    /// server. Returns the CRDT update to broadcast to the other peers.
    pub fn set_server_photo(&mut self, record: &ServerPhoto) -> Result<Vec<u8>> {
        record.verify()?;
        if !self.is_moderator(record.server, &record.by)? {
            return Err(beacon_core::Error::BadSignature.into());
        }
        self.insert_photo_record(record.server, &record.key(), record.to_bytes())
    }

    /// The record that decides a server's photo: the newest one signed by
    /// someone who may moderate it. `None` when nobody set one.
    pub fn server_photo(&mut self, server: ServerId) -> Result<Option<ServerPhoto>> {
        let mut records = self.photo_records(server)?;
        records.sort_by(|a, b| match (b.supersedes(a), a.supersedes(b)) {
            (true, _) => std::cmp::Ordering::Greater,
            (_, true) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Equal,
        });
        for record in records {
            if self.is_moderator(server, &record.by)? {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    /// Every validly signed photo record in the feed. Anyone can write to
    /// the doc: keep only records for this server, under their own key.
    fn photo_records(&mut self, server: ServerId) -> Result<Vec<ServerPhoto>> {
        let feed = self.feed(server)?;
        let LoroValue::Map(map) = feed.doc.get_map(PHOTOS).get_value() else {
            return Ok(Vec::new());
        };
        Ok(map
            .iter()
            .filter_map(|(key, value)| {
                let LoroValue::Binary(bytes) = value else {
                    return None;
                };
                let record = ServerPhoto::from_bytes(bytes).ok()?;
                (record.server == server && record.key() == *key).then_some(record)
            })
            .collect())
    }

    fn insert_photo_record(
        &mut self,
        server: ServerId,
        key: &str,
        bytes: Vec<u8>,
    ) -> Result<Vec<u8>> {
        let feed = self.feed(server)?;
        let before = feed.doc.oplog_vv();
        feed.doc.get_map(PHOTOS).insert(key, bytes)?;
        feed.doc.commit();
        let update = feed.doc.export(ExportMode::updates(&before))?;
        self.persist(server)?;
        Ok(update)
    }
}

#[cfg(test)]
mod tests {
    use beacon_core::{AvatarRef, BlobHash, SecretKey, Server};

    use super::*;

    fn setup() -> (Store, Server, SecretKey) {
        let mut store = Store::open_in_memory().unwrap();
        let owner = SecretKey::generate();
        let server = Server::create(owner.public(), "lan party");
        store.add_server(&server).unwrap();
        (store, server, owner)
    }

    fn record(key: &SecretKey, server: ServerId, n: u8, at: u64) -> ServerPhoto {
        let photo = (n > 0).then_some(AvatarRef {
            hash: BlobHash([n; 32]),
            size: 1000,
        });
        ServerPhoto::new(key, server, photo, at).unwrap()
    }

    #[test]
    fn the_owners_photo_syncs_to_another_peer() {
        let (mut a, server, owner) = setup();
        let mut b = Store::open_in_memory().unwrap();
        b.add_server(&server).unwrap();
        assert_eq!(b.server_photo(server.id).unwrap(), None);
        let p = record(&owner, server.id, 1, 1);
        let update = a.set_server_photo(&p).unwrap();
        b.import(server.id, &update).unwrap();
        assert_eq!(b.server_photo(server.id).unwrap(), Some(p));
    }

    #[test]
    fn the_newest_photo_wins_and_removing_it_counts() {
        let (mut store, server, owner) = setup();
        let second = record(&owner, server.id, 2, 20);
        store.set_server_photo(&second).unwrap();
        store
            .set_server_photo(&record(&owner, server.id, 1, 10))
            .unwrap();
        assert_eq!(store.server_photo(server.id).unwrap(), Some(second));
        let removed = record(&owner, server.id, 0, 30);
        store.set_server_photo(&removed).unwrap();
        let now = store.server_photo(server.id).unwrap().unwrap();
        assert_eq!(now.photo, None);
    }

    #[test]
    fn only_the_owner_can_set_the_photo() {
        let (mut store, server, owner) = setup();
        let mallory = SecretKey::generate();
        let theirs = record(&mallory, server.id, 9, 50);
        assert!(store.set_server_photo(&theirs).is_err());
        let mine = record(&owner, server.id, 1, 10);
        store.set_server_photo(&mine).unwrap();

        // Written straight into the doc, newer than the owner's: ignored.
        store
            .insert_photo_record(server.id, &theirs.key(), theirs.to_bytes())
            .unwrap();
        // So are the owner's records under the wrong key or server.
        let moved = record(&owner, server.id, 7, 60);
        store
            .insert_photo_record(server.id, "not-its-key", moved.to_bytes())
            .unwrap();
        let elsewhere = record(&owner, ServerId([9; 32]), 8, 70);
        store
            .insert_photo_record(server.id, &elsewhere.key(), elsewhere.to_bytes())
            .unwrap();
        assert_eq!(store.server_photo(server.id).unwrap(), Some(mine));
    }
}
