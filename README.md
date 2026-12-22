# Beacon

A peer-to-peer group chat app written in Rust, built for gaming with a group
of friends: group video chat and screensharing first, text second.

## Scope

- Each **server** has exactly **one voice/video call** and **one text feed**.
- No central backend: peers connect directly, with NAT hole-punching.
- Chat history syncs between peers when they come back online.

## Planned stack

| Layer | Crates | Why |
|---|---|---|
| P2P networking | `iroh`, `iroh-gossip` | QUIC connections, hole-punching and pub/sub rooms out of the box |
| Voice | `cpal`, Opus (`unsafe-libopus`), `nnnoiseless`, `sonora` | Native audio I/O, low-latency voice codec, RNNoise noise suppression, WebRTC AEC3 echo cancellation; our own jitter buffer and mixer |
| Video and screenshare | WebCodecs in the webview, iroh QUIC | Hardware H.264 encode/decode where available; frames ride the same iroh connections as everything else |
| Photos, GIFs, videos | `iroh-blobs` | BLAKE3-verified blob transfer between peers; every peer that has a file can serve it |
| Storage and sync | `loro`, `rusqlite` | CRDTs merge offline edits without conflicts; SQLite for local persistence |
| UI | Tauri v2 | HTML/CSS/JS frontend in a native webview on computers and Android phones, backed by the Rust crates; no web hosting needed |

## Workspace layout

```
apps/
  desktop/
    src-tauri   Tauri v2 app (beacon-desktop binary)
    ui          static HTML/CSS/JS frontend
crates/
  beacon-core   shared types (servers, members, messages)
  beacon-net    iroh connections and gossip topics
  beacon-media  voice: capture, noise suppression, Opus, jitter buffer, mixer
  beacon-store  CRDT chat history and SQLite persistence
```

## Building

