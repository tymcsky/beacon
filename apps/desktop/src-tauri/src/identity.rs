//! Backing up and restoring your identity (Settings > Identity backup).
//!
//! A backup is a small text file with your key, name and servers, written
//! to the Downloads folder. Restoring one replaces this device's identity
//! and restarts the app, since networking runs under the key.
//!
//! Linking does the same over the network: one PC makes a one-time code,
//! the other enters it and becomes the same account (see
//! [`beacon_net::devices`]).

use std::path::PathBuf;

use beacon_net::Node;
use serde::Serialize;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_opener::OpenerExt;

use crate::{CmdResult, call, err};

#[derive(Serialize)]
pub struct SavedBackup {
    path: String,
    file_name: String,
}

/// Writes a backup to the Downloads folder (or the app's data folder when
/// there is none) and returns where.
#[tauri::command]
pub fn backup_identity(
    app: AppHandle,
    node: State<'_, Node>,
    password: String,
) -> CmdResult<SavedBackup> {
    let text = node.backup_identity(&password).map_err(err)?;
    let dir = app
        .path()
        .download_dir()
        .or_else(|_| app.path().app_data_dir())
        .map_err(err)?;
    std::fs::create_dir_all(&dir).map_err(err)?;
    let name = file_safe(&node.display_name().unwrap_or_default());
    let day = date(beacon_core::now_ms());
    let path = unused(dir.join(format!("Beacon identity - {name} - {day}.txt")));
    std::fs::write(&path, text).map_err(err)?;
    tracing::info!(path = %path.display(), protected = !password.is_empty(), "identity backed up");
    Ok(SavedBackup {
        file_name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: path.to_string_lossy().into_owned(),
    })
}

/// Shows a saved backup in the file manager.
#[tauri::command]
pub fn reveal_backup(app: AppHandle, path: String) -> CmdResult<()> {
    let path = PathBuf::from(path);
    // Only our own backup files.
    let ours = path
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("Beacon identity - "));
    if !ours {
        return Err("not a Beacon backup".into());
    }
    app.opener().reveal_item_in_dir(path).map_err(err)
}

#[derive(Serialize)]
pub struct BackupInfo {
    needs_password: bool,
}

/// Looks at a picked file before restoring: is it a backup, and does it
/// need a password?
#[tauri::command]
pub fn inspect_backup(text: String) -> CmdResult<BackupInfo> {
    let needs_password = beacon_store::Identity::needs_password(&text).map_err(err)?;
    Ok(BackupInfo { needs_password })
}

/// Restores a backup over this device's identity, then restarts the app.
#[tauri::command]
pub async fn restore_identity(
    app: AppHandle,
    node: State<'_, Node>,
    text: String,
    password: String,
) -> CmdResult<()> {
    let node = node.inner().clone();
    let identity = node.restore_identity(&text, &password).map_err(err)?;
    tracing::info!(
        id = %identity.id().fmt_short(),
        servers = identity.servers.len(),
        "identity restored, restarting"
    );
    app.state::<call::CallApp>().inner().leave();
    let _ = node.shutdown().await;
    app.restart();
}

/// A one-time code that lets another PC join this account.
#[tauri::command]
pub async fn link_code(node: State<'_, Node>) -> CmdResult<String> {
    Ok(node.link_code().await.map_err(err)?.to_string())
}

/// Joins the account of the PC that made `code`, then restarts.
#[tauri::command]
pub async fn link_device(app: AppHandle, node: State<'_, Node>, code: String) -> CmdResult<()> {
    let node = node.inner().clone();
    let identity = node.link_with(&code).await.map_err(err)?;
    tracing::info!(
        id = %identity.id().fmt_short(),
        servers = identity.servers.len(),
        "linked to an account, restarting"
    );
    app.state::<call::CallApp>().inner().leave();
    let _ = node.shutdown().await;
    app.restart();
}

/// A name that is safe in a file name on every OS.
fn file_safe(name: &str) -> String {
    let s: String = name
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c => c,
        })
        .take(40)
        .collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() { "me".into() } else { s }
}

/// `path`, or `path (2)`, `path (3)`... if it exists.
fn unused(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    (2..)
        .map(|n| path.with_file_name(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .expect("some number is free")
}

/// YYYY-MM-DD (UTC) for a Unix time in milliseconds.
fn date(ms: u64) -> String {
    // Howard Hinnant's days-to-civil.
    let z = (ms / 86_400_000) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_names() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_797_760_800_000), "2026-12-20");
        assert_eq!(date(951_782_400_000), "2000-02-29");
        assert_eq!(file_safe("a/b:c?"), "a_b_c_");
        assert_eq!(file_safe("..."), "me");
    }
}
