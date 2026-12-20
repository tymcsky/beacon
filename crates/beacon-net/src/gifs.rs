//! The GIF picker's library: every GIF shared in this device's servers.
//!
//! Beacon has no GIF search service. Instead the picker offers the GIFs
//! your groups have already posted, newest first, searchable by what was
//! said around them. Nothing leaves the device to build it: it reads the
//! chat history already here.
//!
//! Re-sending a GIF from the library doesn't upload anything new: the
//! message names the same blob, which this device fetches from the server
//! it was first shared in (if it doesn't have it yet) and then serves to
//! the new server's friends like any other attachment.

use std::collections::HashMap;

use anyhow::Result;
use beacon_core::{Attachment, BlobHash, ChatMessage, PublicKey, ServerId};

use crate::Node;

/// Messages read per server when building the library.
pub const LIBRARY_HISTORY: usize = 5000;
/// Most GIFs the library returns.
pub const LIBRARY_MAX: usize = 1000;
/// Most text kept for searching one GIF.
const MAX_SEARCH_TEXT: usize = 600;

/// One GIF in the library.
#[derive(Debug, Clone, PartialEq)]
pub struct SharedGif {
    pub attachment: Attachment,
    /// Where it was last shared, and by whom: fetch it from there.
    pub server: ServerId,
    pub author: PublicKey,
    pub author_name: String,
    pub sent_at_ms: u64,
    /// How many times it was shared, across all servers.
    pub times: u32,
    /// What it was posted with (message text, file name, link), lower case,
    /// for searching.
    pub text: String,
}

impl Node {
    /// GIFs shared in any of this device's servers, newest first.
    pub fn gif_library(&self) -> Result<Vec<SharedGif>> {
        let mut messages = Vec::new();
        for s in self.servers()? {
            messages.extend(self.messages(s.id, LIBRARY_HISTORY)?);
        }
        Ok(collect(messages.iter(), LIBRARY_MAX))
    }
}

fn is_gif(a: &Attachment) -> bool {
    a.mime == "image/gif"
}

/// The GIFs in `messages`, each once, newest first.
pub(crate) fn collect<'a>(
    messages: impl IntoIterator<Item = &'a ChatMessage>,
    max: usize,
) -> Vec<SharedGif> {
    let mut by_hash: HashMap<BlobHash, SharedGif> = HashMap::new();
    for m in messages {
        let attached = m
            .attachments
            .iter()
            .filter(|a| is_gif(a))
            .map(|a| (a, None));
        // A link straight to a GIF shows as the GIF itself: it counts too.
        let linked = m.previews.iter().filter(|p| p.direct).filter_map(|p| {
            Some((
                p.image.as_ref().filter(|a| is_gif(a))?,
                Some(p.url.as_str()),
            ))
        });
        for (a, url) in attached.chain(linked) {
            let words = [m.body.as_str(), a.name.as_str(), url.unwrap_or("")];
            let entry = by_hash.entry(a.hash).or_insert_with(|| SharedGif {
                attachment: a.clone(),
                server: m.server,
                author: m.author,
                author_name: m.author_name.clone(),
                sent_at_ms: m.sent_at_ms,
                times: 0,
                text: String::new(),
            });
            entry.times += 1;
            if m.sent_at_ms >= entry.sent_at_ms {
                // The newest share is where it is fetched from: most likely
                // still online.
                entry.attachment = a.clone();
                entry.server = m.server;
                entry.author = m.author;
                entry.author_name = m.author_name.clone();
                entry.sent_at_ms = m.sent_at_ms;
            }
            for w in words {
                let w = w.trim().to_lowercase();
                if !w.is_empty()
                    && !entry.text.contains(&w)
                    && entry.text.len() + w.len() < MAX_SEARCH_TEXT
                {
                    if !entry.text.is_empty() {
                        entry.text.push('\n');
                    }
                    entry.text.push_str(&w);
                }
            }
        }
    }
    let mut out: Vec<_> = by_hash.into_values().collect();
    out.sort_by_key(|g| std::cmp::Reverse(g.sent_at_ms));
    out.truncate(max);
    out
}