Install the [Tauri v2 prerequisites](https://v2.tauri.app/start/prerequisites/)
for your OS. On Debian/Ubuntu:

```sh
sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev \
  libayatana-appindicator3-dev libsoup-3.0-dev libasound2-dev
```

Then:

```sh
cargo build                      # whole workspace
cargo install tauri-cli --version "^2"
cd apps/desktop/src-tauri
cargo tauri dev                  # run the desktop app
```

### Android

Beacon also runs on Android phones, as an APK people install from the Releases
page. [docs/android.md](docs/android.md) says what works differently there, how
to build it and how its signing key is set up.

### Releasing

GitHub Actions builds Beacon for Windows, macOS (Apple Silicon and Intel),
Linux and Android and publishes it on the repo's Releases page
(`.github/workflows/release.yml`). Installed copies on computers update
themselves from there; see [docs/updates.md](docs/updates.md), which also has the one-time
signing key setup. Bump `version` in
`Cargo.toml` and `apps/desktop/src-tauri/tauri.conf.json`, put the release
notes in `docs/releases/v<version>.md`, and merge to `main`. Then either open
Actions > Release > Run workflow on `main` (it creates the `v<version>` tag),
or push the tag yourself:

```sh
git tag v1.0.0 && git push origin v1.0.0
```

### Logs

The desktop app writes its log to `beacon.log` in its data folder (on
Windows `%APPDATA%\app.beacon.desktop\logs\beacon.log`). During a call it
logs, every 10 s per friend, whether the link is relayed, the round trip,
audio packets and video frames sent, received and lost, and keyframe
requests, plus which video encoder was picked and when the first frame from
each friend was shown. Set `RUST_LOG=beacon=debug` for more.

A pair of iroh warnings, `Ignoring connection: accepting failed:
authentication failed`, can show up now and then. They are harmless: QUIC
couldn't decrypt one stray connection-opening packet, typically a late copy
(often one that came the slow way, through a relay) of a handshake for a
short connection that had already finished, so the packet is dropped. No
connection is lost.

### Identity backup

Your identity is the key in `beacon.db`. Settings > Identity saves it, with
your name and server list, to an (optionally password-encrypted) text file
in Downloads; restoring one on a new install makes that PC you again and
rejoins your servers, whose history then syncs back from friends.

### Several devices

Settings > App & updates > Link another device makes a one-time code (10
minutes), as text and as a QR code. Pasting it on another computer, or scanning
it with a phone, makes that device the same account, with your servers.
Every device holds the account key, which signs what you write, and also has an
endpoint key of its own so they can be online at the same time. A device
certificate signed by both keys tells friends which endpoints are you
(`beacon_net::devices`). Restoring a backup on a second device works the same
way.

Your devices connect straight to each other (`beacon_net::account`), so they
stay in step and share history with no friend online:

- **The same everywhere**: servers you make, join or leave, your name, photo,
  status and notification settings, whose messages you allowed or declined,
  conversations you deleted, and what you've read. Each change is an entry
  that goes only to your own devices, over the `beacon/account/0` ALPN; the
  newest one wins, so a device that was off catches up when it's back.
- **One call at a time**: joining a call on a second device moves it there,
  and to friends you never left.
- **Removing a device**: Settings > App & updates > Your devices lists them
  and removes one you lost or sold. The others stop sharing with it at once,
  and it signs out and erases its messages, media and copy of the account key
  as soon as it's online with any of them (`beacon_net::account::removal`).
  It is a sign-out, not a lock: every device holds the account key, so
  someone who copied the key first, or stops Beacon from connecting, can
  still be you. Any device can remove any other, so keep a backup.
- **One status**: you're online while any of your devices is. The one with
  the most to say (a game, say) speaks for you.

Every device needs a version with this; one that lacks it only syncs chat.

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
- **Adding one.** The + beside "Beacons" in the sidebar creates a server or
  joins one with an invite.
- **Invites** are `beacon…` tickets holding the server id, its name and a few
  peer addresses. Anyone with an invite can join and read the history.
- **Beacon photos**: whoever made a beacon can give it a photo in its
  settings (right-click it in the sidebar), shown in place of its initials
  for everyone. Like a profile photo it is cropped square and re-encoded as
  a small JPEG before it leaves the PC, then named in a signed record in
  the feed, so friends who were offline or join later get it too. Each peer
  checks and re-encodes the copy it fetches and shows only its own; records
  from anyone but the creator are ignored.

### Photos, GIFs, videos and link previews

Media never goes through gossip. A message carries each attachment's
BLAKE3 hash, size, type and pixel size, plus a small JPEG thumbnail's hash,
all covered by the author's signature. The bytes stay in each peer's
`iroh-blobs` store (a `<db name>-media` folder beside the database) and move
over the `/iroh-bytes/4` ALPN, verified against the hash as they stream.

- **Who sends it**: a peer asks the author first, then the server's online
  peers, then peers seen there recently. Everyone who fetched a file also
  serves it, so it spreads across the group instead of every friend pulling
  it from the author, and stays available after the author logs off.
- **Bandwidth**: the feed fetches thumbnails (at most 720 px) as they scroll
  into view. Full photos load when opened, videos when played, and GIFs up
  to 15 MB play inline. Files are capped at 100 MB.
- **Link previews** are fetched once, by the sender, while they type: the
  page's OpenGraph or Twitter card title, description and image, or the
  media itself for a link straight to an image or GIF. The preview and its
  image travel with the message, so friends never visit the site (or leak
  their IP to it) just to see the preview.
- **Disk**: each file is tagged per server. Leaving a server drops its tags
  and garbage collection deletes media no other server uses.
- **Access**: any peer that knows a file's hash can fetch it from a peer
  that has it. Hashes are only shared inside a server's feed.
- **Mixed versions**: plain text messages keep the original format, so
  friends on a version without media still get them; they skip messages
  with media. History from before media still shows.

To try two copies on one machine:

```sh
cd apps/desktop/src-tauri
BEACON_DB=/tmp/alice.db cargo tauri dev   # in one terminal
BEACON_DB=/tmp/bob.db   cargo run         # in another
```

Normally a second launch just brings the running Beacon to the front;
setting `BEACON_DB` lets a second copy start.

Set `BEACON_LOCAL_ONLY=1` to skip relays and address lookup (LAN only).

## Direct messages

Anyone in a server with you can message you one to one. Conversations show
under "Direct messages" in the sidebar, with photos, GIFs, videos and link
previews just like a server's feed.

- **New message.** The + beside "Direct messages", or Ctrl+K from anywhere,
  opens a list of everyone from all your servers, online first, with what
  they're doing and which servers you share. Type to search by name or
  server, pick with the arrow keys and Enter. The speech bubble on someone
  in a members list does the same for one person.

- **Private by construction.** A conversation never goes through gossip or
  any third peer. Its history is a loro feed held only by the two of you
  and synced over a direct iroh QUIC connection (`beacon/dm/0` ALPN), which
  is end-to-end encrypted and authenticates both ends. Each message is
  signed for that conversation only, and a feed accepts messages from its
  two people and nobody else.
- **Who can start one.** Only someone who posted in a server with you or
  whose newest join record says they are in one, or someone you already
  talk to. Anyone else is refused before anything is read. Conversation ids can
  be worked out from the two keys, so they are refused on the server sync
  protocol and can't be joined as a server.
- **Offline friends.** One sync sends both sides what they lack and
  acknowledges it. A message to someone offline waits (dimmed, with a note
  above the composer) and goes out the moment you see each other online in
  any shared server, when either app starts, or on a retry every two
  minutes while something is undelivered.
- **Message requests.** A conversation someone else starts shows as a
  "Message request": you can read it, and an Allow / Decline bar takes the
  composer's place. Allowing lets it go both ways. Declining deletes it and
  refuses anything more from them until you write to them yourself.
  Writing to someone allows their answers, so whoever writes first never
  has to allow the reply.
- **Deleting** a conversation removes it from your device only; it comes
  back, with its history, if they write again.

## Voice and video calls

Each server has one call. Joining it is announced on the server's gossip
topic (signed, repeated every 15 s), so everyone sees who is in the call
before joining. People in the call form a full mesh of direct iroh QUIC
connections over the `beacon/call/0` ALPN: for a group of friends that is
lower latency than routing through anyone, and iroh hole-punches each pair.
While you're in the call, anyone connected to you in it is listed as in it
too, so the list beside the call always matches the people on screen, even
if some of their announcements get lost on the way.

Beacon has no system title bar. Drag the top bar or the logo to move the
window, double-click there to maximize it, and use the minimize, maximize and
close buttons at the top right.

Closing the window keeps Beacon, and the call, running in the tray (the
hidden icons by the clock on Windows). Left-click the icon to open Beacon;
right-click it to leave the call or quit. Settings has a switch to make the
close button quit instead.

Built for low latency and low bandwidth:

- **Voice is native.** cpal captures the mic (resampled to 48 kHz with a
  32-tap windowed sinc when the card runs at another rate), an 80 Hz
  high-pass removes rumble, echo cancellation (WebRTC's AEC3 via the
  pure-Rust `sonora` port, fed everything we play) takes the call's own
  sound back out for people on speakers and backs off on headphones,
  RNNoise removes background noise and detects
  speech, and a slow automatic gain brings every voice to the same level
  (learning only from speech, with a soft limiter for shouts). Between words
  the gate fades out and then sends nothing at all, so a silent caller costs
  nothing. Speech is 20 ms **fullband (20 kHz) Opus at 64 kbps**, complexity
  10, a common rate for voice chat. In-band FEC is sized to the loss
  listeners actually report (each measures it and tells the sender; the
  encoder protects for the worst), and is off on a clean link so every bit
  goes to quality. Frames are sent as **QUIC datagrams**:
  unreliable and unordered, so a lost packet never delays the next, and QUIC
  sends datagrams ahead of video. Each speaker gets an adaptive jitter buffer
  that holds only as much audio as the network needs: when a packet is late
  (nothing newer has arrived) it plays concealment and waits for it, which
  deepens the buffer by one frame; a real loss (newer packets are there) is
  repaired from FEC. Excess is trimmed by skipping quiet frames, so the
  catch-up can't be heard. The gate fades in and out instead of cutting.
  Playback mixes straight into the sound card callback. Voice never goes
  through the webview, so it keeps working smoothly while a game is in front.
- **Video and screenshare** are captured and encoded in the webview with
  WebCodecs, preferring the GPU's H.264 encoder (`latencyMode: realtime`),
  so encoding a 1080p screen barely touches the CPU the game is using.
  Where the GPU encodes **AV1 or H.265** (AV1 on roughly RTX 40, Arc and
  RX 7000 and newer), Beacon uses it instead, and takes the saving as
  upload: auto ceilings drop to 70% for AV1 and 75% for H.265 (the small
  version too), about the same picture for less bandwidth per watcher. This
  happens only if everyone else in the call
  decodes it on their GPU: each caller tells the others which codecs it
  decodes, and older versions count as H.264 only. When someone who can't
  joins, that stream moves to H.264 for everyone watching it (a keyframe,
  no interruption beyond that); it stays on H.264 until it is restarted.
  If the GPU's AV1 or H.265 encoder fails, the stream moves to H.264 too.
  When a link can't take the full bitrate, the encoder steps down to 75% and
  then 50% of the size instead of smearing blocks at full size, and back up
  with some margin; only "sharp text" screenshares keep their size. Captured
  frames are taken on a steady beat at the picked frame rate, so capture
  timing wobble doesn't cost frames, and encoded frames reach Rust in
  batches rather than one IPC call each, so the call overhead can't cap the
  frame rate. Friends' frames come back the same way: the webview pulls
  whatever arrived since its last pull in one call, so a busy moment costs
  one bigger batch instead of a growing backlog. If the webview still can't
  keep up (over 240 frames or 24 MB waiting), what waits is dropped and each
  stream restarts from a keyframe instead of playing seconds late. A decoder
  handed a batch at once is only restarted if it stays behind for a second;
  one that keeps failing on the GPU switches to software decoding. Every 10 s the log says what became of each track's frames
  (captured, encoded, and why any were skipped). If the encoder fails (a GPU
  driver hiccup), it is started again, then in software, and the share only
  ends after the third failure in a minute.
- **You pick the webcam quality** in Settings, under Video: 360p30 (0.5 Mbps
  ceiling), 480p30 (0.8), 720p30 (1.5, the default), 720p60 (2.5), 1080p30
  (3) or 1080p60 (4.5), and a bitrate limit. It applies right away, also
  during a call.
- **You pick the screenshare quality.** The share button asks for a preset
  and a bitrate limit (remembered for next time). Auto ceilings are tuned
  for realtime H.264 (and scaled down for AV1 or H.265): 720p30 1.5 Mbps, 720p60 2.5, 1080p30 3, 1080p60 4.5
  (default), 1440p60 8, and "sharp text" 1080p15 at 1.2 Mbps with the
  encoder told to keep detail over motion. The capturer downscales to the
  preset (never upscales), the H.264 level follows the pixel rate, and a
  smaller screen gets a proportionally lower ceiling. Mesh means one copy
  per watcher, so the dialog shows the upload cost, and the per-peer
  estimator still lowers each copy when a link can't keep up. Manual limits
  go up to 12 Mbps; Rust clamps any encoder target to 20 Mbps.
- **Screenshares can carry the computer's sound** (Windows 10 2004 and
  later). "Share computer audio" in the share dialog captures everything the
  PC plays except Beacon itself, using WASAPI process loopback in exclude
  mode, so watchers hear the game but never the call echoed back. It goes
  out as 20 ms mono fullband Opus tuned for music at 80 kbps, as its own
  datagram type, only to people watching the screen and only while
  something is playing. Watchers get a separate volume and mute for it on
  the screen tile. Older versions ignore the new datagram type.
