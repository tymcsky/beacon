//! Shared types for Beacon: servers, members and messages.

/// A Beacon "server": a group of friends with one text feed and one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub id: ServerId,
    pub name: String,
}

/// Opaque server identifier (will map to an iroh-gossip topic).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ServerId(pub [u8; 32]);

/// A single message in a server's text feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub author: String,
    pub body: String,
    pub sent_at_ms: u64,
}
