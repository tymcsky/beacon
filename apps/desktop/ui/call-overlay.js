// The in-game overlay, and who's speaking in the sidebar's call list.
//
// The overlay is a transparent, click-through, always-on-top window (made in
// Rust) that lists who's in the call and lights up whoever is talking. We send
// it the call's state whenever that changes.

const CallOverlay = (() => {
  const st = CallState;

  const CORNERS = ["top-left", "top-right", "bottom-left", "bottom-right"];
  function loadOverlay() {
    let saved = {};
    try {
      saved = JSON.parse(localStorage.getItem("beacon.overlay") || "{}");
    } catch {
      // defaults
    }
    return {
      on: saved.on === true,
      corner: CORNERS.includes(saved.corner) ? saved.corner : "top-left",
      only_speaking: saved.only_speaking === true,
    };
  }
  const overlay = loadOverlay();

  function applyOverlay() {
    localStorage.setItem("beacon.overlay", JSON.stringify(overlay));
    $("overlay-options").hidden = !overlay.on;
    lastOverlay = "";
    pushOverlay();
    call("set_overlay", { on: overlay.on, corner: overlay.corner }).catch((e) => uiLog("warn", `overlay: ${e}`));
  }

  let lastOverlay = "";
  function pushOverlay() {
    if (Phone.on) return;
    const members = [];
    if (st.server) {
      const person = (id, name, speaking, muted) => {
        const hash = state.avatars.get(id);
        members.push({ id, name, hue: hue(id), initials: initials(name), photo: hash ? photoUrl(hash) : null, speaking, muted });
      };
      if (state.me) {
        const muted = st.local.muted || st.local.deafened;
        person(state.me.id, state.me.name, st.speaking.me && !muted, muted);
      }
      for (const [id, p] of st.peers) {
        person(id, p.name, st.speaking.peers.has(id), !!(p.state.muted || p.state.deafened));
      }
    }
    const view = { corner: overlay.corner, only_speaking: overlay.only_speaking, members };
    const json = JSON.stringify(view);
    if (json === lastOverlay) return;
    lastOverlay = json;
    invoke("overlay_update", { state: view }).catch(() => {});
  }

  // Speaking dots on the sidebar's list of who's in the call.
  function renderSidebarSpeaking() {
    for (const el of /** @type {NodeListOf<HTMLElement>} */ (document.querySelectorAll(".channel-person[data-person]"))) {
      el.classList.toggle("speaking", isSpeaking(el.dataset.server, el.dataset.person));
    }
  }

  function isSpeaking(server, id) {
    if (!st.server || server !== st.server) return false;
    if (id === state.me?.id) return st.speaking.me && !st.local.muted && !st.local.deafened;
    return st.speaking.peers.has(id);
  }

  {
    const on = $("overlay-input");
    const corner = $("overlay-corner");
    const only = $("overlay-only-speaking");
    on.checked = overlay.on;
    corner.value = overlay.corner;
    only.checked = overlay.only_speaking;
    $("overlay-options").hidden = !overlay.on;
    on.addEventListener("change", () => {
      overlay.on = on.checked;
      applyOverlay();
    });
    corner.addEventListener("change", () => {
      overlay.corner = corner.value;
      applyOverlay();
    });
    only.addEventListener("change", () => {
      overlay.only_speaking = only.checked;
      applyOverlay();
    });
  }

  // The saved overlay, shown again after a restart.
  function applySaved() {
    if (overlay.on && !Phone.on) applyOverlay();
  }

  return { applySaved, push: pushOverlay, renderSidebarSpeaking, isSpeaking };
})();
