// The call's soundboard: short sounds anyone in the server adds, and anyone
// in the call plays for everyone.
//
// A picked file is decoded here (any format the webview plays), mixed to
// mono and resampled to 48 kHz, then sent to Rust, which trims, levels and
// encodes it. Playing a sound only names it; every app plays its own copy
// natively, at its own soundboard volume.
//
// Loaded after call.js, whose CallUI tells us which call we're in, and
// main.js, whose helpers ($, call, showError) it uses.

const Soundboard = (() => {
  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;

  const SAMPLE_RATE = 48000;
  // Picked sounds longer than this are refused before decoding fully; Rust
  // takes up to 30 s so silence around a clip can be trimmed.
  const MAX_PICKED_SECONDS = 30;
  const MAX_SECONDS = 5;
  const HOTKEYS = 9;
  const SETTINGS_KEY = "beacon.soundboard";

  const panel = $("soundboard");
  const grid = $("sb-grid");
  const toggle = $("sb-toggle");
  const form = $("sb-add-form");
  const fileInput = $("sb-file");

  let sounds = [];
  let shownFor = null; // server id whose board is shown
  let picked = null; // { samples: Float32Array } waiting for a name

  // ---- volume, only for us ----

  function loadSettings() {
    try {
      const v = JSON.parse(localStorage.getItem(SETTINGS_KEY));
      if (v && typeof v.volume === "number") return { volume: v.volume, muted: !!v.muted };
    } catch {
      // unset or damaged: defaults
    }
    return { volume: 1, muted: false };
  }

  let settings = loadSettings();

  function applySettings() {
    $("sb-volume").value = Math.round(settings.volume * 100);
    $("sb-volume-value").textContent = `${Math.round(settings.volume * 100)}%`;
    $("sb-mute").setAttribute("aria-pressed", String(settings.muted));
    $("sb-mute").querySelector("use").setAttribute("href", settings.muted ? "#i-volume-off" : "#i-volume");
    panel.classList.toggle("muted-sounds", settings.muted);
    invoke("set_soundboard_volume", { volume: settings.muted ? 0 : settings.volume }).catch(() => {});
  }

  function saveSettings(change) {
    settings = { ...settings, ...change };
    localStorage.setItem(SETTINGS_KEY, JSON.stringify(settings));
    applySettings();
  }

  // ---- the board ----

  function inCall() {
    return CallUI.serverId();
  }

  async function load() {
    const server = inCall();
    if (!server) return;
    try {
      sounds = await invoke("sounds", { serverId: server });
      shownFor = server;
    } catch (e) {
      showError(e);
    }
    render();
  }

  function render() {
    grid.replaceChildren();
    sounds.forEach((s, i) => grid.append(soundButton(s, i)));
    const add = document.createElement("button");
    add.type = "button";
    add.className = "sb-sound sb-add-btn";
    add.title = "Add a sound (up to 5 seconds)";
    add.append(icon("plus"), text("span", "Add sound"));
    add.addEventListener("click", () => fileInput.click());
    grid.append(add);
  }

  function soundButton(s, i) {
    const wrap = document.createElement("div");
    wrap.className = "sb-cell";
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "sb-sound";
    btn.dataset.id = s.id;
    btn.title = `${s.name} · ${(s.duration_ms / 1000).toFixed(1)} s`;
    if (i < HOTKEYS) btn.append(text("span", String(i + 1), "sb-key"));
    btn.append(text("span", s.name, "sb-name"));
    btn.addEventListener("click", () => play(s.id));
    wrap.append(btn);
    if (s.can_remove) {
      const del = document.createElement("button");
      del.type = "button";
      del.className = "icon-btn sm sb-remove";
      del.title = `Remove "${s.name}" for everyone`;
      del.setAttribute("aria-label", del.title);
      del.append(icon("x", "sm"));
      del.addEventListener("click", () => remove(s));
      wrap.append(del);
    }
    return wrap;
  }

  function text(tag, value, cls = "") {
    const el = document.createElement(tag);
    el.textContent = value;
    if (cls) el.className = cls;
    return el;
  }

  function icon(name, cls = "") {
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("class", "icon " + cls);
    const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
    use.setAttribute("href", "#i-" + name);
    svg.append(use);
    return svg;
  }

  async function play(id) {
    await call("play_sound", { soundId: id }).catch(() => {});
  }

  async function remove(s) {
    if (!confirmRemove(s)) return;
    await call("remove_sound", { serverId: shownFor, soundId: s.id }).catch(() => {});
    await load();
  }

  // Inline rather than a browser dialog, which would stall the page: the
  // first click arms the button, a second one within a few seconds removes.
  function confirmRemove(s) {
    const btn = grid.querySelector(`.sb-sound[data-id="${s.id}"]`)?.parentElement.querySelector(".sb-remove");
    if (!btn || btn.classList.contains("armed")) return true;
    btn.classList.add("armed");
    btn.title = "Click again to remove";
    setTimeout(() => {
      btn.classList.remove("armed");
      btn.title = `Remove "${s.name}" for everyone`;
    }, 3000);
    return false;
  }

  function open(show) {
    panel.hidden = !show;
    toggle.classList.toggle("on", show);
    toggle.setAttribute("aria-expanded", String(show));
    if (show) {
      load();
      prefetch();
    } else {
      closeForm();
    }
  }

  // ---- adding a sound ----

  async function decode(file) {
    const ctx = new AudioContext();
    try {
      const audio = await ctx.decodeAudioData(await file.arrayBuffer());
      if (audio.duration > MAX_PICKED_SECONDS) {
        throw `Pick a shorter sound: sounds can be at most ${MAX_SECONDS} seconds.`;
      }
      // Mix down and resample to 48 kHz mono in one pass.
      const frames = Math.ceil(audio.duration * SAMPLE_RATE);
      const offline = new OfflineAudioContext(1, Math.max(1, frames), SAMPLE_RATE);
      const src = offline.createBufferSource();
      src.buffer = audio;
      src.connect(offline.destination);
      src.start();
      return (await offline.startRendering()).getChannelData(0);
    } catch (e) {
      throw typeof e === "string" ? e : "That file isn't a sound Beacon can read.";
    } finally {
      ctx.close();
    }
  }

  async function onPicked() {
    const file = fileInput.files[0];
    fileInput.value = "";
    if (!file) return;
    try {
      const samples = await decode(file);
      stopPreview();
      picked = { samples };
      $("sb-name").value = file.name.replace(/\.[^.]+$/, "").slice(0, 32);
      const seconds = samples.length / SAMPLE_RATE;
      $("sb-length").textContent =
        seconds > MAX_SECONDS ? `${seconds.toFixed(1)} s: silence at the ends is cut, the rest must fit in ${MAX_SECONDS} s` : `${seconds.toFixed(1)} s`;
      form.hidden = false;
      $("sb-name").focus();
      $("sb-name").select();
    } catch (e) {
      showError(e);
    }
  }

  function closeForm() {
    stopPreview();
    picked = null;
    form.hidden = true;
  }

  // ---- listening before adding ----
  //
  // Played here in the webview, only for us: nobody in the call hears it,
  // and it works outside a call too.

  let preview = null; // { ctx, src } while playing

  function stopPreview() {
    if (!preview) return;
    preview.src.onended = null;
    preview.ctx.close();
    preview = null;
    setPreviewIcon(false);
  }

  function setPreviewIcon(playing) {
    const btn = $("sb-preview");
    btn.querySelector("use").setAttribute("href", playing ? "#i-stop" : "#i-play");
    btn.setAttribute("aria-pressed", String(playing));
    btn.title = playing ? "Stop" : "Listen to it (only you hear this)";
  }

  function togglePreview() {
    if (preview) {
      stopPreview();
      return;
    }
    if (!picked) return;
    const ctx = new AudioContext({ sampleRate: SAMPLE_RATE });
    const buffer = ctx.createBuffer(1, picked.samples.length, SAMPLE_RATE);
    buffer.copyToChannel(picked.samples, 0);
    const src = ctx.createBufferSource();
    src.buffer = buffer;
    const gain = ctx.createGain();
    gain.gain.value = settings.muted ? 0 : settings.volume;
    src.connect(gain).connect(ctx.destination);
    src.onended = stopPreview;
    src.start();
    preview = { ctx, src };
    setPreviewIcon(true);
  }

  async function save(e) {
    e.preventDefault();
    const name = $("sb-name").value.trim();
    if (!picked || !name || !shownFor) return;
    const nameBytes = new TextEncoder().encode(name);
    const body = new Uint8Array(2 + nameBytes.length + picked.samples.length * 4);
    const view = new DataView(body.buffer);
    view.setUint16(0, nameBytes.length, true);
    body.set(nameBytes, 2);
    let at = 2 + nameBytes.length;
    for (const s of picked.samples) {
      view.setFloat32(at, s, true);
      at += 4;
    }
    $("sb-add-save").disabled = true;
    try {
      await invoke("add_sound", body, { headers: { "x-server-id": shownFor } });
      closeForm();
      await load();
    } catch (err) {
      showError(err);
    } finally {
      $("sb-add-save").disabled = false;
    }
  }

  // ---- who played what ----

  let toastTimer = 0;
  function onPlayed({ payload }) {
    if (payload.server_id !== inCall()) return;
    const btn = grid.querySelector(`.sb-sound[data-id="${payload.sound_id}"]`);
    if (btn) {
      btn.classList.remove("playing");
      void btn.offsetWidth; // restart the animation
      btn.classList.add("playing");
    }
    const toast = $("sb-toast");
    toast.textContent = `${payload.who} played ${payload.name}`;
    toast.hidden = false;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => (toast.hidden = true), 2500);
  }

  // Fetch the board's clips ahead, so sounds play the moment they're pressed.
  function prefetch() {
    const server = inCall();
    if (server) invoke("prefetch_sounds", { serverId: server }).catch(() => {});
  }

  // ---- wiring ----

  toggle.addEventListener("click", () => open(panel.hidden));
  $("sb-close").addEventListener("click", () => open(false));
  $("sb-mute").addEventListener("click", () => saveSettings({ muted: !settings.muted }));
  $("sb-volume").addEventListener("input", (e) => saveSettings({ volume: e.target.value / 100, muted: false }));
  fileInput.addEventListener("change", onPicked);
  form.addEventListener("submit", save);
  $("sb-add-cancel").addEventListener("click", closeForm);
  $("sb-preview").addEventListener("click", togglePreview);

  document.addEventListener("keydown", (e) => {
    if (panel.hidden || e.ctrlKey || e.altKey || e.metaKey) return;
    if (/** @type {Element} */ (e.target).closest("input, textarea, select")) return;
    if (e.key === "Escape") {
      open(false);
      return;
    }
    const n = Number(e.key);
    if (Number.isInteger(n) && n >= 1 && n <= Math.min(HOTKEYS, sounds.length)) {
      e.preventDefault();
      play(sounds[n - 1].id);
    }
  });

  listen("soundboard:played", onPlayed);
  listen("soundboard:changed", ({ payload }) => {
    if (payload !== inCall()) return;
    prefetch();
    if (!panel.hidden) load();
  });
  // Someone's link opened, so we're in a call with people who may press a
  // sound: have the clips ready.
  listen("call:peer-joined", prefetch);
  listen("call:ended", () => open(false));
  // The panel belongs to one call: close it when that call isn't shown.
  new MutationObserver(() => {
    if ($("call").hidden && !panel.hidden) open(false);
  }).observe($("call"), { attributes: true, attributeFilter: ["hidden"] });

  applySettings();

  return { open };
})();
