// Your own settings and status: the settings dialog, your name, and the
// status menu by your name.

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
  // Devices can come and go, so the lists are fresh each time it opens.
  if (typeof CallDevices !== "undefined") CallDevices.load();
  loadDevices();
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
  if (!/** @type {Element} */ (e.target).closest("#status-menu")) closeStatusMenu();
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
