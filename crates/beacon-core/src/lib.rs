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
/// Most attachments one message can carry.
pub const MAX_ATTACHMENTS: usize = 10;
/// Most link previews one message can carry.
pub const MAX_PREVIEWS: usize = 3;
/// Largest attachment, in bytes. Media travels peer to peer, so keep it to
/// what a friend can fetch in reasonable time.
pub const MAX_ATTACHMENT_BYTES: u64 = 100 * 1024 * 1024;
/// Largest profile photo, in bytes, that peers fetch. Photos are re-encoded
/// as a small square JPEG before they are shared, so real ones are far
/// smaller.
pub const MAX_AVATAR_BYTES: u64 = 256 * 1024;
/// Longest file name, MIME type, URL or preview text field, in characters.
const MAX_FIELD_CHARS: usize = 2048;

/// Errors from building or checking core types.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("message body is empty")]
    EmptyBody,
    #[error("message body is longer than {MAX_BODY_CHARS} characters")]
    BodyTooLong,
    #[error("display name is longer than {MAX_NAME_CHARS} characters")]
    NameTooLong,
    #[error("too many attachments or previews")]
    TooMuchMedia,
    #[error("attachment or preview is invalid: {0}")]
    BadMedia(&'static str),
    #[error("invalid signature")]
    BadSignature,
    #[error("sound is invalid: {0}")]
    BadSound(&'static str),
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
hex_id!(
    /// BLAKE3 hash of a blob of media (an iroh-blobs hash). Media bytes
    /// never travel in messages: a message names them by hash and peers
    /// fetch them from each other, verified against the hash.
    BlobHash,
    32
);

mod sound;
pub use sound::{
    MAX_SOUND_BYTES, MAX_SOUND_MS, MAX_SOUND_NAME_CHARS, MAX_SOUNDS, NewSound, Sound, SoundId,
    SoundRemoval,
};
mod server_photo;
pub use server_photo::ServerPhoto;

/// A small preview image of an attachment, made by the sender, so peers can
/// show the feed without fetching full-size photos and videos.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thumbnail {
    pub hash: BlobHash,
    pub size: u64,
    pub mime: String,
    pub width: u32,
    pub height: u32,
}

/// A photo, GIF or video attached to a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub hash: BlobHash,
    pub size: u64,
    pub name: String,
    pub mime: String,
    /// Pixel size, so the feed can lay it out before it loads. 0 if unknown.
    pub width: u32,
    pub height: u32,
    /// Length of a video, in milliseconds. 0 if unknown or not a video.
    pub duration_ms: u64,
    /// A smaller still to show until (or instead of) the full media.
    pub thumbnail: Option<Thumbnail>,
}

impl Attachment {
    fn check(&self) -> Result<(), Error> {
        if self.size > MAX_ATTACHMENT_BYTES {
            return Err(Error::BadMedia("attachment is too large"));
        }
        check_field(&self.name)?;
        check_field(&self.mime)?;
        if let Some(t) = &self.thumbnail {
            check_field(&t.mime)?;
            if t.size > MAX_ATTACHMENT_BYTES {
                return Err(Error::BadMedia("thumbnail is too large"));
            }
        }
        Ok(())
    }
}

/// A preview of a link in the message body, fetched once by the sender so
/// that the other peers don't each have to visit the site.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkPreview {
    pub url: String,
    pub site_name: String,
    pub title: String,
    pub description: String,
    /// The page's preview image, or the media itself when the link points
    /// straight at an image, GIF or video.
    pub image: Option<Attachment>,
    /// True when the link is the media itself (e.g. a .gif URL), so the
    /// feed shows just the media rather than a card.
    pub direct: bool,
    /// True when the site asks for a large image ("summary_large_image").
    pub large_image: bool,
}

impl LinkPreview {
    fn check(&self) -> Result<(), Error> {
        for f in [&self.url, &self.site_name, &self.title, &self.description] {
            check_field(f)?;
        }
        if !(self.url.starts_with("https://") || self.url.starts_with("http://")) {
            return Err(Error::BadMedia("preview url must be http(s)"));
        }
        if let Some(a) = &self.image {
            a.check()?;
        }
        Ok(())
    }
}

fn check_field(s: &str) -> Result<(), Error> {
    if s.chars().count() > MAX_FIELD_CHARS {
        return Err(Error::BadMedia("text field is too long"));
    }
    Ok(())
}

/// A Beacon "server": a group of friends with one text feed and one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub id: ServerId,
    pub name: String,
    /// Who created the server, if known. Only servers made by versions that
    /// record it have one.
    pub owner: Option<ServerOwner>,
}

impl Server {
    /// A new server owned by `owner`, with an id derived from its key.
    pub fn create(owner: PublicKey, name: &str) -> Self {
        let owner = ServerOwner {
            key: owner,
            nonce: rand::random(),
        };
        Self {
            id: owner.server_id(),
            name: name.to_string(),
            owner: Some(owner),
        }
    }

    /// True when `key` created this server.
    pub fn is_owned_by(&self, key: &PublicKey) -> bool {
        self.owner.is_some_and(|o| o.key == *key && o.owns(self.id))
    }
}

/// Proof of who created a server. The id of an owned server is a hash of
/// its creator's key and a random nonce, so anyone holding the id, key and
/// nonce can check the claim, and no one else can claim the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerOwner {
    pub key: PublicKey,
    pub nonce: [u8; 16],
}

impl ServerOwner {
    /// The server id this owner and nonce stand for.
    pub fn server_id(&self) -> ServerId {
        let mut h = blake3::Hasher::new_derive_key("beacon server id v1");
        h.update(self.key.as_bytes());
        h.update(&self.nonce);
        ServerId(*h.finalize().as_bytes())
    }

