# Beacon

A peer-to-peer, simplified Discord written in Rust, built for gaming with a
group of friends: group video chat and screensharing first, text second.

## Scope

- Each **server** has exactly **one voice/video call** and **one text feed**.
- No central backend: peers connect directly, with NAT hole-punching.
- Chat history syncs between peers when they come back online.

## Planned stack

| Layer | Crates | Why |
|---|---|---|
| P2P networking | `iroh`, `iroh-gossip` | QUIC connections, hole-punching and pub/sub rooms out of the box |
| Voice and video | `cpal`, `opus`, `webrtc` | Cross-platform audio I/O, low-latency voice codec, jitter buffers and P2P media streams |
| Storage and sync | `automerge` or `loro`, `rusqlite` | CRDTs merge offline edits without conflicts; SQLite for local persistence |
| Desktop UI | Tauri v2 | Discord-style HTML/CSS/JS frontend in a native webview, backed by the Rust crates; no web hosting needed |

## Workspace layout

```
apps/
  desktop/
    src-tauri   Tauri v2 app (beacon-desktop binary)
    ui          static HTML/CSS/JS frontend
crates/
  beacon-core   shared types (servers, members, messages)
  beacon-net    iroh connections and gossip topics
  beacon-media  audio/video capture, encoding and transport
  beacon-store  CRDT chat history and SQLite persistence
```

## Building

Install the [Tauri v2 prerequisites](https://v2.tauri.app/start/prerequisites/)
for your OS. On Debian/Ubuntu:

```sh
sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev \
  libayatana-appindicator3-dev libsoup-3.0-dev
```

Then:

```sh
cargo build                      # whole workspace
cargo install tauri-cli --version "^2"
cd apps/desktop/src-tauri
cargo tauri dev                  # run the desktop app
```
