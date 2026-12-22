// Making, joining, inviting to, leaving and deleting a Beacon.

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
  await selectServer(s.id, "chat");
}));

$("join-form").addEventListener("submit", safe(async (e) => {
  e.preventDefault();
  const s = await call("join_server", { ticket: $("join-ticket").value });
  $("add-dialog").close();
  addServer(s);
  await selectServer(s.id, "chat");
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
