//! Soundboard sounds: short clips that members add to a server, and that
//! anyone in its call can play for everyone.
//!
//! A [`Sound`] is a signed record in the server's shared feed naming the
//! clip's blob, so the list syncs like messages and reaches friends who were
//! offline. The clip itself travels peer to peer as a blob. A sound's id is
//! derived from its author, server, clip and time, so nobody can sign a
//! different sound under someone else's id. A [`SoundRemoval`] takes a sound
//! off the board; peers accept one from the sound's author or from someone
//! who may moderate the server.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{BlobHash, Error, PublicKey, SecretKey, ServerId, Signature};

/// Largest clip, in bytes. Clips are at most [`MAX_SOUND_MS`] of mono Opus,
/// which is well under this.
pub const MAX_SOUND_BYTES: u64 = 64 * 1024;
/// Longest clip, in milliseconds.
pub const MAX_SOUND_MS: u32 = 5_000;
/// Longest sound name, in characters.
pub const MAX_SOUND_NAME_CHARS: usize = 32;
/// Most sounds on one server's board. Beyond this the oldest ones win, so
/// every peer shows the same board.
pub const MAX_SOUNDS: usize = 48;

hex_id!(
    /// Id of one soundboard sound, derived from what it is (see
    /// [`Sound::new`]).
    SoundId,
    16
);

/// A sound on a server's board, signed by the member who added it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sound {
    pub server: ServerId,
    pub id: SoundId,
    pub author: PublicKey,
    pub name: String,
    /// The clip's blob: mono Opus in Beacon's clip format.
    pub clip: BlobHash,
    pub size: u64,
    pub duration_ms: u32,
    pub added_at_ms: u64,
    signature: Signature,
}

/// What a new sound is: everything but who signs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSound<'a> {
    pub server: ServerId,
    pub name: &'a str,
    pub clip: BlobHash,
    pub size: u64,
    pub duration_ms: u32,
    pub added_at_ms: u64,
}

impl Sound {
    /// Signs a new sound with `key`. Fails if the name, size or length is
    /// out of bounds.
    pub fn new(key: &SecretKey, new: NewSound<'_>) -> Result<Self, Error> {
        let author = key.public();
        let mut s = Self {
            server: new.server,
            id: sound_id(new.server, &author, new.clip, new.added_at_ms),
            author,
            name: new.name.to_string(),
            clip: new.clip,
            size: new.size,
            duration_ms: new.duration_ms,
            added_at_ms: new.added_at_ms,
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        s.check_fields()?;
        s.signature = key.sign(&s.signed_bytes());
        Ok(s)
    }

    /// The key this record is stored under in the feed.
    pub fn key(&self) -> String {
        self.id.to_string()
    }

    /// Checks the fields and the signature.
    pub fn verify(&self) -> Result<(), Error> {
        self.check_fields()?;
        if self.id != sound_id(self.server, &self.author, self.clip, self.added_at_ms) {
            return Err(Error::BadSound("id does not match"));
        }
        self.author
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes a record and checks it.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let s: Self = postcard::from_bytes(bytes)?;
        s.verify()?;
        Ok(s)
    }

    fn check_fields(&self) -> Result<(), Error> {
        let chars = self.name.chars().count();
        if chars == 0 || self.name.trim().is_empty() {
            return Err(Error::BadSound("name is empty"));
        }
        if chars > MAX_SOUND_NAME_CHARS {
            return Err(Error::BadSound("name is too long"));
        }
        if self.size == 0 || self.size > MAX_SOUND_BYTES {
            return Err(Error::BadSound("clip is too large"));
        }
        if self.duration_ms == 0 || self.duration_ms > MAX_SOUND_MS {
            return Err(Error::BadSound("clip is too long"));
        }
        Ok(())
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&(
            "beacon-sound-v1",
            self.server,
            self.id,
            self.author.as_bytes(),
            &self.name,
            self.clip,
            self.size,
            self.duration_ms,
            self.added_at_ms,
        ))
        .expect("postcard encoding to a Vec cannot fail")
    }
}

