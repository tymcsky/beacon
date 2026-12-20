const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);

// Wraps an async handler: call() already shows the error, so swallow it here.
const safe = (fn) => (...args) => fn(...args).catch(() => {});

const state = {
  me: null,
  servers: [], // [{ id, name, online }]
  current: null, // server id
  seen: new Set(), // message ids shown in the current feed
  unread: new Map(), // server or conversation id -> { count, mentions } not yet seen
  status: new Map(), // person id -> { availability, game, game_since_ms } in the current server
  me_status: null, // our own status: { mode, shown, game, game_since_ms, detected }
  prefs: null, // status and notification settings (see activity.rs)
  members: new Map(), // author id -> { name, last } for the current server
  roster: null, // the current server's settings info, with join and leave records
  avatars: new Map(), // person id -> hash of their profile photo in the media store
  view: localStorage.getItem("beacon.view") === "call" ? "call" : "chat", // what the main area shows
  // Servers whose text chat / call entries are shown in the sidebar.
  expanded: new Set(JSON.parse(localStorage.getItem("beacon.expanded") || "[]")),
};

function saveExpanded() {
  localStorage.setItem("beacon.expanded", JSON.stringify([...state.expanded]));
}

function showError(e) {
  const el = $("error");
  el.textContent = String(e);
  el.hidden = false;
  clearTimeout(showError.timer);
  showError.timer = setTimeout(() => (el.hidden = true), 6000);
}

async function call(cmd, args) {
  try {
    return await invoke(cmd, args);
  } catch (e) {
    showError(e);
    throw e;
  }
}

// ---- servers ----

function initials(name) {
  const words = name.trim().split(/\s+/).filter(Boolean);
  return (words.length > 1 ? words[0][0] + words[1][0] : name.slice(0, 2)).toUpperCase();
}

// A stable hue per id, so a person or server keeps its color everywhere.
function hue(id) {
  let h = 0;
  for (const c of String(id)) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  return h % 360;
}

// Profile photos are JPEGs this device re-encoded itself (see avatar.rs),
// served from the media store.
const photoBase = window.__TAURI__.core.convertFileSrc("", "beacon-media");
const photoUrl = (hash) => `${photoBase}${hash}?t=image%2Fjpeg`;

// Shows a person's photo if they have one, else their initials. Remembers
// who it is for, so refreshAvatars() can update it when the photo changes.
function avatar(el, id, name) {
  el.dataset.avatarId = id;
  el.dataset.avatarName = name ?? "";
  el.style.setProperty("--hue", hue(id));
  const photo = state.avatars.get(id);
  el.classList.toggle("photo", !!photo);
  if (photo) {
    el.textContent = "";
    el.style.backgroundImage = `url("${photoUrl(photo)}")`;
  } else {
    el.textContent = name ? initials(name) : "";
    el.style.removeProperty("background-image");
  }
  return el;
}

// Repaints every avatar of `id` on screen, and call tiles' backdrops.
function refreshAvatars(id) {
  const sel = `[data-avatar-id="${CSS.escape(id)}"]`;
  for (const el of document.querySelectorAll(`.avatar${sel}`)) avatar(el, id, el.dataset.avatarName);
  for (const el of document.querySelectorAll(`.tile${sel}`)) tilePhoto(el, id);
}

// A call tile shows a dimmed, blurred copy of the person's photo behind
// their avatar while their camera is off.
function tilePhoto(el, id) {
  el.dataset.avatarId = id;
  const photo = state.avatars.get(id);
  el.classList.toggle("has-photo", !!photo);
  if (photo) el.style.setProperty("--photo", `url("${photoUrl(photo)}")`);
  else el.style.removeProperty("--photo");
}

function setAvatar(id, hash) {
  if (hash) state.avatars.set(id, hash);
  else state.avatars.delete(id);
  refreshAvatars(id);
}

function newAvatar(id, name, cls = "") {
  const el = document.createElement("span");
  el.className = "avatar " + cls;
  el.setAttribute("aria-hidden", "true");
  return avatar(el, id, name);
}

function svgIcon(name) {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("class", "icon");
  svg.setAttribute("aria-hidden", "true");
  const use = document.createElementNS(ns, "use");
  use.setAttribute("href", `#i-${name}`);
  svg.append(use);
  return svg;
}

