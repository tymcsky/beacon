// The sidebar: Beacons with their text chat and call entries, direct
// messages below them, and switching between them.

// Each server is a group: a header that expands or collapses it, then its
// two entries, the text chat and the call. The main area shows whichever
// entry is selected.
function renderServers() {
  const list = $("server-list");
  list.replaceChildren();
  const callServer = typeof CallUI !== "undefined" ? CallUI.serverId() : null;
  if (!state.servers.length) list.append(el("p", "dm-hint", "None yet. Press + to create one, or to join with a friend's invite."));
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
  label.className = "section-label section-head dm-label";
  label.append("Direct messages", NewMessage.button());
  list.append(label);
  if (!state.dms.length) {
    const hint = document.createElement("p");
    hint.className = "dm-hint";
    hint.textContent = `No conversations yet. Press +${Phone.on ? "" : " or Ctrl+K"} to message someone.`;
    list.append(hint);
    return;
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
}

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
  clearTimeout(timers.delivery);
  if (age < 4000) timers.delivery = setTimeout(renderDelivery, 4000 - age + 50);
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
  if (d) {
    $("server-name").textContent = d.name;
    $("server-name").title = d.peer_id;
    avatar($("server-avatar"), d.peer_id, d.name);
    $("server-avatar").hidden = false;
    $("online").replaceChildren(
      d.request
        ? `Message request · only you and ${d.name} can see this`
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
  $("server-name").textContent = s ? s.name : "";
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
  // Nothing to list yet: the way to start is on the other panel.
  if (!state.servers.length && !state.dms.length) Phone.leaveHome();
  await selectServer(state.current);
}

// Shows a server, and optionally switches between its text chat and call.
async function selectServer(id, view) {
  closeMemberMenu();
  if (view) Phone.leaveHome();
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
  const showing = !Phone.atHome();
  invoke("set_viewing", { id: showing ? id : null, view: state.view }).catch(() => {});
  if (id && showing && state.view === "chat") {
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
  if (typeof MediaComposer !== "undefined") MediaComposer.onServer();
  if (changed && typeof ChatUI !== "undefined") ChatUI.onServer(id);
  if (changed || !view) await Promise.all([loadMessages(), loadStatuses()]);
  // On a phone that would bring up the keyboard.
  if (id && state.view === "chat" && !Phone.on) $("message-input").focus();
}