    /// True when this is the owner of server `id`.
    pub fn owns(&self, id: ServerId) -> bool {
        self.server_id() == id
    }
}

/// A server's owner deleting it for everyone, signed by the owner. Peers
/// keep it after removing the server, to pass on to members who were
/// offline when it happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerDeletion {
    pub owner: ServerOwner,
    pub deleted_at_ms: u64,
    signature: Signature,
}

impl ServerDeletion {
    /// Signs the deletion of the server that `owner` stands for. `key` must
    /// be the owner's.
    pub fn new(key: &SecretKey, owner: ServerOwner, deleted_at_ms: u64) -> Result<Self, Error> {
        if key.public() != owner.key {
            return Err(Error::BadSignature);
        }
        let mut d = Self {
            owner,
            deleted_at_ms,
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        d.signature = key.sign(&d.signed_bytes());
        Ok(d)
    }

    /// The deleted server.
    pub fn server(&self) -> ServerId {
        self.owner.server_id()
    }

    pub fn verify(&self) -> Result<(), Error> {
        self.owner
            .key
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes a deletion and checks its signature.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let d: Self = postcard::from_bytes(bytes)?;
        d.verify()?;
        Ok(d)
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&("beacon-server-delete-v1", self.server(), self.deleted_at_ms))
            .expect("postcard encoding to a Vec cannot fail")
    }
}

/// Someone joining or leaving a server, signed by them. Records live in the
/// server's shared feed, so they sync like messages and reach friends who
/// were offline. A person's newest record says whether they are in the
/// server: joining again after leaving writes a newer one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Membership {
    pub server: ServerId,
    pub member: PublicKey,
    /// Their display name when they wrote it, so people who never posted
    /// still show up by name.
    pub name: String,
    pub joined: bool,
    pub at_ms: u64,
    signature: Signature,
}

impl Membership {
    pub fn new(
        key: &SecretKey,
        server: ServerId,
        name: &str,
        joined: bool,
        at_ms: u64,
    ) -> Result<Self, Error> {
        if name.chars().count() > MAX_NAME_CHARS {
            return Err(Error::NameTooLong);
        }
        let mut m = Self {
            server,
            member: key.public(),
            name: name.to_string(),
            joined,
            at_ms,
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        m.signature = key.sign(&m.signed_bytes());
        Ok(m)
    }

    /// The key this record is stored under in the feed. One per member and
    /// time, so records are only ever added, never overwritten.
    pub fn key(&self) -> String {
        format!("{}:{}", self.member, self.at_ms)
    }

    pub fn verify(&self) -> Result<(), Error> {
        if self.name.chars().count() > MAX_NAME_CHARS {
            return Err(Error::NameTooLong);
        }
        self.member
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes a record and checks its signature.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let m: Self = postcard::from_bytes(bytes)?;
        m.verify()?;
        Ok(m)
    }

    /// True when this record replaces `other` as its member's state: it is
    /// newer, or as new and a leave (so a tie can't keep someone in).
    pub fn supersedes(&self, other: &Membership) -> bool {
        (self.at_ms, !self.joined) > (other.at_ms, !other.joined)
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&(
            "beacon-membership-v1",
            self.server,
            self.member.as_bytes(),
            &self.name,
            self.joined,
            self.at_ms,
        ))
        .expect("postcard encoding to a Vec cannot fail")
    }
}

/// What a moderator did to a member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModKind {
    /// Removed from the server. They can come back with an invite.
    Kick,
    /// Removed, and refused from then on until unbanned.
    Ban,
    /// Lifts a ban. They still need an invite to come back.
    Unban,
}

/// A moderator kicking, banning or unbanning someone, signed by the
/// moderator. Records live in the server's shared feed, so they sync like
/// messages and reach friends who were offline. Each peer accepts one only
/// if its signer may moderate the server (its creator); a person's newest
/// record decides their standing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModAction {
    pub server: ServerId,
    pub target: PublicKey,
    /// The target's name, to show them in the ban list.
    pub target_name: String,
    pub by: PublicKey,
    pub kind: ModKind,
    pub at_ms: u64,
    signature: Signature,
}

impl ModAction {
    pub fn new(
        key: &SecretKey,
        server: ServerId,
        target: PublicKey,
        target_name: &str,
        kind: ModKind,
        at_ms: u64,
    ) -> Result<Self, Error> {
        if target_name.chars().count() > MAX_NAME_CHARS {
            return Err(Error::NameTooLong);
        }
        let mut a = Self {
            server,
            target,
            target_name: target_name.to_string(),
            by: key.public(),
            kind,
            at_ms,
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        a.signature = key.sign(&a.signed_bytes());
        Ok(a)
    }

    /// The key this record is stored under in the feed: one per target and
    /// time, so records are only ever added.
    pub fn key(&self) -> String {
        format!("{}:{}", self.target, self.at_ms)
    }

    pub fn verify(&self) -> Result<(), Error> {
        if self.target_name.chars().count() > MAX_NAME_CHARS {
            return Err(Error::NameTooLong);
        }
        self.by
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes a record and checks its signature (not whether its signer
    /// may moderate: that depends on the server).
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let a: Self = postcard::from_bytes(bytes)?;
        a.verify()?;
        Ok(a)
    }

    /// True when this record replaces `other` as its target's standing:
    /// newer, or as new and harsher (ban over kick over unban).
    pub fn supersedes(&self, other: &ModAction) -> bool {
        let rank = |k: ModKind| match k {
            ModKind::Unban => 0,
            ModKind::Kick => 1,
            ModKind::Ban => 2,
        };
        (self.at_ms, rank(self.kind)) > (other.at_ms, rank(other.kind))
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&(
            "beacon-mod-action-v1",
            self.server,
            self.target.as_bytes(),
            &self.target_name,
            self.by.as_bytes(),
            self.kind,
            self.at_ms,
        ))
        .expect("postcard encoding to a Vec cannot fail")
    }
}

/// When an invite stops working, signed by whoever made it so the time
/// can't be changed without breaking the invite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteExpiry {
    pub server: ServerId,
    pub expires_at_ms: u64,
    pub by: PublicKey,
    signature: Signature,
}