// Each server is a group: a header that expands or collapses it, then its
// two entries, the text chat and the call. The main area shows whichever
// entry is selected.
function renderServers() {
  const list = $("server-list");
  list.replaceChildren();
  const callServer = typeof CallUI !== "undefined" ? CallUI.serverId() : null;
  for (const s of state.servers) {
    const active = s.id === state.current;
    const open = state.expanded.has(s.id);
    const counts = state.unread.get(s.id);
    const unread = !!counts?.count;
    const mentions = counts?.mentions ?? 0;
    const group = document.createElement("div");
    group.className = "server-group" + (open ? " open" : "");

    const b = document.createElement("button");
    b.className =
      "server" + (active ? " active" : "") + (unread && !open ? " unread" : "") + (callServer === s.id ? " in-call" : "");
    b.dataset.id = s.id;
    b.title = s.name;
    b.setAttribute("aria-expanded", String(open));
    const name = document.createElement("span");
    name.className = "server-name";
    name.textContent = s.name;
    const chevron = svgIcon("chevron");
    chevron.classList.add("sm", "chevron");
    b.append(newAvatar(s.id, s.name), name);
    if (mentions) b.append(mentionBadge(mentions));
    b.append(chevron);
    b.addEventListener("click", () => {
      if (active || !open) toggleExpanded(s.id, !open);
      if (!active) selectServer(s.id);
    });
    // Right-click a server for its menu (invite, leave, delete).
    b.addEventListener("contextmenu", async (e) => {
      e.preventDefault();
      e.stopPropagation();
      if (!active) await selectServer(s.id);
      openMenu();
    });
    group.append(b);

    if (open) {
      const items = document.createElement("div");
      items.className = "channels";
      const people = typeof CallUI !== "undefined" ? CallUI.presence(s.id) : [];
      const entry = (view, icon, label) => {
        const c = document.createElement("button");
        const selected = active && state.view === view;
        c.className = "channel" + (selected ? " selected" : "");
        if (selected) c.setAttribute("aria-current", "page");
        const text = document.createElement("span");
        text.className = "channel-name";
        text.textContent = label;
        c.append(svgIcon(icon), text);
        c.addEventListener("click", () => selectServer(s.id, view));
        items.append(c);
        return c;
      };
      const chat = entry("chat", "hash", "Text chat");
      if (mentions) chat.append(mentionBadge(mentions));
      else if (unread) chat.classList.add("unread");
      const voice = entry("call", "volume", "Voice & video");
      if (callServer === s.id) voice.classList.add("live");
      if (people.length) {
        const count = document.createElement("span");
        count.className = "channel-count";
        count.textContent = people.length;
        count.title = `${people.length} in the call`;
        voice.append(count);
        // Who's in the call, so friends can see it without opening it.
        const who = document.createElement("div");
        who.className = "channel-people";
        for (const p of people.slice(0, 6)) {
          const row = document.createElement("div");
          row.className = "channel-person";
          const n = document.createElement("span");
          n.textContent = p.id === state.me?.id ? `${p.name} (you)` : p.name;
          row.append(newAvatar(p.id, p.name, "xs"), n);
          who.append(row);
        }
        if (people.length > 6) {
          const more = document.createElement("div");
          more.className = "channel-person more";
          more.textContent = `and ${people.length - 6} more`;
          who.append(more);
        }
        items.append(who);
      }
      group.append(items);
    }
    list.append(group);
  }
}

// A red pill with how many messages mention you.
function mentionBadge(n) {
  const b = document.createElement("span");
  b.className = "mention-badge";
  b.textContent = n > 99 ? "99+" : String(n);
  b.title = `${n} mention${n === 1 ? "" : "s"}`;
  return b;
}

function toggleExpanded(id, open) {
  if (open) state.expanded.add(id);
  else state.expanded.delete(id);
  saveExpanded();
  renderServers();
}

function renderView() {
  const s = currentServer();
  $("app").classList.toggle("view-call", !!s && state.view === "call");
  $("app").classList.toggle("view-chat", !s || state.view === "chat");
}

function addServer(s) {
  if (!state.servers.some((x) => x.id === s.id)) state.servers = [...state.servers, s];
}

function currentServer() {
  return state.servers.find((s) => s.id === state.current) || null;
}

function renderHeader() {
  const s = currentServer();
  $("server-name").textContent = s ? s.name : "Welcome to Beacon";
  avatar($("server-avatar"), s?.id ?? "", s?.name ?? "");
  $("server-avatar").hidden = !s;
  const online = $("online");
  online.replaceChildren();
  if (s) {
    const dot = document.createElement("span");
    dot.className = "dot";
    const n = s.online;
    online.append(dot, n === 0 ? "Only you right now" : `${n} friend${n === 1 ? "" : "s"} online`);
  }
  online.classList.toggle("live", !!s && s.online > 0);
  for (const id of ["invite", "server-options", "server-menu-btn", "message-input", "send", "attach"]) $(id).disabled = !s;
  $("message-input").placeholder = s ? `Message ${s.name}` : "Message";
  $("stage").hidden = !s;
  $("empty").hidden = !!s;
  $("messages").hidden = !s;
  $("composer").hidden = !s;
  $("app").classList.toggle("no-server", !s);
}

