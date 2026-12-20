"""Writes latest.json, the file installed copies of Beacon check for updates.

Usage: latest_json.py <version> <notes-file> <base-url> <sig-dir> <out-file>

<sig-dir> holds the release's .sig files, which the build jobs upload next to
each update bundle. Each platform gets the bundle that its updater installs:

  windows-x86_64   Beacon_<v>_x64-setup.exe   (NSIS installer)
  darwin-aarch64   Beacon_aarch64.app.tar.gz  (Apple Silicon)
  darwin-x86_64    Beacon_x64.app.tar.gz      (Intel)
  linux-x86_64     Beacon_<v>_amd64.AppImage
"""

import datetime
import json
import pathlib
import sys
import urllib.parse


def platform(bundle: str) -> str | None:
    if bundle.endswith("-setup.exe"):
        return "windows-x86_64"
    if bundle.endswith(".app.tar.gz"):
        if "aarch64" in bundle:
            return "darwin-aarch64"
        if "x64" in bundle or "x86_64" in bundle:
            return "darwin-x86_64"
    if bundle.endswith(".AppImage"):
        return "linux-x86_64"
    return None


def main() -> None:
    version, notes_file, base_url, sig_dir, out = sys.argv[1:]
    platforms = {}
    for sig in sorted(pathlib.Path(sig_dir).glob("*.sig")):
        bundle = sig.name.removesuffix(".sig")
        key = platform(bundle)
        if key is None:
            continue
        if key in platforms:
            sys.exit(f"two update bundles for {key}: {platforms[key]['url']} and {bundle}")
        platforms[key] = {
            "signature": sig.read_text().strip(),
            "url": f"{base_url}/{urllib.parse.quote(bundle)}",
        }
    expected = {"windows-x86_64", "darwin-aarch64", "darwin-x86_64", "linux-x86_64"}
    missing = expected - platforms.keys()
    if missing:
        sys.exit(f"no signed update bundle for: {', '.join(sorted(missing))}")
    doc = {
        "version": version,
        "notes": pathlib.Path(notes_file).read_text(),
        "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "platforms": platforms,
    }
    pathlib.Path(out).write_text(json.dumps(doc, indent=2) + "\n")
    for key, p in sorted(platforms.items()):
        print(f"{key}: {p['url']}")


if __name__ == "__main__":
    main()