- **One QUIC stream per video frame.** A frame not acknowledged within its
  deadline (300 ms, keyframes 800 ms) is reset instead of queueing behind
  newer ones; frames that depended on it are cancelled and the next frame to
  that peer is a keyframe. A late frame that nothing refers to (every other
  frame of a 60 fps stream with two temporal layers) is just skipped on both
  ends: no keyframe, so one bad moment on one link doesn't send a big frame
  to everyone watching. Receivers reorder briefly and ask for a keyframe
  when they can't go on.
- **Bitrate follows the link.** Per peer and track, the sender watches how
  long frames take to be acknowledged; a rise over the fastest time seen
  means a queue is building, and it backs off before packets are lost. Only
  a delay that every frame in a 300 ms window shares counts, so Wi-Fi jitter
  doesn't starve the picture, and the estimate recovers within seconds. Peers
  whose link is backed up skip enhancement-layer frames (half frame rate, no
  keyframe needed).
- **Two sizes of each video.** Beside the full picture the sender encodes a
  small one (camera 360p at up to 400 kbps, screen 540p at up to 900 kbps,
  half again for 60 fps; not for "sharp text"), only while someone needs it.
  The small one keeps the frame rate you picked, so a 60 fps share is 60 fps
  in a small tile too. Each watcher's app
  says how large it shows the video: a small tile gets the small picture,
  and so does a weak link, so one slow friend no longer lowers the quality
  for everyone. A video that isn't on screen (Beacon minimized, or showing
  text chat) isn't sent at all; screenshare sound goes on. Older versions
  can watch either size, and keep getting the full one unless their link is
  weak.
