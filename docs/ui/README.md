# Beacon UI standard

The desktop UI (`apps/desktop/ui`) is plain HTML, CSS and JS with no build
step. These rules keep new screens consistent with it.

![Text feed](feed.png)

## Layout

Three columns: servers sidebar, the current server, and its members.

- **Sidebar**: brand, the primary "New server" action, the server list
  (unread servers get an orange dot), and your profile card at the bottom.
- **Top bar**: server avatar and name. The name opens the server menu
  (invite, leave). Invite and the members toggle sit on the right.
- **Stage**: the server's one call. While you're not in it, a banner with
  who is in the call and "Join call". In a call (`.app.in-call`) the stage fills the middle column
  with a tile grid and call controls, and the text feed docks to the right
  in place of the members list.
- **Feed**: messages with avatars, grouped by author within 5 minutes, a
  "New messages" divider, and the composer.

![In a call](in-call-preview.png)

### Call tiles

Fill `#tiles` with one `.tile` per person, and show `#call` instead of
`#lobby`:

- `.tile` holds a `<video>` or an `.avatar`, plus a `.tile-label`.
- `.tile.speaking` draws the green speaking ring.
- `.tile.screen` is a screenshare: it spans the whole first row, so the
  game is what everyone sees.
- `.tile.screen.mine` is your own screen's preview, at normal tile size.
- `.tile.has-video` shows the tile's `<video>` (yours) or `<canvas>`
  (decoded remote video) instead of the avatar.
- `.tile-actions` holds hover buttons (full screen, stop watching);
  `.tile-paused` covers a screenshare you stopped watching.
- The label shows a red mic-off icon when muted, and an amber "Relay" badge
  while the peer is only reachable through a relay.
- Hovering a person's tile shows a volume slider and a "mute for you"
  button (`.vol-wrap`, `.local-mute`); a muted-for-you person gets a grey
  speaker-off icon in their label. These only change what you hear.
- `.ctrl.on` / `.ctrl.off` show a control's state; `.ctrl.hangup` leaves.
- While in a call, the sidebar shows `.call-bar` (where the call is, mute,
  leave) above your profile, and the call's server gets a green dot.

The call logic lives in `call.js`, loaded after `main.js`.

### Settings

The gear on your profile card (and in the call controls) opens Settings:
display name, microphone, speakers, noise suppression and camera. Device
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

## Components

- Buttons: `.btn` with `.primary`, `.ghost` or `.danger`; `.icon-btn` for
  icon-only actions (give it a `title` and `aria-label`).
- Icons are inline SVG symbols in `index.html`: `<svg class="icon"><use href="#i-name"/></svg>`.
- Errors show as a toast at the bottom (`#error`).

## Tone

Keep it calm and grown-up: muted colors, flat fills, no glows or neon
shadows, bold weights only for names and titles. The logo is the
concentric-rings beacon in the accent color.
