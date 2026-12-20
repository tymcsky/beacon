# Beacon UI standard

The desktop UI (`apps/desktop/ui`) is plain HTML, CSS and JS with no build
step. These rules keep new screens consistent with it.

![Text feed](feed.png)

## Layout

Each server has two views, its **text chat** and its **voice & video**
call. Only the selected one is shown.

- **Sidebar**: brand, the primary "New server" action, then each server as
  a collapsible group (chevron) with two entries under it: "Text chat"
  (orange dot when unread) and "Voice & video" (a count and the names of
  who's in the call; green while you're in it). The selected entry gets
  the accent bar. Collapsed servers show the unread dot on the server row.
  Your profile card sits at the bottom, with the call bar above it while
  you're in a call.
- **Top bar**: server avatar and name. The name, or right-clicking a server in the
  sidebar, opens the server menu (invite, settings, leave, and delete for
  the server's creator). The gear on the right opens **Server settings**: who
  made it, members (with who left), invite, leave and delete. Its creator
  also gets Remove and Ban on each member, and a Banned list with Unban.
  The invite dialog picks when the invite stops working (default 7 days). Invite, and in text chat the members toggle, sit on the
  right.
- **Text chat** (`.app.view-chat`): the feed (avatars, grouping within
  5 minutes, a "New messages" divider, the composer) and the members panel.
- **Voice & video** (`.app.view-call`): the whole main area. Not in the
  call: a centered lobby with who's in it and "Join call". In the call
  (`.app.in-call`): the tile grid with call controls below.

![Voice & video, before joining](voice-lobby.png)

![In a call](in-call-preview.png)

### Media in the text chat

Messages can carry photos, GIFs, videos (`media.js`) and link previews.

![Photo and link preview](chat-media.png)

- `.attachments.single` holds one `.media-item` sized to the media's
  aspect ratio (max 420×320); `.attachments.grid` tiles 2 to 10 items.
- `.media-item.image` opens the lightbox (`#lightbox`) on click.
  `.media-item.gif` plays inline; `.media-item.video` shows its poster
  with `.media-play` and a duration `.media-chip`, and plays in place.
- While media is fetched from friends, `.media-item.loading` shows the
  `.media-progress` bar and `.media-loading` label; `.failed` shows a
  retry button.
- `.link-card` is a link preview: site, title (accent link), up to three
  lines of description, and the image to the right, or below it for
  `.link-card.large`. A link straight to an image or GIF shows just the
  media.
- Links open in the default browser, never inside Beacon.

![Video download and photo grid](chat-media-video.png)

The composer has an attach button on the left. Picked, pasted or dropped
files and link previews wait in `.composer-tray` above it, each with a
remove button. Dropping files over the feed shows `.drop-zone`.

![Composer with files and a GIF link](composer-media.png)

### Replies, mentions, reactions, pins and search

`chat.js` adds these to each message after `main.js` draws it.

![Replies, mentions and reactions](chat-replies.png)

- **Hover toolbar** (top right of a message): three quick reactions, the
  reaction picker, reply, edit (your own messages only) and pin. Double-click
  your own message, or press Up in an empty composer, to edit it inline
  (Enter saves, Esc cancels). Edited messages show a small "(edited)".
- **Replies** show a one-line quote of the original above the name, with a
  thread line curving into the avatar. Clicking it jumps to the original.
  While writing a reply, a "Replying to name" strip sits on the composer.
- **Mentions**: typing `@` opens a list of people in the server plus
  `@everyone` and `@here`. Mentions are tinted accent; mentions of you,
  `@everyone` and `@here` are amber, and a message that mentions or replies
  to you gets an amber edge and wash.
- **Reactions** are pills under the message (emoji and count); yours are
  accent-tinted. Click to toggle.
- **Search and pins** open in a panel in place of the members list, from
  the search (Ctrl+F) and pin buttons in the top bar. Search covers this
  server or all servers, and understands `from:`, `has:` and `is:pinned`.

![Search](chat-search.png)

### Call tiles

Fill `#tiles` with one `.tile` per person, and show `#call` instead of
`#lobby`:

- `.tile` holds a `<video>` or an `.avatar`, plus a `.tile-label`.
- `.tile.speaking` draws the green speaking ring.
- `.tile.screen` is a screenshare: it spans the whole first row, so the
  game is what everyone sees.
- `.tile.screen.mine` is your own screen's preview, at normal tile size;
  its label shows the quality and bitrate ceiling you picked.
- `#share-dialog` (a `dialog.settings`) opens from the share button and
  asks for quality and bitrate before the system picker opens.
- `.tile.has-photo` (camera off, person has a profile photo) shows the
  photo larger over a dimmed, blurred copy of it (`--photo`).
- `.tile.has-video` shows the tile's `<video>` (yours) or `<canvas>`
  (decoded remote video) instead of the avatar.
- `.tile-actions` holds hover buttons (back to grid, full screen, stop watching);
  `.tile-paused` covers a screenshare you stopped watching.
- The label shows a red mic-off icon when muted, and an amber "Relay" badge
  while the peer is only reachable through a relay.
- Hovering a person's tile shows a volume slider and a "mute for you"
  button (`.vol-wrap`, `.local-mute`); a muted-for-you person gets a grey
  speaker-off icon in their label. These only change what you hear.
- Clicking a tile (or Enter on it) focuses it: `#tiles.focused` gives the
  `.tile.focus` most of the call view, letterboxed, and moves the rest into
  `.tile-strip` beside it (below it when the call view is under 720px wide).
  Clicking it again, its grid button (`.unfocus`) or Esc goes back to the
  grid. Focus is only what you see; nobody else is told.
- Tiles can be dragged to reorder them. A `.drag-ghost` picture follows the
  pointer while the `.drag-source` waits dashed in its slot and the others
  slide aside. In focus mode, dropping a strip tile on the big one (or the
  big one on a strip tile) swaps which is focused; `.drop-target` marks it.
  The order lasts until you leave the call.

![Focused screenshare with the strip](call-focus.png)

![Dragging a tile onto the focused one](call-drag.png)

- `.ctrl.on` / `.ctrl.off` show a control's state; `.ctrl.hangup` leaves.
- While in a call, the sidebar shows `.call-bar` (where the call is, mute,
  leave) above your profile, and the call's server gets a green dot.

The call logic lives in `call.js`, loaded after `main.js`.

![Call tiles with profile photos](call-photos.png)

### Presence, unread and mentions

- **Status dots** sit on the bottom-right of an avatar: green online, amber
  idle, red with a bar for do not disturb, a hollow ring for offline or
  invisible. Offline members are dimmed and listed after online ones.
- **"Playing X · 42 min"** replaces the member's sub-line in green while a
  game is detected and shared.
- **Mentions** show as a red count pill on the server row and its "Text
  chat" entry (instead of the orange unread dot), and the message itself
  gets an amber tint with a bar on the left.
- **Your status** is set from your profile card at the bottom of the
  sidebar, which opens a menu above it.

![Presence and mentions](presence.png)

![Status menu](status-menu.png)

### Settings

The gear on your profile card (and in the call controls) opens Settings:
profile photo (applies at once), display name, microphone, speakers, noise suppression and camera. Device
choices apply at once, also mid-call, and are remembered on this device.

## Tokens

All colors, radii and sizes are CSS variables at the top of `styles.css`.
Reuse them instead of adding one-off values.

- Surfaces `--bg-0` (darkest) to `--bg-4`; text `--text`, `--text-2`, `--text-3`.
- One accent, a muted copper orange (`--accent`, `--accent-grad`), for primary actions,
  your own name, unread and focus. Green is only for presence and speaking;
  red only for leaving and errors.
- Avatars are initials on a gradient whose hue comes from the id, so a
  person or server keeps the same color everywhere.
  A person with a profile photo gets `.avatar.photo` instead, everywhere
  `avatar()` draws them; `refreshAvatars(id)` repaints them all when it
  changes. Photos are JPEGs this device re-encoded itself, never the
  sender's bytes.

## Components

- Buttons: `.btn` with `.primary`, `.ghost` or `.danger`; `.icon-btn` for
  icon-only actions (give it a `title` and `aria-label`).
- Icons are inline SVG symbols in `index.html`: `<svg class="icon"><use href="#i-name"/></svg>`.
- Errors show as a toast at the bottom (`#error`).

## Tone

Keep it calm and grown-up: muted colors, flat fills, no glows or neon
shadows, bold weights only for names and titles. The logo is the
concentric-rings beacon in the accent color.