#[cfg(test)]
mod tests {
    use beacon_core::{LinkPreview, SecretKey};

    use super::*;

    fn gif(n: u8, name: &str) -> Attachment {
        Attachment {
            hash: BlobHash([n; 32]),
            size: 1000 + n as u64,
            name: name.into(),
            mime: "image/gif".into(),
            width: 320,
            height: 240,
            duration_ms: 0,
            thumbnail: None,
        }
    }

    fn msg(
        key: &SecretKey,
        server: ServerId,
        body: &str,
        at: u64,
        atts: Vec<Attachment>,
    ) -> ChatMessage {
        ChatMessage::with_media(key, server, "tyler", body, atts, vec![], at).unwrap()
    }

    #[test]
    fn collects_each_gif_once_newest_first() {
        let key = SecretKey::generate();
        let friend = SecretKey::generate();
        let (a, b) = (ServerId::random(), ServerId::random());
        let mut photo = gif(9, "shot.png");
        photo.mime = "image/png".into();
        let msgs = vec![
            msg(
                &key,
                a,
                "When the raid wipes",
                10,
                vec![gif(1, "wipe.gif"), photo],
            ),
            msg(&friend, b, "gg", 30, vec![gif(2, "dance.gif")]),
            ChatMessage::with_media(
                &friend,
                b,
                "sam",
                "again lol",
                vec![gif(1, "wipe.gif")],
                vec![],
                20,
            )
            .unwrap(),
            msg(&key, a, "just text", 40, vec![]),
        ];
        let lib = collect(&msgs, 100);
        assert_eq!(lib.len(), 2, "the photo and the repeat are left out");

        assert_eq!(lib[0].attachment.hash, BlobHash([2; 32]));
        let wipe = &lib[1];
        assert_eq!(wipe.attachment.hash, BlobHash([1; 32]));
        assert_eq!(wipe.times, 2);
        // Fetched from where it was shared last.
        assert_eq!(
            (wipe.server, wipe.author_name.as_str(), wipe.sent_at_ms),
            (b, "sam", 20)
        );
        assert_eq!(wipe.author, friend.public());
        // Searchable by everything it was posted with.
        assert!(wipe.text.contains("when the raid wipes"));
        assert!(wipe.text.contains("again lol"));
        assert!(wipe.text.contains("wipe.gif"));
        assert_eq!(wipe.text.matches("wipe.gif").count(), 1);
    }

    #[test]
    fn counts_links_straight_to_gifs() {
        let key = SecretKey::generate();
        let s = ServerId::random();
        let link = |url: &str, direct: bool, image: Attachment| LinkPreview {
            url: url.into(),
            site_name: "example.com".into(),
            title: String::new(),
            description: String::new(),
            image: Some(image),
            direct,
            large_image: false,
        };
        let mut card_image = gif(4, "og.gif");
        card_image.mime = "image/jpeg".into();
        let m = ChatMessage::with_media(
            &key,
            s,
            "tyler",
            "https://example.com/party-parrot.gif https://example.com/page",
            vec![],
            vec![
                link(
                    "https://example.com/party-parrot.gif",
                    true,
                    gif(3, "party-parrot.gif"),
                ),
                // A page's card image is not a GIF someone shared.
                link("https://example.com/page", false, gif(5, "hero.gif")),
                link("https://example.com/x.jpg", true, card_image),
            ],
            5,
        )
        .unwrap();
        let lib = collect([&m], 100);
        assert_eq!(lib.len(), 1);
        assert_eq!(lib[0].attachment.hash, BlobHash([3; 32]));
        assert!(lib[0].text.contains("party-parrot"));
    }

    #[test]
    fn keeps_the_newest_when_over_the_limit() {
        let key = SecretKey::generate();
        let s = ServerId::random();
        let msgs: Vec<_> = (1..=5u8)
            .map(|n| msg(&key, s, "", n as u64, vec![gif(n, "x.gif")]))
            .collect();
        let lib = collect(&msgs, 3);
        let hashes: Vec<_> = lib.iter().map(|g| g.attachment.hash.0[0]).collect();
        assert_eq!(hashes, [5, 4, 3]);
    }
}
