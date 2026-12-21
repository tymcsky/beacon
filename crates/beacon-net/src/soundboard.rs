//! Soundboard sounds: the board each server keeps in its feed, and the
//! clips behind it.
//!
//! Adding a sound stores its clip in the media store, like a photo, and
//! writes a signed [`Sound`] to the server's feed, so everyone's board
//! syncs like chat history. Peers fetch a clip from whoever has it the
//! first time it is needed (the app fetches the board's clips when it joins
//! the call), verified against its hash. Playing a sound in a call is a
//! small control message naming it; see `call/soundboard.rs`.

use anyhow::{Result, bail};
use beacon_core::{MAX_SOUND_BYTES, MAX_SOUND_NAME_CHARS, NewSound, ServerId, Sound, SoundId};
use beacon_core::{SoundRemoval, display_safe, now_ms};
use bytes::Bytes;

use crate::{Event, Node};

impl Node {
    /// The sounds on a server's board, oldest first.
    pub fn sounds(&self, server: ServerId) -> Result<Vec<Sound>> {
        self.store(|s| s.sounds(server))
    }

    /// Adds a clip (in the format of `beacon_media::clip`) to a server's
    /// board, for everyone. `name` is cleaned up and shortened to fit.
    pub async fn add_sound(
        &self,
        server: ServerId,
        name: &str,
        clip: Bytes,
        duration_ms: u32,
    ) -> Result<Sound> {
        if self.is_dm(server) {
            bail!("sounds belong to a server");
        }
        if clip.len() as u64 > MAX_SOUND_BYTES {
            bail!("the sound is too large to share");
        }
        let name = display_safe(name, MAX_SOUND_NAME_CHARS);
        if name.trim().is_empty() {
            bail!("give the sound a name");
        }
        let (hash, size) = self.add_media(server, clip).await?;
        let new = NewSound {
            server,
            name: &name,
            clip: hash,
            size,
            duration_ms,
            added_at_ms: now_ms(),
        };
        let sound = Sound::new(&self.inner.account, new)?;
        let update = self.store(|s| s.add_sound(&sound))?;
        let _ = self.inner.events.send(Event::Sounds { server });
        self.broadcast_update(server, update).await;
        Ok(sound)
    }

    /// Takes a sound off a server's board for everyone. Only its author or
    /// the server's owner may.
    pub async fn remove_sound(&self, server: ServerId, id: SoundId) -> Result<()> {
        let removal = SoundRemoval::new(&self.inner.account, server, id, now_ms());
        let update = self.store(|s| s.remove_sound(&removal))?;
        let _ = self.inner.events.send(Event::Sounds { server });
        self.broadcast_update(server, update).await;
        Ok(())
    }

    /// True when we may take `sound` off the board.
    pub fn may_remove_sound(&self, sound: &Sound) -> bool {
        let me = self.id();
        self.store(|s| s.may_remove_sound(sound, &me))
            .unwrap_or(false)
    }

    /// A sound's clip, fetched from peers first if this device lacks it.
    pub async fn sound_clip(&self, sound: &Sound) -> Result<Vec<u8>> {
        self.fetch_media(sound.server, sound.clip, sound.size, Some(sound.author))
            .await?;
        let (size, bytes) = self.read_media(sound.clip, (0, sound.size)).await?;
        if size != sound.size {
            bail!("the sound's clip is not the size it should be");
        }
        Ok(bytes)
    }
}
