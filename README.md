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
| Storage and sync | `loro`, `rusqlite` | CRDTs merge offline edits without conflicts; SQLite for local persistence |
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

## Text chat

Each server's text feed is an iroh-gossip topic whose id is the server id.

- **Messages** are signed with the author's iroh endpoint key, so peers can
  tell who wrote what even when history reaches them through a third peer.
- **History** is a loro CRDT doc per server (message id to signed message),
  stored in SQLite as a snapshot plus incremental updates.
- **Live delivery**: a new message is broadcast over gossip as a loro update.
- **Catch-up**: when two peers become gossip neighbors they run a sync over
  the `beacon/chat-sync/0` ALPN, each sending its version vector and getting
  back the history it lacks. Neighbors also re-sync every two minutes.
- **Invites** are `beacon…` tickets holding the server id, its name and a few
  peer addresses. Anyone with an invite can join and read the history.

To try two copies on one machine:

```sh
cd apps/desktop/src-tauri
BEACON_DB=/tmp/alice.db cargo tauri dev   # in one terminal
BEACON_DB=/tmp/bob.db   cargo run         # in another
```

Set `BEACON_LOCAL_ONLY=1` to skip relays and address lookup (LAN only).