impl InviteExpiry {
    pub fn new(key: &SecretKey, server: ServerId, expires_at_ms: u64) -> Self {
        let mut e = Self {
            server,
            expires_at_ms,
            by: key.public(),
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        e.signature = key.sign(&e.signed_bytes());
        e
    }

    pub fn verify(&self) -> Result<(), Error> {
        self.by
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&("beacon-invite-expiry-v1", self.server, self.expires_at_ms))
            .expect("postcard encoding to a Vec cannot fail")
    }
}

/// Deletion of a server made before servers recorded their creator. There
/// is no proof of who made such a server, so peers accept it from whoever
/// wrote the server's first message, which is almost always its creator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyServerDeletion {
    pub server: ServerId,
    /// Who deleted it: must be the author of the server's first message.
    pub by: PublicKey,
    pub deleted_at_ms: u64,
    signature: Signature,
}

impl LegacyServerDeletion {
    pub fn new(key: &SecretKey, server: ServerId, deleted_at_ms: u64) -> Self {
        let mut d = Self {
            server,
            by: key.public(),
            deleted_at_ms,
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        d.signature = key.sign(&d.signed_bytes());
        d
    }

    pub fn verify(&self) -> Result<(), Error> {
        self.by
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes a deletion and checks its signature.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let d: Self = postcard::from_bytes(bytes)?;
        d.verify()?;
        Ok(d)
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&(
            "beacon-legacy-server-delete-v1",
            self.server,
            self.deleted_at_ms,
        ))
        .expect("postcard encoding to a Vec cannot fail")
    }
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
    /// Photos, GIFs and videos, by hash.
    pub attachments: Vec<Attachment>,
    /// Previews of links in the body.
    pub previews: Vec<LinkPreview>,
    /// Set on messages in the original format, which has no media and signs
    /// fewer fields. Plain text messages still use it.
    #[serde(skip)]
    legacy: bool,
}

/// The original encoding of [`ChatMessage`], before media. Still decoded so
/// history written by earlier versions keeps showing.
#[derive(Deserialize)]
struct LegacyMessage {
    id: MessageId,
    server: ServerId,
    author: PublicKey,
    author_name: String,
    body: String,
    sent_at_ms: u64,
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
        Self::with_media(key, server, author_name, body, vec![], vec![], sent_at_ms)
    }

    /// Builds and signs a new message with attachments and link previews.
    /// The body may be empty when there are attachments.
    pub fn with_media(
        key: &SecretKey,
        server: ServerId,
        author_name: &str,
        body: &str,
        attachments: Vec<Attachment>,
        previews: Vec<LinkPreview>,
        sent_at_ms: u64,
    ) -> Result<Self, Error> {
        let body = body.trim();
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
            // Plain text keeps the original format, so peers on versions
            // from before media can still read it.
            legacy: attachments.is_empty() && previews.is_empty(),
            attachments,
            previews,
        };
        msg.check_content()?;
        msg.signature = key.sign(&msg.signed_bytes());
        Ok(msg)
    }

    fn check_content(&self) -> Result<(), Error> {
        if self.attachments.is_empty() {
            check_body(&self.body)?;
        } else if self.body.chars().count() > MAX_BODY_CHARS {
            return Err(Error::BodyTooLong);
        }
        if self.attachments.len() > MAX_ATTACHMENTS || self.previews.len() > MAX_PREVIEWS {
            return Err(Error::TooMuchMedia);
        }
        for a in &self.attachments {
            a.check()?;
        }
        for p in &self.previews {
            p.check()?;
        }
        Ok(())
    }

    /// Checks the signature and the limits on name, body and media.
    pub fn verify(&self) -> Result<(), Error> {
        self.check_content()?;
        if self.author_name.chars().count() > MAX_NAME_CHARS {
            return Err(Error::NameTooLong);
        }
        self.author
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    /// Encodes the message, signature included.
    pub fn to_bytes(&self) -> Vec<u8> {
        if self.legacy {
            // Re-encode in the original format, which its signature covers.
            let fields = (
                &self.id,
                &self.server,
                &self.author,
                &self.author_name,
                &self.body,
                self.sent_at_ms,
                &self.signature,
            );
            return postcard::to_stdvec(&fields).expect("postcard encoding to a Vec cannot fail");
        }
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes a message and checks its signature.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        // The current format extends the original one, so original messages
        // run out of bytes here and fall back to the legacy decoder.
        let msg = match postcard::take_from_bytes::<Self>(bytes) {
            Ok((msg, [])) => msg,
            _ => {
                let (old, rest) = postcard::take_from_bytes::<LegacyMessage>(bytes)?;
                if !rest.is_empty() {
                    return Err(Error::Decode(postcard::Error::DeserializeBadEncoding));
                }
                Self {
                    id: old.id,
                    server: old.server,
                    author: old.author,
                    author_name: old.author_name,
                    body: old.body,
                    sent_at_ms: old.sent_at_ms,
                    signature: old.signature,
                    attachments: vec![],
                    previews: vec![],
                    legacy: true,
                }
            }
        };
        msg.verify()?;
        Ok(msg)
    }

    /// The bytes the signature covers: every field but the signature, with a
    /// domain tag so the signature can't be replayed in another context.
    fn signed_bytes(&self) -> Vec<u8> {
        let head = (
            if self.legacy {
                "beacon-chat-message-v1"
            } else {
                "beacon-chat-message-v2"
            },
            &self.id,
            &self.server,
            self.author.as_bytes(),
            &self.author_name,
            &self.body,
            self.sent_at_ms,
        );
        let mut out = postcard::to_stdvec(&head).expect("postcard encoding to a Vec cannot fail");
        if !self.legacy {
            let media = (&self.attachments, &self.previews);
            out.extend(
                postcard::to_stdvec(&media).expect("postcard encoding to a Vec cannot fail"),
            );
        }
        out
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

/// Text written by a peer, made safe to show: control characters and
/// bidirectional overrides are dropped (they can flip how a name or link
/// reads, e.g. to pass "exe.jpg" off as "gpj.exe"), and whitespace runs
/// become one space. Use for names and other single-line labels.
pub fn display_safe(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars * 4));
    let mut space = false;
    for c in s.chars() {
        if is_hidden_format(c) {
            continue;
        }
        if c.is_whitespace() || c.is_control() {
            space = !out.is_empty();
            continue;
        }
        if out.chars().count() >= max_chars {
            break;
        }
        if space {
            out.push(' ');
            space = false;
        }
        out.push(c);
    }
    out
}

