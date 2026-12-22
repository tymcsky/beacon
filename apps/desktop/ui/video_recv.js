// Friends' video: encoded frames pulled from Rust in batches, decoded here
// with WebCodecs and drawn on their tiles' canvases.
//
// Loaded after main.js, whose helpers (call) it uses, log.js and
// hevc-size.js, and before call.js, which creates it with what it needs to
// know about the call.

const VideoRecv = (() => {
  // peer id (32) | track | flags | timestamp (8, LE) | data; Rust's
  // call/incoming.rs writes it, each frame behind a length (u32, LE).
  const HEADER = 42;
  const LEN_PREFIX = 4;
  // Frames waiting in a decoder beyond which it counts as behind. Frames
  // come in batches, so a short burst over this is normal and clears in
  // milliseconds; only one that lasts means the decoder can't keep up, and
  // then a fresh keyframe beats showing old frames late. Resetting at the
  // first burst asked for a keyframe each time, and keyframes make bursts.
  const BEHIND_FRAMES = 8;
  const BEHIND_MS = 1000;
  // Far enough behind to start over at once.
  const HOPELESS_FRAMES = 90;
  // Decoder failures for a stream after which it is decoded in software:
  // some GPU decoders fail over and over on streams they claim to support.
  const SOFTWARE_AFTER = 2;
  // After a failed pull (not in a call any more, or a hiccup).
  const RETRY_MS = 500;

  // Splits a pulled batch into frames, each a view into it.
  function unpack(u8) {
    const view = new DataView(u8.buffer, u8.byteOffset, u8.byteLength);
    const frames = [];
    let at = 0;
    while (at + LEN_PREFIX <= u8.length) {
      const len = view.getUint32(at, true);
      at += LEN_PREFIX;
      if (at + len > u8.length) break;
      frames.push(u8.subarray(at, at + len));
      at += len;
    }
    return frames;
  }

  // Whether a decoder with `queued` frames waiting, behind since `since`
  // (null if it wasn't), should start over; and since when it is behind.
  function behind(queued, since, now) {
    if (queued >= HOPELESS_FRAMES) return { reset: true, since: null };
    if (queued <= BEHIND_FRAMES) return { reset: false, since: null };
    const start = since ?? now;
    return { reset: now - start > BEHIND_MS, since: start };
  }

  const toHex = (bytes) => Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");

  // hooks: codecOf(peer, track), the codec a peer said a track uses (none
  // yet: we can't decode it); inCall(); canvasFor(peer, track), where its
  // frames are drawn (none while it has no tile).
  function create(hooks) {
    const supported = typeof VideoEncoder !== "undefined" && typeof VideoDecoder !== "undefined";
    const decoders = new Map(); // "peer:track" -> { decoder, codec, config, size, needKey, behindSince }
    const failures = new Map(); // "peer:track" -> decoder failures
    let pulling = false;

    function decoderFor(peer, track) {
      const key = `${peer}:${track}`;
      const codec = hooks.codecOf(peer, track);
      if (!codec) return null;
      let d = decoders.get(key);
      if (d && d.codec !== codec) {
        close(key);
        d = null;
      }
      if (!d) {
        d = { codec, needKey: true, decoder: null };
        d.decoder = new VideoDecoder({
          output: (frame) => {
            const canvas = hooks.canvasFor(peer, track);
            if (canvas) {
              if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
                canvas.width = frame.displayWidth;
                canvas.height = frame.displayHeight;
                canvas.classList.toggle("upright", frame.displayHeight > frame.displayWidth);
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
            failures.set(key, (failures.get(key) ?? 0) + 1);
            uiLog("warn", `video decoder ${track} (${codec}) failed: ${e?.message || e}`);
            resetDecoder(peer, track);
          },
        });
        const software = (failures.get(key) ?? 0) >= SOFTWARE_AFTER;
        if (software) uiLog("info", `decoding ${track} from ${peer.slice(0, 10)} in software`);
        d.config = {
          codec,
          optimizeForLatency: true,
          hardwareAcceleration: software ? "prefer-software" : "no-preference",
        };
        configure(d, {});
        decoders.set(key, d);
      }
      return d;
    }

    function configure(d, size) {
      try {
        d.decoder.configure({ ...d.config, ...size });
      } catch (e) {
        uiLog("warn", `can't decode ${d.codec}: ${e?.message || e}`);
      }
    }

    // Tells an H.265 decoder the size of the keyframe it gets next, when
    // that is new to it (see hevc-size.js).
    function followSize(d, keyframe) {
      const size = d.codec.startsWith("hvc1") ? HevcSize.read(keyframe) : null;
      if (!size || (size.width === d.size?.width && size.height === d.size?.height)) return;
      d.size = size;
      configure(d, { codedWidth: size.width, codedHeight: size.height });
    }

    function close(key) {
      const d = decoders.get(key);
      if (!d) return;
      decoders.delete(key);
      if (d.decoder.state !== "closed") d.decoder.close();
    }

    function closeAll() {
      for (const key of [...decoders.keys()]) close(key);
    }

    const keyAsked = new Map(); // "peer:track" -> ms
    function askKeyframe(peer, track) {
      const k = `${peer}:${track}`;
      const now = performance.now();
      if (!hooks.inCall() || now - (keyAsked.get(k) ?? -Infinity) < 1000) return;
      keyAsked.set(k, now);
      call("request_keyframe", { peerId: peer, track }).catch(() => {});
    }

    function resetDecoder(peer, track) {
      close(`${peer}:${track}`);
      askKeyframe(peer, track);
    }

    function onVideo(u8) {
      if (u8.length < HEADER + 1) return;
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
      if (!key) {
        const late = behind(d.decoder.decodeQueueSize, d.behindSince, performance.now());
        d.behindSince = late.since;
        if (late.reset) {
          uiLog("info", `${track} decoder from ${peer.slice(0, 10)} fell behind; starting over`);
          resetDecoder(peer, track);
          return;
        }
      }
      d.needKey = false;
      if (key) followSize(d, u8.subarray(HEADER));
      try {
        d.decoder.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp: ts, data: u8.subarray(HEADER) }));
      } catch (e) {
        console.warn("decode", e);
        resetDecoder(peer, track);
      }
    }

    // Pulls friends' frames from Rust while we're in a call: each pull
    // returns all that came during the last, so a busy moment costs one
    // larger batch, not a backlog of calls.
    async function pull() {
      if (pulling || !supported) return;
      pulling = true;
      try {
        while (hooks.inCall()) {
          let batch;
          try {
            batch = new Uint8Array(await window.__TAURI__.core.invoke("video_pull"));
          } catch {
            await new Promise((r) => setTimeout(r, RETRY_MS));
            continue;
          }
          if (!hooks.inCall()) break;
          for (const frame of unpack(batch)) onVideo(frame);
        }
      } finally {
        pulling = false;
      }
    }

    return { pull, close, closeAll };
  }

  return { create, unpack, behind };
})();

if (typeof module !== "undefined") module.exports = VideoRecv;
