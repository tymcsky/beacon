//! Join and leave records in a server's feed.

use std::collections::HashMap;

use beacon_core::{Membership, PublicKey, ServerId};
use loro::{ExportMode, LoroValue};

use crate::{MEMBERS, Result, Store};

impl Store {
    /// Adds a join or leave record written on this device. Returns the CRDT
    /// update to broadcast to the other peers.
    pub fn record_membership(&mut self, record: &Membership) -> Result<Vec<u8>> {
        record.verify()?;
        let feed = self.feed(record.server)?;
        let before = feed.doc.oplog_vv();
        feed.doc
            .get_map(MEMBERS)
            .insert(&record.key(), record.to_bytes())?;
        feed.doc.commit();
        let update = feed.doc.export(ExportMode::updates(&before))?;
        self.persist(record.server)?;
        Ok(update)
    }

    /// Each person's newest valid join or leave record in a server, ordered
    /// by name. People who never wrote one (versions from before records)
    /// aren't listed.
    pub fn members(&mut self, server: ServerId) -> Result<Vec<Membership>> {
        let feed = self.feed(server)?;
        let LoroValue::Map(map) = feed.doc.get_map(MEMBERS).get_value() else {
            return Ok(Vec::new());
        };
        let mut newest: HashMap<PublicKey, Membership> = HashMap::new();
        for (key, value) in map.iter() {
            let LoroValue::Binary(bytes) = value else {
                continue;
            };
            // Anyone can write to the doc: keep only records signed by
            // their member, for this server, under their own key.
            let Ok(record) = Membership::from_bytes(bytes) else {
                continue;
            };
            if record.server != server || record.key() != *key {
                continue;
            }
            match newest.get(&record.member) {
                Some(have) if !record.supersedes(have) => {}
                _ => {
                    newest.insert(record.member, record);
                }
            }
        }
        let mut out: Vec<_> = newest.into_values().collect();
        out.sort_by_key(|m| m.name.to_lowercase());
        Ok(out)
    }
}
