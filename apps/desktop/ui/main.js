// Shared state and helpers every other script uses, and start-up. Each area
// of the window has its own script; index.html loads them in order.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

// Elements come from index.html, whose ids map to many element types, so
// lookups are untyped rather than cast at every use.
/** @type {(id: string) => any} */
const $ = (id) => document.getElementById(id);

// Turn off the webview's own right-click menu (back, refresh, inspect, print).
// Text boxes keep it so cut, copy and paste still work there; our own menus
// (like right-clicking a server) call preventDefault themselves and still open.
document.addEventListener("contextmenu", (e) => {
  const t = e.target instanceof Element ? e.target : null;
  const field = t?.closest("input, textarea, [contenteditable]:not([contenteditable='false'])");
  const typing =
    field && (!(field instanceof HTMLInputElement) || ["text", "search", "url", "email", "password", "number", ""].includes(field.type));
  if (!typing) e.preventDefault();
});

// Wraps an async handler: call() already shows the error, so swallow it here.
const safe = (fn) => (...args) => fn(...args).catch(() => {});

const state = {
  me: null,
  servers: [], // [{ id, name, online }]
  dms: [], // direct message conversations: [{ id, peer_id, name, delivered_ms, last_ms }]
  current: null, // server id, or a conversation's id
  seen: new Set(), // message ids shown in the current feed
  unread: new Map(), // server or conversation id -> { count, mentions } not yet seen
  status: new Map(), // person id -> { availability, game, game_since_ms } in the current server
  me_status: null, // our own status: { mode, shown, game, game_since_ms, detected }
  prefs: null, // status and notification settings (see activity.rs)
  members: new Map(), // author id -> { name, last } for the current server
  roster: null, // the current server's settings info, with join and leave records
  avatars: new Map(), // person or server id -> hash of its photo in the media store
  view: localStorage.getItem("beacon.view") === "call" ? "call" : "chat", // what the main area shows
  // Servers whose text chat / call entries are shown in the sidebar.
  expanded: new Set(JSON.parse(localStorage.getItem("beacon.expanded") || "[]")),
};

function saveExpanded() {
  localStorage.setItem("beacon.expanded", JSON.stringify([...state.expanded]));
}

// Timers that hide or redraw something a moment later; each restarts on a new call.
const timers = { notice: 0, error: 0, delivery: 0, members: 0 };

// A short neutral note at the bottom of the window.
function showNotice(text) {
  const el = $("notice");
  el.textContent = text;
  el.hidden = false;
  clearTimeout(timers.notice);
  timers.notice = setTimeout(() => (el.hidden = true), 4000);
}

function showError(e) {
  const el = $("error");
  el.textContent = String(e);
  el.hidden = false;
  clearTimeout(timers.error);
  timers.error = setTimeout(() => (el.hidden = true), 6000);
}

// A new element with a class and text, both optional. Text goes in as text,
// never as HTML.
function el(tag, cls, text) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text != null) e.textContent = text;
  return e;
}

// Escapes a string for use inside a RegExp.
const escapeRe = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

async function call(cmd, args, options) {
  try {
    return await invoke(cmd, args, options);
  } catch (e) {
    showError(e);
    throw e;
  }
}

// ---- start ----

// Starts once every script has loaded, so media.js and call.js are ready
// when the first messages render.
window.addEventListener("DOMContentLoaded", async () => {
  invoke("app_version").then((v) => ($("version").textContent = `v${v}`));
  if (!Phone.on) invoke("update_ready").then(showUpdate).catch(() => {});
  renderMembersToggle();
  state.me = await call("whoami");
  const activity = await call("activity");
  state.prefs = activity.prefs;
  state.me_status = activity.me;
  for (const u of activity.unread) state.unread.set(u.id, { count: u.count, mentions: u.mentions });
  renderActivityPrefs();
  for (const a of await call("avatars")) state.avatars.set(a.id, a.hash);
  if (state.me.avatar) state.avatars.set(state.me.id, state.me.avatar);
  renderMe();
  state.current = localStorage.getItem("beacon.server") || null;
  state.dms = await call("list_dms");
  await loadServers();
});