async function loadServers() {
  state.servers = await call("list_servers");
  if (!currentServer()) state.current = state.servers[0]?.id ?? null;
  renderServers();
  await selectServer(state.current);
}

// Shows a server, and optionally switches between its text chat and call.
async function selectServer(id, view) {
  closeMenu();
  const changed = id !== state.current;
  state.current = id;
  if (view) {
    state.view = view;
    localStorage.setItem("beacon.view", view);
  }
  if (id) {
    state.expanded.add(id);
    saveExpanded();
  }
  // Tells the app what's on screen, so messages there don't count as
  // unread or notify while you're looking.
  invoke("set_viewing", { id, view: state.view }).catch(() => {});
  if (id && state.view === "chat") {
    state.unread.delete(id);
    // A new server's feed marks itself read once it has placed the divider.
    if (!changed) markRead(id);
  }
  localStorage.setItem("beacon.server", id ?? "");
  renderServers();
  renderHeader();
  renderView();
  if (typeof CallUI !== "undefined") CallUI.onServer(id);
  if (typeof MediaUI !== "undefined") MediaUI.onServer(id);
  if (changed || !view) await Promise.all([loadMessages(), loadStatuses()]);
  if (id && state.view === "chat") $("message-input").focus();
}

// ---- messages ----

function fmtTime(ms) {
  const d = new Date(ms);
  const today = new Date();
  const time = d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  return d.toDateString() === today.toDateString() ? time : `${d.toLocaleDateString()} ${time}`;
}

function nearBottom(el) {
  return el.scrollHeight - el.scrollTop - el.clientHeight < 80;
}

function appendMessage(m) {
  if (state.seen.has(m.id)) return;
  state.seen.add(m.id);
  const list = $("messages");
  const stick = nearBottom(list) || m.mine;

  // Messages arrive in order except when history syncs in: put an older
  // message in its place instead of at the end.
  let before = null;
  for (let el = list.lastElementChild; el; el = el.previousElementSibling) {
    if (Number(el.dataset.time) <= m.sent_at_ms) break;
    before = el;
  }

  const li = document.createElement("li");
  li.className = "message" + (m.mine ? " mine" : "") + (m.mentions_me ? " mention" : "");
  li.dataset.time = m.sent_at_ms;
  li.dataset.author = m.author_id;
  noteMember(m);

  const prev = before ? before.previousElementSibling : list.lastElementChild;
  const grouped =
    prev &&
    prev.dataset.author === m.author_id &&
    m.sent_at_ms - Number(prev.dataset.time) < 5 * 60 * 1000;
  const content = document.createElement("div");
  content.className = "content";
  if (!grouped) {
    li.append(newAvatar(m.author_id, m.author_name));
    const head = document.createElement("div");
    head.className = "meta";
    const name = document.createElement("span");
    name.className = "author";
    name.textContent = m.author_name;
    name.title = m.author_id;
    const time = document.createElement("time");
    time.textContent = fmtTime(m.sent_at_ms);
    time.dateTime = new Date(m.sent_at_ms).toISOString();
    head.append(name, time);
    content.append(head);
  } else {
    li.classList.add("grouped");
    const t = document.createElement("time");
    t.className = "gutter-time";
    t.textContent = new Date(m.sent_at_ms).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
    li.append(t);
  }
  // Text (with links), then photos, GIFs, videos and link previews.
  if (typeof MediaUI !== "undefined") {
    MediaUI.renderMessage(m, content);
  } else {
    const body = document.createElement("div");
    body.className = "body";
    body.textContent = m.body;
    content.append(body);
  }
  li.append(content);

  list.insertBefore(li, before);
  if (stick) list.scrollTop = list.scrollHeight;
}

// When this device last showed each server's feed, for the "New" divider.
const readKey = (id) => `beacon.read.${id}`;
function markRead(id) {
  if (!id) return;
  localStorage.setItem(readKey(id), String(Date.now()));
  if (state.unread.has(id)) invoke("mark_read", { id }).catch(() => {});
}

