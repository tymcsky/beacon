// The server's voice/video call: lobby, tiles, controls, and video.
//
// Voice is handled entirely in Rust (capture, Opus, playback). Our own video
// is captured and encoded in video_send.js; friends' video is decoded in
// video_recv.js. Rust only carries the encoded frames over the network.
//
// Loaded after main.js, whose helpers ($, call, state, newAvatar, ...) it
// uses, and after log.js, video_send.js, video_recv.js and the call-*.js
// scripts: call-state.js (shared state), call-share.js (share dialog),
// call-tile-label.js (tile labels and per-person volume), call-sizes.js
// (telling friends how large we show them), call-devices.js
// (voice and video settings), call-overlay.js (in-game overlay) and
// call-ptt.js (push-to-talk).

const CallUI = (() => {
  const TRACKS = ["camera", "screen"];
  const { local } = VideoSend;
  const startTrack = VideoSend.start;
  const stopTrack = VideoSend.stop;

  const st = CallState;
  const { peerVolume, applyPeerVolume, setPeerVolume, fillLabel } = CallTileLabel;

  const videoSupported = typeof VideoEncoder !== "undefined" && typeof VideoDecoder !== "undefined";

  // ---- receiving video ----

  function canvasFor(peer, track) {
    const tile = tiles.get(`${peer}:${track === "screen" ? "screen" : "person"}`);
    return tile?.querySelector("canvas") ?? null;
  }

  const recv = VideoRecv.create({
    codecOf: (peer, track) => st.peers.get(peer)?.state?.[track]?.codec,
    inCall: () => !!st.server,
    canvasFor,
  });
  const closeDecoder = recv.close;

  // ---- tiles ----

  const tiles = new Map(); // "id:person" | "id:screen" -> element
  const sizes = CallSizes.create({ tiles });
  const layoutUI = CallLayout.create({ box: $("tiles"), tiles, wantedTiles, render, resized: () => sizes.changed() });

  function makeTile(key, { id, name, screen, mine }) {
    const el = document.createElement("div");
    el.className = "tile" + (screen ? " screen" : " cam") + (mine ? " mine" : "");
    el.dataset.key = key;
    el.style.setProperty("--hue", String(hue(id)));
    if (!screen) tilePhoto(el, id);
    el.append(newAvatar(id, mine ? state.me?.name ?? name : name));
    if (mine) {
      addOwnVideo(el, screen);
    } else {
      el.append(document.createElement("canvas"));
    }
    const label = document.createElement("div");
    label.className = "tile-label";
    el.append(label);
    const actions = document.createElement("div");
    actions.className = "tile-actions";
    const full = document.createElement("button");
    full.title = "Full screen";
    full.setAttribute("aria-label", "Full screen");
    full.append(svgIcon("expand"));
    full.addEventListener("click", () => toggleFullscreen(el));
    actions.append(full);
    if (!mine) {
      // How loud this person (or the sound of their screen) is, for us only.
      const kind = screen ? "screen" : "voice";
      const what = screen ? `${name}'s screen sound` : name;
      const wrap = document.createElement("span");
      wrap.className = "vol-wrap";
      const vol = document.createElement("input");
      vol.type = "range";
      vol.className = "vol";
      vol.min = "0";
      vol.max = "200";
      vol.step = "5";
      vol.title = screen ? "Screen sound volume (only for you)" : "Volume (only for you)";
      vol.setAttribute("aria-label", `Volume of ${what} (only for you)`);
      vol.value = String(Math.round(peerVolume(id, kind).volume * 100));
      vol.addEventListener("input", () => setPeerVolume(id, { volume: Number(vol.value) / 100, muted: false }, kind));
      wrap.append(vol);
      const mute = document.createElement("button");
      mute.className = "local-mute";
      mute.append(svgIcon("volume"));
      mute.addEventListener("click", () => setPeerVolume(id, { muted: !peerVolume(id, kind).muted }, kind));
      actions.append(wrap, mute);
    }
    if (screen && !mine) {
      const stop = document.createElement("button");
      stop.title = "Stop watching";
      stop.setAttribute("aria-label", "Stop watching");
      stop.append(svgIcon("eye-off"));
      stop.addEventListener("click", () => setWatch(id, "screen", false));
      actions.append(stop);
    }
    const back = document.createElement("button");
    back.className = "unfocus";
    back.title = "Back to grid (Esc)";
    back.setAttribute("aria-label", "Back to grid");
    back.append(svgIcon("grid"));
    back.addEventListener("click", () => layoutUI.setFocus(null));
    actions.prepend(back);
    el.append(actions);
    el.tabIndex = 0;
    el.addEventListener("pointerdown", layoutUI.onTileDown);
    el.addEventListener("keydown", (e) => {
      if (e.target === el && (e.key === "Enter" || e.key === " ")) {
        e.preventDefault();
        layoutUI.toggleFocus(key);
      }
    });
    return el;
  }

  // Our own picture, straight from the camera or screen.
  function addOwnVideo(el, screen) {
    const v = document.createElement("video");
    v.muted = true;
    v.autoplay = true;
    v.playsInline = true;
    v.addEventListener("resize", () => v.classList.toggle("upright", v.videoHeight > v.videoWidth));
    el.append(v);
    if (screen || !Phone.on) return;
    const flip = document.createElement("button");
    flip.className = "tile-flip";
    flip.title = "Switch camera";
    flip.setAttribute("aria-label", flip.title);
    flip.append(svgIcon("flip"));
    flip.addEventListener("click", () => VideoSend.flipCamera().catch(showError));
    el.append(flip);
  }

  function toggleFullscreen(el) {
    if (document.fullscreenElement) document.exitFullscreen();
    else el.requestFullscreen?.().catch(() => {});
  }

  function setWatch(peer, track, on) {
    const p = st.peers.get(peer);
    if (!p) return;
    if (on) p.unwatched.delete(track);
    else p.unwatched.add(track);
    if (!on) closeDecoder(`${peer}:${track}`);
    call("watch", { peerId: peer, track, on }).catch(() => {});
    render();
  }

  function wantedTiles() {
    const me = state.me;
    const out = [];
    const people = [];
    if (local.screen) {
      const t = local.screen;
      const name = `Your screen · ${t.height}p${t.fps} · up to ${mbps(t.maxBitrate)}`;
      out.push({ key: `${me.id}:screen`, id: me.id, name, screen: true, mine: true });
    }
    for (const [id, p] of st.peers) {
      const watched = !p.unwatched.has("screen");
      if (p.state.screen) out.push({ key: `${id}:screen`, id, name: `${p.name}'s screen`, screen: true, watched, peer: p });
      people.push({ key: `${id}:person`, id, name: p.name, peer: p });
    }
    out.push({ key: `${me.id}:person`, id: me.id, name: "You", mine: true });
    return out.concat(people);
  }

  let shownShape = ""; // who is shown how, to notice when tiles change size

  function renderTiles() {
    const want = layoutUI.arrange(wantedTiles());
    const keys = new Set(want.map((w) => w.key));
    for (const [key, el] of tiles) {
      if (!keys.has(key)) {
        el.remove();
        tiles.delete(key);
      }
    }
    for (const w of want) if (!tiles.has(w.key)) tiles.set(w.key, makeTile(w.key, w));
    layoutUI.place(want);
    for (const w of want) updateTile(tiles.get(w.key), w);
    const shape = `${layoutUI.focused()}|${[...tiles.keys()].join()}|${want.map((w) => (w.peer ? w.peer.state[w.screen ? "screen" : "camera"]?.height : "")).join()}`;
    if (shape !== shownShape) {
      shownShape = shape;
      sizes.changed();
    }
  }

  // What one tile shows: its video, who is speaking or muted, and its label.
  function updateTile(el, w) {
    const track = w.screen ? "screen" : "camera";
    if (w.mine) {
      const t = local[track];
      const v = el.querySelector("video");
      if (t && v.srcObject !== t.stream) v.srcObject = t.stream;
      if (!t) v.srcObject = null;
      // Like a mirror, except from a phone's back camera.
      v.classList.toggle("mirror", !!t && !w.screen && !Camera.facesAway(t.track));
      el.classList.toggle("has-video", !!t);
      el.classList.toggle("speaking", !w.screen && st.speaking.me && !st.local.muted);
      fillLabel(el, { name: w.name, muted: !w.screen && st.local.muted });
    } else {
      const p = w.peer;
      const on = !!p.state[track] && !p.unwatched.has(track);
      if (!on) el.classList.remove("has-video");
      el.classList.toggle("speaking", !w.screen && st.speaking.peers.has(w.id));
      const vol = peerVolume(w.id, w.screen ? "screen" : "voice");
      const mute = el.querySelector(".local-mute");
      if (mute) {
        mute.classList.toggle("on", vol.muted);
        setIcon(mute, vol.muted ? "volume-off" : "volume");
        if (w.screen) mute.title = vol.muted ? `Unmute ${p.name}'s screen sound` : `Mute ${p.name}'s screen sound for you`;
        else mute.title = vol.muted ? `Unmute ${p.name} for you` : `Mute ${p.name} for you (others still hear them)`;
        mute.setAttribute("aria-label", mute.title);
        mute.setAttribute("aria-pressed", String(vol.muted));
      }
      fillLabel(el, {
        name: w.name,
        localMuted: !w.screen && vol.muted,
        muted: !w.screen && (p.state.muted || p.state.deafened),
        peer: p,
      });
      let paused = el.querySelector(".tile-paused");
      if (w.screen && p.unwatched.has("screen")) {
        if (!paused) {
          paused = document.createElement("div");
          paused.className = "tile-paused";
          paused.textContent = "Not watching. Click to watch.";
          paused.addEventListener("click", () => setWatch(w.id, "screen", true));
          el.append(paused);
        }
      } else paused?.remove();
    }
  }

  // ---- lobby, controls, sidebar bar ----

  // Whether we're in this server's call on another of our devices.
  function onOtherDevice(server) {
    return !st.server && (st.presence.get(server) ?? []).some((p) => p.id === state.me?.id);
  }

  // What joining the call does, for the line under the lobby's title.
  function lobbyHint(server, count) {
    if (onOtherDevice(server)) return "You're in it on another device. Move it here to carry on from this one.";
    const here = state.servers.find((s) => s.id === st.server);
    if (here && here.id !== server) return `Joining leaves your call in ${here.name}.`;
    const other = state.servers.find((s) => onOtherDevice(s.id));
    if (other) return `Joining leaves your call in ${other.name} on your other device.`;
    if (count === 0) return "Start it, and friends can hop in when they're ready.";
    return Phone.on ? "Talk, or turn on your camera." : "Talk, turn on your camera or share your screen.";
  }

  function renderLobby() {
    const server = state.current;
    const peers = st.presence.get(server) ?? [];
    const count = peers.length;
    $("lobby-title").textContent =
      count === 0 ? "No one's in the call" : count === 1 ? "1 person in the call" : `${count} people in the call`;
    $("lobby-sub").textContent = lobbyHint(server, count);
    $("join-call").disabled = st.joining;
    $("join-call").textContent = onOtherDevice(server) ? "Move call here" : count === 0 ? "Start call" : "Join call";
    const people = $("lobby-people");
    people.replaceChildren();
    if (count === 0) {
      const seat = document.createElement("span");
      seat.className = "lobby-empty";
      seat.append(svgIcon("volume"));
      people.append(seat);
      return;
    }
    const shown = count > 6 ? 5 : count;
    for (const p of peers.slice(0, shown)) {
      const person = document.createElement("div");
      person.className = "lobby-person";
      person.title = p.name;
      const name = document.createElement("span");
      name.textContent = p.id === state.me?.id ? "You" : p.name;
      person.append(newAvatar(p.id, p.name), name);
      people.append(person);
    }
    if (count > shown) {
      const more = document.createElement("div");
      more.className = "lobby-person more";
      const n = document.createElement("span");
      n.className = "count";
      n.textContent = `+${count - shown}`;
      const label = document.createElement("span");
      label.textContent = "more";
      more.append(n, label);
      people.append(more);
    }
  }

  function renderControls() {
    /** @type {(name: string) => HTMLButtonElement} */
    const ctrl = (name) => document.querySelector(`.ctrl[data-ctrl="${name}"]`);
    const mic = ctrl("mic");
    mic.classList.toggle("off", st.local.muted);
    setIcon(mic, st.local.muted ? "mic-off" : "mic");
    mic.title = st.local.muted ? "Unmute" : "Mute";
    mic.setAttribute("aria-pressed", String(st.local.muted));
    const deaf = ctrl("deafen");
    deaf.classList.toggle("off", st.local.deafened);
    setIcon(deaf, st.local.deafened ? "headphones-off" : "headphones");
    deaf.title = st.local.deafened ? "Undeafen" : "Deafen";
    deaf.setAttribute("aria-pressed", String(st.local.deafened));
    for (const [name, kind, onTitle, offTitle] of [
      ["cam", "camera", "Turn camera off", "Turn camera on"],
      ["screen", "screen", "Stop sharing", "Share your screen"],
    ]) {
      const b = ctrl(name);
      const on = !!local[kind];
      b.classList.toggle("on", on);
      b.title = videoSupported ? (on ? onTitle : offTitle) : "Video isn't supported on this system";
      b.disabled = !videoSupported;
      b.setAttribute("aria-pressed", String(on));
    }

    const bar = $("call-bar");
    const server = state.servers.find((s) => s.id === st.server);
    bar.hidden = !server;
    if (server) {
      $("call-bar-server").textContent = server.name;
      const m = $("call-bar-mic");
      m.setAttribute("aria-pressed", String(st.local.muted));
      setIcon(m, st.local.muted ? "mic-off" : "mic");
      m.title = st.local.muted ? "Unmute" : "Mute";
    }
    for (const el of /** @type {NodeListOf<HTMLElement>} */ (document.querySelectorAll("#server-list .server"))) {
      el.classList.toggle("in-call", el.dataset.id === st.server);
    }
  }

  let shownCallServer = null;
  function render() {
    if (shownCallServer !== st.server) {
      shownCallServer = st.server;
      renderServers(); // the call's entry in the sidebar turns green
    }
    const here = !!st.server && st.server === state.current;
    $("app").classList.toggle("in-call", here);
    $("lobby").hidden = here;
    $("call").hidden = !here;
    if (here) renderTiles();
    else renderLobby();
    renderControls();
    CallOverlay.push();
  }

  // ---- actions ----

  async function join() {
    const server = state.current;
    if (!server || st.joining) return;
    st.joining = true;
    renderLobby();
    try {
      if (st.server) await leave();
      // Set before joining: peers can connect while audio starts up.
      st.server = server;
      let info;
      try {
        info = await call("join_call", { serverId: server });
      } catch (e) {
        st.server = null;
        st.peers.clear();
        throw e;
      }
      enterCall(info);
      if (info.audio_error) showError(`Joined without audio: ${info.audio_error}`);
    } finally {
      st.joining = false;
      render();
    }
  }

  function enterCall(info) {
    st.server = info.server_id;
    recv.pull();
    st.local = info.state;
    sizes.clear();
    sizes.changed();
    for (const p of info.peers) {
      applyPeerVolume(p.id);
      applyPeerVolume(p.id, "screen");
      const known = st.peers.get(p.id);
      st.peers.set(p.id, {
        name: p.name,
        state: p.state,
        relayed: p.relayed,
        rtt: known?.rtt ?? 0,
        unwatched: known?.unwatched ?? new Set(),
      });
    }
  }

  async function leave() {
    await Promise.all(TRACKS.map(stopTrack));
    recv.closeAll();
    for (const el of tiles.values()) el.remove();
    tiles.clear();
    layoutUI.reset();
    const was = st.server;
    st.server = null;
    st.peers.clear();
    sizes.clear();
    st.local = { muted: false, deafened: false, camera: null, screen: null };
    if (was) await call("leave_call").catch(() => {});
    render();
  }

  async function toggleMute() {
    st.local = await call("set_muted", { muted: !st.local.muted });
    render();
  }

  async function toggleDeafen() {
    const deafened = !st.local.deafened;
    st.local = await call("set_deafened", { deafened });
    render();
  }

  async function toggleTrack(kind) {
    if (local[kind]) return stopTrack(kind);
    if (kind === "screen") return CallShare.open();
    try {
      await startTrack(kind);
    } catch (e) {
      if (e?.name === "NotAllowedError" || e?.name === "AbortError") return; // picker cancelled
      showError(e?.message || String(e));
    }
  }

  $("join-call").addEventListener("click", safe(join));
  $("lobby-settings").addEventListener("click", () => openSettingsDialog("voice"));
  $("call-bar-leave").addEventListener("click", safe(leave));
  $("call-bar-mic").addEventListener("click", safe(toggleMute));
  $("call-bar-go").addEventListener("click", () => st.server && selectServer(st.server, "call"));
  document.querySelector(".call-controls").addEventListener(
    "click",
    safe(async (e) => {
      const name = e.target.closest("[data-ctrl]")?.dataset.ctrl;
      if (name === "mic") await toggleMute();
      if (name === "deafen") await toggleDeafen();
      if (name === "cam") await toggleTrack("camera");
      if (name === "screen") await toggleTrack("screen");
      if (name === "leave") await leave();
      if (name === "settings") openSettingsDialog("voice");
    }),
  );

  // ---- events from Rust ----

  const { listen } = window.__TAURI__.event;

  // "Leave call" in the tray menu, maybe while the window is hidden.
  listen("tray:leave-call", () => {
    if (st.server) leave();
  });
  listen("call:presence", ({ payload }) => {
    st.presence.set(payload.server_id, payload.peers);
    renderServers();
    if (payload.server_id === state.current) render();
  });
  listen("call:peer-joined", ({ payload }) => {
    if (!st.server) return;
    applyPeerVolume(payload.peer_id);
    applyPeerVolume(payload.peer_id, "screen");
    if (!st.peers.has(payload.peer_id)) {
      st.peers.set(payload.peer_id, {
        name: payload.name,
        state: { muted: false, deafened: false, camera: null, screen: null },
        relayed: false,
        rtt: 0,
        unwatched: new Set(),
      });
    }
    render();
  });
  listen("call:peer-left", ({ payload }) => {
    st.peers.delete(payload.peer_id);
    sizes.forget(payload.peer_id);
    for (const t of TRACKS) closeDecoder(`${payload.peer_id}:${t}`);
    render();
  });
  listen("call:peer-state", ({ payload }) => {
    const p = st.peers.get(payload.peer_id);
    if (!p) return;
    p.state = payload.state;
    render();
  });
  listen("call:peer-link", ({ payload }) => {
    const p = st.peers.get(payload.peer_id);
    if (!p) return;
    p.relayed = payload.relayed;
    p.rtt = payload.rtt_ms;
    render();
  });
  listen("call:peer-quality", ({ payload }) => {
    const p = st.peers.get(payload.peer_id);
    if (!p) return;
    const { peer_id, ...quality } = payload;
    p.quality = quality;
    p.relayed = quality.relayed;
    p.rtt = quality.rtt_ms;
    if (st.server === state.current) renderTiles();
  });
  listen("call:keyframe", ({ payload }) => VideoSend.forceKey(payload.track, payload.rendition));
  listen("call:bitrate", ({ payload }) => VideoSend.setBitrate(payload.track, payload.rendition, payload.bps));
  listen("call:speaking", ({ payload }) => {
    st.speaking = { me: payload.me, peers: new Set(payload.peers) };
    if (st.server === state.current) renderTiles();
    CallOverlay.renderSidebarSpeaking();
    CallOverlay.push();
  });
  listen("call:ended", () => leave());
  listen("call:moved", async () => {
    await leave();
    showNotice("Your call moved to your other device");
  });

  // Called by main.js when the shown server changes.
  async function onServer(id) {
    // Who's in each server's call, for the sidebar.
    for (const s of state.servers) {
      if (s.id === id || st.presence.has(s.id)) continue;
      st.presence.set(s.id, []);
      invoke("call_presence", { serverId: s.id })
        .then((p) => {
          st.presence.set(s.id, p);
          renderServers();
        })
        .catch(() => {});
    }
    if (id && !st.presence.has(id)) {
      try {
        st.presence.set(id, await invoke("call_presence", { serverId: id }));
      } catch {
        // shown as empty
      }
    }
    renderServers();
    render();
  }

  // ---- start ----

  CallTileLabel.connect({ render, renderTiles });

  VideoSend.connect({
    inCall: () => !!st.server,
    onState: (state) => {
      if (state) st.local = state;
      render();
    },
  });

  (async () => {
    // Saved device choices and noise suppression, before any call starts.
    await CallDevices.applySaved();
    await CallPtt.applySaved();
    CallOverlay.applySaved();
    // After a reload while in a call, pick it up again. Our encoders are
    // gone, so turn our video off.
    const info = await invoke("current_call").catch(() => null);
    if (info) {
      enterCall(info);
      if (info.state.camera) st.local = await call("stop_video", { track: "camera" });
      if (info.state.screen) st.local = await call("stop_video", { track: "screen" });
    }
    // main.js may have picked a server before this script ran.
    await onServer(state.current);
  })();

  return {
    onServer,
    render,
    presence: (id) => st.presence.get(id) ?? [],
    isSpeaking: CallOverlay.isSpeaking,
    serverId: () => st.server,
    toggleTrack,
  };
})();