/// Like [`display_safe`], for multi-line text such as message bodies:
/// keeps line breaks and tabs, drops other control characters and
/// bidirectional overrides.
pub fn body_safe(s: &str) -> String {
    s.chars()
        .filter(|&c| !is_hidden_format(c) && (!c.is_control() || c == '\n' || c == '\t'))
        .collect()
}

/// Bidirectional embedding, override and isolate characters.
fn is_hidden_format(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// A person's profile photo, as a blob to fetch from peers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvatarRef {
    pub hash: BlobHash,
    pub size: u64,
}

/// What a person shows others about themselves beyond their name, signed
/// by them, so nobody can set someone else's photo. The newest one (by
/// `updated_at_ms`) wins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub peer: PublicKey,
    /// The profile photo, or `None` when they removed it.
    pub avatar: Option<AvatarRef>,
    pub updated_at_ms: u64,
    signature: Signature,
}

impl Profile {
    /// Builds and signs a profile.
    pub fn new(
        key: &SecretKey,
        avatar: Option<AvatarRef>,
        updated_at_ms: u64,
    ) -> Result<Self, Error> {
        let mut p = Self {
            peer: key.public(),
            avatar,
            updated_at_ms,
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        p.check()?;
        p.signature = key.sign(&p.signed_bytes());
        Ok(p)
    }

    fn check(&self) -> Result<(), Error> {
        match self.avatar {
            Some(a) if a.size == 0 || a.size > MAX_AVATAR_BYTES => {
                Err(Error::BadMedia("profile photo is too large"))
            }
            _ => Ok(()),
        }
    }

    /// Checks the signature and the photo's size limit.
    pub fn verify(&self) -> Result<(), Error> {
        self.check()?;
        self.peer
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes a profile and checks its signature.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let p: Self = postcard::from_bytes(bytes)?;
        p.verify()?;
        Ok(p)
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&(
            "beacon-profile-v1",
            self.peer.as_bytes(),
            &self.avatar,
            self.updated_at_ms,
        ))
        .expect("postcard encoding to a Vec cannot fail")
    }
}

/// Proof that an iroh endpoint (one PC) speaks for an account.
///
/// Your account is a key; each PC you use it on also has its own endpoint
/// key, so two PCs can be online at once (iroh routes by endpoint id, and
/// two PCs with one id would keep knocking each other off). Everything you
/// write is signed with the account key, which every one of your PCs holds;
/// this certificate, also signed with it, tells friends which endpoints are
/// you when they connect, call or message you.
///
/// A PC whose endpoint key *is* the account key (every PC from before
/// multi-device, and the first PC of a new account) needs no certificate.
///
/// Both keys sign it: the account, so no one can add a PC to your account,
/// and the device, so no one can claim someone else's PC as theirs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCert {
    pub account: PublicKey,
    pub device: PublicKey,
    pub issued_at_ms: u64,
    signature: Signature,
    device_signature: Signature,
}

impl DeviceCert {
    /// Certifies `device` for `account`.
    pub fn new(account: &SecretKey, device: &SecretKey, issued_at_ms: u64) -> Self {
        let mut c = Self {
            account: account.public(),
            device: device.public(),
            issued_at_ms,
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
            device_signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        c.signature = account.sign(&c.signed_bytes());
        c.device_signature = device.sign(&c.signed_bytes());
        c
    }

    pub fn verify(&self) -> Result<(), Error> {
        let bytes = self.signed_bytes();
        self.account
            .verify(&bytes, &self.signature)
            .and_then(|_| self.device.verify(&bytes, &self.device_signature))
            .map_err(|_| Error::BadSignature)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes a certificate and checks its signature.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let c: Self = postcard::from_bytes(bytes)?;
        c.verify()?;
        Ok(c)
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&(
            "beacon-device-v1",
            self.account.as_bytes(),
            self.device.as_bytes(),
            self.issued_at_ms,
        ))
        .expect("postcard encoding to a Vec cannot fail")
    }
}

