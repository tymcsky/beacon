// App updates: the "Update ready" card and the checks in settings.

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
async function restartToUpdate(btn) {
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

// Android has no way for Beacon to update itself: this opens the download.
$("update-get").addEventListener("click", () => {
  call("open_link", { url: "https://github.com/tymcsky/beacon/releases/latest" }).catch(() => {});
});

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
