//! Backing up and restoring this device's identity.
//!
//! A backup holds what makes you *you* to your friends and what you need to
//! find them again: the secret key behind your id, your display name, and
//! the servers you are in with a few peers seen in each. Chat history and
//! media are not in it: they sync back from friends once you rejoin.
//!
//! The file is text, so it survives being emailed or pasted:
//!
//! ```text
//! BEACON IDENTITY BACKUP v1
//! <base64 of the postcard-encoded envelope>
//! ```
//!
//! The envelope is always encrypted with ChaCha20-Poly1305 under a key
//! derived from the password with Argon2id. With no password the key comes
//! from an empty one, which only guards against corruption; the envelope
//! records which it was, so a restore knows whether to ask.

use argon2::Argon2;
use beacon_core::{DeviceCert, PublicKey, SecretKey, Server};
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit,
    aead::{Aead, Payload},
};
use serde::{Deserialize, Serialize};

use crate::{Result, Store};

const HEADER: &str = "BEACON IDENTITY BACKUP v1";
/// Peers kept per server: enough to find someone online.
const PEERS_PER_SERVER: usize = 16;
/// Largest backup accepted, so a wrong file can't eat memory.
pub const MAX_BACKUP_BYTES: usize = 4 * 1024 * 1024;

/// Why a backup couldn't be read.
#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("this isn't a Beacon identity backup")]
    NotABackup,
    #[error("this backup needs its password")]
    NeedsPassword,
    #[error("wrong password, or the backup is damaged")]
    WrongPassword,
    #[error("the backup is damaged")]
    Damaged,
}

/// What a backup holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    secret_key: [u8; 32],
    pub display_name: Option<String>,
    pub servers: Vec<BackedUpServer>,
    pub created_at_ms: u64,
    /// Certificates of the account's devices, so a new one can reach them
    /// all. Older versions ignore them.
    devices: Vec<DeviceCert>,
}

/// What a backup from before device certificates holds.
#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize)]
struct IdentityV1 {
    secret_key: [u8; 32],
    display_name: Option<String>,
    servers: Vec<BackedUpServer>,
    created_at_ms: u64,
}

