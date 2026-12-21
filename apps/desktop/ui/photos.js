// Profile photos: the photo field in Settings, and photos changing on
// other devices. Rust decodes, crops and re-encodes every photo (see
// avatar.rs); the avatar() helpers in main.js show them.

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

