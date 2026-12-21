// Push-to-talk: the setting, rebinding its key, and passing key presses made
// inside Beacon's window to Rust.

const CallPtt = (() => {
  const st = CallState;

  function loadPtt() {
    let saved = {};
    try {
      saved = JSON.parse(localStorage.getItem("beacon.ptt") || "{}");
    } catch {
      // defaults
    }
    return {
      enabled: saved.enabled === true,
      key: typeof saved.key === "string" ? saved.key : null,
      release_ms: Number.isFinite(saved.release_ms) ? saved.release_ms : 200,
      suppress_typing: saved.suppress_typing !== false,
    };
  }
  let ptt = loadPtt();

  function keyName(code) {
    if (!code) return "Set key";
    const mouse = { Mouse3: "Middle mouse", Mouse4: "Mouse 4", Mouse5: "Mouse 5" }[code];
    if (mouse) return mouse;
    return code
      .replace(/^Key/, "")
      .replace(/^Digit/, "")
      .replace(/^Numpad/, "Num ")
      .replace(/(Left|Right)$/, " ($1)")
      .replace("Backquote", "`")
      .replace("Control", "Ctrl");
  }

  function renderPtt() {
    for (const r of /** @type {NodeListOf<HTMLInputElement>} */ (document.querySelectorAll('input[name="input-mode"]'))) r.checked = (r.value === "ptt") === ptt.enabled;
    $("ptt-options").hidden = !ptt.enabled;
    $("ptt-key").textContent = keyName(ptt.key);
    $("ptt-delay").value = ptt.release_ms;
    $("ptt-delay-value").textContent = `· ${ptt.release_ms} ms`;
    $("typing-input").checked = ptt.suppress_typing;
  }

  function savePtt() {
    localStorage.setItem("beacon.ptt", JSON.stringify(ptt));
    renderPtt();
    return call("set_push_to_talk", { config: ptt }).catch(() => {});
  }

  for (const r of /** @type {NodeListOf<HTMLInputElement>} */ (document.querySelectorAll('input[name="input-mode"]'))) {
    r.addEventListener("change", () => {
      ptt.enabled = r.value === "ptt" && r.checked;
      savePtt();
      if (ptt.enabled && !ptt.key) listenForKey();
    });
  }
  $("ptt-delay").addEventListener("input", () => {
    ptt.release_ms = Number($("ptt-delay").value);
    $("ptt-delay-value").textContent = `· ${ptt.release_ms} ms`;
  });
  $("ptt-delay").addEventListener("change", () => savePtt());
  $("typing-input").addEventListener("change", () => {
    ptt.suppress_typing = $("typing-input").checked;
    savePtt();
  });

  // Rebinding: the next key or mouse button (not the left or right one)
  // becomes the push-to-talk key. Escape cancels.
  let keyListener = null;
  function listenForKey() {
    if (keyListener) return;
    const btn = $("ptt-key");
    btn.classList.add("listening");
    btn.textContent = "Press a key…";
    const done = (code) => {
      window.removeEventListener("keydown", onKey, true);
      window.removeEventListener("mousedown", onMouse, true);
      keyListener = null;
      btn.classList.remove("listening");
      if (code) ptt.key = code;
      savePtt();
    };
    const onKey = (e) => {
      e.preventDefault();
      e.stopPropagation();
      done(e.code === "Escape" ? null : e.code);
    };
    const onMouse = (e) => {
      const code = { 1: "Mouse3", 3: "Mouse4", 4: "Mouse5" }[e.button];
      if (!code) return;
      e.preventDefault();
      e.stopPropagation();
      done(code);
    };
    keyListener = { onKey, onMouse };
    window.addEventListener("keydown", onKey, true);
    window.addEventListener("mousedown", onMouse, true);
  }
  $("ptt-key").addEventListener("click", (e) => {
    // A click on the button is the left mouse button: not a binding.
    e.preventDefault();
    listenForKey();
  });

  // Keys pressed inside Beacon's window. On Windows Rust watches the
  // keyboard globally and ignores these; elsewhere this is the only way.
  const mouseCodes = { 1: "Mouse3", 3: "Mouse4", 4: "Mouse5" };
  const sendKey = (code, down) => {
    if (keyListener || !st.server) return;
    window.__TAURI__.core.invoke("ptt_local_key", { code, down }).catch(() => {});
  };
  window.addEventListener("keydown", (e) => !e.repeat && sendKey(e.code, true));
  window.addEventListener("keyup", (e) => sendKey(e.code, false));
  window.addEventListener("mousedown", (e) => mouseCodes[e.button] && sendKey(mouseCodes[e.button], true));
  window.addEventListener("mouseup", (e) => mouseCodes[e.button] && sendKey(mouseCodes[e.button], false));
  // Losing focus while holding the key must not leave the mic open.
  window.addEventListener("blur", () => ptt.enabled && ptt.key && sendKey(ptt.key, false));

  renderPtt();

  function applySaved() {
    return call("set_push_to_talk", { config: ptt }).catch(() => {});
  }

  return { applySaved };
})();