- **An upload limit** for all video together can be set in Settings, under
  Video, to leave room for the game.
- **Screenshares pass through a friend.** When 3 or more people watch the
  full picture, the sharer sends it to the watcher with the best direct
  link, and that friend's PC forwards each frame to the others, pacing each link as the sharer would.
  The sharer uploads one copy of the full picture instead of one per watcher
  (a 1080p60 share to 4 friends: about 4.5 Mbps instead of 18 on H.264).
  The small version, watchers on older versions, and anyone whose link from
  that friend is weak still get it straight from the sharer. Each watcher
  takes the share only from the friend the sharer named. If that friend
  leaves or hides the share, everyone gets it directly again from the next
  keyframe. Keyframe requests still go to the sharer.
- **Nothing is sent that nobody watches.** Receivers subscribe per track;
  when nobody watches a camera or screen, its encoder pauses. You can stop
  watching a screenshare from its tile.
- **BBR** congestion control on all iroh connections keeps network queues
  short (Cubic would fill buffers until packets drop). It runs with a floor
  under its sending rate (`beacon-net/src/congestion.rs`), because BBR can
  take a link that carried only voice for a very slow one, and then hold
  back a camera that is turned on. The floor gives way on loss or delay.

### Devices and per-person volume

Settings (the gear) picks the microphone, speakers and camera; changes apply
immediately, even mid-call, and fall back to the system default if a device
is unplugged. Each person's tile has a volume slider (0-200%) and a "mute for
you" button that only changes what you hear, remembered per person.

