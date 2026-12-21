//! Which video codecs everyone in the call can decode.
//!
//! Each caller says which codec families its app can decode (AV1 and H.265
//! only where its GPU decodes them). A sender uses a codec every other
//! caller can decode, so newer codecs are used only when the whole call can
//! take them; a friend joining who can't makes the sender fall back.

use super::*;

/// What a caller decodes that never said: versions from before this have
/// decoded H.264 and VP8 since video began.
const LEGACY_DECODERS: [&str; 2] = ["avc1", "vp8"];
/// Most codec families taken from a peer, and the longest name.
const MAX_FAMILIES: usize = 8;
const MAX_FAMILY_CHARS: usize = 8;
/// How long a new peer that hasn't said what it decodes is left out, before
/// it is taken for an older version. Ours goes right after the hello, so a
/// current version says within a round trip; counting it as older meanwhile
/// would make every sender fall back at each join.
const DECODERS_GRACE: Duration = Duration::from_secs(4);

/// A peer's list of codec families with anything odd left out.
pub(super) fn checked(families: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for f in families {
        let ok = !f.is_empty()
            && f.len() <= MAX_FAMILY_CHARS
            && f.bytes().all(|b| b.is_ascii_alphanumeric());
        if ok && !out.contains(&f) && out.len() < MAX_FAMILIES {
            out.push(f);
        }
    }
    out
}

/// The families every peer decodes, given each peer's list (`None` for one
/// that never said). `None` if there are no peers: anything goes.
fn common(peers: impl IntoIterator<Item = Option<Vec<String>>>) -> Option<Vec<String>> {
    let legacy = || LEGACY_DECODERS.map(String::from).to_vec();
    peers.into_iter().fold(None, |acc, peer| {
        let peer = peer.unwrap_or_else(legacy);
        Some(match acc {
            None => peer,
            Some(acc) => acc.into_iter().filter(|f| peer.contains(f)).collect(),
        })
    })
}

impl Call {
    /// Says which codec families our app decodes, to everyone in the call
    /// now and later.
    pub fn set_decoders(&self, families: Vec<String>) {
        let families = checked(families);
        *self.0.decoders.lock().unwrap() = families.clone();
        for link in self.0.links.lock().unwrap().values() {
            let _ = link.shared.control.try_send(Control::Decoders {
                families: families.clone(),
            });
        }
    }

    /// The codec families everyone else in the call decodes (`None` while
    /// we are alone).
    pub fn common_decoders(&self) -> Option<Vec<String>> {
        self.0.current_common_decoders()
    }
}

impl CallState {
    fn current_common_decoders(&self) -> Option<Vec<String>> {
        let lists: Vec<_> = self
            .links
            .lock()
            .unwrap()
            .values()
            .filter_map(|l| {
                let said = l.shared.decoders.lock().unwrap().clone();
                let waiting = said.is_none() && l.shared.up_since.elapsed() < DECODERS_GRACE;
                (!waiting).then_some(said)
            })
            .collect();
        common(lists)
    }

    /// Tells the app when what everyone decodes changed: someone joined,
    /// left or said what they decode, or an older version's grace ran out
    /// (checked every call tick).
    pub(super) fn decoders_changed(&self) {
        let now = self.current_common_decoders();
        let mut last = self.common_decoders.lock().unwrap();
        if last.as_ref() != Some(&now) {
            *last = Some(now.clone());
            drop(last);
            self.emit(CallEvent::Decoders { families: now });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(families: &[&str]) -> Option<Vec<String>> {
        Some(families.iter().map(|f| f.to_string()).collect())
    }

    #[test]
    fn alone_anything_goes() {
        assert_eq!(common([]), None);
    }

    #[test]
    fn only_what_everyone_decodes_is_common() {
        let got = common([list(&["av01", "hvc1", "avc1"]), list(&["hvc1", "avc1"])]);
        assert_eq!(got, list(&["hvc1", "avc1"]));
    }

    #[test]
    fn an_older_version_means_h264_or_vp8() {
        let got = common([list(&["av01", "hvc1", "avc1", "vp8"]), None]);
        assert_eq!(got, list(&["avc1", "vp8"]));
    }

    #[test]
    fn odd_families_from_a_peer_are_left_out() {
        let many: Vec<String> = (0..20).map(|i| format!("c{i}")).collect();
        assert_eq!(checked(many).len(), MAX_FAMILIES);
        let odd = vec![
            "".into(),
            "av01".into(),
            "av01".into(),
            "a v1".into(),
            "waytoolongname".into(),
        ];
        assert_eq!(checked(odd), ["av01"]);
    }
}
