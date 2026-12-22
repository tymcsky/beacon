#!/usr/bin/env bash
# Installs the APK that was just built on the running emulator, with its
# permissions allowed, and runs smoke.js on it. Screenshots go to $1.
set -euo pipefail
cd "$(dirname "$0")/../.."

adb install -r src-tauri/gen/android/app/build/outputs/apk/universal/release/app-universal-release.apk
for permission in POST_NOTIFICATIONS RECORD_AUDIO CAMERA; do
  adb shell pm grant app.beacon.desktop "android.permission.$permission"
done
if ! node tests/android/smoke.js "$1"; then
  adb logcat -d | grep -E "RustStdout|AndroidRuntime|chromium|Tauri" | tail -80
  exit 1
fi