/// The id of the direct message conversation between `a` and `b`: the same
/// whichever of the two asks. It names the conversation's feed, the way a
/// server id names a server's, and its messages are signed for it, so a
/// direct message can't be passed off as a post in a server or in another
/// conversation. Anyone can work it out from the two keys, so it is never
/// used as a gossip topic or served to anyone but `a` and `b`.
pub fn dm_id(a: &PublicKey, b: &PublicKey) -> ServerId {
    let (lo, hi) = if a.as_bytes() <= b.as_bytes() {
        (a, b)
    } else {
        (b, a)
    };
    let mut h = blake3::Hasher::new_derive_key("beacon direct messages v1");
    h.update(lo.as_bytes());
    h.update(hi.as_bytes());
    ServerId(*h.finalize().as_bytes())
}

/// Longest reaction, in bytes. Room for any single emoji, including flags
/// and skin-tone or family sequences.
pub const MAX_REACTION_BYTES: usize = 32;
/// Most people one message or edit can mention.
pub const MAX_MENTIONS: usize = 50;

hex_id!(
    /// Unique id of one [`MessageAction`].
    ActionId,
    16
);

/// What a [`MessageAction`] does to its message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionKind {
    /// Parts of a new message that the message formats older versions read
    /// can't carry: what it replies to and who it mentions. Written by the
    /// message's author together with it, so older versions still show the
    /// message itself.
    Extras {
        reply_to: Option<MessageId>,
        mentions: Vec<PublicKey>,
    },
    /// The author changed the message's text. The newest edit wins.
    Edit {
        body: String,
        mentions: Vec<PublicKey>,
    },
    /// Someone added (`on`) or took back a reaction. Each person's newest
    /// record for an emoji wins.
    React { emoji: String, on: bool },
    /// Someone pinned or unpinned the message. The newest record wins.
    Pin { pinned: bool },
}

/// Something a member did to a message after sending it, or to someone
/// else's message: an edit, a reaction, a pin. Signed by whoever did it.
///
/// Actions are only ever added to a feed, never changed, each under its own
/// id, so peers that were offline merge them without conflicts. What a
/// message looks like is worked out from all of its actions the same way on
/// every peer: the newest record wins, with ties broken by id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageAction {
    pub id: ActionId,
    pub server: ServerId,
    /// The message it acts on.
    pub target: MessageId,
    pub by: PublicKey,
    pub at_ms: u64,
    pub kind: ActionKind,
    signature: Signature,
}

impl MessageAction {
    pub fn new(
        key: &SecretKey,
        server: ServerId,
        target: MessageId,
        kind: ActionKind,
        at_ms: u64,
    ) -> Result<Self, Error> {
        let kind = match kind {
            ActionKind::Edit { body, mentions } => ActionKind::Edit {
                body: body.trim().to_string(),
                mentions,
            },
            other => other,
        };
        let mut a = Self {
            id: ActionId::random(),
            server,
            target,
            by: key.public(),
            at_ms,
            kind,
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        a.check()?;
        a.signature = key.sign(&a.signed_bytes());
        Ok(a)
    }

    fn check(&self) -> Result<(), Error> {
        match &self.kind {
            ActionKind::Extras { mentions, .. } if mentions.len() > MAX_MENTIONS => {
                Err(Error::BadMedia("too many mentions"))
            }
            ActionKind::Edit { body, mentions } => {
                if mentions.len() > MAX_MENTIONS {
                    return Err(Error::BadMedia("too many mentions"));
                }
                // May be empty: a photo's caption can be removed.
                if body.chars().count() > MAX_BODY_CHARS {
                    return Err(Error::BodyTooLong);
                }
                Ok(())
            }
            ActionKind::React { emoji, .. } => {
                if emoji.is_empty()
                    || emoji.len() > MAX_REACTION_BYTES
                    || emoji.chars().any(|c| c.is_control() || c.is_whitespace())
                    || emoji.chars().any(is_hidden_format)
                {
                    return Err(Error::BadMedia("not a reaction"));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// The key this action is stored under in the feed.
    pub fn key(&self) -> String {
        self.id.to_string()
    }

    /// Checks the signature and the limits.
    pub fn verify(&self) -> Result<(), Error> {
        self.check()?;
        self.by
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes an action and checks its signature.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let a: Self = postcard::from_bytes(bytes)?;
        a.verify()?;
        Ok(a)
    }

    /// Orders actions of the same kind: the greater one wins.
    pub fn order(&self) -> (u64, ActionId) {
        (self.at_ms, self.id)
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&(
            "beacon-message-action-v1",
            self.id,
            self.server,
            self.target,
            self.by.as_bytes(),
            self.at_ms,
            &self.kind,
        ))
        .expect("postcard encoding to a Vec cannot fail")
    }
}

/// Longest game name in a [`Status`], in characters.
pub const MAX_GAME_CHARS: usize = 64;

/// How available someone says they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Availability {
    Online,
    /// Away from the keyboard for a while, or set by hand.
    Idle,
    /// Around, but asked not to be disturbed.
    DoNotDisturb,
    /// Gone: they quit, or went invisible. Peers forget them at once
    /// instead of waiting for their status to time out.
    Offline,
}

/// The game someone is playing, as their device detected it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Game {
    pub name: String,
    /// When they started playing, for "for 2 h".
    pub since_ms: u64,
}

/// Someone's online status in one server, signed by them. Sent over the
/// server's gossip topic when it changes and repeated every minute or so;
/// peers forget it if it stops coming. It names the server so it can't be
/// replayed into another one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub server: ServerId,
    pub peer: PublicKey,
    pub availability: Availability,
    pub game: Option<Game>,
    pub at_ms: u64,
    signature: Signature,
}

impl Status {
    pub fn new(
        key: &SecretKey,
        server: ServerId,
        availability: Availability,
        game: Option<Game>,
        at_ms: u64,
    ) -> Result<Self, Error> {
        let mut s = Self {
            server,
            peer: key.public(),
            availability,
            game,
            at_ms,
            signature: Signature::from_bytes(&[0; Signature::LENGTH]),
        };
        s.check()?;
        s.signature = key.sign(&s.signed_bytes());
        Ok(s)
    }

