// The server's voice/video call: lobby, tiles, controls, and video.
//
// Voice is handled entirely in Rust (capture, Opus, playback). Video is
// captured and encoded here with WebCodecs, preferring the GPU's H.264
// encoder, and decoded here too; Rust only carries the encoded frames over
// the network and tells us when to send a keyframe and at what bitrate.
//
// Loaded after main.js, whose helpers ($, call, state, newAvatar, ...) it uses.

const CallUI = (() => {
  const { Channel } = window.__TAURI__.core;

  const TRACKS = ["camera", "screen"];
  const TRACK_ID = { camera: 0, screen: 1 };

  const st = {
    server: null, // server id of the call we're in
    local: { muted: false, deafened: false, camera: null, screen: null },
    peers: new Map(), // id -> { name, state, relayed, rtt, quality, unwatched: Set }
    presence: new Map(), // server id -> [{ id, name }]
    speaking: { me: false, peers: new Set() },
    joining: false,
    // Connection details on each tile, toggled from the signal bars.
    showStats: localStorage.getItem("beacon.callStats") === "1",
  };

  // ---- helpers ----

  const toHex = (bytes) => Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");

  function icon(name, cls = "") {
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("class", "icon " + cls);
    const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
    use.setAttribute("href", "#i-" + name);
    svg.append(use);
    return svg;
  }

  function setIcon(btn, name) {
    btn.querySelector("use").setAttribute("href", "#i-" + name);
  }

  // To the log file, since the webview's console can't be seen in the app.
  function uiLog(level, message) {
    window.__TAURI__.core.invoke("ui_log", { level, message: String(message) }).catch(() => {});
  }

  const videoSupported = typeof VideoEncoder !== "undefined" && typeof VideoDecoder !== "undefined";

  // ---- sending video ----
  //
  // Each local track: capture -> (frame rate cap, pause when nobody watches,
  // drop before encoding if the encoder or IPC lags) -> VideoEncoder ->
  // invoke("video_frame", bytes) in order.

  const local = { camera: null, screen: null };

  // Screen share presets. Bitrates are the "auto" ceilings: enough for clean
  // H.264 at that pixel rate with realtime/VBR encoding, without spending upload
  // on bits that barely show. Every watcher costs the sharer one copy (mesh), and
  // the per-peer estimator in Rust lowers each copy further when a link can't
  // take it, so these are upper bounds, not targets.
  const SHARE_PRESETS = {
    "720p30": { label: "720p30", width: 1280, height: 720, fps: 30, bps: 1_500_000, hint: "motion" },
    "720p60": { label: "720p60", width: 1280, height: 720, fps: 60, bps: 2_500_000, hint: "motion" },
    "1080p30": { label: "1080p30", width: 1920, height: 1080, fps: 30, bps: 3_000_000, hint: "motion" },
    "1080p60": { label: "1080p60", width: 1920, height: 1080, fps: 60, bps: 4_500_000, hint: "motion" },
    "1440p60": { label: "1440p60", width: 2560, height: 1440, fps: 60, bps: 8_000_000, hint: "motion" },
    // Slides, code, documents: full detail, few frames. Static content costs
    // almost nothing between changes, so a low ceiling still looks sharp.
    text: { label: "1080p15 text", width: 1920, height: 1080, fps: 15, bps: 1_200_000, hint: "detail" },
  };
  const DEFAULT_SHARE = "1080p60";

  function shareChoice() {
    const q = localStorage.getItem("beacon.share.quality");
    const b = localStorage.getItem("beacon.share.bitrate");
    return {
      quality: SHARE_PRESETS[q] ? q : DEFAULT_SHARE,
      bitrate: b && (b === "auto" || Number(b) > 0) ? b : "auto",
    };
  }

  // The ceiling for a preset at the size actually captured: a 4:3 or smaller
  // screen has fewer pixels than the preset, so it gets fewer bits.
  function autoBitrate(preset, choice, width, height) {
    if (choice !== "auto") return Number(choice);
    const share = Math.min(1, (width * height) / (preset.width * preset.height));
    return Math.max(Math.min(500_000, preset.bps), Math.round(preset.bps * share));
  }

  // H.264 level by pixel rate: 4.0 to 1080p30, 4.2 to 1080p60, 5.1 above.
  function avcLevel(width, height, fps) {
    const mbs = Math.ceil(width / 16) * Math.ceil(height / 16);
    if (mbs <= 8192 && mbs * fps <= 245_760) return "28";
    if (mbs <= 8704 && mbs * fps <= 522_240) return "2A";
    return "33";
  }

  function codecsFor(width, height, fps) {
    const level = avcLevel(width, height, fps);
    return [
      { codec: `avc1.6400${level}`, avc: { format: "annexb" } }, // High
      { codec: `avc1.4D00${level}`, avc: { format: "annexb" } }, // Main
      { codec: `avc1.42E0${level}`, avc: { format: "annexb" } }, // Constrained Baseline
      { codec: "vp8" },
    ];
  }

  async function pickEncoderConfig(width, height, framerate, bitrate, wantLayers, contentHint) {
    for (const hw of ["prefer-hardware", "no-preference"]) {
      for (const base of codecsFor(width, height, framerate)) {
        for (const scalabilityMode of wantLayers ? ["L1T2", undefined] : [undefined]) {
          const config = {
            ...base,
            width,
            height,
            framerate,
            bitrate,
            bitrateMode: "variable",
            latencyMode: "realtime",
            hardwareAcceleration: hw,
          };
          if (scalabilityMode) config.scalabilityMode = scalabilityMode;
          // Newer encoders tune rate control for text vs motion; others ignore it.
          if (contentHint) config.contentHint = contentHint;
          try {
            const res = await VideoEncoder.isConfigSupported(config);
            if (res.supported) return { ...config, ...res.config };
          } catch {
            // not supported in this form; try the next
          }
        }
      }
    }
    throw new Error("This system can't encode video (no WebCodecs encoder).");
  }

  // The small version of a track, made beside the full one when some friend
  // shows it in a small tile or has a weak link (Rust decides who gets which),
  // so neither slows down or costs upload for everybody. None for text, which
  // is unreadable small, or for video that is small already.
  const LOW_RENDITION = {
    camera: { width: 640, height: 360, fps: 30, bps: 400_000 },
    screen: { width: 960, height: 540, fps: 30, bps: 900_000 },
  };

  function lowSize(kind, scalable, width, height, fps, maxBitrate) {
    const low = LOW_RENDITION[kind];
    if (!scalable || height < low.height * 1.3 || maxBitrate < low.bps * 1.5) return null;
    const [w, h] = fit(width, height, low.width, low.height);
    const rate = Math.min(fps, low.fps);
    return { w, h, fps: rate, bps: low.bps };
  }

  // Even dimensions no larger than max, keeping the aspect ratio.
  function fit(w, h, maxW, maxH) {
    const scale = Math.min(1, maxW / w, maxH / h);
    return [Math.max(2, Math.round((w * scale) / 2) * 2), Math.max(2, Math.round((h * scale) / 2) * 2)];
  }

  // Webcam presets, picked in Settings. Like the screen's, the bitrates are
  // "auto" ceilings, and a camera steps down in resolution as the bitrate
  // drops (see setBitrate). A camera that can't do the preset gives its
  // closest mode.
  const CAMERA_PRESETS = {
    "360p30": { width: 640, height: 360, fps: 30, bps: 500_000 },
    "480p30": { width: 854, height: 480, fps: 30, bps: 800_000 },
    "720p30": { width: 1280, height: 720, fps: 30, bps: 1_500_000 },
    "720p60": { width: 1280, height: 720, fps: 60, bps: 2_500_000 },
    "1080p30": { width: 1920, height: 1080, fps: 30, bps: 3_000_000 },
    "1080p60": { width: 1920, height: 1080, fps: 60, bps: 4_500_000 },
  };
  const DEFAULT_CAMERA = "720p30";

  function cameraChoice() {
    const q = localStorage.getItem("beacon.camera.quality");
    const b = localStorage.getItem("beacon.camera.bitrate");
    return {
      quality: CAMERA_PRESETS[q] ? q : DEFAULT_CAMERA,
      bitrate: b && (b === "auto" || Number(b) > 0) ? b : "auto",
    };
  }

  async function openCamera(preset) {
    const video = {
      width: { ideal: preset.width },
      height: { ideal: preset.height },
      frameRate: { ideal: preset.fps, max: preset.fps },
    };
    const id = localStorage.getItem("beacon.camera");
    if (id) {
      try {
        return await navigator.mediaDevices.getUserMedia({ audio: false, video: { ...video, deviceId: { exact: id } } });
      } catch (e) {
        if (e?.name === "NotAllowedError") throw e;
        // The chosen camera is gone: use the default.
      }
    }
    return navigator.mediaDevices.getUserMedia({ audio: false, video });
  }

  async function startTrack(kind) {
    if (!videoSupported) throw new Error("Video isn't supported in this webview.");
    const camera = kind === "camera";
    const choice = camera ? cameraChoice() : shareChoice();
    const preset = (camera ? CAMERA_PRESETS : SHARE_PRESETS)[choice.quality];
    const stream = camera
      ? await openCamera(preset)
      : await navigator.mediaDevices.getDisplayMedia({
          audio: false,
          // Ask the capturer for the preset size and rate so it does the
          // downscale (cheaper than scaling every frame in the encoder).
          video: {
            frameRate: { ideal: preset.fps, max: preset.fps },
            width: { max: preset.width },
            height: { max: preset.height },
          },
        });
    const track = stream.getVideoTracks()[0];
    // Games keep the frame rate up and shed detail under pressure; text keeps
    // detail and sheds frames.
    if (!camera) track.contentHint = preset.hint;
    const s = track.getSettings();
    // Never upscale: a 1080p screen shared at "1440p" stays 1080p.
    const [width, height] = fit(s.width || preset.width, s.height || preset.height, preset.width, preset.height);
    const fps = Math.max(1, Math.min(preset.fps, Math.round(s.frameRate || preset.fps)));
    const maxBitrate = autoBitrate(preset, choice.bitrate, width, height);
    let config;
    try {
      // Temporal layers let a weak link get half the frames instead of a
      // stalled stream, at no cost to the others.
      config = await pickEncoderConfig(width, height, fps, maxBitrate, fps > 30, camera ? undefined : preset.hint);
    } catch (e) {
      stream.getTracks().forEach((t) => t.stop());
      throw e;
    }
    config.framerate = fps;
    uiLog(
      "info",
      `${kind} encoder: ${config.codec} ${width}x${height}@${fps} ${config.hardwareAcceleration} ` +
        `${config.scalabilityMode ?? "no layers"}, up to ${maxBitrate} bps`,
    );

    const t = {
      kind,
      stream,
      track,
      config,
      fps,
      width,
      height,
      maxBitrate,
      // Text stays at full size (blurry text is worse than a low frame
      // rate); everything else may step down on a weak link.
      scalable: camera || preset.hint !== "detail",
      scale: 1,
      paused: true, // until Rust says someone is watching
      forceKey: true,
      bitrate: 0,
      lastTs: -Infinity,
      low: null,
      inflight: 0,
      chain: Promise.resolve(),
      stopped: false,
      encoder: null,
    };
    t.encoder = new VideoEncoder({
      output: (chunk, meta) => sendChunk(t, chunk, meta),
      error: (e) => {
        console.error(`${kind} encoder`, e);
        uiLog("error", `${kind} encoder stopped: ${e?.message || e}`);
        showError(`Video encoder stopped: ${e.message || e}`);
        stopTrack(kind);
      },
    });
    t.encoder.configure(config);
    await startLow(t);
    local[kind] = t;
    track.addEventListener("ended", () => stopTrack(kind)); // e.g. "Stop sharing"

    const state = await call("start_video", {
      track: kind,
      codec: config.codec,
      width,
      height,
      maxBitrate,
    });
    st.local = state;
    await offerLow(t);
    pump(t);
    render();
  }

  // Sets up the encoder for a track's small version. Going without is fine.
  async function startLow(t) {
    const size = lowSize(t.kind, t.scalable, t.width, t.height, t.fps, t.maxBitrate);
    if (!size) return;
    // The codec friends were told about must do for both.
    const { scalabilityMode, ...base } = t.config;
    const config = { ...base, width: size.w, height: size.h, framerate: size.fps, bitrate: size.bps };
    try {
      if (!(await VideoEncoder.isConfigSupported(config)).supported) return;
      const low = {
        config,
        fps: size.fps,
        width: size.w,
        height: size.h,
        maxBitrate: size.bps,
        scalable: true,
        scale: 1,
        paused: true,
        forceKey: true,
        bitrate: 0,
        lastTs: -Infinity,
        encoder: null,
      };
      low.encoder = new VideoEncoder({
        output: (chunk, meta) => sendChunk(t, chunk, meta, true),
        error: (e) => {
          // E.g. the GPU has no room for another encoder: the full one
          // serves everyone, as it does without this.
          uiLog("warn", `${t.kind} small encoder stopped: ${e?.message || e}`);
          t.low = null;
          offerLow(t);
        },
      });
      low.encoder.configure(config);
      t.low = low;
    } catch (e) {
      uiLog("warn", `no small ${t.kind} encoder: ${e?.message || e}`);
    }
  }

  function offerLow(t) {
    if (t.stopped || !st.server) return Promise.resolve();
    const { height, maxBitrate } = t.low ?? { height: 0, maxBitrate: 0 };
    return invoke("set_low_rendition", { track: t.kind, height, maxBitrate }).catch(() => {});
  }

  async function pump(t) {
    const encodeWith = (e, frame) => {
      const minGap = 1e6 / e.fps - 4000; // µs, with slack for capture jitter
      const late = e.paused || t.stopped || e.encoder.state !== "configured";
      const behind = e.encoder.encodeQueueSize > 1 || t.inflight > 4;
      // Dropping before the encoder keeps the stream decodable.
      if (late || behind || frame.timestamp - e.lastTs < minGap) return;
      e.lastTs = frame.timestamp;
      const keyFrame = e.forceKey;
      e.forceKey = false;
      e.encoder.encode(frame, { keyFrame });
    };
    const encode = (frame) => {
      encodeWith(t, frame);
      if (t.low) encodeWith(t.low, frame);
      frame.close();
    };
    if (typeof MediaStreamTrackProcessor !== "undefined") {
      const reader = new MediaStreamTrackProcessor({ track: t.track }).readable.getReader();
      t.reader = reader;
      while (!t.stopped) {
        const { value, done } = await reader.read().catch(() => ({ done: true }));
        if (done) break;
        encode(value);
      }
    } else {
      // Fallback: grab frames from a video element.
      const video = document.createElement("video");
      video.muted = true;
      video.srcObject = t.stream;
      await video.play();
      const step = () => {
        if (t.stopped) return;
        try {
          encode(new VideoFrame(video, { timestamp: Math.round(performance.now() * 1000) }));
        } catch {
          // no frame yet
        }
        video.requestVideoFrameCallback(step);
      };
      video.requestVideoFrameCallback(step);
    }
  }

  function sendChunk(t, chunk, meta, low = false) {
    if (t.stopped) return;
    const buf = new Uint8Array(11 + chunk.byteLength);
    buf[0] = TRACK_ID[t.kind];
    buf[1] = (chunk.type === "key" ? 1 : 0) | (low ? 2 : 0);
    buf[2] = meta?.svc?.temporalLayerId ?? 0;
    new DataView(buf.buffer).setBigUint64(3, BigInt(Math.max(0, Math.round(chunk.timestamp))), true);
    chunk.copyTo(buf.subarray(11));
    // In order: frame n+1 may depend on frame n.
    t.inflight++;
    t.chain = t.chain
      .then(() => window.__TAURI__.core.invoke("video_frame", buf))
      .catch((e) => {
        // Usually nothing (we just left), but say so once per track, or a
        // broken send path is invisible.
        if (!t.sendFailed) {
          t.sendFailed = true;
          uiLog("error", `${t.kind} frames can't reach the network: ${e?.message || e}`);
        }
      })
      .finally(() => t.inflight--);
  }

  async function stopTrack(kind) {
    const t = local[kind];
    if (!t) return;
    local[kind] = null;
    t.stopped = true;
    t.reader?.cancel().catch(() => {});
    t.stream.getTracks().forEach((x) => x.stop());
    for (const e of [t.encoder, t.low?.encoder]) if (e && e.state !== "closed") e.close();
    if (kind === "screen" && st.server) call("set_screen_audio", { on: false }).catch(() => {});
    if (st.server) {
      try {
        st.local = await call("stop_video", { track: kind });
      } catch {
        // already left
      }
    }
    render();
  }

  function setBitrate(kind, rendition, bps) {
    const t = rendition === "low" ? local[kind]?.low : local[kind];
    if (!t) return;
    if (bps === 0) {
      t.paused = true;
      return;
    }
    if (t.paused) t.forceKey = true;
    t.paused = false;
    const scale = t.scalable ? pickScale(t.scale, bps / t.maxBitrate) : 1;
    if ((t.bitrate !== bps || t.scale !== scale) && t.encoder.state === "configured") {
      t.bitrate = bps;
      const resized = scale !== t.scale;
      t.scale = scale;
      const [width, height] = fit(t.width * scale, t.height * scale, t.width * scale, t.height * scale);
      t.config = { ...t.config, bitrate: bps, width, height };
      t.encoder.configure(t.config);
      if (resized) {
        // The encoder scales our frames to the new size; a new size starts
        // with a keyframe.
        t.forceKey = true;
        uiLog("info", `${kind} now ${width}x${height} at ${bps} bps`);
      }
    }
  }

  // Resolution for a bitrate, as a fraction of the full size: fewer pixels
  // with enough bits look sharper than many starved ones (blocky smears).
  // Steps down at once, back up only with some margin, so it doesn't flap.
  function pickScale(current, ratio) {
    const down = ratio < 0.25 ? 0.5 : ratio < 0.5 ? 0.75 : 1;
    const up = ratio >= 0.65 ? 1 : ratio >= 0.33 ? 0.75 : 0.5;
    if (down < current) return down;
    if (up > current) return up;
    return current;
  }

  // ---- receiving video ----

  const decoders = new Map(); // "peer:track" -> { decoder, codec, canvas, ctx, needKey }

  function canvasFor(peer, track) {
    const tile = tiles.get(`${peer}:${track === "screen" ? "screen" : "person"}`);
    return tile?.querySelector("canvas") ?? null;
  }

  function decoderFor(peer, track) {
    const key = `${peer}:${track}`;
    const codec = st.peers.get(peer)?.state?.[track]?.codec;
    if (!codec) return null;
    let d = decoders.get(key);
    if (d && d.codec !== codec) {
      closeDecoder(key);
      d = null;
    }
    if (!d) {
      d = { codec, needKey: true, decoder: null };
      d.decoder = new VideoDecoder({
        output: (frame) => {
          const canvas = canvasFor(peer, track);
          if (canvas) {
            if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
              canvas.width = frame.displayWidth;
              canvas.height = frame.displayHeight;
            }
            canvas.getContext("2d").drawImage(frame, 0, 0);
            if (!d.shown) {
              d.shown = true;
              uiLog("info", `first ${track} frame from ${peer.slice(0, 10)} (${codec} ${frame.displayWidth}x${frame.displayHeight})`);
            }
            canvas.closest(".tile")?.classList.add("has-video");
          }
          frame.close();
        },
        error: (e) => {
          d.errors = (d.errors ?? 0) + 1;
          uiLog("warn", `video decoder ${track} (${codec}) failed: ${e?.message || e}`);
          resetDecoder(peer, track);
        },
      });
      try {
        d.decoder.configure({ codec, optimizeForLatency: true, hardwareAcceleration: "no-preference" });
      } catch (e) {
        uiLog("warn", `can't decode ${codec}: ${e?.message || e}`);
      }
      decoders.set(key, d);
    }
    return d;
  }

  function closeDecoder(key) {
    const d = decoders.get(key);
    if (!d) return;
    decoders.delete(key);
    if (d.decoder.state !== "closed") d.decoder.close();
  }

  const keyAsked = new Map(); // "peer:track" -> ms
  function askKeyframe(peer, track) {
    const k = `${peer}:${track}`;
    const now = performance.now();
    if (!st.server || now - (keyAsked.get(k) ?? -Infinity) < 1000) return;
    keyAsked.set(k, now);
    call("request_keyframe", { peerId: peer, track }).catch(() => {});
  }

  function resetDecoder(peer, track) {
    closeDecoder(`${peer}:${track}`);
    askKeyframe(peer, track);
  }

  function onVideo(buf) {
    if (!videoSupported || !st.server) return;
    const u8 = buf instanceof ArrayBuffer ? new Uint8Array(buf) : new Uint8Array(buf.buffer ?? buf, buf.byteOffset ?? 0);
    if (u8.length < 43) return;
    const peer = toHex(u8.subarray(0, 32));
    const track = u8[32] === 1 ? "screen" : "camera";
    const key = (u8[33] & 1) === 1;
    const ts = Number(new DataView(u8.buffer, u8.byteOffset, u8.byteLength).getBigUint64(34, true));
    const d = decoderFor(peer, track);
    if (!d || (d.needKey && !key)) {
      // We can't use this frame (we don't know the codec yet, or our
      // decoder was reset): without asking, the next keyframe might not
      // come until something else goes wrong.
      askKeyframe(peer, track);
      return;
    }
    if (d.decoder.decodeQueueSize > 6 && !key) {
      // We fell behind: catch up from a fresh keyframe instead of
      // showing old frames late.
      resetDecoder(peer, track);
      return;
    }
    d.needKey = false;
    try {
      d.decoder.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp: ts, data: u8.subarray(42) }));
    } catch (e) {
      console.warn("decode", e);
      resetDecoder(peer, track);
    }
  }

  // ---- tiles ----

  const tiles = new Map(); // "id:person" | "id:screen" -> element

  function makeTile(key, { id, name, screen, mine }) {
    const el = document.createElement("div");
    el.className = "tile" + (screen ? " screen" : " cam") + (mine ? " mine" : "");
    el.dataset.key = key;
    el.style.setProperty("--hue", hue(id));
    if (!screen) tilePhoto(el, id);
    el.append(newAvatar(id, mine ? state.me?.name ?? name : name));
    if (mine) {
      const v = document.createElement("video");
      v.muted = true;
      v.autoplay = true;
      v.playsInline = true;
      if (!screen) v.className = "mirror";
      el.append(v);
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
    full.append(icon("expand"));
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
      mute.append(icon("volume"));
      mute.addEventListener("click", () => setPeerVolume(id, { muted: !peerVolume(id, kind).muted }, kind));
      actions.append(wrap, mute);
    }
    if (screen && !mine) {
      const stop = document.createElement("button");
      stop.title = "Stop watching";
      stop.setAttribute("aria-label", "Stop watching");
      stop.append(icon("eye-off"));
      stop.addEventListener("click", () => setWatch(id, "screen", false));
      actions.append(stop);
    }
    const back = document.createElement("button");
    back.className = "unfocus";
    back.title = "Back to grid (Esc)";
    back.setAttribute("aria-label", "Back to grid");
    back.append(icon("grid"));
    back.addEventListener("click", () => setFocus(null));
    actions.prepend(back);
    el.append(actions);
    el.tabIndex = 0;
    el.addEventListener("pointerdown", onTileDown);
    el.addEventListener("keydown", (e) => {
      if (e.target === el && (e.key === "Enter" || e.key === " ")) {
        e.preventDefault();
        toggleFocus(key);
      }
    });
    return el;
  }

  function toggleFullscreen(el) {
    if (document.fullscreenElement) document.exitFullscreen();
    else el.requestFullscreen?.().catch(() => {});
  }

  // ---- layout: focus one tile, drag tiles around ----
  //
  // Clicking a tile focuses it: it takes most of the call view and everyone
  // else moves to a strip beside it. Dragging a tile moves it; in focus mode,
  // dropping a strip tile on the big one (or the big one on a strip tile)
  // swaps which one is focused. Both only change what you see.

  const layout = { focus: null, order: null }; // order: tile keys, once you've dragged

  function setFocus(key) {
    if (layout.focus === key) return;
    layout.focus = key;
    render();
    if (key) tiles.get(key)?.focus({ preventScroll: true });
  }

  function toggleFocus(key) {
    setFocus(layout.focus === key ? null : key);
  }

  // The tiles we want, in the order you dragged them into. Tiles you haven't
  // placed yet (someone joined, a share started) keep their default spot.
  function arrange(want) {
    if (!layout.order) return want;
    const pos = new Map(layout.order.map((k, i) => [k, i]));
    const out = want.filter((w) => pos.has(w.key)).sort((a, b) => pos.get(a.key) - pos.get(b.key));
    want.forEach((w, i) => {
      if (!pos.has(w.key)) out.splice(Math.min(i, out.length), 0, w);
    });
    return out;
  }

  function moveTile(key, target) {
    const keys = arrange(wantedTiles()).map((w) => w.key);
    const from = keys.indexOf(key);
    const to = keys.indexOf(target);
    if (from < 0 || to < 0 || from === to) return;
    keys.splice(from, 1);
    keys.splice(to, 0, key);
    layout.order = keys;
    // Slide the other tiles into their new places instead of jumping.
    const before = new Map();
    for (const [k, el] of tiles) if (k !== key) before.set(el, el.getBoundingClientRect());
    render();
    for (const [el, r] of before) {
      const n = el.getBoundingClientRect();
      const dx = r.left - n.left;
      const dy = r.top - n.top;
      if (!dx && !dy) continue;
      el.animate([{ transform: `translate(${dx}px, ${dy}px)` }, { transform: "none" }], {
        duration: 180,
        easing: "cubic-bezier(0.2, 0, 0, 1)",
      });
    }
  }

  // A picture of the tile that follows the pointer while the real one waits
  // in the layout. Video can't be cloned, so draw its current frame.
  function dragGhost(el) {
    const r = el.getBoundingClientRect();
    const ghost = el.cloneNode(true);
    ghost.classList.remove("speaking", "focus");
    ghost.classList.add("drag-ghost");
    ghost.removeAttribute("tabindex");
    ghost.querySelector(".tile-actions")?.remove();
    const src = el.querySelectorAll("video, canvas");
    ghost.querySelectorAll("video, canvas").forEach((node, i) => {
      const from = src[i];
      const c = document.createElement("canvas");
      c.width = from.videoWidth || from.width || 1;
      c.height = from.videoHeight || from.height || 1;
      try {
        c.getContext("2d").drawImage(from, 0, 0, c.width, c.height);
      } catch {
        // nothing to draw yet
      }
      if (from.classList.contains("mirror")) c.style.transform = "scaleX(-1)";
      node.replaceWith(c);
    });
    Object.assign(ghost.style, { left: `${r.left}px`, top: `${r.top}px`, width: `${r.width}px`, height: `${r.height}px` });
    document.body.append(ghost);
    return ghost;
  }

  let drag = null;

  function onTileDown(e) {
    if (e.button !== 0 || drag) return;
    if (e.target.closest(".tile-actions, .tile-paused, button, input")) return;
    const el = e.currentTarget;
    drag = { el, key: el.dataset.key, x: e.clientX, y: e.clientY, moved: false, ghost: null, drop: null };
    el.setPointerCapture(e.pointerId);
    el.addEventListener("pointermove", onTileMove);
    el.addEventListener("pointerup", onTileUp);
    el.addEventListener("lostpointercapture", onTileUp);
  }

  function setDropTarget(el) {
    if (drag.drop === el) return;
    drag.drop?.classList.remove("drop-target");
    drag.drop = el;
    el?.classList.add("drop-target");
  }

  function onTileMove(e) {
    if (!drag) return;
    const dx = e.clientX - drag.x;
    const dy = e.clientY - drag.y;
    if (!drag.moved) {
      if (Math.hypot(dx, dy) < 6) return;
      drag.moved = true;
      drag.ghost = dragGhost(drag.el);
      drag.el.classList.add("drag-source");
      $("tiles").classList.add("dragging");
    }
    drag.ghost.style.transform = `translate(${dx}px, ${dy}px) scale(1.03)`;

    const over = document.elementFromPoint(e.clientX, e.clientY)?.closest("#tiles .tile");
    if (!over || over === drag.el || over.getAnimations().length) {
      if (!over || over !== drag.drop) setDropTarget(null);
      return;
    }
    // Between the focused tile and the strip: swap focus when dropped.
    const focus = layout.focus;
    if (focus && (over.dataset.key === focus || drag.key === focus)) {
      setDropTarget(over);
      return;
    }
    setDropTarget(null);
    moveTile(drag.key, over.dataset.key);
  }

  function onTileUp(e) {
    if (!drag || (e.type === "pointerup" && e.button !== 0)) return;
    const d = drag;
    drag = null;
    d.el.removeEventListener("pointermove", onTileMove);
    d.el.removeEventListener("pointerup", onTileUp);
    d.el.removeEventListener("lostpointercapture", onTileUp);
    if (!d.moved) {
      if (e.type === "pointerup") toggleFocus(d.key);
      return;
    }
    $("tiles").classList.remove("dragging");
    d.drop?.classList.remove("drop-target");
    if (d.drop && e.type === "pointerup") {
      setFocus(d.key === layout.focus ? d.drop.dataset.key : d.key);
    }
    d.el.classList.remove("drag-source");
    // Settle the picture into the tile's place, then drop it.
    const from = d.ghost.getBoundingClientRect();
    const to = d.el.getBoundingClientRect();
    d.ghost
      .animate(
        [
          { transform: d.ghost.style.transform, opacity: 1 },
          {
            transform: `translate(${to.left - parseFloat(d.ghost.style.left)}px, ${to.top - parseFloat(d.ghost.style.top)}px) scale(${to.width / (from.width / 1.03)}, ${to.height / (from.height / 1.03)})`,
            opacity: 0,
          },
        ],
        { duration: 160, easing: "cubic-bezier(0.2, 0, 0, 1)" },
      )
      .finished.finally(() => d.ghost.remove());
  }

  document.addEventListener("keydown", (e) => {
    if (e.key !== "Escape" || !layout.focus || $("call").hidden) return;
    if (document.querySelector("dialog[open]") || e.target.closest?.("input, textarea")) return;
    setFocus(null);
  });

  function setWatch(peer, track, on) {
    const p = st.peers.get(peer);
    if (!p) return;
    if (on) p.unwatched.delete(track);
    else p.unwatched.add(track);
    if (!on) closeDecoder(`${peer}:${track}`);
    call("watch", { peerId: peer, track, on }).catch(() => {});
    render();
  }

  // ---- per-person volume, only for us ----

  // kind: "voice" for the person, "screen" for the sound of their screenshare.
  const volKey = (id, kind = "voice") => (kind === "screen" ? `beacon.svol.${id}` : `beacon.vol.${id}`);

  function peerVolume(id, kind = "voice") {
    try {
      const v = JSON.parse(localStorage.getItem(volKey(id, kind)));
      if (v && typeof v.volume === "number") return { volume: v.volume, muted: !!v.muted };
    } catch {
      // unset or damaged: defaults
    }
    return { volume: 1, muted: false };
  }

  function applyPeerVolume(id, kind = "voice") {
    const v = peerVolume(id, kind);
    const cmd = kind === "screen" ? "set_screen_volume" : "set_peer_volume";
    call(cmd, { peerId: id, volume: v.muted ? 0 : v.volume }).catch(() => {});
  }

  function setPeerVolume(id, change, kind = "voice") {
    const v = { ...peerVolume(id, kind), ...change };
    if (v.volume === 1 && !v.muted) localStorage.removeItem(volKey(id, kind));
    else localStorage.setItem(volKey(id, kind), JSON.stringify(v));
    applyPeerVolume(id, kind);
    render();
  }

  const GRADE_TEXT = { good: "Good connection", fair: "Fair connection", poor: "Poor connection" };

  function kbps(n) {
    return n >= 1000 ? `${(n / 1000).toFixed(1)} Mbps` : `${n} kbps`;
  }

  // One line per fact, for the tooltip and the stats overlay.
  function qualityLines(p) {
    const q = p.quality;
    const how = p.relayed ? "Through a relay" : "Direct";
    if (!q) return [`${how} · ${p.rtt} ms`];
    const lines = [
      `${how} · ${q.rtt_ms} ms round trip`,
      `Down ${kbps(q.recv_kbps)} · Up ${kbps(q.send_kbps)}`,
      `Packet loss ${q.packet_loss}% · Voice loss in ${q.voice_loss_in}%, out ${q.voice_loss_out}%`,
    ];
    const video = [];
    if (p.state.camera) video.push(`Camera ${q.camera_fps} fps`);
    if (p.state.screen) video.push(`Screen ${q.screen_fps} fps`);
    if (q.frames_lost) video.push(`${q.frames_lost} frames lost`);
    if (video.length) lines.push(video.join(" · "));
    return lines;
  }

  // Three bars, colored by how good the link is, plus Direct or Relay.
  // Clicking them shows or hides the details on every tile.
  function linkBadge(p) {
    const grade = p.quality?.grade ?? (p.rtt > 300 ? "poor" : p.rtt > 150 ? "fair" : "good");
    const b = document.createElement("button");
    b.type = "button";
    b.className = `link-q ${grade}` + (p.relayed ? " relayed" : "");
    const bars = document.createElement("span");
    bars.className = "bars";
    for (let i = 0; i < 3; i++) bars.append(document.createElement("i"));
    b.append(bars, p.relayed ? "Relay" : "Direct");
    const relayNote = p.relayed
      ? "\nConnected through a relay server, so video is kept at lower quality. " +
        "It improves on its own if a direct connection is found."
      : "";
    b.title = `${GRADE_TEXT[grade]}\n${qualityLines(p).join("\n")}${relayNote}\n\nClick to ${st.showStats ? "hide" : "show"} call stats`;
    b.setAttribute("aria-label", `${GRADE_TEXT[grade]}, ${p.relayed ? "relayed" : "direct"}. Show or hide call stats`);
    b.setAttribute("aria-pressed", String(st.showStats));
    b.addEventListener("click", (e) => {
      e.stopPropagation();
      st.showStats = !st.showStats;
      localStorage.setItem("beacon.callStats", st.showStats ? "1" : "0");
      renderTiles();
    });
    return b;
  }

  function fillLabel(el, { name, muted, localMuted, peer }) {
    // Tiles re-render on every speaking change: rebuild only when something
    // shown changed, so the badge's tooltip stays up while hovered.
    const key = JSON.stringify([name, muted, localMuted, st.showStats, peer && [peer.relayed, peer.rtt, peer.quality, peer.state]]);
    if (el.dataset.label === key) return;
    el.dataset.label = key;
    const label = el.querySelector(".tile-label");
    label.replaceChildren();
    if (muted) label.append(icon("mic-off", "muted"));
    if (localMuted) {
      const i = icon("volume-off", "local-muted");
      label.append(i);
    }
    label.append(name);
    if (peer) label.append(linkBadge(peer));
    let stats = el.querySelector(".tile-stats");
    if (peer && st.showStats) {
      if (!stats) {
        stats = document.createElement("div");
        stats.className = "tile-stats";
        el.append(stats);
      }
      stats.replaceChildren(...qualityLines(peer).map((t) => Object.assign(document.createElement("div"), { textContent: t })));
    } else stats?.remove();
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
      if (p.state.screen) out.push({ key: `${id}:screen`, id, name: `${p.name}'s screen`, screen: true, peer: p });
      people.push({ key: `${id}:person`, id, name: p.name, peer: p });
    }
    out.push({ key: `${me.id}:person`, id: me.id, name: "You", mine: true });
    return out.concat(people);
  }

  let shownShape = ""; // who is shown how, to notice when tiles change size
  let strip = null; // the column of other tiles while one is focused

  function renderTiles() {
    const box = $("tiles");
    const want = arrange(wantedTiles());
    const keys = new Set(want.map((w) => w.key));
    for (const [key, el] of tiles) {
      if (!keys.has(key)) {
        el.remove();
        tiles.delete(key);
      }
    }
    if (layout.focus && !keys.has(layout.focus)) layout.focus = null;
    const focus = layout.focus;
    box.classList.toggle("focused", !!focus);
    if (focus && !strip) {
      strip = document.createElement("div");
      strip.className = "tile-strip";
    }
    let inBox = focus ? 1 : 0;
    let inStrip = 0;
    want.forEach((w) => {
      let el = tiles.get(w.key);
      if (!el) {
        el = makeTile(w.key, w);
        tiles.set(w.key, el);
      }
      el.classList.toggle("focus", w.key === focus);
      if (w.key === focus) {
        if (box.firstElementChild !== el) box.prepend(el);
      } else if (focus) {
        if (strip.children[inStrip] !== el) strip.insertBefore(el, strip.children[inStrip] ?? null);
        inStrip++;
      } else {
        if (box.children[inBox] !== el) box.insertBefore(el, box.children[inBox] ?? null);
        inBox++;
      }

      const track = w.screen ? "screen" : "camera";
      if (w.mine) {
        const t = local[track];
        const v = el.querySelector("video");
        if (t && v.srcObject !== t.stream) v.srcObject = t.stream;
        if (!t) v.srcObject = null;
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
    });
    const shape = `${focus}|${[...tiles.keys()].join()}|${want.map((w) => (w.peer ? w.peer.state[w.screen ? "screen" : "camera"]?.height : "")).join()}`;
    if (shape !== shownShape) {
      shownShape = shape;
      sizesChanged();
    }
    if (focus) {
      if (box.children[1] !== strip) box.insertBefore(strip, box.children[1] ?? null);
      strip.hidden = inStrip === 0;
    } else strip?.remove();
  }

  // ---- telling friends how large we show them ----
  //
  // Their app sends a small picture for a small tile, and none while we can't
  // see it (Beacon is minimized, or shows text chat or another server).

  const askedSize = new Map(); // "peer:track" -> pixels
  let minimized = false;

  // The height their picture fills on this screen, in device pixels.
  function shownHeight(peer, track, info) {
    const visible = !document.hidden && !minimized && st.server === state.current;
    const el = visible && tiles.get(`${peer}:${track === "screen" ? "screen" : "person"}`);
    const box = el && el.getBoundingClientRect();
    if (!box || box.width < 1 || box.height < 1) return 0;
    if (document.fullscreenElement && !document.fullscreenElement.contains(el)) return 0;
    const height = Math.min(box.height, (box.width * info.height) / info.width);
    return Math.min(65535, Math.max(1, Math.round(height * devicePixelRatio)));
  }

  function reportSizes() {
    if (!st.server) return askedSize.clear();
    for (const [peer, p] of st.peers) {
      for (const track of TRACKS) {
        const key = `${peer}:${track}`;
        const info = p.state[track];
        if (!info?.height || !info.width) continue;
        const height = shownHeight(peer, track, info);
        const was = askedSize.get(key);
        // Only changes that matter.
        if (was !== undefined && (was === 0) === (height === 0) && Math.abs(height - was) <= was * 0.1) continue;
        askedSize.set(key, height);
        invoke("set_video_size", { peerId: peer, track, height }).catch(() => askedSize.delete(key));
      }
    }
  }

  // Soon after things change. Hiding waits longer, so a quick look at the chat
  // doesn't stop the video.
  let sizeTimer = null;
  function sizesChanged() {
    clearTimeout(sizeTimer);
    const seen = !document.hidden && !minimized && !$("call").hidden && $("call").offsetParent !== null;
    sizeTimer = setTimeout(reportSizes, seen ? 150 : 3000);
  }

  new ResizeObserver(sizesChanged).observe($("tiles"));
  document.addEventListener("visibilitychange", sizesChanged);
  document.addEventListener("fullscreenchange", sizesChanged);
  // The webview doesn't count as hidden when the window is minimized.
  window.__TAURI__.event.listen("tauri://resize", async () => {
    minimized = await window.__TAURI__.window.getCurrentWindow().isMinimized().catch(() => false);
    sizesChanged();
  });

  // ---- lobby, controls, sidebar bar ----

  function renderLobby() {
    const server = state.current;
    const peers = st.presence.get(server) ?? [];
    const count = peers.length;
    $("lobby-title").textContent =
      count === 0 ? "No one's in the call" : count === 1 ? "1 person in the call" : `${count} people in the call`;
    const elsewhere = st.server && st.server !== server ? state.servers.find((s) => s.id === st.server) : null;
    $("lobby-sub").textContent = elsewhere
      ? `Joining leaves your call in ${elsewhere.name}.`
      : count === 0
        ? "Start it, and friends can hop in when they're ready."
        : "Talk, turn on your camera or share your screen.";
    $("join-call").disabled = st.joining;
    $("join-call").textContent = count === 0 ? "Start call" : "Join call";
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
    for (const el of document.querySelectorAll("#server-list .server")) {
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
    pushOverlay();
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
    st.local = info.state;
    askedSize.clear();
    sizesChanged();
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
    for (const key of [...decoders.keys()]) closeDecoder(key);
    for (const el of tiles.values()) el.remove();
    tiles.clear();
    layout.focus = null;
    layout.order = null;
    const was = st.server;
    st.server = null;
    st.peers.clear();
    askedSize.clear();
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
    if (kind === "screen") return openShareDialog();
    try {
      await startTrack(kind);
    } catch (e) {
      if (e?.name === "NotAllowedError" || e?.name === "AbortError") return; // picker cancelled
      showError(e?.message || String(e));
    }
  }

  // ---- screen share quality ----

  const mbps = (bps) => `${(bps / 1e6).toFixed(bps % 1e6 ? 1 : 0)} Mbps`;

  function updateShareNote() {
    const preset = SHARE_PRESETS[$("share-quality").value] || SHARE_PRESETS[DEFAULT_SHARE];
    const choice = $("share-bitrate").value;
    const bps = choice === "auto" ? preset.bps : Number(choice);
    const watchers = st.peers.size;
    let note = `Up to ${mbps(bps)} of upload per friend watching. Peer-to-peer means each watcher gets their own copy`;
    note += watchers > 1 ? `, so ${watchers} watching can use up to ${mbps(bps * watchers)}.` : ".";
    note += " Beacon lowers it for anyone whose connection can't keep up, and sends nothing to people who aren't watching.";
    if (choice !== "auto" && bps > preset.bps * 1.5) {
      note += ` That's well above the ${mbps(preset.bps)} this quality needs, so most of it buys little.`;
    } else if (choice !== "auto" && bps < preset.bps * 0.5) {
      note += ` That's tight for this quality: expect blur in fast motion.`;
    }
    $("share-note").textContent = note;
  }

  let screenAudioSupported = false;
  invoke("screen_audio_supported")
    .then((ok) => {
      screenAudioSupported = !!ok;
    })
    .catch(() => {});

  function openShareDialog() {
    $("share-audio-row").hidden = !screenAudioSupported;
    $("share-audio").checked = localStorage.getItem("beacon.share.audio") !== "0";
    const choice = shareChoice();
    $("share-quality").value = choice.quality;
    $("share-bitrate").value = choice.bitrate;
    if ($("share-bitrate").value !== choice.bitrate) $("share-bitrate").value = "auto";
    updateShareNote();
    $("share-dialog").showModal();
  }

  $("share-quality").addEventListener("change", updateShareNote);
  $("share-bitrate").addEventListener("change", updateShareNote);
  $("share-form").addEventListener("submit", (e) => {
    e.preventDefault();
    localStorage.setItem("beacon.share.quality", $("share-quality").value);
    localStorage.setItem("beacon.share.bitrate", $("share-bitrate").value);
    localStorage.setItem("beacon.share.audio", $("share-audio").checked ? "1" : "0");
    const withAudio = screenAudioSupported && $("share-audio").checked;
    $("share-dialog").close();
    // Still inside the click, so the screen picker is allowed to open.
    startTrack("screen")
      .then(() => {
        if (!withAudio || !local.screen) return;
        call("set_screen_audio", { on: true }).catch((err) => {
          uiLog("warn", `screen audio: ${err}`);
          showError(`Sharing your screen without sound: ${err}`);
        });
      })
      .catch((err) => {
        if (err?.name === "NotAllowedError" || err?.name === "AbortError") return; // picker cancelled
        showError(err?.message || String(err));
      });
  });

  $("join-call").addEventListener("click", safe(join));
  $("lobby-settings").addEventListener("click", () => $("me").click());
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
      if (name === "settings") $("me").click();
    }),
  );

  // ---- settings: devices ----

  function fillSelect(select, devices, chosen, defaultLabel) {
    select.replaceChildren();
    const def = document.createElement("option");
    def.value = "";
    def.textContent = defaultLabel;
    select.append(def);
    for (const d of devices) {
      const o = document.createElement("option");
      o.value = d.id;
      o.textContent = d.name;
      select.append(o);
    }
    select.value = devices.some((d) => d.id === chosen) ? chosen : "";
  }

  async function loadDeviceSettings() {
    try {
      const a = await invoke("audio_devices");
      const named = (list) => {
        const def = list.find((d) => d.is_default);
        return def ? `System default (${def.name})` : "System default";
      };
      fillSelect($("mic-select"), a.inputs, a.input, named(a.inputs));
      fillSelect($("speaker-select"), a.outputs, a.output, named(a.outputs));
    } catch (e) {
      fillSelect($("mic-select"), [], "", "System default");
      fillSelect($("speaker-select"), [], "", "System default");
    }
    let cams = [];
    try {
      cams = (await navigator.mediaDevices.enumerateDevices())
        .filter((d) => d.kind === "videoinput" && d.deviceId)
        .map((d, i) => ({ id: d.deviceId, name: d.label || `Camera ${i + 1}` }));
    } catch {
      // no camera access
    }
    fillSelect($("camera-select"), cams, localStorage.getItem("beacon.camera") ?? "", "System default");
  }

  async function applyAudioDevices() {
    const input = localStorage.getItem("beacon.mic") || null;
    const output = localStorage.getItem("beacon.speaker") || null;
    const status = await call("set_audio_devices", { input, output });
    if (status?.audio_error) showError(`Audio problem: ${status.audio_error}`);
  }

  for (const [id, key] of [
    ["mic-select", "beacon.mic"],
    ["speaker-select", "beacon.speaker"],
  ]) {
    $(id).addEventListener(
      "change",
      safe(async () => {
        if ($(id).value) localStorage.setItem(key, $(id).value);
        else localStorage.removeItem(key);
        await applyAudioDevices();
      }),
    );
  }
  // Reopens a camera that's on, with the settings as they are now. One at a
  // time, so quick changes can't leave two captures running.
  let cameraRestart = Promise.resolve();
  function restartCamera() {
    cameraRestart = cameraRestart
      .catch(() => {})
      .then(async () => {
        if (!local.camera) return;
        await stopTrack("camera");
        await toggleTrack("camera");
      });
    return cameraRestart;
  }

  $("camera-select").addEventListener(
    "change",
    safe(async () => {
      const v = $("camera-select").value;
      if (v) localStorage.setItem("beacon.camera", v);
      else localStorage.removeItem("beacon.camera");
      await restartCamera();
    }),
  );

  function updateCameraNote() {
    const { quality, bitrate } = cameraChoice();
    const preset = CAMERA_PRESETS[quality];
    const bps = bitrate === "auto" ? preset.bps : Number(bitrate);
    let note = `Up to ${mbps(bps)} of upload per friend watching. Beacon lowers it when a connection can't keep up.`;
    if (bps < preset.bps * 0.5) note += " That's tight for this quality: expect blur when you move.";
    note += " If your camera can't do this quality, it uses the closest it can.";
    $("camera-note").textContent = note;
  }

  for (const [id, part] of [
    ["camera-quality", "quality"],
    ["camera-bitrate", "bitrate"],
  ]) {
    const select = $(id);
    select.value = cameraChoice()[part];
    if (!select.value) select.value = "auto"; // a saved limit we no longer offer
    select.addEventListener(
      "change",
      safe(async () => {
        localStorage.setItem(`beacon.camera.${part}`, select.value);
        updateCameraNote();
        await restartCamera();
      }),
    );
  }
  updateCameraNote();

  const uploadLimit = $("upload-limit");
  uploadLimit.value = localStorage.getItem("beacon.video.upload") ?? "0";
  if (!uploadLimit.value) uploadLimit.value = "0";
  const applyUploadLimit = () => invoke("set_upload_limit", { bps: Number(uploadLimit.value) }).catch(() => {});
  uploadLimit.addEventListener("change", () => {
    localStorage.setItem("beacon.video.upload", uploadLimit.value);
    applyUploadLimit();
  });

  $("me").addEventListener("click", () => loadDeviceSettings());

  const nsInput = $("ns-input");
  nsInput.checked = localStorage.getItem("beacon.ns") !== "0";
  nsInput.addEventListener("change", () => {
    localStorage.setItem("beacon.ns", nsInput.checked ? "1" : "0");
    call("set_noise_suppression", { on: nsInput.checked }).catch(() => {});
  });

  const aecInput = $("aec-input");
  aecInput.checked = localStorage.getItem("beacon.aec") !== "0";
  aecInput.addEventListener("change", () => {
    localStorage.setItem("beacon.aec", aecInput.checked ? "1" : "0");
    call("set_echo_cancellation", { on: aecInput.checked }).catch(() => {});
  });

  // ---- in-game overlay ----
  //
  // A transparent, click-through, always-on-top window (made in Rust) that
  // lists who's in the call and lights up whoever is talking. We send it the
  // call's state whenever that changes.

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
    for (const el of document.querySelectorAll(".channel-person[data-person]")) {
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

  // ---- push-to-talk and key clicks ----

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
    for (const r of document.querySelectorAll('input[name="input-mode"]')) r.checked = (r.value === "ptt") === ptt.enabled;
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

  for (const r of document.querySelectorAll('input[name="input-mode"]')) {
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
    for (const t of TRACKS) askedSize.delete(`${payload.peer_id}:${t}`);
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
  listen("call:keyframe", ({ payload }) => {
    const t = local[payload.track];
    const e = payload.rendition === "low" ? t?.low : t;
    if (e) e.forceKey = true;
  });
  listen("call:bitrate", ({ payload }) => setBitrate(payload.track, payload.rendition, payload.bps));
  listen("call:speaking", ({ payload }) => {
    st.speaking = { me: payload.me, peers: new Set(payload.peers) };
    if (st.server === state.current) renderTiles();
    renderSidebarSpeaking();
    pushOverlay();
  });
  listen("call:ended", () => leave());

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

  const media = new Channel();
  media.onmessage = onVideo;
  invoke("call_media", { channel: media });

  (async () => {
    // Saved device choices and noise suppression, before any call starts.
    await applyAudioDevices().catch(() => {});
    if (!nsInput.checked) await call("set_noise_suppression", { on: false }).catch(() => {});
    if (!aecInput.checked) await call("set_echo_cancellation", { on: false }).catch(() => {});
    await call("set_push_to_talk", { config: ptt }).catch(() => {});
    await applyUploadLimit();
    if (overlay.on) applyOverlay();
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
    isSpeaking,
    serverId: () => st.server,
  };
})();
