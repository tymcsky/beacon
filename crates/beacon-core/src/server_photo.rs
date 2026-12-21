//! A server's photo: the picture shown for it in the sidebar and in its
//! settings, in place of its initials.
//!
//! A [`ServerPhoto`] is a signed record in the server's shared feed naming a
//! small JPEG blob, so it syncs like messages and reaches friends who were
//! offline. Peers accept one only from someone who may moderate the server
//! (its creator); the newest accepted record wins, and one without a photo
//! puts the initials back.

use serde::{Deserialize, Serialize};

use crate::{AvatarRef, Error, MAX_AVATAR_BYTES, PublicKey, SecretKey, ServerId, Signature};

/// A server's photo being set or removed, signed by whoever did it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerPhoto {
    pub server: ServerId,
    /// The photo, or `None` when it was removed.
    pub photo: Option<AvatarRef>,
    pub by: PublicKey,
    pub set_at_ms: u64,
    signature: Signature,
}

impl ServerPhoto {
    /// Builds and signs a record setting (or, with `None`, removing)
    /// `server`'s photo.
    pub fn new(
        key: &SecretKey,
        server: ServerId,
        photo: Option<AvatarRef>,
        set_at_ms: u64,
    ) -> Result<Self, Error> {
        let mut p = Self {
            server,
            photo,
            by: key.public(),
            set_at_ms,
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        p.check()?;
        p.signature = key.sign(&p.signed_bytes());
        Ok(p)
    }

    /// The key this record is stored under in the feed: one per signer and
    /// time, so records are only ever added.
    pub fn key(&self) -> String {
        format!("{}:{}", self.by, self.set_at_ms)
    }

    fn check(&self) -> Result<(), Error> {
        match self.photo {
            Some(a) if a.size == 0 || a.size > MAX_AVATAR_BYTES => {
                Err(Error::BadMedia("server photo is too large"))
            }
            _ => Ok(()),
        }
    }

    /// Checks the signature and the photo's size limit (not whether its
    /// signer may moderate: that depends on the server).
    pub fn verify(&self) -> Result<(), Error> {
        self.check()?;
        self.by
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    /// Encodes the record for the feed.
    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes a record and checks its signature.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let p: Self = postcard::from_bytes(bytes)?;
        p.verify()?;
        Ok(p)
    }

    /// True when this record replaces `other`: newer, or as new and from
    /// the larger key, so every peer picks the same one.
    pub fn supersedes(&self, other: &ServerPhoto) -> bool {
        (self.set_at_ms, self.by.as_bytes()) > (other.set_at_ms, other.by.as_bytes())
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&(
            "beacon-server-photo-v1",
            self.server,
            &self.photo,
            self.by.as_bytes(),
            self.set_at_ms,
        ))
        .expect("postcard encoding to a Vec cannot fail")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BlobHash;

    fn photo(size: u64) -> Option<AvatarRef> {
        Some(AvatarRef {
            hash: BlobHash([3; 32]),
            size,
        })
    }

    #[test]
    fn round_trips_and_rejects_tampering() {
        let key = SecretKey::generate();
        let p = ServerPhoto::new(&key, ServerId([1; 32]), photo(1000), 5).unwrap();
        assert_eq!(ServerPhoto::from_bytes(&p.to_bytes()).unwrap(), p);

        let mut moved = p.clone();
        moved.server = ServerId([2; 32]);
        assert!(ServerPhoto::from_bytes(&moved.to_bytes()).is_err());
        let mut cleared = p.clone();
        cleared.photo = None;
        assert!(ServerPhoto::from_bytes(&cleared.to_bytes()).is_err());
    }

    #[test]
    fn photos_must_fit_the_size_limit() {
        let key = SecretKey::generate();
        let server = ServerId([1; 32]);
        assert!(ServerPhoto::new(&key, server, photo(0), 1).is_err());
        assert!(ServerPhoto::new(&key, server, photo(MAX_AVATAR_BYTES + 1), 1).is_err());
        assert!(ServerPhoto::new(&key, server, None, 1).is_ok());
    }

    #[test]
    fn newer_wins_and_ties_break_the_same_everywhere() {
        let (a, b) = (SecretKey::generate(), SecretKey::generate());
        let server = ServerId([1; 32]);
        let old = ServerPhoto::new(&a, server, photo(10), 1).unwrap();
        let new = ServerPhoto::new(&a, server, None, 2).unwrap();
        assert!(new.supersedes(&old) && !old.supersedes(&new));
        let x = ServerPhoto::new(&a, server, photo(10), 3).unwrap();
        let y = ServerPhoto::new(&b, server, photo(10), 3).unwrap();
        assert!(x.supersedes(&y) != y.supersedes(&x));
    }
}