### Call layout

A phone's camera sends an upright or a sideways picture depending on how the
phone is held, and an upright one is shown whole, with bars at its sides. On
the phone, the round button on your own picture switches between the front and
back camera.

Tiles sit in a grid of 16:9 cells sized to fill the call view. A
screenshare you watch starts two cells wide and two tall (one wide for a
screen taller than it is wide); everything else, including a screenshare
you aren't watching, takes one cell. Drag a tile to move it, and drag its
bottom-right corner to make it bigger or smaller in whole cells (or press
`+` and `-` on a selected tile); double-click the corner to reset it.

Click a tile to focus it: it fills the view and everyone else moves to a
strip beside it, or below it on a tall or narrow window such as a vertical
monitor, where the strip takes the room the picture leaves free and becomes
a small grid. The Layout button in the call controls pins the strip beside
or below, and resets tile sizes and order. Drag the edge between the
focused tile and the strip to resize it. Sizes and order last for the
call; the strip settings are remembered. All of it only changes what you
see, and a smaller tile asks the sender for the smaller picture.

The call controls float over the bottom of the tiles and fade out when the
pointer leaves the call or rests for a moment; moving it over the call
brings them back. They stay while the pointer or keyboard focus is on
them, or while the soundboard or Layout menu is open.

The members list starts hidden in a call, so the video gets the room; the
people button in the top bar shows it, and the call remembers your choice
separately from the text chat.