impl From<IdentityV1> for Identity {
    fn from(old: IdentityV1) -> Self {
        Self {
            secret_key: old.secret_key,
            display_name: old.display_name,
            servers: old.servers,
            created_at_ms: old.created_at_ms,
            devices: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackedUpServer {
    pub server: Server,
    pub peers: Vec<PublicKey>,
}

impl Identity {
    pub fn secret_key(&self) -> SecretKey {
        SecretKey::from_bytes(&self.secret_key)
    }

    pub fn id(&self) -> PublicKey {
        self.secret_key().public()
    }

    /// Encodes the backup as text, encrypted with `password` (empty for
    /// none).
    pub fn to_text(&self, password: &str) -> String {
        let plain = postcard::to_stdvec(self).expect("postcard encoding to a Vec cannot fail");
        Self::seal(&plain, password)
    }

    fn seal(plain: &[u8], password: &str) -> String {
        let salt: [u8; 16] = rand_bytes();
        let nonce: [u8; 12] = rand_bytes();
        let cipher = cipher(password, &salt);
        let ciphertext = cipher
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: plain,
                    aad: HEADER.as_bytes(),
                },
            )
            .expect("encrypting to a Vec cannot fail");
        let envelope = Envelope {
            protected: !password.is_empty(),
            salt,
            nonce,
            ciphertext,
        };
        let bytes = postcard::to_stdvec(&envelope).expect("postcard encoding to a Vec cannot fail");
        let body = data_encoding::BASE64.encode(&bytes);
        // Wrapped, so it pastes cleanly anywhere.
        let mut out = format!("{HEADER}\n");
        for line in body.as_bytes().chunks(76) {
            out.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
            out.push('\n');
        }
        out
    }

    /// Whether a backup's text asks for a password, without opening it.
    pub fn needs_password(text: &str) -> Result<bool, BackupError> {
        Ok(envelope(text)?.protected)
    }

    /// Reads a backup made by [`Identity::to_text`].
    pub fn from_text(text: &str, password: &str) -> Result<Self, BackupError> {
        let envelope = envelope(text)?;
        if envelope.protected && password.is_empty() {
            return Err(BackupError::NeedsPassword);
        }
        // A password typed for an unprotected backup is ignored.
        let password = if envelope.protected { password } else { "" };
        let plain = cipher(password, &envelope.salt)
            .decrypt(
                (&envelope.nonce).into(),
                Payload {
                    msg: &envelope.ciphertext,
                    aad: HEADER.as_bytes(),
                },
            )
            .map_err(|_| {
                if envelope.protected {
                    BackupError::WrongPassword
                } else {
                    BackupError::Damaged
                }
            })?;
        // Later versions add fields at the end.
        postcard::from_bytes(&plain)
            .or_else(|_| postcard::from_bytes::<IdentityV1>(&plain).map(Into::into))
            .map_err(|_| BackupError::Damaged)
    }
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    protected: bool,
    salt: [u8; 16],
    nonce: [u8; 12],
    ciphertext: Vec<u8>,
}

fn envelope(text: &str) -> Result<Envelope, BackupError> {
    if text.len() > MAX_BACKUP_BYTES {
        return Err(BackupError::NotABackup);
    }
    let text = text.trim_start_matches('\u{feff}').trim();
    let body = text.strip_prefix(HEADER).ok_or(BackupError::NotABackup)?;
    let body: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = data_encoding::BASE64
        .decode(body.as_bytes())
        .map_err(|_| BackupError::Damaged)?;
    postcard::from_bytes(&bytes).map_err(|_| BackupError::Damaged)
}

fn cipher(password: &str, salt: &[u8; 16]) -> ChaCha20Poly1305 {
    let mut key = [0u8; 32];
    // Argon2id with the crate's defaults (19 MiB, 2 passes): well under a
    // second, and slow enough to make guessing a password expensive.
    Argon2::default()
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .expect("salt and output lengths are valid");
    ChaCha20Poly1305::new((&key).into())
}

fn rand_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).expect("the OS has a random source");
    out
}

impl Store {
    /// Everything a backup holds, from this device.
    pub fn export_identity(&self) -> Result<Identity> {
        let mut servers = Vec::new();
        for server in self.servers()? {
            let peers = self.peers(server.id, PEERS_PER_SERVER)?;
            servers.push(BackedUpServer { server, peers });
        }
        Ok(Identity {
            secret_key: self.secret_key()?.to_bytes(),
            display_name: self.display_name()?,
            servers,
            created_at_ms: beacon_core::now_ms(),
            devices: self.own_certs()?,
        })
    }

