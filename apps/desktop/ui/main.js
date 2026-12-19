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
  lastAuthor: null,
  lastTime: 0,
};

function showError(e) {
  const el = $("error");
  el.textContent = String(e);
  clearTimeout(showError.timer);
  showError.timer = setTimeout(() => (el.textContent = ""), 6000);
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

function renderServers() {
  const list = $("server-list");
  list.replaceChildren();
  for (const s of state.servers) {
    const b = document.createElement("button");
    b.className = "server-icon" + (s.id === state.current ? " active" : "");
    b.textContent = initials(s.name);
    b.title = s.name;
    b.setAttribute("aria-label", s.name);
    b.addEventListener("click", () => selectServer(s.id));
    list.append(b);
  }
}

function addServer(s) {
  if (!state.servers.some((x) => x.id === s.id)) state.servers = [...state.servers, s];
}

function currentServer() {
  return state.servers.find((s) => s.id === state.current) || null;
}

function renderHeader() {
  const s = currentServer();
  $("server-name").textContent = s ? s.name : "No server";
  $("online").textContent = s ? `${s.online} online` : "";
  $("online").classList.toggle("live", !!s && s.online > 0);
  $("invite").disabled = !s;
  $("leave").disabled = !s;
  $("message-input").disabled = !s;
  $("message-input").placeholder = s ? `Message ${s.name}` : "Message";
  $("empty").hidden = !!s;
  $("messages").hidden = !s;
}

async function loadServers() {
  state.servers = await call("list_servers");
  if (!currentServer()) state.current = state.servers[0]?.id ?? null;
  renderServers();
  await selectServer(state.current);
}

async function selectServer(id) {
  state.current = id;
  localStorage.setItem("beacon.server", id ?? "");
  renderServers();
  renderHeader();
  await loadMessages();
  if (id) $("message-input").focus();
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
  li.className = "message" + (m.mine ? " mine" : "");
  li.dataset.time = m.sent_at_ms;
  li.dataset.author = m.author_id;

  const prev = before ? before.previousElementSibling : list.lastElementChild;
  const grouped =
    prev &&
    prev.dataset.author === m.author_id &&
    m.sent_at_ms - Number(prev.dataset.time) < 5 * 60 * 1000;
  if (!grouped) {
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
    li.append(head);
  } else {
    li.classList.add("grouped");
    li.title = fmtTime(m.sent_at_ms);
  }
  const body = document.createElement("div");
  body.className = "body";
  body.textContent = m.body;
  li.append(body);

  list.insertBefore(li, before);
  if (stick) list.scrollTop = list.scrollHeight;
}

async function loadMessages() {
  const list = $("messages");
  list.replaceChildren();
  state.seen.clear();
  if (!state.current) return;
  const id = state.current;
  const msgs = await call("messages", { serverId: id });
  if (state.current !== id) return;
  for (const m of msgs) appendMessage(m);
  list.scrollTop = list.scrollHeight;
}

$("composer").addEventListener("submit", safe(async (e) => {
  e.preventDefault();
  const input = $("message-input");
  const body = input.value.trim();
  if (!body || !state.current) return;
  input.value = "";
  try {
    const m = await call("send_message", { serverId: state.current, body });
    if (m.server_id === state.current) appendMessage(m);
  } catch {
    input.value = body; // keep the text so it can be retried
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

$("invite").addEventListener("click", safe(async () => {
  const ta = $("invite-ticket");
  ta.value = "Getting an address friends can reach…";
  $("invite-dialog").showModal();
  ta.value = await call("invite", { serverId: state.current });
  ta.select();
}));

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

$("leave").addEventListener("click", () => {
  $("leave-name").textContent = currentServer()?.name ?? "";
  $("leave-dialog").showModal();
});

$("confirm-leave").addEventListener("click", safe(async () => {
  const id = state.current;
  $("leave-dialog").close();
  await call("leave_server", { serverId: id });
  state.servers = state.servers.filter((s) => s.id !== id);
  state.current = state.servers[0]?.id ?? null;
  await selectServer(state.current);
}));

function renderMe() {
  $("me").textContent = state.me ? state.me.name : "";
}

$("me").addEventListener("click", () => {
  $("name-input").value = state.me?.name ?? "";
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

// ---- events from the node ----

listen("chat:message", ({ payload: m }) => {
  if (m.server_id === state.current) appendMessage(m);
});

listen("chat:peers", ({ payload }) => {
  const s = state.servers.find((x) => x.id === payload.server_id);
  if (!s) return;
  s.online = payload.online;
  if (s.id === state.current) renderHeader();
});

listen("chat:reload", () => loadMessages());

// ---- start ----

(async () => {
  invoke("app_version").then((v) => ($("version").textContent = `v${v}`));
  state.me = await call("whoami");
  renderMe();
  state.current = localStorage.getItem("beacon.server") || null;
  await loadServers();
})();
