# The Android app

Beacon for Android is the same app as on a computer, in one APK that people
download from the Releases page and open on their phone. It isn't on the Play
Store. It needs Android 8 or newer on a 64-bit ARM phone, which is nearly
every phone from the last several years.

## What a phone does differently

- One panel at a time: the list of Beacons, or what you picked from it. The
  Back button goes back to the list.
- No screensharing, overlay, push-to-talk or game detection. You can watch
  friends' screenshares.
- A call keeps going with the screen off or another app open, and shows a
  notification while it does.
- Outside a call, Android pauses Beacon soon after you leave it. There is no
  server to wake it, so messages arrive when you open it again.
- The camera follows how the phone is held, if Android's auto-rotate is on. The
  round button on your own picture switches between front and back.
- It doesn't pass friends' screenshares on, to save battery and mobile data.
- It doesn't update itself. **Settings > App & updates > Get the newest
  version** opens the Releases page; installing the newer APK over the old one
  keeps your account and history.

To use your account on a phone, open **Settings > App & updates > Link another
device** on your computer and scan the code with the phone.

## One-time setup: the signing key

Android only installs an update that is signed with the same key as the app
it replaces. **If the key is lost, everyone has to uninstall Beacon and start
over, so keep a copy somewhere safe.** Do this once, on your own computer:

1. Make the key. `keytool` comes with Java (`winget install
   EclipseAdoptium.Temurin.21.JDK`, then open a new PowerShell window):

   ```powershell
   keytool -genkeypair -v -keystore "$HOME\beacon.jks" -storetype PKCS12 -alias beacon -keyalg RSA -keysize 4096 -validity 20000 -dname "CN=Beacon"
   ```

   It asks for a password. Pick one and save it with the file.

2. On GitHub, open the repo's **Settings > Secrets and variables > Actions**
   and add two repository secrets:
   - `ANDROID_KEYSTORE_BASE64`: copy the value with
     `[Convert]::ToBase64String([IO.File]::ReadAllBytes("$HOME\beacon.jks")) | Set-Clipboard`
   - `ANDROID_KEYSTORE_PASSWORD`: the password.

3. Back up `beacon.jks` and the password outside GitHub, which never shows a
   secret again. Never commit the file.

From then on every release has `Beacon_<version>_android.apk`. Without the
secrets a release still works, with no APK in it.

To try one before releasing, run the Release workflow with **Test build only**
ticked, then open the finished run in your phone's browser, signed in to
GitHub, and download the APK under **Artifacts**. Until the secrets are set, a
test build is signed with a throwaway key: uninstall it before installing any
other build, which erases Beacon's data on the phone.

## Building it yourself

Install [Android Studio](https://developer.android.com/studio) with an NDK,
set `ANDROID_HOME` and `NDK_HOME`, and add the Rust target:

```sh
rustup target add aarch64-linux-android
cd apps/desktop && npm ci
npm run tauri -- android dev                              # on a connected phone
npm run tauri -- android build --apk --target aarch64     # an APK
```

The Android project is in `apps/desktop/src-tauri/gen/android`. What Rust asks
of Android (the microphone, the call notification, saving a file) goes through
`PhonePlugin.kt`, called from `src/shell/phone.rs`.

Every pull request that touches the app also runs it in an emulator on GitHub
(`.github/workflows/android-check.yml`), which sets a name, chats, calls and
turns on the camera. Its screenshots are attached to the run.
