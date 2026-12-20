# Automatic updates

Beacon updates itself from this repo's GitHub Releases.

- About 10 seconds after it starts, and every 3 hours after that, Beacon reads
  `latest.json` from the newest published release.
- If that version is newer, it downloads the installer for its platform in the
  background and checks its signature against the public key built into the
  app. A file that isn't signed with Beacon's private key is thrown away.
- Then **Update ready** shows in the sidebar. **Restart** installs it and
  reopens Beacon. During a call the button first asks **Leave call?**.
- Settings has a **Check for updates** link next to the version.

Which file each platform updates from:

| Platform | Update file |
|---|---|
| Windows | `Beacon_<version>_x64-setup.exe` (installs quietly with a progress bar) |
| macOS, Apple Silicon | `Beacon_aarch64.app.tar.gz` |
| macOS, Intel | `Beacon_x64.app.tar.gz` |
| Linux | `Beacon_<version>_amd64.AppImage` (the `.deb` and `.rpm` don't update themselves) |

Copies of Beacon from before automatic updates (1.0.0) can't update
themselves: install the first release with updates by hand, and every release
after that arrives on its own.

Local and debug builds have no public key, so they never check.

## One-time setup: the signing key

Releases are signed with a key pair. The **private key** stays secret, in
the repo's Actions secrets. The **public key** is built into the app. Do this
once, on your own computer:

1. Make the key pair. In PowerShell (needs [Node.js](https://nodejs.org)):

   ```powershell
   npx @tauri-apps/cli signer generate -w "$HOME\.tauri\beacon-updater.key"
   ```

   It asks for a password. Pick one and keep it somewhere safe, or press Enter
   twice for none. (Without Node.js: `cargo install tauri-cli --version "^2"`,
   then the same command starting with `cargo tauri signer generate`.)

   This writes `beacon-updater.key` (private) and `beacon-updater.key.pub`
   (public) in `C:\Users\<you>\.tauri\`.

2. On GitHub, open the repo's **Settings > Secrets and variables > Actions**.

3. On the **Secrets** tab, click **New repository secret**:
   - Name `TAURI_SIGNING_PRIVATE_KEY`. For the value, copy the private key with
     `Get-Content "$HOME\.tauri\beacon-updater.key" -Raw | Set-Clipboard`
     and paste it.
   - If you set a password: another secret named
     `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` with the password.

4. On the **Variables** tab, click **New repository variable**: name
   `UPDATER_PUBKEY`. For the value, copy the public key with
   `Get-Content "$HOME\.tauri\beacon-updater.key.pub" -Raw | Set-Clipboard`
   and paste it.

5. Back up `beacon-updater.key` (and its password) somewhere safe, like a
   password manager. **If it's lost, installed copies can never be updated
   again**: everyone would have to reinstall by hand. Never commit it or paste
   it anywhere else.

The Release workflow stops with a clear error if the secret or the variable
is missing.

## Releasing

Same as before: bump the version in `Cargo.toml` and
`apps/desktop/src-tauri/tauri.conf.json`, write `docs/releases/v<version>.md`
(the install steps for each platform are added for you, so leave those out),
merge to `main`, then **Actions > Release > Run workflow**. Once it's
published, everyone's Beacon picks it up within a few hours, or right away
when they restart it.
