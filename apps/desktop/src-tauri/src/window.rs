//! Beacon's own window, and what it may show.

use anyhow::Context;
use tauri::{AppHandle, WebviewWindowBuilder, webview::NewWindowResponse};

/// Opens the main window. Made here rather than from the config alone, to
/// lock it down: it never leaves Beacon's own pages and never opens other
/// windows. Links open in the default browser.
pub fn open(app: &AppHandle) -> anyhow::Result<()> {
    let config = app
        .config()
        .app
        .windows
        .first()
        .cloned()
        .context("no window in the config")?;
    WebviewWindowBuilder::from_config(app, &config)?
        .on_navigation(is_app_url)
        .on_new_window(|url, _| {
            tracing::warn!(%url, "blocked a new window");
            NewWindowResponse::Deny
        })
        .build()?;
    Ok(())
}

/// True for Beacon's own pages (and the dev server in `cargo tauri dev`).
/// Everything else is refused: chat content must never be able to move the
/// window, which can call Beacon's commands, to another site.
pub(crate) fn is_app_url(url: &tauri::Url) -> bool {
    let ok = match url.scheme() {
        "tauri" => url.host_str() == Some("localhost"),
        "http" | "https" => {
            url.host_str() == Some("tauri.localhost")
                || (cfg!(dev) && matches!(url.host_str(), Some("localhost" | "127.0.0.1")))
        }
        "about" => url.as_str() == "about:blank",
        _ => false,
    };
    if !ok {
        tracing::warn!(%url, "blocked navigation away from Beacon");
    }
    ok
}