async function loadMessages() {
  const list = $("messages");
  list.replaceChildren();
  state.seen.clear();
  state.members.clear();
  if (state.me) state.members.set(state.me.id, { name: state.me.name, last: 0 });
  renderMembers();
  if (!state.current) return;
  const id = state.current;
  const msgs = await call("messages", { serverId: id });
  if (state.current !== id) return;
  const lastRead = Number(localStorage.getItem(readKey(id)) || 0);
  let firstNew = null;
  for (const m of msgs) {
    if (!firstNew && lastRead && m.sent_at_ms > lastRead && !m.mine) {
      // Goes in before the message, which then starts a new group.
      firstNew = document.createElement("li");
      firstNew.className = "divider";
      firstNew.textContent = "New messages";
      firstNew.dataset.time = m.sent_at_ms - 1;
      list.append(firstNew);
    }
    appendMessage(m);
  }
  if (state.view === "chat") markRead(id);
  loadRoster();
  (firstNew ?? list.lastElementChild)?.scrollIntoView({ block: firstNew ? "center" : "end" });
}

// ---- members ----
// Everyone in the server: online friends first (with what they're playing),
// then the rest, most recent poster first.

// Who's online in the current server, from their signed status updates.
async function loadStatuses() {
  const id = state.current;
  state.status.clear();
  if (!id) return;
  try {
    const all = await invoke("statuses", { serverId: id });
    if (state.current !== id) return;
    state.status = new Map(all.map((s) => [s.id, s]));
  } catch {
    // The server may have just been left or deleted.
  }
  renderMembers();
}

// Our own status, shaped like a friend's.
function myStatus() {
  const me = state.me_status;
  if (!me) return { availability: "online" };
  return { availability: me.shown === "offline" ? "invisible" : me.shown, game: me.game, game_since_ms: me.game_since_ms };
}

const AVAILABILITY = { online: "Online", idle: "Idle", dnd: "Do not disturb", invisible: "Invisible", offline: "Offline" };
// Online first, then busy, then idle, then offline.
const RANK = { online: 0, dnd: 1, idle: 2, invisible: 3 };

function forHow(sinceMs) {
  const mins = Math.floor((Date.now() - sinceMs) / 60000);
  if (!sinceMs || mins < 1) return "";
  return mins < 60 ? ` · ${mins} min` : ` · ${Math.floor(mins / 60)} h ${mins % 60} min`;
}

// The line under a name: the game they're in, else how available they are.
function statusLine(st) {
  if (!st) return "";
  if (st.game) return `Playing ${st.game}${forHow(st.game_since_ms)}`;
  return st.availability === "online" ? "" : AVAILABILITY[st.availability] ?? "";
}

function presenceDot(st) {
  const dot = document.createElement("span");
  dot.className = "presence " + (st ? st.availability : "offline");
  dot.title = st ? AVAILABILITY[st.availability] ?? "" : "Offline";
  return dot;
}

function noteMember(m) {
  const prev = state.members.get(m.author_id);
  if (prev && prev.last > m.sent_at_ms) return;
  state.members.set(m.author_id, { name: m.author_name, last: m.sent_at_ms });
  clearTimeout(noteMember.timer);
  noteMember.timer = setTimeout(renderMembers, 0);
}

// Names are chosen freely, so two people can show the same one, e.g. to
// pass as someone else. Ids that share a name get a short tag of their id
// wherever the name shows, so the copy can be told apart.
function twinIds() {
  const byName = new Map();
  for (const [id, p] of state.members) {
    const key = (p.name || "").trim().toLowerCase();
    if (!byName.has(key)) byName.set(key, []);
    byName.get(key).push(id);
  }
  if (state.me?.name) {
    const mine = byName.get(state.me.name.trim().toLowerCase());
    if (mine && !mine.includes(state.me.id)) mine.push(state.me.id);
  }
  return new Set([...byName.values()].filter((ids) => ids.length > 1).flat());
}

function idTag(id) {
  const tag = document.createElement("span");
  tag.className = "id-tag";
  tag.textContent = `#${id.slice(0, 6)}`;
  tag.title = "Someone else here uses this name too. This tag shows which person this is.";
  return tag;
}

function markTwins(twins) {
  for (const name of $("messages").querySelectorAll(".message .author")) {
    const id = name.closest(".message")?.dataset.author;
    if (id && twins.has(id) && !name.querySelector(".id-tag")) name.append(" ", idTag(id));
  }
}

