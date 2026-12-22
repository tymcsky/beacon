//! Which endpoints speak for which account, from the certificates devices
//! show; see [`beacon_core::DeviceCert`].

use beacon_core::{DeviceCert, PublicKey};
use rusqlite::{OptionalExtension, params};

use crate::{Result, Store};

impl Store {
    /// Keeps a checked device certificate. A device belongs to one account:
    /// the newest certificate for it wins.
    pub fn save_device(&self, cert: &DeviceCert) -> Result<bool> {
        cert.verify()?;
        if cert.device == cert.account {
            return Ok(false);
        }
        let changed = self.conn.execute(
            "INSERT INTO devices (device, account, cert, seen_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(device) DO UPDATE SET account = excluded.account,
                 cert = excluded.cert, seen_at = excluded.seen_at
             WHERE excluded.account != devices.account OR excluded.seen_at > devices.seen_at + 3600000",
            params![
                &cert.device.as_bytes()[..],
                &cert.account.as_bytes()[..],
                cert.to_bytes(),
                beacon_core::now_ms() as i64
            ],
        )? > 0;
        Ok(changed)
    }

    /// The account an endpoint speaks for: from its certificate, or the
    /// endpoint itself when it has none.
    pub fn account_of(&self, device: &PublicKey) -> Result<PublicKey> {
        let cert: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT cert FROM devices WHERE device = ?1",
                [&device.as_bytes()[..]],
                |r| r.get(0),
            )
            .optional()?;
        Ok(cert
            .and_then(|c| DeviceCert::from_bytes(&c).ok())
            .filter(|c| c.device == *device)
            .map_or(*device, |c| c.account))
    }

    /// Every endpoint known to speak for `account`, the account's own key
    /// first, then its other PCs, most recently seen first.
    pub fn devices_of(&self, account: &PublicKey) -> Result<Vec<PublicKey>> {
        let mut stmt = self.conn.prepare(
            "SELECT cert FROM devices WHERE account = ?1 ORDER BY seen_at DESC LIMIT 16",
        )?;
        let rows = stmt.query_map([&account.as_bytes()[..]], |r| r.get::<_, Vec<u8>>(0))?;
        let mut out = vec![*account];
        for row in rows {
            if let Ok(c) = DeviceCert::from_bytes(&row?)
                && c.account == *account
            {
                out.push(c.device);
            }
        }
        Ok(out)
    }

    /// Certificates of this account's devices, this one's included.
    pub fn own_certs(&self) -> Result<Vec<DeviceCert>> {
        let account = self.secret_key()?;
        let device = self.device_key()?;
        let mut stmt = self.conn.prepare(
            "SELECT cert FROM devices WHERE account = ?1 ORDER BY seen_at DESC LIMIT 16",
        )?;
        let rows = stmt.query_map([&account.public().as_bytes()[..]], |r| {
            r.get::<_, Vec<u8>>(0)
        })?;
        let mut certs = Vec::new();
        for row in rows {
            certs.extend(DeviceCert::from_bytes(&row?).ok());
        }
        certs.retain(|c| c.account == account.public() && c.device != device.public());
        if device.public() != account.public() {
            certs.push(DeviceCert::new(&account, &device, beacon_core::now_ms()));
        }
        Ok(certs)
    }
}
