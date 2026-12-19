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
| Desktop UI | Tauri v2, or `egui` / `iced` | Still to be decided |

## Workspace layout

```
crates/
  beacon-core   shared types (servers, members, messages)
  beacon-net    iroh connections and gossip topics
  beacon-media  audio/video capture, encoding and transport
  beacon-store  CRDT chat history and SQLite persistence
```

A UI crate will be added once the UI framework is chosen.

## Building

```sh
cargo build
```
