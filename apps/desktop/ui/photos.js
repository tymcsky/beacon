// Profile photos and server photos: the photo fields in Settings and in a
// server's settings, and photos changing on other devices. Rust decodes,
// crops and re-encodes every photo (see avatar.rs); the avatar() helpers in
// main.js show them, keyed by person or server id.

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

listen("profile:photo", ({ payload }) => {
  setAvatar(payload.id, payload.hash);
  if (payload.id === state.me?.id) renderPhotoField();
});

// ---- server photos ----

// Only the server's creator sees the buttons; everyone sees the photo.
function renderServerPhotoField(info) {
  const has = state.avatars.has(info.id);
  $("ss-photo-actions").hidden = !info.can_delete;
  $("ss-photo-pick").textContent = has ? "Change photo" : "Upload photo";
  $("ss-photo-remove").hidden = !has;
}

function refreshServerPhotoField(id) {
  if ($("server-settings").open && state.roster?.id === id) renderServerPhotoField(state.roster);
}

$("ss-photo-pick").addEventListener("click", () => $("ss-photo-input").click());

$("ss-photo-input").addEventListener("change", safe(async (e) => {
  const file = e.target.files?.[0];
  e.target.value = "";
  const id = state.roster?.id;
  if (!file || !id) return;
  const pick = $("ss-photo-pick");
  pick.disabled = true;
  pick.textContent = "Saving…";
  try {
    const body = new Uint8Array(await file.arrayBuffer());
    const hash = await call("set_server_photo", Phone.packBytes(body), { headers: { "x-server-id": id } });
    setAvatar(id, hash);
  } finally {
    pick.disabled = false;
    refreshServerPhotoField(id);
  }
}));

$("ss-photo-remove").addEventListener("click", safe(async () => {
  const id = state.roster?.id;
  if (!id) return;
  await call("clear_server_photo", { serverId: id });
  setAvatar(id, null);
  refreshServerPhotoField(id);
}));

listen("server:photo", ({ payload }) => {
  setAvatar(payload.id, payload.hash);
  refreshServerPhotoField(payload.id);
});

window.addEventListener("DOMContentLoaded", async () => {
  for (const p of await invoke("server_photos").catch(() => [])) setAvatar(p.id, p.hash);
});