fn sound_id(server: ServerId, author: &PublicKey, clip: BlobHash, at_ms: u64) -> SoundId {
    let mut h = blake3::Hasher::new_derive_key("beacon sound id v1");
    h.update(&server.0);
    h.update(author.as_bytes());
    h.update(&clip.0);
    h.update(&at_ms.to_le_bytes());
    let mut id = [0u8; 16];
    id.copy_from_slice(&h.finalize().as_bytes()[..16]);
    SoundId(id)
}

/// Takes a sound off a server's board, signed by whoever removed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundRemoval {
    pub server: ServerId,
    pub sound: SoundId,
    pub by: PublicKey,
    pub at_ms: u64,
    signature: Signature,
}

impl SoundRemoval {
    pub fn new(key: &SecretKey, server: ServerId, sound: SoundId, at_ms: u64) -> Self {
        let mut r = Self {
            server,
            sound,
            by: key.public(),
            at_ms,
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        r.signature = key.sign(&r.signed_bytes());
        r
    }

    /// The key this record is stored under in the feed, beside its sound's.
    pub fn key(&self) -> String {
        format!("{}/removed", self.sound)
    }

    /// Checks the signature (not whether its signer may remove the sound:
    /// that depends on the sound and the server).
    pub fn verify(&self) -> Result<(), Error> {
        self.by
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes a record and checks its signature.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let r: Self = postcard::from_bytes(bytes)?;
        r.verify()?;
        Ok(r)
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&(
            "beacon-sound-removal-v1",
            self.server,
            self.sound,
            self.by.as_bytes(),
            self.at_ms,
        ))
        .expect("postcard encoding to a Vec cannot fail")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_sound(name: &str) -> NewSound<'_> {
        NewSound {
            server: ServerId([7; 32]),
            name,
            clip: BlobHash([1; 32]),
            size: 20_000,
            duration_ms: 1_500,
            added_at_ms: 42,
        }
    }

    #[test]
    fn sounds_round_trip_and_verify() {
        let key = SecretKey::generate();
        let s = Sound::new(&key, new_sound("airhorn")).unwrap();
        let back = Sound::from_bytes(&s.to_bytes()).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.author, key.public());
    }

    #[test]
    fn nobody_can_sign_a_sound_under_someone_elses_id() {
        let alice = SecretKey::generate();
        let mallory = SecretKey::generate();
        let real = Sound::new(&alice, new_sound("airhorn")).unwrap();
        let mut forged = Sound::new(&mallory, new_sound("airhorn")).unwrap();
        assert_ne!(forged.id, real.id);
        // Re-signed with alice's id: the id no longer matches the author.
        forged.id = real.id;
        forged.signature = mallory.sign(&forged.signed_bytes());
        assert!(Sound::from_bytes(&forged.to_bytes()).is_err());
    }

    #[test]
    fn out_of_bounds_sounds_are_refused() {
        let key = SecretKey::generate();
        assert!(Sound::new(&key, new_sound("")).is_err());
        assert!(Sound::new(&key, new_sound("   ")).is_err());
        assert!(Sound::new(&key, new_sound(&"x".repeat(MAX_SOUND_NAME_CHARS + 1))).is_err());
        let big = NewSound {
            size: MAX_SOUND_BYTES + 1,
            ..new_sound("big")
        };
        assert!(Sound::new(&key, big).is_err());
        let long = NewSound {
            duration_ms: MAX_SOUND_MS + 1,
            ..new_sound("long")
        };
        assert!(Sound::new(&key, long).is_err());
    }

    #[test]
    fn removals_round_trip_and_reject_tampering() {
        let key = SecretKey::generate();
        let r = SoundRemoval::new(&key, ServerId([7; 32]), SoundId([3; 16]), 9);
        assert_eq!(SoundRemoval::from_bytes(&r.to_bytes()).unwrap(), r);
        let mut tampered = r.clone();
        tampered.sound = SoundId([4; 16]);
        assert!(SoundRemoval::from_bytes(&tampered.to_bytes()).is_err());
    }
}
