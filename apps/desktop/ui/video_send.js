// Sending our own video: camera and screen share, captured and encoded here
// with WebCodecs, preferring the GPU's H.264 encoder. Rust carries the
// encoded frames to whoever watches and tells us when to send a keyframe and
// at what bitrate.
//
// Each local track: capture -> (frame rate cap, pause when nobody watches,
// drop before encoding if the encoder or the hand-off lags) -> VideoEncoder
// -> Outbox, which hands frames to Rust in order.
//
// Loaded after main.js, whose helpers (call, invoke, listen, showError) it
// uses, log.js, video_outbox.js and video_codecs.js, and before call.js,
// which shows the tracks and connects it to the call.

const VideoSend = (() => {
  const TRACK_ID = { camera: 0, screen: 1 };
  // Track, flags, temporal layer, timestamp (µs, u64 little endian); Rust's
  // call/outgoing.rs reads it.
  const FRAME_HEADER = 11;
  // Frames encoded but not yet with Rust beyond which new ones are dropped
  // before encoding, so a stalled hand-off can't build a growing delay.
  const MAX_BACKLOG = 8;
  const STATS_EVERY_MS = 10_000;
  const supported = typeof VideoEncoder !== "undefined" && typeof VideoDecoder !== "undefined";

  // Set by call.js: whether we're in a call, and what to do with the media
  // state Rust returns after a track starts or stops (none if we just left).
  /** @type {{ inCall: () => boolean, onState: (state: any) => void }} */
  let hooks = { inCall: () => false, onState: () => {} };

  const local = { camera: null, screen: null };
  // Codec families everyone else in the call decodes; null while alone.
  let allowed = null;
  // What every version decodes, and what a track falls back to.
  const H264_FAMILIES = ["avc1", "vp8"];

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

  // The small version of a track, made beside the full one when some friend
  // shows it in a small tile or has a weak link (Rust decides who gets which),
  // so neither slows down or costs upload for everybody. None for text, which
  // is unreadable small, or for video that is small already.
  //
  // It keeps the track's frame rate: a small tile is smaller, not choppier.
  // The bitrates are for 30 fps; 60 takes more bits, though far from twice
  // as many, since frames that close together are much alike.
  const LOW_RENDITION = {
    camera: { width: 640, height: 360, bps: 400_000 },
    screen: { width: 960, height: 540, bps: 900_000 },
  };
  const LOW_BASE_FPS = 30;
  const LOW_FAST_BITRATE = 1.5;

  function lowSize(t) {
    const low = LOW_RENDITION[t.kind];
    const share = VideoCodecs.bitrateShare(t.config.codec);
    const bps = Math.round(low.bps * share * (t.fps > LOW_BASE_FPS ? LOW_FAST_BITRATE : 1));
    if (!t.scalable || t.height < low.height * 1.3 || t.maxBitrate < bps * 1.5) return null;
    const [w, h] = fit(t.width, t.height, low.width, low.height);
    return { w, h, fps: t.fps, bps };
  }

  // A track's ceiling with the codec it uses now. Auto ceilings are tuned
  // for H.264 and shrink for codecs that need fewer bits; a limit the
  // person set is kept as it is.
  function ceiling(t, codec) {
    return t.autoBitrate ? Math.round(t.h264Bitrate * VideoCodecs.bitrateShare(codec)) : t.h264Bitrate;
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
    if (!supported) throw new Error("Video isn't supported in this webview.");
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
    const h264Bitrate = autoBitrate(preset, choice.bitrate, width, height);
    const hint = camera ? undefined : preset.hint;
    let config;
    try {
      if (hooks.inCall()) allowed = await invoke("common_decoders").catch(() => allowed);
      config = await pickConfig({ width, height, fps, maxBitrate: h264Bitrate, hint });
    } catch (e) {
      stream.getTracks().forEach((t) => t.stop());
      throw e;
    }
    config.framerate = fps;
    const autoBitrateOn = choice.bitrate === "auto";
    const maxBitrate = ceiling({ autoBitrate: autoBitrateOn, h264Bitrate }, config.codec);
    config.bitrate = maxBitrate;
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
      // The ceiling as H.264 would need it, and whether it is ours to tune
      // (see ceiling).
      h264Bitrate,
      autoBitrate: autoBitrateOn,
      hint,
      switching: false,
      h264Only: false,
      // Text stays at full size (blurry text is worse than a low frame
      // rate); everything else may step down on a weak link.
      scalable: camera || preset.hint !== "detail",
      scale: 1,
      paused: true, // until Rust says someone is watching
      forceKey: true,
      bitrate: 0,
      nextTs: -Infinity,
      encoded: 0,
      low: null,
      outbox: new Outbox(kind),
      stats: newStats(),
      stopped: false,
      encoder: null,
      failures: [], // when the encoder failed, for recovering
    };
    startEncoder(t, config);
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
    hooks.onState(state);
    await offerLow(t);
    pump(t);
  }

  // A failed encoder (a GPU driver hiccup, or a reconfigure it didn't
  // like) is started again with the same settings, then in software, before
  // the track is given up: ending a share over one bad moment was worse.
  // Friends' decoders know the codec already, and a keyframe restarts them.
  const MAX_RECOVERIES = 3;
  const RECOVERY_WINDOW_MS = 60_000;

  function startEncoder(t, config) {
    t.encoder = new VideoEncoder({
      output: (chunk, meta) => sendChunk(t, chunk, meta),
      error: (e) => recoverEncoder(t, e),
    });
    t.encoder.configure(config);
    t.config = config;
    t.forceKey = true;
  }

  function recoverEncoder(t, e) {
    if (t.stopped) return;
    const message = e?.message || e;
    const now = performance.now();
    t.failures = t.failures.filter((at) => now - at < RECOVERY_WINDOW_MS);
    t.failures.push(now);
    if (t.failures.length > MAX_RECOVERIES) {
      console.error(`${t.kind} encoder`, e);
      uiLog("error", `${t.kind} encoder stopped: ${message}`);
      showError(`Video encoder stopped: ${message}`);
      stopTrack(t.kind);
      return;
    }
    const software = t.failures.length > 1;
    if (software && !H264_FAMILIES.includes(VideoCodecs.family(t.config.codec))) {
      // No software AV1 or H.265 encoder is worth the CPU: use H.264.
      uiLog("warn", `${t.kind} ${t.config.codec} encoder failed (${message}); moving to H.264`);
      t.h264Only = true;
      switchCodec(t);
      return;
    }
    uiLog("warn", `${t.kind} encoder failed (${message}); starting it again${software ? " in software" : ""}`);
    try {
      startEncoder(t, software ? { ...t.config, hardwareAcceleration: "prefer-software" } : t.config);
    } catch (err) {
      recoverEncoder(t, err);
    }
  }

  // Temporal layers let a weak link get half the frames instead of a
  // stalled stream, at no cost to the others.
  // `h264Only`: the GPU's AV1 or H.265 encoder failed on this track.
  /** @param {{ width: number, height: number, fps: number, maxBitrate: number, hint?: string, h264Only?: boolean }} opts */
  function pickConfig({ width, height, fps, maxBitrate, hint, h264Only }) {
    const families = h264Only ? H264_FAMILIES.filter((f) => VideoCodecs.allows(allowed, f)) : allowed;
    return VideoCodecs.pickEncoderConfig({
      width,
      height,
      framerate: fps,
      bitrate: maxBitrate,
      layers: fps > 30,
      contentHint: hint,
      allowed: families,
    });
  }

  // Someone joined, left or said what they decode. A track whose codec a
  // friend can't decode moves to one they all can; one that could do better
  // keeps going (it would cost everyone a restart, for a while).
  function setAllowed(families) {
    allowed = families ?? null;
    for (const t of Object.values(local)) {
      if (t && !VideoCodecs.allows(allowed, t.config.codec)) switchCodec(t);
    }
  }

  // Starts a track's encoders over with a codec everyone decodes, at the
  // size and bitrate it has now, and tells friends: their decoders start
  // over with it from the keyframe that follows.
  async function switchCodec(t) {
    if (t.switching) return;
    t.switching = true;
    try {
      const picked = await pickConfig(t);
      if (t.stopped) return;
      uiLog("info", `${t.kind} encoder: ${t.config.codec} -> ${picked.codec}, which everyone in the call decodes`);
      const { width, height } = t.config;
      // Keep the bitrate where the link put it, in the new codec's terms.
      const maxBitrate = ceiling(t, picked.codec);
      const bitrate = Math.round((t.config.bitrate * maxBitrate) / t.maxBitrate);
      t.maxBitrate = maxBitrate;
      for (const e of [t.encoder, t.low?.encoder]) if (e && e.state !== "closed") e.close();
      t.low = null;
      startEncoder(t, { ...picked, framerate: t.fps, bitrate, width, height });
      await startLow(t);
      const state = await call("start_video", {
        track: t.kind,
        codec: picked.codec,
        width: t.width,
        height: t.height,
        maxBitrate: t.maxBitrate,
      });
      hooks.onState(state);
      await offerLow(t);
    } catch (e) {
      uiLog("warn", `${t.kind} encoder can't switch codec: ${e?.message || e}`);
    } finally {
      t.switching = false;
    }
    // What everyone decodes changed again meanwhile.
    if (!t.stopped && !VideoCodecs.allows(allowed, t.config.codec)) switchCodec(t);
  }

  // Sets up the encoder for a track's small version. Going without is fine.
  async function startLow(t) {
    const size = lowSize(t);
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
        nextTs: -Infinity,
        encoded: 0,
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
    if (t.stopped || !hooks.inCall()) return Promise.resolve();
    const { height, maxBitrate } = t.low ?? { height: 0, maxBitrate: 0 };
    return invoke("set_low_rendition", { track: t.kind, height, maxBitrate }).catch(() => {});
  }

  // Whether a captured frame fits an encoder's frame rate. Frames are taken
  // on a steady beat of one per interval, each allowed to come up to half an
  // interval off it: capture timing wobbles, and a strict minimum gap since
  // the last frame threw good frames away (a 60 fps capture sent as 50, a
  // late frame costing the next one too). A faster capture is still thinned
  // to the rate on average, and after a pause the beat starts over.
  function takesFrame(e, ts) {
    const interval = 1e6 / e.fps; // µs
    if (ts < e.nextTs - interval / 2) return false;
    e.nextTs = Math.max(e.nextTs, ts - interval / 2) + interval;
    return true;
  }

  async function pump(t) {
    const encodeWith = (e, frame) => {
      if (e.paused || t.stopped || e.encoder.state !== "configured") return;
      // Dropping before the encoder keeps the stream decodable.
      if (!takesFrame(e, frame.timestamp)) return void t.stats.rateCap++;
      if (e.encoder.encodeQueueSize > 1) return void t.stats.encoderBusy++;
      if (t.outbox.backlog > MAX_BACKLOG) return void t.stats.handOffBusy++;
      e.encoded++;
      const keyFrame = e.forceKey;
      e.forceKey = false;
      e.encoder.encode(frame, { keyFrame });
    };
    const encode = (frame) => {
      t.stats.captured++;
      encodeWith(t, frame);
      if (t.low) encodeWith(t.low, frame);
      frame.close();
      logStats(t);
    };
    if (typeof MediaStreamTrackProcessor !== "undefined") {
      const reader = new MediaStreamTrackProcessor({ track: t.track }).readable.getReader();
      t.reader = reader;
      while (!t.stopped) {
        const { value, done } = await reader.read().catch(() => ({ done: true, value: undefined }));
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
    const buf = new Uint8Array(FRAME_HEADER + chunk.byteLength);
    buf[0] = TRACK_ID[t.kind];
    buf[1] = (chunk.type === "key" ? 1 : 0) | (low ? 2 : 0);
    buf[2] = meta?.svc?.temporalLayerId ?? 0;
    new DataView(buf.buffer).setBigUint64(3, BigInt(Math.max(0, Math.round(chunk.timestamp))), true);
    chunk.copyTo(buf.subarray(FRAME_HEADER));
    t.outbox.push(buf);
  }

  function newStats() {
    return { since: performance.now(), captured: 0, rateCap: 0, encoderBusy: 0, handOffBusy: 0 };
  }

  // Every 10 s while a track runs, one line on what became of its captured
  // frames, so a stream that arrives at a lower frame rate than picked can be
  // traced to the capture, the encoder or the hand-off to Rust.
  function logStats(t) {
    const s = t.stats;
    const ms = performance.now() - s.since;
    if (ms < STATS_EVERY_MS) return;
    const fps = (n) => ((n * 1000) / ms).toFixed(1);
    const shown = (name, e) =>
      e.paused ? `${name} not watched` : `${name} ${e.config.width}x${e.config.height} at ${fps(e.encoded)} fps`;
    const handOff = t.outbox.takeStats();
    uiLog(
      "info",
      `${t.kind} sending (last ${Math.round(ms / 1000)} s): captured ${fps(s.captured)} fps, ` +
        `${shown("full", t)}${t.low ? `, ${shown("small", t.low)}` : ""}; ` +
        `skipped ${s.rateCap} over the frame rate, ${s.encoderBusy} with the encoder busy, ` +
        `${s.handOffBusy} with the hand-off behind; ${handOff.count} hand-offs, ${handOff.avgMs.toFixed(1)} ms each`,
    );
    t.stats = newStats();
    t.encoded = 0;
    if (t.low) t.low.encoded = 0;
  }

  async function stopTrack(kind) {
    const t = local[kind];
    if (!t) return;
    local[kind] = null;
    t.stopped = true;
    t.reader?.cancel().catch(() => {});
    t.stream.getTracks().forEach((x) => x.stop());
    for (const e of [t.encoder, t.low?.encoder]) if (e && e.state !== "closed") e.close();
    if (kind === "screen" && hooks.inCall()) call("set_screen_audio", { on: false }).catch(() => {});
    let state;
    if (hooks.inCall()) {
      try {
        state = await call("stop_video", { track: kind });
      } catch {
        // already left
      }
    }
    hooks.onState(state);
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

  // Takes in-call state from, and gives it back to, call.js.
  function connect(h) {
    hooks = h;
  }

  // Tell Rust what we decode, so friends pick a codec we can show, and
  // follow what everyone else decodes.
  if (supported) {
    VideoCodecs.decodable().then((families) => {
      uiLog("info", `video decoders: ${families.join(", ")}`);
      invoke("set_decoders", { families }).catch(() => {});
    });
    listen("call:decoders", ({ payload }) => setAllowed(payload));
    VideoCodecs.probeEncoders().catch(() => {});
  }

  // Rust asked for a keyframe of one rendition of a track.
  function forceKey(kind, rendition) {
    const t = local[kind];
    const e = rendition === "low" ? t?.low : t;
    if (e) e.forceKey = true;
  }

  return {
    local,
    SHARE_PRESETS,
    DEFAULT_SHARE,
    CAMERA_PRESETS,
    shareChoice,
    cameraChoice,
    connect,
    start: startTrack,
    stop: stopTrack,
    setBitrate,
    forceKey,
    // An auto ceiling as a new track will likely send it, for settings notes.
    autoCeiling: (bps) => Math.round((bps * VideoCodecs.likelyShare(allowed)) / 1e5) * 1e5,
  };
})();