function renderMembers() {
  const twins = twinIds();
  markTwins(twins);
  const list = $("member-list");
  list.replaceChildren();
  const s = currentServer();
  $("members").hidden = !s;
  if (!s) return;
  // Posters, plus people who joined but haven't posted, minus people who
  // left. Friends on versions without join records show once they post.
  const all = new Map(state.members);
  const roster = state.roster?.id === s.id ? state.roster.members : [];
  for (const m of roster) {
    if (m.id === state.me?.id) continue;
    if (!m.joined) all.delete(m.id);
    else if (!all.has(m.id)) all.set(m.id, { name: m.name, last: 0, joinedAt: m.at_ms });
  }
  const statusOf = (id) => (id === state.me?.id ? myStatus() : state.status.get(id));
  const rank = (id) => RANK[statusOf(id)?.availability] ?? 9;
  const people = [...all.entries()].sort((a, b) => rank(a[0]) - rank(b[0]) || b[1].last - a[1].last);
  const online = people.filter(([id]) => id !== state.me?.id && state.status.has(id)).length;
  $("members-online").textContent = `Members — ${people.length}` + (online ? ` · ${online} online` : "");
  for (const [id, p] of people) {
    const me = id === state.me?.id;
    const st = statusOf(id);
    const li = document.createElement("li");
    li.className = "member" + (me ? " me" : "") + (st && st.availability !== "invisible" ? "" : " offline");
    const wrap = document.createElement("span");
    wrap.className = "avatar-wrap";
    wrap.append(newAvatar(id, p.name, "sm"), presenceDot(st));
    const text = document.createElement("div");
    text.className = "member-text";
    const name = document.createElement("div");
    name.className = "member-name";
    name.textContent = p.name;
    name.title = id;
    if (twins.has(id)) name.append(" ", idTag(id));
    const sub = document.createElement("div");
    sub.className = "member-sub";
    const line = statusLine(st);
    if (st?.game) sub.classList.add("playing");
    sub.textContent = line
      ? (me ? `You · ${line}` : line)
      : me
      ? "You"
      : p.last
        ? `Last posted ${fmtTime(p.last)}`
        : p.joinedAt
          ? `Joined ${fmtTime(p.joinedAt)}`
          : "";
    text.append(name, sub);
    li.append(wrap, text);
    list.append(li);
  }
}

$("toggle-members").addEventListener("click", () => {
  const shown = !$("app").classList.toggle("no-members");
  $("toggle-members").setAttribute("aria-pressed", String(shown));
  $("toggle-members").title = shown ? "Hide members" : "Show members";
  localStorage.setItem("beacon.members", shown ? "1" : "0");
});

$("composer").addEventListener("submit", safe(async (e) => {
  e.preventDefault();
  const input = $("message-input");
  const body = input.value.trim();
  const server = state.current;
  if (!server) return;
  // Attachments that are still being read in finish first.
  const media = typeof MediaUI !== "undefined" ? await MediaUI.takeOutgoing() : null;
  if (!body && !media?.attachments.length) return;
  input.value = "";
  try {
    const m = await call("send_message", {
      serverId: server,
      body,
      attachments: media?.attachments ?? [],
      previews: media?.previews ?? [],
    });
    media?.sent();
    if (m.server_id === state.current) appendMessage(m);
  } catch {
    input.value = body; // keep the text and media so it can be retried
    media?.restore();
  }
}));

// ---- dialogs ----

for (const btn of document.querySelectorAll("[data-close]")) {
  btn.addEventListener("click", () => btn.closest("dialog").close());
}

function openAdd() {
  $("create-name").value = "";
  $("join-ticket").value = "";
  $("add-dialog").showModal();
  $("create-name").focus();
}
$("add-server").addEventListener("click", openAdd);
$("empty-add").addEventListener("click", openAdd);

$("create-form").addEventListener("submit", safe(async (e) => {
  e.preventDefault();
  const s = await call("create_server", { name: $("create-name").value });
  $("add-dialog").close();
  addServer(s);
  await selectServer(s.id);
}));

$("join-form").addEventListener("submit", safe(async (e) => {
  e.preventDefault();
  const s = await call("join_server", { ticket: $("join-ticket").value });
  $("add-dialog").close();
  addServer(s);
  await selectServer(s.id);
}));

const openInvite = safe(async () => {
  const ta = $("invite-ticket");
  ta.value = "Getting an address friends can reach…";
  $("invite-dialog").showModal();
  ta.value = await call("invite", { serverId: state.current });
  ta.select();
});
$("invite").addEventListener("click", openInvite);

$("copy-invite").addEventListener("click", safe(async () => {
  const ta = $("invite-ticket");
  ta.select();
  try {
    await navigator.clipboard.writeText(ta.value);
  } catch {
    document.execCommand("copy");
  }
  $("copy-invite").textContent = "Copied";
  setTimeout(() => ($("copy-invite").textContent = "Copy"), 1500);
}));

function openDelete() {
  $("delete-name").textContent = currentServer()?.name ?? "";
  $("delete-dialog").showModal();
}

function openLeave() {
  $("leave-name").textContent = currentServer()?.name ?? "";
  $("leave-dialog").showModal();
}

// ---- server menu ----

function closeMenu() {
  $("server-menu").hidden = true;
  $("server-menu-btn").setAttribute("aria-expanded", "false");
}

