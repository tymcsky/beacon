//! Shared types for Beacon: servers, members and messages.
//!
//! Chat messages are signed by their author's endpoint key, so any peer can
//! check who wrote a message, whether it arrived live over gossip or later
//! through history sync from a third peer.

use std::{fmt, str::FromStr};

pub use iroh_base::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};

/// Longest message body, in characters, that Beacon will send or accept.
pub const MAX_BODY_CHARS: usize = 4000;
/// Longest display name, in characters.
pub const MAX_NAME_CHARS: usize = 64;

/// Errors from building or checking core types.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("message body is empty")]
    EmptyBody,
    #[error("message body is longer than {MAX_BODY_CHARS} characters")]
    BodyTooLong,
    #[error("display name is longer than {MAX_NAME_CHARS} characters")]
    NameTooLong,
    #[error("invalid signature")]
    BadSignature,
    #[error("invalid id: {0}")]
    BadId(String),
    #[error("decode error: {0}")]
    Decode(#[from] postcard::Error),
}

macro_rules! hex_id {
    ($(#[$m:meta])* $name:ident, $len:literal) => {
        $(#[$m])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        pub struct $name(pub [u8; $len]);

        impl $name {
            /// Returns a new random id.
            pub fn random() -> Self {
                Self(rand::random())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&data_encoding::HEXLOWER.encode(&self.0))
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({self})", stringify!($name))
            }
        }

        impl FromStr for $name {
            type Err = Error;
            fn from_str(s: &str) -> Result<Self, Error> {
                let bytes = data_encoding::HEXLOWER_PERMISSIVE
                    .decode(s.as_bytes())
                    .map_err(|_| Error::BadId(s.to_string()))?;
                let arr = bytes
                    .try_into()
                    .map_err(|_| Error::BadId(s.to_string()))?;
                Ok(Self(arr))
            }
        }
    };
}

hex_id!(
    /// Server identifier. It is also the iroh-gossip topic of the server's
    /// text feed, so anyone who knows it can join: share it only in invites.
    ServerId,
    32
);
hex_id!(
    /// Unique id of one chat message.
    MessageId,
    16
);

/// A Beacon "server": a group of friends with one text feed and one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub id: ServerId,
    pub name: String,
}

/// A single message in a server's text feed, signed by its author.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: MessageId,
    pub server: ServerId,
    /// The author's endpoint id (an ed25519 public key).
    pub author: PublicKey,
    /// The display name the author had when sending.
    pub author_name: String,
    pub body: String,
    pub sent_at_ms: u64,
    signature: Signature,
}

impl ChatMessage {
    /// Builds and signs a new message.
    pub fn new(
        key: &SecretKey,
        server: ServerId,
        author_name: &str,
        body: &str,
        sent_at_ms: u64,
    ) -> Result<Self, Error> {
        let body = body.trim();
        check_body(body)?;
        if author_name.chars().count() > MAX_NAME_CHARS {
            return Err(Error::NameTooLong);
        }
        let mut msg = Self {
            id: MessageId::random(),
            server,
            author: key.public(),
            author_name: author_name.to_string(),
            body: body.to_string(),
            sent_at_ms,
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        msg.signature = key.sign(&msg.signed_bytes());
        Ok(msg)
    }

    /// Checks the signature and the limits on name and body.
    pub fn verify(&self) -> Result<(), Error> {
        check_body(&self.body)?;
        if self.author_name.chars().count() > MAX_NAME_CHARS {
            return Err(Error::NameTooLong);
        }
        self.author
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    /// Encodes the message, signature included.
    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes a message and checks its signature.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let msg: Self = postcard::from_bytes(bytes)?;
        msg.verify()?;
        Ok(msg)
    }

    /// The bytes the signature covers: every field but the signature, with a
    /// domain tag so the signature can't be replayed in another context.
    fn signed_bytes(&self) -> Vec<u8> {
        let fields = (
            "beacon-chat-message-v1",
            &self.id,
            &self.server,
            self.author.as_bytes(),
            &self.author_name,
            &self.body,
            self.sent_at_ms,
        );
        postcard::to_stdvec(&fields).expect("postcard encoding to a Vec cannot fail")
    }
}

fn check_body(body: &str) -> Result<(), Error> {
    if body.trim().is_empty() {
        return Err(Error::EmptyBody);
    }
    if body.chars().count() > MAX_BODY_CHARS {
        return Err(Error::BodyTooLong);
    }
    Ok(())
}

/// Milliseconds since the Unix epoch, for message timestamps.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify_roundtrip() {
        let key = SecretKey::generate();
        let server = ServerId::random();
        let msg = ChatMessage::new(&key, server, "tyler", "  gg  ", 42).unwrap();
        assert_eq!(msg.body, "gg");
        let decoded = ChatMessage::from_bytes(&msg.to_bytes()).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn tampered_message_fails() {
        let key = SecretKey::generate();
        let mut msg = ChatMessage::new(&key, ServerId::random(), "a", "hi", 1).unwrap();
        msg.body = "bye".into();
        assert!(matches!(msg.verify(), Err(Error::BadSignature)));
        let mut msg = ChatMessage::new(&key, ServerId::random(), "a", "hi", 1).unwrap();
        msg.author = SecretKey::generate().public();
        assert!(msg.verify().is_err());
    }

    #[test]
    fn rejects_empty_and_long_bodies() {
        let key = SecretKey::generate();
        let s = ServerId::random();
        assert!(matches!(
            ChatMessage::new(&key, s, "a", "   ", 1),
            Err(Error::EmptyBody)
        ));
        let long = "x".repeat(MAX_BODY_CHARS + 1);
        assert!(matches!(
            ChatMessage::new(&key, s, "a", &long, 1),
            Err(Error::BodyTooLong)
        ));
    }

    #[test]
    fn ids_parse_from_hex() {
        let id = ServerId::random();
        assert_eq!(id.to_string().parse::<ServerId>().unwrap(), id);
        assert!("abc".parse::<ServerId>().is_err());
    }
}
