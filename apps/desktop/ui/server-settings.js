// Beacon settings: its photo, members and moderation, and leaving or
// deleting it.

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
  renderServerPhotoField(info);
  $("ss-name").textContent = info.name;
  const creator = info.members.find((m) => m.id === info.creator_id);
  $("ss-creator").textContent = info.legacy
    ? "Made before Beacon kept track of who made Beacons"
    : info.creator_id === state.me?.id
      ? "You made this Beacon"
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
      joined: `${me ? "You · joined" : "Joined"} ${fmtDay(m.at_ms)}`,
      left: `Left ${fmtDay(m.at_ms)}`,
      kicked: `Removed ${fmtDay(m.at_ms)}`,
      banned: `Banned ${fmtDay(m.at_ms)}`,
    }[m.standing];
    text.append(name, sub);
    li.append(newAvatar(m.id, m.name, "sm"), text);
    const actions = document.createElement("div");
    actions.className = "member-actions";
    if (m.standing === "joined" && !me) actions.append(messageButton(m.id, m.name));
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
    ? "This Beacon is from before Beacon kept track of who made it, so it lets whoever posted first delete it. That's you. Deletes it and its history for everyone, and friends who are offline lose it the next time they connect. This can't be undone."
    : "Deletes it and its history for everyone. Friends who are offline lose it the next time they connect. This can't be undone.";
  const noDelete = $("ss-no-delete");
  noDelete.hidden = info.can_delete;
  noDelete.textContent = info.legacy
    ? "This Beacon is from before Beacon kept track of who made it. Whoever posted first in it can delete it for everyone."
    : "Only the person who made this Beacon can delete it for everyone.";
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

// What the open confirmation does once confirmed.
let pendingConfirm = null;

/**
 * Asks before doing something that matters.
 * @param {{ title: string, text: string, ok: string, danger: boolean, run: () => Promise<void> }} question
 */
function askFirst({ title, text, ok, danger, run }) {
  $("confirm-title").textContent = title;
  $("confirm-text").textContent = text;
  $("confirm-ok").textContent = ok;
  $("confirm-ok").className = "btn " + (danger ? "danger" : "primary");
  pendingConfirm = run;
  $("confirm-dialog").showModal();
}

// Asks before kicking, banning or unbanning someone.
function confirmModerate(info, m, action) {
  const who = m.name || "them";
  const [title, text, ok] = {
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
  askFirst({
    title,
    text,
    ok,
    danger: action !== "unban",
    run: async () => {
      await call("moderate", { serverId: info.id, memberId: m.id, action });
      await loadRoster();
      if (action === "unban") await loadMessages();
    },
  });
}

$("confirm-ok").addEventListener("click", safe(async () => {
  $("confirm-dialog").close();
  const run = pendingConfirm;
  pendingConfirm = null;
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