// Opens the server menu under the server name.
function openMenu() {
  const s = currentServer();
  if (!s) return;
  // Only the person who made a server can delete it.
  const del = $("server-menu").querySelector('[data-action="delete"]');
  del.hidden = !s.owned;
  $("server-menu").hidden = false;
  $("server-menu-btn").setAttribute("aria-expanded", "true");
  $("server-menu").querySelector("button").focus();
  // For older servers this depends on who posted first, which can change
  // as history syncs, so ask again.
  invoke("can_delete_server", { serverId: s.id })
    .then((can) => {
      s.owned = can;
      if (currentServer() === s) del.hidden = !can;
    })
    .catch(() => {});
}

$("server-menu-btn").addEventListener("click", (e) => {
  e.stopPropagation();
  if ($("server-menu").hidden) openMenu();
  else closeMenu();
});
$("server-options").addEventListener("click", () => openSettings());

// ---- server settings ----

// Shows the server's details, its members, and leave and delete.
const openSettings = safe(async () => {
  const id = state.current;
  if (!id) return;
  const info = await call("server_info", { serverId: id });
  if (state.current !== id) return;
  renderSettings(info);
  if (!$("server-settings").open) $("server-settings").showModal();
});

function renderSettings(info) {
  state.roster = info;
  const s = currentServer();
  if (s) s.owned = info.can_delete;
  avatar($("ss-avatar"), info.id, info.name);
  $("ss-name").textContent = info.name;
  const creator = info.members.find((m) => m.id === info.creator_id);
  $("ss-creator").textContent = info.legacy
    ? "Made before Beacon kept track of who made servers"
    : info.creator_id === state.me?.id
      ? "You made this server"
      : `Made by ${creator?.name ?? `#${info.creator_id.slice(0, 6)}`}`;
  const joined = info.members.filter((m) => m.joined);
  const left = info.members.filter((m) => !m.joined);
  $("ss-count").textContent = String(joined.length);
  const list = $("ss-members");
  list.replaceChildren();
  for (const m of [...joined, ...left]) {
    const li = document.createElement("li");
    li.className = "member" + (m.id === state.me?.id ? " me" : "") + (m.joined ? "" : " left");
    const text = document.createElement("div");
    text.className = "member-text";
    const name = document.createElement("div");
    name.className = "member-name";
    name.textContent = m.name;
    name.title = m.id;
    if (m.id === info.creator_id) {
      const badge = document.createElement("span");
      badge.className = "ss-badge";
      badge.textContent = "Creator";
      name.append(badge);
    }
    const sub = document.createElement("div");
    sub.className = "member-sub";
    sub.textContent = m.joined
      ? (m.id === state.me?.id ? "You · " : "") + `joined ${fmtTime(m.at_ms)}`
      : `Left ${fmtTime(m.at_ms)}`;
    text.append(name, sub);
    li.append(newAvatar(m.id, m.name, "sm"), text);
    list.append(li);
  }
  $("ss-delete-row").hidden = !info.can_delete;
  $("ss-delete-why").textContent = info.legacy
    ? "This server is from before Beacon kept track of who made it, so it lets whoever posted first delete it. That's you. Deletes it and its history for everyone, and friends who are offline lose it the next time they connect. This can't be undone."
    : "Deletes it and its history for everyone. Friends who are offline lose it the next time they connect. This can't be undone.";
  const noDelete = $("ss-no-delete");
  noDelete.hidden = info.can_delete;
  noDelete.textContent = info.legacy
    ? "This server is from before Beacon kept track of who made it. Whoever posted first in it can delete it for everyone."
    : "Only the person who made this server can delete it for everyone.";
  renderMembers();
}

// Reloads who's in the current server, for the members list and settings.
async function loadRoster() {
  const id = state.current;
  if (!id) return;
  try {
    const info = await invoke("server_info", { serverId: id });
    if (state.current === id) renderSettings(info);
  } catch {
    // The server may have just been left or deleted.
  }
}

$("ss-invite").addEventListener("click", () => {
  $("server-settings").close();
  openInvite();
});
$("ss-leave").addEventListener("click", () => {
  $("server-settings").close();
  openLeave();
});
$("ss-delete").addEventListener("click", () => {
  $("server-settings").close();
  openDelete();
});
$("server-menu").addEventListener("click", (e) => {
  const action = e.target.closest("[data-action]")?.dataset.action;
  closeMenu();
  if (action === "invite") openInvite();
  if (action === "leave") openLeave();
  if (action === "delete") openDelete();
});
document.addEventListener("click", (e) => {
  if (!e.target.closest("#server-menu")) closeMenu();
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !$("server-menu").hidden) {
    closeMenu();
    $("server-menu-btn").focus();
  }
});

