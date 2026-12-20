// Settings > Identity: back up this PC's identity to a file, or restore one
// (which replaces the identity here and restarts Beacon).
//
// Loaded after main.js, whose helpers ($, call, safe, showError) it uses.

(() => {
  // ---- back up ----

  let savedPath = null;

  function resetGo() {
    delete $("backup-go").dataset.confirm;
    $("backup-go").textContent = "Save backup";
  }

  for (const id of ["backup-pass", "backup-pass2"]) $(id).addEventListener("input", resetGo);

  $("backup-open").addEventListener("click", () => {
    $("backup-pass").value = "";
    $("backup-pass2").value = "";
    $("backup-done").hidden = true;
    $("backup-go").disabled = false;
    resetGo();
    savedPath = null;
    $("backup-dialog").showModal();
    $("backup-pass").focus();
  });

  $("backup-form").addEventListener("submit", safe(async (e) => {
    e.preventDefault();
    const password = $("backup-pass").value;
    if (password !== $("backup-pass2").value) {
      showError("The two passwords don't match.");
      return;
    }
    // No password: ask once more, on the button itself.
    if (!password && $("backup-go").dataset.confirm !== "1") {
      $("backup-go").dataset.confirm = "1";
      $("backup-go").textContent = "Save without a password";
      return;
    }
    $("backup-go").disabled = true;
    try {
      const saved = await call("backup_identity", { password });
      savedPath = saved.path;
      $("backup-file").textContent = saved.file_name;
      $("backup-file").title = saved.path;
      $("backup-done").hidden = false;
      resetGo();
    } finally {
      $("backup-go").disabled = false;
    }
  }));

  $("backup-reveal").addEventListener("click", () => {
    if (savedPath) call("reveal_backup", { path: savedPath }).catch(() => {});
  });

  // ---- restore ----

  let picked = null; // { name, text, needsPassword }

  function renderRestore() {
    $("restore-file").textContent = picked ? picked.name : "No file chosen";
    $("restore-pass-field").hidden = !picked?.needsPassword;
    $("restore-go").disabled = !picked;
  }

  $("restore-open").addEventListener("click", () => {
    picked = null;
    $("restore-pass").value = "";
    renderRestore();
    $("restore-dialog").showModal();
  });

  $("restore-pick").addEventListener("click", () => $("restore-input").click());

  $("restore-input").addEventListener("change", safe(async (e) => {
    const file = e.target.files?.[0];
    e.target.value = "";
    if (!file) return;
    if (file.size > 4 * 1024 * 1024) {
      showError("That file is too big to be a Beacon backup.");
      return;
    }
    const text = await file.text();
    const info = await call("inspect_backup", { text });
    picked = { name: file.name, text, needsPassword: info.needs_password };
    renderRestore();
    if (picked.needsPassword) $("restore-pass").focus();
  }));

  $("restore-form").addEventListener("submit", safe(async (e) => {
    e.preventDefault();
    if (!picked) return;
    $("restore-go").disabled = true;
    $("restore-go").textContent = "Restoring…";
    try {
      // Beacon restarts as soon as this succeeds.
      await call("restore_identity", { text: picked.text, password: $("restore-pass").value });
    } finally {
      $("restore-go").disabled = false;
      $("restore-go").textContent = "Restore and restart";
    }
  }));
})();

// ---- link another PC ----

(() => {
  const go = $("link-go");

  $("link-open").addEventListener("click", safe(async () => {
    $("link-code").value = "";
    $("link-input").value = "";
    $("link-copy").disabled = true;
    go.disabled = true;
    $("link-dialog").showModal();
    // Waits for a home relay, so the other PC can reach us from anywhere.
    const code = await call("link_code");
    $("link-code").value = code;
    $("link-copy").disabled = false;
  }));

  $("link-copy").addEventListener("click", async () => {
    await navigator.clipboard.writeText($("link-code").value).catch(() => {});
    $("link-copy").textContent = "Copied";
    setTimeout(() => ($("link-copy").textContent = "Copy code"), 1500);
  });

  $("link-input").addEventListener("input", () => {
    go.disabled = !$("link-input").value.trim().startsWith("beaconlink");
  });

  $("link-form").addEventListener("submit", safe(async (e) => {
    e.preventDefault();
    const code = $("link-input").value.trim();
    if (!code) return;
    go.disabled = true;
    go.textContent = "Linking…";
    try {
      // Beacon restarts as soon as this succeeds.
      await call("link_device", { code });
    } finally {
      go.disabled = false;
      go.textContent = "Link and restart";
    }
  }));
})();