    /// Makes this device the backed-up identity: its key and name, plus its
    /// servers alongside the ones already here. Servers deleted by their
    /// owner are skipped. Takes effect when the node next starts.
    ///
    /// This PC keeps an endpoint key of its own, so it can be online at the
    /// same time as the account's other PCs; see [`beacon_core::DeviceCert`].
    pub fn restore_identity(&mut self, identity: &Identity) -> Result<()> {
        if self.secret_key()?.to_bytes() != identity.secret_key {
            // What the old account's devices shared isn't the new one's.
            self.clear_account_entries()?;
            if self.kv_get("device_key")?.is_none() {
                // A fresh endpoint key rather than the old account's: that
                // one still means the old account to everyone who knew it.
                self.kv_set("device_key", &SecretKey::generate().to_bytes())?;
            }
        }
        self.kv_set("secret_key", &identity.secret_key)?;
        if let Some(name) = &identity.display_name
            && name.chars().count() <= beacon_core::MAX_NAME_CHARS
        {
            self.set_display_name(name)?;
        }
        for cert in &identity.devices {
            // Only its own devices: a cert says nothing about anyone else.
            if cert.account == identity.id() && cert.verify().is_ok() {
                self.save_device(cert)?;
            }
        }
        let me = self.device_key()?.public();
        for s in &identity.servers {
            if self.is_deleted(s.server.id)? {
                continue;
            }
            self.add_server(&s.server)?;
            for peer in &s.peers {
                if *peer != me {
                    self.add_peer(s.server.id, *peer)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> (Store, Identity) {
        let mut store = Store::open_in_memory().unwrap();
        store.set_display_name("alice").unwrap();
        let me = store.secret_key().unwrap().public();
        let server = Server::create(me, "squad");
        store.add_server(&server).unwrap();
        let friend = SecretKey::generate().public();
        store.add_peer(server.id, friend).unwrap();
        let id = store.export_identity().unwrap();
        (store, id)
    }

    #[test]
    fn roundtrip_with_and_without_password() {
        let (_, id) = identity();
        let text = id.to_text("hunter22");
        assert!(text.starts_with(HEADER));
        assert!(Identity::needs_password(&text).unwrap());
        assert!(matches!(
            Identity::from_text(&text, ""),
            Err(BackupError::NeedsPassword)
        ));
        assert!(matches!(
            Identity::from_text(&text, "hunter2"),
            Err(BackupError::WrongPassword)
        ));
        assert_eq!(Identity::from_text(&text, "hunter22").unwrap(), id);

        let open = id.to_text("");
        assert!(!Identity::needs_password(&open).unwrap());
        // Pasting mangles whitespace; that's fine.
        let mangled = open.replace('\n', "\r\n  ");
        assert_eq!(Identity::from_text(&mangled, "anything").unwrap(), id);
        assert!(matches!(
            Identity::from_text("hello", ""),
            Err(BackupError::NotABackup)
        ));
        // Flip one character of the encrypted part.
        let mut damaged = open.clone().into_bytes();
        let i = damaged.len() - 10;
        damaged[i] = if damaged[i] == b'A' { b'B' } else { b'A' };
        let damaged = String::from_utf8(damaged).unwrap();
        assert!(matches!(
            Identity::from_text(&damaged, ""),
            Err(BackupError::Damaged)
        ));
    }

    #[test]
    fn backups_work_across_versions() {
        let (_, id) = identity();
        let old = IdentityV1 {
            secret_key: id.secret_key,
            display_name: id.display_name.clone(),
            servers: id.servers.clone(),
            created_at_ms: id.created_at_ms,
        };
        let plain = postcard::to_stdvec(&old).unwrap();
        let text = Identity::seal(&plain, "hunter22");
        assert_eq!(Identity::from_text(&text, "hunter22").unwrap(), id);

        // The other way: an older version stops reading before the devices.
        let mut linked = id.clone();
        let device = SecretKey::generate();
        linked.devices = vec![DeviceCert::new(&id.secret_key(), &device, 1)];
        let new = postcard::to_stdvec(&linked).unwrap();
        let read: IdentityV1 = postcard::from_bytes(&new).unwrap();
        assert_eq!(read.servers, id.servers);

        // Restoring learns of the account's other devices.
        let mut fresh = Store::open_in_memory().unwrap();
        fresh.restore_identity(&linked).unwrap();
        let known = fresh.devices_of(&id.id()).unwrap();
        assert_eq!(known, [id.id(), device.public()]);
    }

    #[test]
    fn restore_brings_back_key_name_and_servers() {
        let (old, id) = identity();
        let mut fresh = Store::open_in_memory().unwrap();
        let other = Server::create(fresh.secret_key().unwrap().public(), "other");
        fresh.add_server(&other).unwrap();
        fresh.restore_identity(&id).unwrap();
        assert_eq!(
            fresh.secret_key().unwrap().public(),
            old.secret_key().unwrap().public()
        );
        // This PC gets an endpoint key of its own, so both can be online.
        let device = fresh.device_key().unwrap().public();
        assert_ne!(device, old.device_key().unwrap().public());
        assert_ne!(device, old.secret_key().unwrap().public());
        assert_eq!(fresh.display_name().unwrap().as_deref(), Some("alice"));
        let servers = fresh.servers().unwrap();
        assert_eq!(servers.len(), 2, "servers already here are kept");
        let squad = &id.servers[0];
        assert!(servers.contains(&squad.server));
        assert_eq!(fresh.peers(squad.server.id, 10).unwrap(), squad.peers);
    }
}