$("confirm-leave").addEventListener("click", safe(async () => {
  const id = state.current;
  $("leave-dialog").close();
  await call("leave_server", { serverId: id });
  state.servers = state.servers.filter((s) => s.id !== id);
  state.current = state.servers[0]?.id ?? null;
  await selectServer(state.current);
}));

// Drops a server from the list, moving to another if it was showing.
async function removeServer(id) {
  state.servers = state.servers.filter((s) => s.id !== id);
  state.unread.delete(id);
  if (state.current === id) {
    state.current = state.servers[0]?.id ?? null;
    await selectServer(state.current);
  } else {
    renderServers();
  }
}

$("confirm-delete").addEventListener("click", safe(async () => {
  const id = state.current;
  $("delete-dialog").close();
  await call("delete_server", { serverId: id });
  await removeServer(id);
}));

function renderMe() {
  $("me-name").textContent = state.me?.name ?? "";
  const st = myStatus();
  $("me-dot").className = "presence " + st.availability;
  $("me-status").textContent = st.game ? `Playing ${st.game}` : AVAILABILITY[st.availability] ?? "Online";
  $("me-status").title = st.game ? AVAILABILITY[st.availability] : "";
  for (const b of $("status-menu").querySelectorAll("[data-status]")) {
    b.setAttribute("aria-checked", String(b.dataset.status === (state.prefs?.status ?? "online")));
  }
  avatar($("me-avatar"), state.me?.id ?? "", state.me?.name ?? "");
  if (state.me && state.members.has(state.me.id)) {
    state.members.get(state.me.id).name = state.me.name;
    renderMembers();
  }
}

$("me").addEventListener("click", () => {
  $("name-input").value = state.me?.name ?? "";
  renderPhotoField();
  $("name-dialog").showModal();
  $("name-input").select();
});

$("name-form").addEventListener("submit", safe(async (e) => {
  e.preventDefault();
  const name = $("name-input").value.trim();
  await call("set_name", { name });
  state.me.name = name;
  renderMe();
  $("name-dialog").close();
}));

// ---- profile photo ----

function renderPhotoField() {
  avatar($("photo-preview"), state.me?.id ?? "", state.me?.name ?? "");
  const has = state.avatars.has(state.me?.id);
  $("photo-pick").textContent = has ? "Change photo" : "Upload photo";
  $("photo-remove").hidden = !has;
}

$("photo-pick").addEventListener("click", () => $("photo-input").click());

$("photo-input").addEventListener("change", safe(async (e) => {
  const file = e.target.files?.[0];
  e.target.value = "";
  if (!file) return;
  const pick = $("photo-pick");
  pick.disabled = true;
  pick.textContent = "Saving…";
  try {
    // Rust decodes, crops and re-encodes it; nothing else from the file
    // leaves this device.
    const hash = await call("set_avatar", new Uint8Array(await file.arrayBuffer()));
    setAvatar(state.me.id, hash);
  } finally {
    pick.disabled = false;
    renderPhotoField();
  }
}));

$("photo-remove").addEventListener("click", safe(async () => {
  await call("clear_avatar");
  setAvatar(state.me.id, null);
  renderPhotoField();
}));

// ---- status and notifications ----

async function savePrefs(change) {
  const before = state.prefs;
  state.prefs = { ...state.prefs, ...change };
  renderMe();
  renderActivityPrefs();
  try {
    await call("set_prefs", { prefs: state.prefs });
  } catch {
    state.prefs = before;
    renderMe();
    renderActivityPrefs();
  }
}

// The checkboxes in Settings, which apply as soon as they're changed.
const PREF_BOXES = {
  "pref-share-game": "share_game",
  "pref-mentions": "notify_mentions",
  "pref-messages": "notify_messages",
  "pref-calls": "notify_calls",
  "pref-dms": "notify_dms",
};

function renderActivityPrefs() {
  if (!state.prefs) return;
  for (const [id, key] of Object.entries(PREF_BOXES)) $(id).checked = !!state.prefs[key];
  const detected = state.me_status?.detected;
  $("game-detected").textContent = detected
    ? `Playing now: ${detected}`
    : "Shows the game you're playing next to your name. Nothing is shared until a game is running.";
  $("pref-dnd-note").hidden = state.prefs.status !== "dnd";
}

for (const [id, key] of Object.entries(PREF_BOXES)) {
  $(id).addEventListener("change", (e) => savePrefs({ [key]: e.target.checked }));
}

function closeStatusMenu() {
  $("status-menu").hidden = true;
  $("me-status-btn").setAttribute("aria-expanded", "false");
}

