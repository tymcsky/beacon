//! What the node tells the app about.

use beacon_core::{ChatMessage, PublicKey, ServerId};

use crate::{CallEvent, FeedMessage, MediaProgress, MentionReason, PeerStatus};

/// Something the UI should know about.
#[derive(Debug, Clone)]
pub enum Event {
    /// A message was added to a feed, by us or by a peer. For a direct
    /// message, `server` is the conversation's id (see [`crate::Node::dms`]).
    Message(ChatMessage),
    /// The other person in a conversation got our messages up to its new
    /// [`crate::Dm::delivered_ms`].
    DmDelivered { dm: ServerId },
    /// A message was edited, reacted to, pinned or unpinned, by us or by a
    /// peer. Carries its new state.
    MessageChanged(FeedMessage),
    /// A message from someone else mentions us, replies to us, or says
    /// @everyone or @here. Sent once, after its [`Event::Message`].
    Mention {
        message: ChatMessage,
        reason: MentionReason,
    },
    /// The number of directly connected peers in a server changed.
    Peers { server: ServerId, online: usize },
    /// Something about calls changed.
    Call(CallEvent),
    /// A media download made progress.
    MediaProgress(MediaProgress),
    /// A server's owner deleted it, so it is gone from this device too.
    ServerDeleted { server: ServerId, name: String },
    /// Someone joined, left, was kicked or banned; see [`crate::Node::roster`].
    Members { server: ServerId },
    /// A sound was added to or removed from a server's board; see
    /// [`crate::Node::sounds`].
    Sounds { server: ServerId },
    /// A server's photo changed; `photo` is this device's checked copy in
    /// the media store, `None` to show its initials.
    ServerPhoto {
        server: ServerId,
        photo: Option<beacon_core::BlobHash>,
    },
    /// Our name, servers or conversations changed on another of our devices,
    /// or our list of devices did.
    AccountChanged,
    /// Another of our devices removed this one from the account. Restart the
    /// node: everything here is erased when it opens again.
    SignedOut,
    /// Another of our devices read a feed; see [`crate::Node::read_elsewhere`].
    ReadElsewhere { feed: ServerId },
    /// Another of our devices changed an app setting; see
    /// [`crate::Node::account_setting`].
    AccountSetting { key: String },
    /// The server's creator kicked or banned this peer, so the server is
    /// gone from this device.
    Removed {
        server: ServerId,
        name: String,
        banned: bool,
    },
    /// Someone's profile photo changed, ours included: the checked copy in
    /// the media store, or `None` when they removed it.
    Avatar {
        peer: PublicKey,
        photo: Option<beacon_core::BlobHash>,
    },
    /// Someone's online status in a server changed; `None` when they went
    /// offline. See [`crate::Node::statuses`].
    Status {
        server: ServerId,
        peer: PublicKey,
        status: Option<PeerStatus>,
    },
}
