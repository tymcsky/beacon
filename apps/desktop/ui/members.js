// The members panel: who's in the current Beacon, their status, and the
// menu that opens when you click one.

// Who the member menu is open for, if anyone.
const memberMenu = { id: null, name: "" };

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
  clearTimeout(timers.members);
  timers.members = setTimeout(renderMembers, 0);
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
      actions.append(messageButton(id, p.name));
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
// Clicking someone in the members list offers to message them, next to
// where they are in the list.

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
  mb.focus();
}

$("member-menu").addEventListener("click", (e) => {
  e.stopPropagation();
  const b = e.target.closest("button");
  const id = memberMenu.id;
  if (!b || !id) return;
  closeMemberMenu();
  if (b.dataset.action === "message") openDm(id);
});
document.addEventListener("click", (e) => {
  if (!/** @type {Element} */ (e.target).closest("#member-menu")) closeMemberMenu();
});
document.addEventListener("keydown", (e) => {
  if (e.key !== "Escape" || !memberMenu.id) return;
  const id = memberMenu.id;
  closeMemberMenu();
  /** @type {HTMLElement | null} */ (document.querySelector(`.member-list .member[data-id="${CSS.escape(id)}"]`))?.focus();
});
$("member-list").addEventListener("scroll", closeMemberMenu);
window.addEventListener("resize", closeMemberMenu);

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
// The call starts without it, so video gets the room.
const membersKey = () => (state.view === "call" ? "beacon.members.call" : "beacon.members");

function membersShown() {
  const saved = localStorage.getItem(membersKey());
  // On a phone it would cover the chat.
  return saved === null ? state.view !== "call" && !Phone.on : saved !== "0";
}

function renderMembersToggle() {
  const shown = membersShown();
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