$("me-status-btn").addEventListener("click", (e) => {
  e.stopPropagation();
  const open = $("status-menu").hidden;
  $("status-menu").hidden = !open;
  $("me-status-btn").setAttribute("aria-expanded", String(open));
  if (open) $("status-menu").querySelector('[aria-checked="true"]')?.focus();
});

$("status-menu").addEventListener("click", (e) => {
  const b = e.target.closest("[data-status]");
  if (!b) return;
  closeStatusMenu();
  savePrefs({ status: b.dataset.status });
});

document.addEventListener("click", (e) => {
  if (!e.target.closest("#status-menu")) closeStatusMenu();
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !$("status-menu").hidden) {
    closeStatusMenu();
    $("me-status-btn").focus();
  }
});

// "Playing X · 12 min" moves on by itself.
setInterval(() => {
  if (state.me_status?.game || [...state.status.values()].some((s) => s.game)) renderMembers();
}, 60000);

// ---- events from the node ----

listen("profile:photo", ({ payload }) => {
  setAvatar(payload.id, payload.hash);
  if (payload.id === state.me?.id) renderPhotoField();
});

listen("chat:message", ({ payload: m }) => {
  if (m.server_id === state.current && state.view === "chat") {
    appendMessage(m);
    if (document.hasFocus()) markRead(m.server_id);
  } else if (m.server_id === state.current) {
    appendMessage(m);
  }
  // Unread counts come from the app, in unread:changed.
});

listen("unread:changed", ({ payload: u }) => {
  if (u.count || u.mentions) state.unread.set(u.id, { count: u.count, mentions: u.mentions });
  else state.unread.delete(u.id);
  renderServers();
});

listen("presence:changed", ({ payload: p }) => {
  if (p.server_id !== state.current) return;
  if (p.status) state.status.set(p.id, p.status);
  else state.status.delete(p.id);
  clearTimeout(renderMembers.timer);
  renderMembers.timer = setTimeout(renderMembers, 50);
});

listen("presence:me", ({ payload }) => {
  state.me_status = payload;
  renderMe();
  renderMembers();
  renderActivityPrefs();
});

listen("chat:peers", ({ payload }) => {
  const s = state.servers.find((x) => x.id === payload.server_id);
  if (!s) return;
  s.online = payload.online;
  renderServers();
  if (s.id === state.current) renderHeader();
});

window.addEventListener("focus", () => {
  if (state.view === "chat") markRead(state.current);
});

listen("chat:reload", () => loadMessages());

listen("server:members", ({ payload }) => {
  if (payload.server_id === state.current) loadRoster();
});

listen("server:deleted", async ({ payload }) => {
  if (!state.servers.some((s) => s.id === payload.server_id)) return;
  await removeServer(payload.server_id);
  showError(`${payload.name || "A server"} was deleted by the person who made it.`);
});

// ---- updates ----

// Beacon downloads new versions in the background (see updater.rs); this
// shows the card that installs one with a restart.
function showUpdate(u) {
  if (!u) return;
  $("update-version").textContent = `Beacon ${u.version}`;
  $("update-card").hidden = false;
}

listen("update:ready", ({ payload }) => showUpdate(payload));

$("update-restart").addEventListener("click", async () => {
  const inCall = !$("call-bar").hidden;
  $("update-restart").title = "";
  if (inCall && $("update-restart").dataset.confirm !== "1") {
    // Ask once by changing the button, instead of a dialog.
    $("update-restart").dataset.confirm = "1";
    $("update-restart").textContent = "Leave call?";
    $("update-restart").title = "Restarting ends your call";
    return;
  }
  $("update-restart").disabled = true;
  $("update-restart").textContent = "Restarting…";
  try {
    await call("install_update");
  } catch {
    $("update-restart").disabled = false;
    $("update-restart").textContent = "Restart";
    delete $("update-restart").dataset.confirm;
  }
});

$("update-check").addEventListener("click", async () => {
  const btn = $("update-check");
  btn.disabled = true;
  btn.textContent = "Checking…";
  try {
    const u = await call("check_for_update");
    if (u) showUpdate(u);
    btn.textContent = u ? `Beacon ${u.version} is ready, restart to update` : "You're up to date";
  } catch {
    btn.textContent = "Check for updates";
  } finally {
    btn.disabled = false;
  }
});

// ---- start ----

// Starts once every script has loaded, so media.js and call.js are ready
// when the first messages render.
window.addEventListener("DOMContentLoaded", async () => {
  invoke("app_version").then((v) => ($("version").textContent = `v${v}`));
  invoke("update_ready").then(showUpdate).catch(() => {});
  if (localStorage.getItem("beacon.members") === "0") {
    $("app").classList.add("no-members");
    $("toggle-members").setAttribute("aria-pressed", "false");
  }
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
  await loadServers();
});
