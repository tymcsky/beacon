// Events from the node: new and changed messages, unread counts, presence,
// conversations and Beacons that changed elsewhere.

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
  clearTimeout(timers.members);
  timers.members = setTimeout(renderMembers, 50);
});

listen("presence:me", ({ payload }) => {
  state.me_status = payload;
  renderMe();
  renderMembers();
  renderActivityPrefs();
});

// Status and notification settings changed on another of our devices.
listen("prefs:changed", ({ payload }) => {
  state.prefs = payload;
  renderMe();
  renderActivityPrefs();
});

// Our name, Beacons or conversations changed on another of our devices, or
// the list of devices did.
listen("account:changed", safe(async () => {
  const [me, servers, dms] = await Promise.all([invoke("whoami"), invoke("list_servers"), invoke("list_dms")]);
  // Settings may be open with the old name in it, which closing would save.
  if ($("name-input").value === state.me?.name) $("name-input").value = me.name;
  state.me = me;
  state.servers = servers;
  state.dms = dms;
  renderMe();
  if ($("name-dialog").open) loadDevices();
  if (currentServer() || currentDm()) {
    renderServers();
    renderHeader();
    return;
  }
  // What we were looking at is gone, or this is our first Beacon.
  state.current = servers[0]?.id ?? null;
  await selectServer(state.current);
}));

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
  const name = payload.name || "a Beacon";
  showError(
    payload.banned
      ? `You were banned from ${name}.`
      : `You were removed from ${name}. You can come back if someone sends you an invite.`,
  );
});

listen("server:deleted", async ({ payload }) => {
  if (!state.servers.some((s) => s.id === payload.server_id)) return;
  await removeServer(payload.server_id);
  showError(`${payload.name || "A Beacon"} was deleted by the person who made it.`);
});
