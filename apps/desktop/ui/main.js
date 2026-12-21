const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);

// Turn off the webview's own right-click menu (back, refresh, inspect, print).
// Text boxes keep it so cut, copy and paste still work there; our own menus
// (like right-clicking a server) call preventDefault themselves and still open.
document.addEventListener("contextmenu", (e) => {
  const t = e.target instanceof Element ? e.target : null;
  const field = t?.closest("input, textarea, [contenteditable]:not([contenteditable='false'])");
  const typing =
    field && (field.tagName !== "INPUT" || ["text", "search", "url", "email", "password", "number", ""].includes(field.type));
  if (!typing) e.preventDefault();
});

// Wraps an async handler: call() already shows the error, so swallow it here.
const safe = (fn) => (...args) => fn(...args).catch(() => {});

const state = {
  me: null,
  servers: [], // [{ id, name, online }]
  friends: [], // [{ id, name, added_at_ms, pending }] (pending: they haven't accepted yet)
  requests: [], // friend requests waiting on us: [{ id, name, at_ms }]
  dms: [], // direct message conversations: [{ id, peer_id, name, delivered_ms, last_ms }]
  current: null, // server id, or a conversation's id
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

// A short neutral note at the bottom of the window.
function showNotice(text) {
  const el = $("notice");
  el.textContent = text;
  el.hidden = false;
  clearTimeout(showNotice.timer);
  showNotice.timer = setTimeout(() => (el.hidden = true), 4000);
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
    // Right-click a server for its settings (invite, leave, delete).
    b.addEventListener("contextmenu", async (e) => {
      e.preventDefault();
      e.stopPropagation();
      if (!active) await selectServer(s.id);
      openSettings();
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
          row.dataset.server = s.id;
          row.dataset.person = p.id;
          if (CallUI.isSpeaking(s.id, p.id)) row.classList.add("speaking");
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
  renderDms(list);
}

// Direct messages, below the servers: one entry per person, newest first.
function renderDms(list) {
  const label = document.createElement("div");
  label.className = "section-label dm-label";
  const text = document.createElement("span");
  text.textContent = "Direct messages";
  const add = document.createElement("button");
  add.className = "icon-btn xs";
  add.title = "Add a friend";
  add.setAttribute("aria-label", "Add a friend");
  add.append(svgIcon("user-plus"));
  add.addEventListener("click", openFriends);
  if (state.requests.length) {
    const count = document.createElement("span");
    count.className = "request-count";
    count.textContent = state.requests.length;
    count.title = `${state.requests.length} friend request${state.requests.length === 1 ? "" : "s"}`;
    text.append(count);
  }
  label.append(text, add);
  list.append(label);
  // Friend requests waiting on us come first.
  for (const r of state.requests) list.append(requestRow(r));
  // Friends we haven't talked to yet show after the conversations.
  const talking = new Set(state.dms.map((d) => d.peer_id));
  const quiet = state.friends.filter((f) => !talking.has(f.id) && f.id !== state.me?.id);
  if (!state.dms.length && !quiet.length) {
    if (state.requests.length) return;
    const hint = document.createElement("p");
    hint.className = "dm-hint";
    hint.textContent = "Message someone from a beacon's member list, or add a friend.";
    list.append(hint);
    return;
  }
  const quietEls = [];
  for (const f of quiet) {
    const b = document.createElement("button");
    b.className = "server dm quiet" + (f.pending ? " pending" : "");
    b.title = f.pending ? `Friend request sent to ${f.name}` : `Message ${f.name}`;
    const name = document.createElement("span");
    name.className = "server-name";
    name.textContent = f.name;
    if (f.pending) {
      const note = document.createElement("small");
      note.textContent = "Request sent";
      name.append(note);
    }
    b.append(newAvatar(f.id, f.name), name);
    b.addEventListener("click", () => openDm(f.id));
    quietEls.push(b);
  }
  for (const d of state.dms) {
    const active = d.id === state.current;
    const b = document.createElement("button");
    b.className =
      "server dm" + (active ? " active" : "") + (d.request ? " request" : "") + (state.unread.has(d.id) && !active ? " unread" : "");
    b.title = `${d.name} · ${d.peer_id}`;
    if (active) b.setAttribute("aria-current", "page");
    const name = document.createElement("span");
    name.className = "server-name";
    name.textContent = d.name;
    if (d.request) {
      const note = document.createElement("small");
      note.textContent = "Message request";
      name.append(note);
    }
    b.append(newAvatar(d.peer_id, d.name), name);
    b.addEventListener("click", () => selectServer(d.id, "chat"));
    list.append(b);
  }
  list.append(...quietEls);
}

// Who the member menu is open for, if anyone.
const memberMenu = { id: null, name: "" };

// Friends who accepted (or were friends before requests existed).
const isFriend = (id) => state.friends.some((f) => f.id === id && !f.pending);
// We asked them and they haven't answered.
const isAsked = (id) => state.friends.some((f) => f.id === id && f.pending);
// They asked us and we haven't answered.
const hasAskedUs = (id) => state.requests.some((r) => r.id === id);

// A small tag saying whether someone is a friend, or on the way to being one.
function friendTag(id) {
  const [text, cls, title] = isFriend(id)
    ? ["Friend", "", "You're friends"]
    : hasAskedUs(id)
      ? ["Wants to be friends", " asked", "They sent you a friend request"]
      : isAsked(id)
        ? ["Request sent", " pending", "Waiting for them to accept your friend request"]
        : [];
  if (!text) return null;
  const tag = document.createElement("span");
  tag.className = "friend-tag" + cls;
  tag.textContent = text;
  tag.title = title;
  return tag;
}

// What the friend button does for someone, and what it says.
function friendAction(id, name) {
  if (hasAskedUs(id)) return { kind: "accept", label: `Accept ${name}'s friend request`, short: "Accept friend request" };
  if (isFriend(id)) return { kind: "remove", label: `Remove ${name} from friends`, short: "Remove from friends" };
  if (isAsked(id)) return { kind: "cancel", label: `Cancel your friend request to ${name}`, short: "Cancel friend request" };
  return { kind: "add", label: `Add ${name} as a friend`, short: "Add as a friend" };
}

async function loadFriends() {
  const [friends, requests] = await Promise.all([
    invoke("list_friends").catch(() => state.friends),
    invoke("friend_requests").catch(() => state.requests),
  ]);
  state.friends = friends;
  state.requests = requests;
  renderServers();
  renderHeader();
  renderMembers();
  const t = $("friend-toast");
  if (!t.hidden && !hasAskedUs(t.dataset.id)) hideFriendToast();
}

// A friend request in the sidebar, with accept and decline.
function requestRow(r) {
  const row = document.createElement("div");
  row.className = "server dm friend-request";
  row.title = r.id;
  const name = document.createElement("span");
  name.className = "server-name";
  name.textContent = r.name;
  const note = document.createElement("small");
  note.textContent = "Friend request";
  name.append(note);
  const accept = document.createElement("button");
  accept.className = "icon-btn sm accept";
  accept.title = `Accept ${r.name}'s friend request`;
  accept.setAttribute("aria-label", accept.title);
  accept.append(svgIcon("check"));
  accept.addEventListener("click", () => answerRequest(r.id, true));
  const decline = document.createElement("button");
  decline.className = "icon-btn sm decline";
  decline.title = `Decline ${r.name}'s friend request`;
  decline.setAttribute("aria-label", decline.title);
  decline.append(svgIcon("x"));
  decline.addEventListener("click", () => answerRequest(r.id, false));
  row.append(newAvatar(r.id, r.name), name, accept, decline);
  return row;
}

const answerRequest = safe(async (id, yes) => {
  const name = state.requests.find((r) => r.id === id)?.name ?? "them";
  if (yes) await call("accept_friend", { peerId: id });
  else await call("decline_friend", { peerId: id });
  if ($("friend-toast").dataset.id === id) hideFriendToast();
  await loadFriends();
  showNotice(yes ? `You and ${name} are now friends` : `Declined ${name}'s friend request`);
});

// Pops up a request that just came in, for a while.
function showFriendToast(r) {
  const t = $("friend-toast");
  t.dataset.id = r.id;
  $("friend-toast-avatar").replaceChildren(newAvatar(r.id, r.name));
  const strong = document.createElement("strong");
  strong.textContent = r.name;
  const sub = document.createElement("span");
  sub.textContent = "sent you a friend request";
  $("friend-toast-text").replaceChildren(strong, sub);
  t.hidden = false;
  clearTimeout(showFriendToast.timer);
  showFriendToast.timer = setTimeout(hideFriendToast, 20000);
}

function hideFriendToast() {
  const t = $("friend-toast");
  t.hidden = true;
  delete t.dataset.id;
}

$("friend-toast-accept").addEventListener("click", () => answerRequest($("friend-toast").dataset.id, true));
$("friend-toast-decline").addEventListener("click", () => answerRequest($("friend-toast").dataset.id, false));

// The add-a-friend dialog: our code to send, and a box for theirs.
const openFriends = safe(async () => {
  const mine = $("my-friend-code");
  mine.value = "Getting an address friends can reach…";
  $("friend-code-input").value = "";
  $("friends-dialog").showModal();
  $("friend-code-input").focus();
  mine.value = await call("friend_code");
});

$("copy-friend-code").addEventListener("click", safe(async () => {
  const ta = $("my-friend-code");
  ta.select();
  try {
    await navigator.clipboard.writeText(ta.value);
  } catch {
    document.execCommand("copy");
  }
  $("copy-friend-code").textContent = "Copied";
  setTimeout(() => ($("copy-friend-code").textContent = "Copy"), 1500);
}));

$("add-friend-form").addEventListener("submit", safe(async (e) => {
  e.preventDefault();
  const id = await call("add_friend_code", { code: $("friend-code-input").value.trim() });
  $("friends-dialog").close();
  await loadFriends();
  const f = state.friends.find((x) => x.id === id);
  if (f?.pending) showNotice(`Friend request sent to ${f.name}`);
  else if (f) showNotice(`You and ${f.name} are now friends`);
}));

const toggleFriend = safe(async (id) => {
  const kind = friendAction(id, "").kind;
  if (kind === "accept") return answerRequest(id, true);
  if (kind === "remove" || kind === "cancel") await call("remove_friend", { peerId: id });
  else await call("add_friend", { peerId: id });
  await loadFriends();
  if (kind === "add") {
    const f = state.friends.find((x) => x.id === id);
    showNotice(f?.pending ? `Friend request sent to ${f.name}` : `You and ${f?.name ?? "them"} are now friends`);
  }
});

function currentDm() {
  return state.dms.find((d) => d.id === state.current) || null;
}

async function loadDms() {
  state.dms = await call("list_dms");
  renderServers();
}

// Keeps a conversation's entry up to date and the list newest first.
function upsertDm(d) {
  state.dms = [d, ...state.dms.filter((x) => x.id !== d.id)].sort((a, b) => b.last_ms - a.last_ms);
}

// Opens (or goes to) the conversation with someone in one of our servers.
const openDm = safe(async (peerId) => {
  const d = await call("open_dm", { peerId });
  // Opening it also allows their messages, if it was a request.
  upsertDm(d);
  await selectServer(d.id, "chat");
});

// Our messages the other person doesn't have yet are dimmed, with a note
// above the composer saying what they wait for.
function renderDelivery() {
  const d = currentDm();
  const note = $("dm-note");
  if (!d) {
    note.hidden = true;
    return;
  }
  let waiting = 0;
  let oldest = Infinity;
  for (const li of $("messages").querySelectorAll(".message.mine")) {
    const t = Number(li.dataset.time);
    const pending = t > d.delivered_ms;
    li.classList.toggle("pending", pending);
    if (pending) {
      waiting++;
      oldest = Math.min(oldest, t);
    }
  }
  note.hidden = !waiting;
  if (!waiting) return;
  // A send normally lands in well under a second; past that, they're
  // probably offline.
  const age = Date.now() - oldest;
  note.textContent =
    age < 4000
      ? "Sending…"
      : `${waiting === 1 ? "1 message is" : `${waiting} messages are`} waiting for ${d.name}. ` +
        `They'll get ${waiting === 1 ? "it" : "them"} the next time you're both online.`;
  clearTimeout(renderDelivery.timer);
  if (age < 4000) renderDelivery.timer = setTimeout(renderDelivery, 4000 - age + 50);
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
  if (currentDm()) {
    $("app").classList.remove("view-call");
    $("app").classList.add("view-chat");
    return;
  }
  $("app").classList.toggle("view-call", !!s && state.view === "call");
  $("app").classList.toggle("view-chat", !s || state.view === "chat");
  renderMembersToggle();
}

function addServer(s) {
  if (!state.servers.some((x) => x.id === s.id)) state.servers = [...state.servers, s];
}

function currentServer() {
  return state.servers.find((s) => s.id === state.current) || null;
}

function renderHeader() {
  const d = currentDm();
  $("app").classList.toggle("in-dm", !!d);
  $("server-avatar").classList.toggle("square", !d);
  $("close-dm").hidden = !d;
  $("dm-friend").hidden = !d;
  if (d) {
    const act = friendAction(d.peer_id, d.name);
    $("dm-friend").title = act.label;
    $("dm-friend").setAttribute("aria-label", act.label);
    $("dm-friend").setAttribute("aria-pressed", String(act.kind === "remove" || act.kind === "cancel"));
  }
  if (d) {
    $("server-name").textContent = d.name;
    $("server-name").title = d.peer_id;
    avatar($("server-avatar"), d.peer_id, d.name);
    $("server-avatar").hidden = false;
    $("online").replaceChildren(
      d.request
        ? `Message request · only you and ${d.name} can see this`
        : isFriend(d.peer_id)
        ? `Friend · only you and ${d.name} can see this`
        : isAsked(d.peer_id)
          ? `Friend request sent · only you and ${d.name} can see this`
          : `Direct message · only you and ${d.name} can see this`,
    );
    $("online").classList.remove("live");
    for (const id of ["invite", "server-options"]) $(id).disabled = true;
    // A conversation they started waits for us to allow it before we write.
    const canWrite = !d.request;
    for (const id of ["message-input", "send", "attach"]) $(id).disabled = !canWrite;
    $("message-input").placeholder = `Message ${d.name}`;
    $("stage").hidden = true;
    $("empty").hidden = true;
    $("messages").hidden = false;
    $("composer").hidden = !canWrite;
    $("dm-locked").hidden = canWrite;
    $("dm-locked-text").textContent = `${d.name} wants to message you. Allow messages from ${d.name}?`;
    $("app").classList.remove("no-server");
    $("members").hidden = true;
    return;
  }
  $("server-name").removeAttribute("title");
  $("dm-note").hidden = true;
  $("dm-locked").hidden = true;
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
  for (const id of ["invite", "server-options", "message-input", "send", "attach", "open-search", "open-pins"]) $(id).disabled = !s;
  $("message-input").placeholder = s ? `Message ${s.name}` : "Message";
  $("stage").hidden = !s;
  $("empty").hidden = !!s;
  $("messages").hidden = !s;
  $("composer").hidden = !s;
  $("app").classList.toggle("no-server", !s);
}

async function loadServers() {
  state.servers = await call("list_servers");
  if (!currentServer() && !currentDm()) state.current = state.servers[0]?.id ?? null;
  renderServers();
  await selectServer(state.current);
}

// Shows a server, and optionally switches between its text chat and call.
async function selectServer(id, view) {
  closeMemberMenu();
  const changed = id !== state.current;
  state.current = id;
  if (view) {
    state.view = view;
    localStorage.setItem("beacon.view", view);
  }
  if (id && !currentDm()) {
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
  // Conversations have no call.
  if (typeof CallUI !== "undefined") CallUI.onServer(currentDm() ? null : id);
  if (typeof MediaUI !== "undefined") MediaUI.onServer(id);
  if (changed && typeof ChatUI !== "undefined") ChatUI.onServer(id);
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
  li.dataset.id = m.id;
  noteMember(m);

  const prev = before ? before.previousElementSibling : list.lastElementChild;
  // A reply always shows who sent it, under the quote.
  const grouped =
    !m.reply_to &&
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
  // Replies, mentions, edits, reactions and pins.
  if (typeof ChatUI !== "undefined") ChatUI.decorate(li, m);

  list.insertBefore(li, before);
  if (stick) list.scrollTop = list.scrollHeight;
  if (m.mine && currentDm()?.id === m.server_id) {
    clearTimeout(appendMessage.delivery);
    appendMessage.delivery = setTimeout(renderDelivery, 0);
  }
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
  if (currentDm()) renderDelivery();
  else loadRoster();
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
    name.title = id;
    const nameText = document.createElement("span");
    nameText.className = "member-name-text";
    nameText.textContent = p.name;
    name.append(nameText);
    if (twins.has(id)) name.append(idTag(id));
    const tag = me ? null : friendTag(id);
    if (tag) name.append(tag);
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
    if (!me) {
      const actions = document.createElement("span");
      actions.className = "member-actions";
      actions.append(...memberButtons(id, p.name));
      li.append(actions);
      li.tabIndex = 0;
      li.dataset.id = id;
      li.setAttribute("aria-haspopup", "menu");
      li.addEventListener("click", (e) => {
        e.stopPropagation();
        openMemberMenu(li, id, p.name);
      });
      li.addEventListener("keydown", (e) => {
        if (e.target !== li || (e.key !== "Enter" && e.key !== " ")) return;
        e.preventDefault();
        openMemberMenu(li, id, p.name);
      });
      if (memberMenu.id === id) li.classList.add("menu-open");
    }
    list.append(li);
  }
}

// ---- member menu ----
// Clicking someone in the members list offers to add them as a friend or
// message them, next to where they are in the list.

function closeMemberMenu() {
  if (!memberMenu.id) return;
  memberMenu.id = null;
  $("member-menu").hidden = true;
  for (const li of document.querySelectorAll(".member.menu-open")) li.classList.remove("menu-open");
}

function openMemberMenu(li, id, name) {
  if (memberMenu.id === id) return closeMemberMenu();
  closeMemberMenu();
  memberMenu.id = id;
  memberMenu.name = name;
  li.classList.add("menu-open");
  const menu = $("member-menu");
  $("member-menu-name").textContent = name;
  const act = friendAction(id, name);
  const fb = menu.querySelector('[data-action="friend"]');
  fb.classList.toggle("on", act.kind === "remove" || act.kind === "cancel");
  fb.classList.toggle("accept", act.kind === "accept");
  fb.querySelector("span").textContent = act.short;
  const mb = menu.querySelector('[data-action="message"]');
  mb.querySelector("span").textContent = `Message ${name}`;
  menu.hidden = false;
  // To the left of the members list, level with the person, kept on screen.
  const r = li.getBoundingClientRect();
  const m = menu.getBoundingClientRect();
  const left = Math.max(8, r.left - m.width - 8);
  const top = Math.min(Math.max(8, r.top), window.innerHeight - m.height - 8);
  menu.style.left = `${left}px`;
  menu.style.top = `${top}px`;
  fb.focus();
}

$("member-menu").addEventListener("click", (e) => {
  e.stopPropagation();
  const b = e.target.closest("button");
  const id = memberMenu.id;
  if (!b || !id) return;
  closeMemberMenu();
  if (b.dataset.action === "friend") toggleFriend(id);
  else if (b.dataset.action === "message") openDm(id);
});
document.addEventListener("click", (e) => {
  if (!e.target.closest("#member-menu")) closeMemberMenu();
});
document.addEventListener("keydown", (e) => {
  if (e.key !== "Escape" || !memberMenu.id) return;
  const id = memberMenu.id;
  closeMemberMenu();
  document.querySelector(`.member-list .member[data-id="${CSS.escape(id)}"]`)?.focus();
});
$("member-list").addEventListener("scroll", closeMemberMenu);
window.addEventListener("resize", closeMemberMenu);

// Adds or removes someone as a friend.
function friendButton(id, name) {
  const b = document.createElement("button");
  const act = friendAction(id, name);
  const on = act.kind === "remove" || act.kind === "cancel";
  b.className = "icon-btn sm dm-btn" + (on ? " on" : "");
  b.title = act.label;
  b.setAttribute("aria-label", b.title);
  b.setAttribute("aria-pressed", String(on));
  b.append(svgIcon("user-plus"));
  b.addEventListener("click", (e) => {
    e.stopPropagation();
    toggleFriend(id);
  });
  return b;
}

// A message button for everyone, and a friend button (add, accept, or cancel
// the request) for people who aren't friends yet.
function memberButtons(id, name) {
  return isFriend(id) ? [messageButton(id, name)] : [friendButton(id, name), messageButton(id, name)];
}

// A button that opens a direct message conversation with someone.
function messageButton(id, name) {
  const b = document.createElement("button");
  b.className = "icon-btn sm dm-btn";
  b.title = `Message ${name}`;
  b.setAttribute("aria-label", `Message ${name}`);
  b.append(svgIcon("chat"));
  b.addEventListener("click", (e) => {
    e.stopPropagation();
    if ($("server-settings").open) $("server-settings").close();
    openDm(id);
  });
  return b;
}

// The text chat and the call each remember whether the members list shows.
const membersKey = () => (state.view === "call" ? "beacon.members.call" : "beacon.members");

function renderMembersToggle() {
  const shown = localStorage.getItem(membersKey()) !== "0";
  $("app").classList.toggle("no-members", !shown);
  $("toggle-members").setAttribute("aria-pressed", String(shown));
  $("toggle-members").title = shown ? "Hide members" : "Show members";
  $("toggle-members").setAttribute("aria-label", $("toggle-members").title);
}

$("toggle-members").addEventListener("click", () => {
  const shown = $("app").classList.contains("no-members");
  localStorage.setItem(membersKey(), shown ? "1" : "0");
  renderMembersToggle();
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
  // What it replies to and who it mentions.
  const extra = typeof ChatUI !== "undefined" ? ChatUI.takeCompose(body) : null;
  try {
    const m = await call("send_message", {
      serverId: server,
      body,
      attachments: media?.attachments ?? [],
      previews: media?.previews ?? [],
      replyTo: extra?.replyTo ?? null,
      mentions: extra?.mentions ?? [],
    });
    media?.sent();
    if (m.server_id === state.current) appendMessage(m);
  } catch {
    input.value = body; // keep the text and media so it can be retried
    media?.restore();
    extra?.restore();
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

// Makes an invite that stops working after the chosen time.
async function makeInvite() {
  const ta = $("invite-ticket");
  ta.value = "Getting an address friends can reach…";
  const secs = $("invite-expiry").value;
  const id = state.current;
  const ticket = await call("invite", {
    serverId: id,
    expiresInSecs: secs ? Number(secs) : null,
  });
  if (state.current !== id) return;
  ta.value = ticket;
  ta.select();
}

const openInvite = safe(async () => {
  $("invite-expiry").value = localStorage.getItem("beacon.inviteExpiry") ?? "604800";
  $("invite-dialog").showModal();
  await makeInvite();
});
$("invite-expiry").addEventListener("change", safe(async () => {
  localStorage.setItem("beacon.inviteExpiry", $("invite-expiry").value);
  await makeInvite();
}));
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
    ? "Made before Beacon kept track of who made beacons"
    : info.creator_id === state.me?.id
      ? "You made this beacon"
      : `Made by ${creator?.name ?? `#${info.creator_id.slice(0, 6)}`}`;
  const joined = info.members.filter((m) => m.standing === "joined");
  const gone = info.members.filter((m) => m.standing === "left" || m.standing === "kicked");
  const banned = info.members.filter((m) => m.standing === "banned");
  $("ss-count").textContent = String(joined.length);
  const mod = info.can_delete;
  const row = (m) => {
    const me = m.id === state.me?.id;
    const li = document.createElement("li");
    li.className = "member" + (me ? " me" : "") + (m.standing === "joined" ? "" : " left");
    const text = document.createElement("div");
    text.className = "member-text";
    const name = document.createElement("div");
    name.className = "member-name";
    name.textContent = m.name || `#${m.id.slice(0, 6)}`;
    name.title = m.id;
    if (m.id === info.creator_id) {
      const badge = document.createElement("span");
      badge.className = "ss-badge";
      badge.textContent = "Creator";
      name.append(badge);
    }
    const sub = document.createElement("div");
    sub.className = "member-sub";
    sub.textContent = {
      joined: (me ? "You · " : "") + `joined ${fmtTime(m.at_ms)}`,
      left: `Left ${fmtTime(m.at_ms)}`,
      kicked: `Removed ${fmtTime(m.at_ms)}`,
      banned: `Banned ${fmtTime(m.at_ms)}`,
    }[m.standing];
    text.append(name, sub);
    li.append(newAvatar(m.id, m.name, "sm"), text);
    const actions = document.createElement("div");
    actions.className = "member-actions";
    if (m.standing === "joined" && !me) actions.append(...memberButtons(m.id, m.name));
    // The creator can remove anyone but themselves.
    if (mod && !me) {
      const button = (label, action, cls) => {
        const b = document.createElement("button");
        b.type = "button";
        b.className = "btn sm " + cls;
        b.textContent = label;
        b.addEventListener("click", () => confirmModerate(info, m, action));
        actions.append(b);
      };
      if (m.standing === "joined") button("Remove", "kick", "ghost");
      if (m.standing === "banned") button("Unban", "unban", "ghost");
      else button("Ban", "ban", "danger-outline");
    }
    if (actions.childElementCount) li.append(actions);
    return li;
  };
  $("ss-members").replaceChildren(...[...joined, ...gone].map(row));
  $("ss-banned").replaceChildren(...banned.map(row));
  $("ss-banned-count").textContent = String(banned.length);
  $("ss-banned-wrap").hidden = banned.length === 0;
  // What banned people wrote disappears from the feed too.
  const hidden = new Set(banned.map((m) => m.id));
  for (const el of $("messages").querySelectorAll(".message")) {
    if (hidden.has(el.dataset.author)) el.remove();
  }
  $("ss-delete-row").hidden = !info.can_delete;
  $("ss-delete-why").textContent = info.legacy
    ? "This beacon is from before Beacon kept track of who made it, so it lets whoever posted first delete it. That's you. Deletes it and its history for everyone, and friends who are offline lose it the next time they connect. This can't be undone."
    : "Deletes it and its history for everyone. Friends who are offline lose it the next time they connect. This can't be undone.";
  const noDelete = $("ss-no-delete");
  noDelete.hidden = info.can_delete;
  noDelete.textContent = info.legacy
    ? "This beacon is from before Beacon kept track of who made it. Whoever posted first in it can delete it for everyone."
    : "Only the person who made this beacon can delete it for everyone.";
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

// Asks before kicking, banning or unbanning someone.
function confirmModerate(info, m, action) {
  const who = m.name || "them";
  const text = {
    kick: [
      `Remove ${who}?`,
      `${who} is removed from ${info.name} for everyone. They can come back if someone sends them an invite.`,
      "Remove",
    ],
    ban: [
      `Ban ${who}?`,
      `${who} is removed from ${info.name} and can't rejoin, even with an invite. What they wrote is hidden. Friends who are offline catch up when they connect.`,
      "Ban",
    ],
    unban: [
      `Unban ${who}?`,
      `${who} can rejoin ${info.name} if someone sends them an invite. What they wrote shows again.`,
      "Unban",
    ],
  }[action];
  $("confirm-title").textContent = text[0];
  $("confirm-text").textContent = text[1];
  $("confirm-ok").textContent = text[2];
  $("confirm-ok").className = "btn " + (action === "unban" ? "primary" : "danger");
  confirmModerate.pending = async () => {
    await call("moderate", { serverId: info.id, memberId: m.id, action });
    await loadRoster();
    if (action === "unban") await loadMessages();
  };
  $("confirm-dialog").showModal();
}

$("confirm-ok").addEventListener("click", safe(async () => {
  $("confirm-dialog").close();
  const run = confirmModerate.pending;
  confirmModerate.pending = null;
  if (run) await run();
}));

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

// Settings: one pane at a time, picked from the list on the left.
function showSettingsPane(name) {
  for (const t of $("name-dialog").querySelectorAll(".prefs-nav [role=tab]")) {
    const on = t.dataset.pane === name;
    t.setAttribute("aria-selected", String(on));
    t.tabIndex = on ? 0 : -1;
  }
  for (const p of $("name-dialog").querySelectorAll(".prefs-pane")) p.hidden = p.dataset.pane !== name;
  $("name-dialog").querySelector(".prefs-body").scrollTop = 0;
}

function openSettingsDialog(pane) {
  $("name-input").value = state.me?.name ?? "";
  renderPhotoField();
  if (pane) showSettingsPane(pane);
  $("name-dialog").showModal();
}

$("name-dialog").querySelector(".prefs-nav").addEventListener("click", (e) => {
  const tab = e.target.closest("[role=tab]");
  if (tab) showSettingsPane(tab.dataset.pane);
});

$("name-dialog").querySelector(".prefs-nav").addEventListener("keydown", (e) => {
  if (!["ArrowDown", "ArrowUp", "ArrowLeft", "ArrowRight"].includes(e.key)) return;
  const tabs = [...$("name-dialog").querySelectorAll(".prefs-nav [role=tab]")];
  const at = tabs.indexOf(document.activeElement);
  if (at < 0) return;
  e.preventDefault();
  const step = e.key === "ArrowDown" || e.key === "ArrowRight" ? 1 : -1;
  const next = tabs[(at + step + tabs.length) % tabs.length];
  showSettingsPane(next.dataset.pane);
  next.focus();
});

$("me").addEventListener("click", () => openSettingsDialog("profile"));

// The display name saves when it changes, like every other setting. An
// empty name goes back to the current one.
async function saveName() {
  const name = $("name-input").value.trim();
  if (!state.me || name === state.me.name) return;
  if (!name) {
    $("name-input").value = state.me.name;
    return;
  }
  await call("set_name", { name });
  state.me.name = name;
  renderMe();
}

$("name-input").addEventListener("change", safe(saveName));
// Enter in the name field saves it without closing Settings.
$("name-input").addEventListener("keydown", (e) => {
  if (e.key !== "Enter") return;
  e.preventDefault();
  safe(saveName)();
});
// Done, Escape and anything else that closes Settings save a name that is
// still being typed.
$("name-dialog").addEventListener("close", safe(saveName));

$("name-form").addEventListener("submit", (e) => {
  e.preventDefault();
  $("name-dialog").close();
});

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
  "pref-close-to-tray": "close_to_tray",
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

listen("chat:message", async ({ payload: m }) => {
  if (!state.servers.some((s) => s.id === m.server_id)) {
    // A direct message: maybe from someone starting a new conversation.
    const d = state.dms.find((x) => x.id === m.server_id);
    if (d) {
      d.last_ms = Math.max(d.last_ms, m.sent_at_ms);
      upsertDm(d);
    } else {
      state.dms = await invoke("list_dms").catch(() => state.dms);
    }
    if (!state.dms.some((x) => x.id === m.server_id)) return;
  }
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

listen("dm:delivered", ({ payload }) => {
  upsertDm(payload);
  if (payload.id === state.current) renderDelivery();
});

$("dm-friend").addEventListener("click", () => {
  const d = currentDm();
  if (d) toggleFriend(d.peer_id);
});
// Answers a message request.
const answerDm = safe(async (allow) => {
  const d = currentDm();
  if (!d) return;
  if (allow) {
    await call("allow_dm", { peerId: d.peer_id });
    upsertDm({ ...d, request: false });
    renderServers();
    renderHeader();
    $("message-input").focus();
    return;
  }
  await call("decline_dm", { peerId: d.peer_id });
  state.dms = state.dms.filter((x) => x.id !== d.id);
  state.current = state.servers[0]?.id ?? null;
  renderServers();
  await selectServer(state.current);
  showNotice(`Declined messages from ${d.name}`);
});
$("dm-locked-action").addEventListener("click", () => answerDm(true));
$("dm-locked-decline").addEventListener("click", () => answerDm(false));

listen("friends:changed", () => loadFriends());
listen("friends:request", ({ payload: r }) => {
  loadFriends();
  showFriendToast(r);
});

$("close-dm").addEventListener("click", () => {
  const d = currentDm();
  if (!d) return;
  $("close-dm-name").textContent = d.name;
  $("close-dm-dialog").showModal();
});

$("confirm-close-dm").addEventListener("click", safe(async () => {
  const d = currentDm();
  $("close-dm-dialog").close();
  if (!d) return;
  await call("close_dm", { dmId: d.id });
  state.dms = state.dms.filter((x) => x.id !== d.id);
  state.unread.delete(d.id);
  state.current = state.servers[0]?.id ?? null;
  await selectServer(state.current);
}));

listen("server:members", ({ payload }) => {
  if (payload.server_id === state.current) loadRoster();
});

listen("server:removed", async ({ payload }) => {
  if (!state.servers.some((s) => s.id === payload.server_id)) return;
  await removeServer(payload.server_id);
  const name = payload.name || "a beacon";
  showError(
    payload.banned
      ? `You were banned from ${name}.`
      : `You were removed from ${name}. You can come back if someone sends you an invite.`,
  );
});

listen("server:deleted", async ({ payload }) => {
  if (!state.servers.some((s) => s.id === payload.server_id)) return;
  await removeServer(payload.server_id);
  showError(`${payload.name || "A beacon"} was deleted by the person who made it.`);
});

// ---- updates ----

// Beacon downloads new versions in the background (see updater.rs). A
// downloaded one shows as a card in the sidebar and in Settings > App &
// updates, and either can restart into it.
function showUpdate(u) {
  if (!u) return;
  $("update-version").textContent = `Beacon ${u.version}`;
  $("update-card").hidden = false;
  $("update-status").textContent = `Beacon ${u.version} is downloaded and ready to install.`;
  $("update-box").classList.add("ready");
  $("update-check").hidden = true;
  $("update-install").hidden = false;
  $("prefs-update-dot").hidden = false;
}

listen("update:ready", ({ payload }) => showUpdate(payload));

// Restarts into the downloaded update. In a call, the first click turns the
// button into a confirmation instead of opening a dialog.
async function restartToUpdate(btn, label) {
  const inCall = !$("call-bar").hidden;
  btn.title = "";
  if (inCall && btn.dataset.confirm !== "1") {
    btn.dataset.confirm = "1";
    btn.textContent = "Leave call and restart?";
    btn.title = "Restarting ends your call";
    return;
  }
  for (const b of [$("update-restart"), $("update-install")]) {
    b.disabled = true;
    b.textContent = "Restarting…";
  }
  try {
    await call("install_update");
  } catch {
    $("update-restart").textContent = "Restart";
    $("update-install").textContent = "Restart and update";
    for (const b of [$("update-restart"), $("update-install")]) {
      b.disabled = false;
      delete b.dataset.confirm;
    }
  }
}

$("update-restart").addEventListener("click", () => restartToUpdate($("update-restart")));
$("update-install").addEventListener("click", () => restartToUpdate($("update-install")));

$("update-check").addEventListener("click", async () => {
  const btn = $("update-check");
  btn.disabled = true;
  btn.textContent = "Checking…";
  $("update-status").textContent = "Looking for a new version, and downloading it if there is one…";
  try {
    const u = await invoke("check_for_update");
    if (u) showUpdate(u);
    else $("update-status").textContent = "You're on the latest version.";
  } catch (e) {
    $("update-status").textContent = `Couldn't check for updates: ${e}`;
  } finally {
    btn.disabled = false;
    btn.textContent = "Check for updates";
  }
});

// ---- start ----

// Starts once every script has loaded, so media.js and call.js are ready
// when the first messages render.
window.addEventListener("DOMContentLoaded", async () => {
  invoke("app_version").then((v) => ($("version").textContent = `v${v}`));
  invoke("update_ready").then(showUpdate).catch(() => {});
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
  state.friends = await call("list_friends");
  state.requests = await invoke("friend_requests").catch(() => []);
  await loadServers();
});