    fn check(&self) -> Result<(), Error> {
        match &self.game {
            Some(g) if g.name.trim().is_empty() || g.name.chars().count() > MAX_GAME_CHARS => {
                Err(Error::BadMedia("game name is empty or too long"))
            }
            _ => Ok(()),
        }
    }

    /// Checks the signature and the game name's length.
    pub fn verify(&self) -> Result<(), Error> {
        self.check()?;
        self.peer
            .verify(&self.signed_bytes(), &self.signature)
            .map_err(|_| Error::BadSignature)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail")
    }

    /// Decodes a status and checks its signature.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let s: Self = postcard::from_bytes(bytes)?;
        s.verify()?;
        Ok(s)
    }

    fn signed_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&(
            "beacon-status-v1",
            self.server,
            self.peer.as_bytes(),
            self.availability,
            &self.game,
            self.at_ms,
        ))
        .expect("postcard encoding to a Vec cannot fail")
    }
}

/// True when `body` mentions someone called `name`: "@name" (any case) not
/// followed by more of a name, or "@everyone" / "@here". An "@" right after
/// a letter or digit, as in an email address, doesn't count.
pub fn mentions(body: &str, name: &str) -> bool {
    let body = body.to_lowercase();
    let name = name.trim().to_lowercase();
    let mut targets = vec!["everyone", "here"];
    if !name.is_empty() {
        targets.push(&name);
    }
    for (at, _) in body.match_indices('@') {
        if body[..at]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        let rest = &body[at + 1..];
        for t in &targets {
            if let Some(after) = rest.strip_prefix(t)
                && !after
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
            {
                return true;
            }
        }
    }
    false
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
    fn dm_id_is_the_same_from_both_sides() {
        let a = SecretKey::generate().public();
        let b = SecretKey::generate().public();
        let c = SecretKey::generate().public();
        assert_eq!(dm_id(&a, &b), dm_id(&b, &a));
        assert_ne!(dm_id(&a, &b), dm_id(&a, &c));
    }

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

    fn photo() -> Attachment {
        Attachment {
            hash: BlobHash([7; 32]),
            size: 2_000_000,
            name: "clip.png".into(),
            mime: "image/png".into(),
            width: 1920,
            height: 1080,
            duration_ms: 0,
            thumbnail: Some(Thumbnail {
                hash: BlobHash([8; 32]),
                size: 40_000,
                mime: "image/jpeg".into(),
                width: 720,
                height: 405,
            }),
        }
    }

    #[test]
    fn media_roundtrip_and_signature_covers_it() {
        let key = SecretKey::generate();
        let preview = LinkPreview {
            url: "https://example.com/a".into(),
            site_name: "Example".into(),
            title: "A page".into(),
            description: "".into(),
            image: None,
            direct: false,
            large_image: false,
        };
        // An attachment alone needs no text.
        let msg = ChatMessage::with_media(
            &key,
            ServerId::random(),
            "tyler",
            "",
            vec![photo()],
            vec![preview],
            5,
        )
        .unwrap();
        let decoded = ChatMessage::from_bytes(&msg.to_bytes()).unwrap();
        assert_eq!(decoded, msg);
        let mut tampered = msg.clone();
        tampered.attachments[0].hash = BlobHash([9; 32]);
        assert!(matches!(tampered.verify(), Err(Error::BadSignature)));
        let mut tampered = msg;
        tampered.previews[0].url = "https://evil.example".into();
        assert!(matches!(tampered.verify(), Err(Error::BadSignature)));
    }

    #[test]
    fn rejects_bad_media() {
        let key = SecretKey::generate();
        let s = ServerId::random();
        let mut big = photo();
        big.size = MAX_ATTACHMENT_BYTES + 1;
        assert!(ChatMessage::with_media(&key, s, "a", "", vec![big], vec![], 1).is_err());
        let many = vec![photo(); MAX_ATTACHMENTS + 1];
        assert!(matches!(
            ChatMessage::with_media(&key, s, "a", "", many, vec![], 1),
            Err(Error::TooMuchMedia)
        ));
        let js = LinkPreview {
            url: "javascript:alert(1)".into(),
            site_name: "".into(),
            title: "".into(),
            description: "".into(),
            image: None,
            direct: false,
            large_image: false,
        };
        assert!(ChatMessage::with_media(&key, s, "a", "hi", vec![], vec![js], 1).is_err());
    }

    #[test]
    fn decodes_messages_from_before_media() {
        // Encode a message the way the first version did, signature and all.
        let key = SecretKey::generate();
        let (id, server, author) = (MessageId::random(), ServerId::random(), key.public());
        let signed = (
            "beacon-chat-message-v1",
            &id,
            &server,
            author.as_bytes(),
            "old",
            "from before",
            9u64,
        );
        let sig = key.sign(&postcard::to_stdvec(&signed).unwrap());
        let old =
            postcard::to_stdvec(&(id, server, author, "old", "from before", 9u64, sig)).unwrap();
        let msg = ChatMessage::from_bytes(&old).unwrap();
        assert_eq!(msg.body, "from before");
        assert!(msg.attachments.is_empty());
        assert_eq!(msg.to_bytes(), old);
        // New plain text messages use that same format, so older versions
        // can still read them.
        let new = ChatMessage::new(&key, server, "old", "from before", 9).unwrap();
        let bytes = new.to_bytes();
        let (decoded, rest) = postcard::take_from_bytes::<LegacyMessage>(&bytes).unwrap();
        assert!(rest.is_empty());
        let mut v1 = postcard::to_stdvec(&("beacon-chat-message-v1", &new.id, &server)).unwrap();
        v1.extend(postcard::to_stdvec(&(author.as_bytes(), "old", "from before", 9u64)).unwrap());
        assert!(author.verify(&v1, &decoded.signature).is_ok());
    }

    #[test]
    fn server_ownership_and_deletion() {
        let key = SecretKey::generate();
        let server = Server::create(key.public(), "squad");
        assert!(server.is_owned_by(&key.public()));
        let other = SecretKey::generate();
        assert!(!server.is_owned_by(&other.public()));
        // Claiming someone else's server means changing the id.
        let mut claimed = server.clone();
        claimed.owner.as_mut().unwrap().key = other.public();
        assert!(!claimed.is_owned_by(&other.public()));
        // A server from before owners has none.
        let old = Server {
            id: ServerId::random(),
            name: "old".into(),
            owner: None,
        };
        assert!(!old.is_owned_by(&key.public()));

        let owner = server.owner.unwrap();
        let d = ServerDeletion::new(&key, owner, 7).unwrap();
        assert_eq!(d.server(), server.id);
        assert_eq!(ServerDeletion::from_bytes(&d.to_bytes()).unwrap(), d);
        // Only the owner can delete.
        assert!(ServerDeletion::new(&other, owner, 7).is_err());
        let forged = ServerDeletion {
            owner: ServerOwner {
                key: other.public(),
                nonce: owner.nonce,
            },
            ..d.clone()
        };
        assert!(forged.verify().is_err());
        let mut tampered = d;
        tampered.deleted_at_ms = 8;
        assert!(ServerDeletion::from_bytes(&tampered.to_bytes()).is_err());
    }

    #[test]
    fn display_safe_strips_tricks() {
        assert_eq!(display_safe("  tyler\n\t x ", 64), "tyler x");
        assert_eq!(display_safe("pic\u{202E}gpj.exe", 64), "picgpj.exe");
        assert_eq!(display_safe("abcdef", 3), "abc");
        assert_eq!(body_safe("a\nb\u{0007}\u{2067}c"), "a\nbc");
    }

    #[test]
    fn profiles_are_signed_and_size_limited() {
        let key = SecretKey::generate();
        let avatar = AvatarRef {
            hash: BlobHash([3; 32]),
            size: 20_000,
        };
        let p = Profile::new(&key, Some(avatar), 5).unwrap();
        assert_eq!(Profile::from_bytes(&p.to_bytes()).unwrap(), p);
        // Nobody can set someone else's photo.
        let mut forged = p.clone();
        forged.peer = SecretKey::generate().public();
        assert!(Profile::from_bytes(&forged.to_bytes()).is_err());
        let mut swapped = p.clone();
        swapped.avatar = Some(AvatarRef {
            hash: BlobHash([4; 32]),
            size: 20_000,
        });
        assert!(swapped.verify().is_err());
        // Too big to be a real profile photo.
        let big = AvatarRef {
            hash: BlobHash([3; 32]),
            size: MAX_AVATAR_BYTES + 1,
        };
        assert!(Profile::new(&key, Some(big), 5).is_err());
        let removed = Profile::new(&key, None, 6).unwrap();
        assert!(removed.verify().is_ok());
    }

    #[test]
    fn membership_is_signed_and_newest_wins() {
        let key = SecretKey::generate();
        let s = ServerId::random();
        let join = Membership::new(&key, s, "tyler", true, 5).unwrap();
        assert_eq!(Membership::from_bytes(&join.to_bytes()).unwrap(), join);
        let mut forged = join.clone();
        forged.joined = false;
        assert!(forged.verify().is_err());
        let leave = Membership::new(&key, s, "tyler", false, 6).unwrap();
        assert!(leave.supersedes(&join));
        assert!(!join.supersedes(&leave));
        let rejoin = Membership::new(&key, s, "tyler", true, 7).unwrap();
        assert!(rejoin.supersedes(&leave));
        // A tie keeps the leave.
        let tie = Membership::new(&key, s, "tyler", false, 7).unwrap();
        assert!(tie.supersedes(&rejoin));
        assert!(!rejoin.supersedes(&tie));
        assert_ne!(join.key(), leave.key());
    }

    #[test]
    fn mod_actions_are_signed_and_newest_wins() {
        let (owner, target) = (SecretKey::generate(), SecretKey::generate());
        let s = ServerId::random();
        let t = target.public();
        let kick = ModAction::new(&owner, s, t, "sam", ModKind::Kick, 5).unwrap();
        assert_eq!(ModAction::from_bytes(&kick.to_bytes()).unwrap(), kick);
        let mut forged = kick.clone();
        forged.kind = ModKind::Ban;
        assert!(forged.verify().is_err());
        let mut retargeted = kick.clone();
        retargeted.target = owner.public();
        assert!(retargeted.verify().is_err());
        let ban = ModAction::new(&owner, s, t, "sam", ModKind::Ban, 6).unwrap();
        assert!(ban.supersedes(&kick));
        let unban = ModAction::new(&owner, s, t, "sam", ModKind::Unban, 7).unwrap();
        assert!(unban.supersedes(&ban));
        // At the same time, the harsher one wins.
        let tie = ModAction::new(&owner, s, t, "sam", ModKind::Ban, 7).unwrap();
        assert!(tie.supersedes(&unban));
        assert!(!unban.supersedes(&tie));
    }

    #[test]
    fn invite_expiry_is_signed() {
        let key = SecretKey::generate();
        let s = ServerId::random();
        let e = InviteExpiry::new(&key, s, 100);
        assert!(e.verify().is_ok());
        let mut longer = e.clone();
        longer.expires_at_ms = u64::MAX;
        assert!(longer.verify().is_err());
    }

    #[test]
    fn device_certs_are_signed_by_the_account() {
        let account = SecretKey::generate();
        let device = SecretKey::generate();
        let cert = DeviceCert::new(&account, &device, 5);
        let back = DeviceCert::from_bytes(&cert.to_bytes()).unwrap();
        assert_eq!(
            (back.account, back.device),
            (account.public(), device.public())
        );
        // Claiming someone else's PC: the device signature doesn't match.
        let mut forged = cert.clone();
        forged.device = SecretKey::generate().public();
        assert!(forged.verify().is_err());
        let mut swapped = cert;
        swapped.account = SecretKey::generate().public();
        assert!(swapped.verify().is_err());
    }

    #[test]
    fn legacy_deletion_is_signed() {
        let key = SecretKey::generate();
        let d = LegacyServerDeletion::new(&key, ServerId::random(), 3);
        assert_eq!(d.by, key.public());
        assert_eq!(LegacyServerDeletion::from_bytes(&d.to_bytes()).unwrap(), d);
        let mut forged = d.clone();
        forged.by = SecretKey::generate().public();
        assert!(forged.verify().is_err());
        let mut other = d;
        other.server = ServerId::random();
        assert!(other.verify().is_err());
    }

    #[test]
    fn ids_parse_from_hex() {
        let id = ServerId::random();
        assert_eq!(id.to_string().parse::<ServerId>().unwrap(), id);
        assert!("abc".parse::<ServerId>().is_err());
    }

    #[test]
    fn actions_are_signed_and_checked() {
        let key = SecretKey::generate();
        let (server, target) = (ServerId::random(), MessageId::random());
        let edit = ActionKind::Edit {
            body: "  fixed  ".into(),
            mentions: vec![SecretKey::generate().public()],
        };
        let a = MessageAction::new(&key, server, target, edit, 5).unwrap();
        assert!(matches!(&a.kind, ActionKind::Edit { body, .. } if body == "fixed"));
        assert_eq!(MessageAction::from_bytes(&a.to_bytes()).unwrap(), a);
        // Nobody can change what it says or claim someone else did it.
        let mut forged = a.clone();
        forged.kind = ActionKind::Pin { pinned: true };
        assert!(forged.verify().is_err());
        let mut forged = a.clone();
        forged.by = SecretKey::generate().public();
        assert!(forged.verify().is_err());
        let mut forged = a;
        forged.target = MessageId::random();
        assert!(forged.verify().is_err());
        // Reactions are one short emoji-like token.
        let react = |e: &str| {
            MessageAction::new(
                &key,
                server,
                target,
                ActionKind::React {
                    emoji: e.into(),
                    on: true,
                },
                1,
            )
        };
        assert!(react("🔥").is_ok());
        assert!(react("👨‍👩‍👧‍👦").is_ok());
        assert!(react("").is_err());
        assert!(react("a b").is_err());
        assert!(react("\u{202E}x").is_err());
        assert!(react(&"x".repeat(MAX_REACTION_BYTES + 1)).is_err());
        let long = ActionKind::Edit {
            body: "x".repeat(MAX_BODY_CHARS + 1),
            mentions: vec![],
        };
        assert!(MessageAction::new(&key, server, target, long, 1).is_err());
    }

    #[test]
    fn status_roundtrip_and_tamper() {
        let key = SecretKey::generate();
        let server = ServerId::random();
        let game = Game {
            name: "Deep Rock Galactic".into(),
            since_ms: 5,
        };
        let s = Status::new(&key, server, Availability::Online, Some(game), 10).unwrap();
        assert_eq!(Status::from_bytes(&s.to_bytes()).unwrap(), s);
        let mut t = s.clone();
        t.server = ServerId::random();
        assert!(Status::from_bytes(&t.to_bytes()).is_err());
        let mut t = s.clone();
        t.availability = Availability::DoNotDisturb;
        assert!(t.verify().is_err());
        let long = Game {
            name: "x".repeat(MAX_GAME_CHARS + 1),
            since_ms: 0,
        };
        assert!(Status::new(&key, server, Availability::Online, Some(long), 1).is_err());
    }

    #[test]
    fn finds_mentions() {
        assert!(mentions("hey @Tyler you up?", "tyler"));
        assert!(mentions("@tyler", "Tyler"));
        assert!(mentions("gg @big tyler!", "Big Tyler"));
        assert!(mentions("@everyone raid at 9", "sam"));
        assert!(mentions("ok @here", ""));
        assert!(!mentions("hey @tylerx", "tyler"));
        assert!(!mentions("mail tyler@tyler.dev", "tyler"));
        assert!(!mentions("tyler, gg", "tyler"));
        assert!(!mentions("@everyones", "sam"));
        assert!(!mentions("@", ""));
    }
}