### Soundboard

The music note in the call controls opens the server's soundboard: short
sounds anyone in the server can add, and anyone in the call can play for
everyone. Keys 1-9 play the first nine while it's open.

- **Adding a sound**: pick any audio (or video) file the app can play. It
  is decoded to 48 kHz mono, silence at the ends is trimmed, the level is
  evened out (peak about -6 dBFS, so it sits under voices), and it is
  encoded as music-mode Opus. While naming it, the play button lets you
  listen to it first; only you hear that, in or out of a call. Sounds are at most 5 seconds and 64 KB, a
  board holds at most 48, and names are up to 32 characters.
- **Sync**: each sound is a signed record in the server's feed, naming its
  clip's BLAKE3 hash, so the board syncs like chat history. Clips travel
  peer to peer like photos and are fetched as you join a call. A sound's id
  is derived from its author and clip, so nobody can replace someone else's
  sound. Its author or the server's owner can remove it for everyone.
- **Playing** sends a few bytes on the call's control stream naming the
  sound; each app plays its own copy through the native mixer (so echo
  cancellation hears it too), at most four at once. Each person may play
  four in a row and then about one a second, counted by every listener.
- **Only for you**: the board has its own volume (0-200%) and mute, and
  muting someone in the call also mutes their sounds. A note at the top of
  the call says who played what.
- Older versions skip the new records and messages.

### Push to talk and key clicks

Settings has an input mode: voice activity (the default) or push to talk.
Push to talk takes any key or mouse button (middle and side buttons too), set
by pressing it. On Windows the key is read with `GetAsyncKeyState` from a
background thread, so it works while a game has focus, without a keyboard hook
that anti-cheat could object to. A release delay (0-1000 ms, default 200 ms)
keeps word endings from being clipped.

"Suppress keyboard clicks" (on by default) watches for key presses anywhere on
the system. In voice activity mode, a key press within 150 ms of a frame that
RNNoise doesn't rate as clear speech stops that frame from opening the gate
and ducks it, so typing and game inputs stay off the call while speech over
the top still goes through. Push to talk sends whatever is said while the key
is held.

### Speaking indicators and the in-game overlay

Whoever is talking gets a green ring on their call tile and on their avatar
in the sidebar's list of who's in the call.

Settings can turn on an **in-game overlay**: a small transparent window,
always on top and click-through, listing who's in the call, who's talking
and who's muted, in a corner of your choice (or only who's talking). It
draws over games in borderless or windowed mode, which most games default
to now. It can't draw over exclusive fullscreen: that would mean injecting
code into the game's renderer, as Discord's overlay does, which anti-cheat
can flag, so Beacon doesn't.

### Relays

iroh connects through a relay first and switches to a direct path once hole
punching works, which is what usually happens. n0's public relays are rate
limited, so while a peer is only reachable through a relay, its video is
capped (camera 250 kbps, screen 1 Mbps) and its tile shows a "Relay" badge;
the cap lifts as soon as a direct path is found. Voice is unaffected. If a
friend's network never allows a direct path, run your own
[`iroh-relay`](https://github.com/n0-computer/iroh/tree/main/iroh-relay) and
point everyone at it:

```sh
BEACON_RELAY_URL=https://relay.example.com cargo tauri dev
```

### Checking audio

`cargo run -p beacon-media --example loopback --release` plays your mic back
through the whole voice path (noise suppression, Opus, jitter buffer) and
prints the voice bitrate.
