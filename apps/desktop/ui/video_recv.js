// Friends' video: encoded frames from Rust, decoded here with WebCodecs and
// drawn on their tiles' canvases.
//
// Loaded after main.js, whose helpers (call) it uses, and log.js, and
// before call.js, which creates it with what it needs to know about the
// call.

const VideoRecv = (() => {
  // peer id (32) | track | flags | timestamp (8, LE) | data; Rust's call.rs
  // writes it.
  const HEADER = 42;

  const toHex = (bytes) => Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");

  // hooks: codecOf(peer, track), the codec a peer said a track uses (none
  // yet: we can't decode it); inCall(); canvasFor(peer, track), where its
  // frames are drawn (none while it has no tile).
  function create(hooks) {
    const supported = typeof VideoEncoder !== "undefined" && typeof VideoDecoder !== "undefined";
    const decoders = new Map(); // "peer:track" -> { decoder, codec, needKey }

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

    function onVideo(buf) {
      if (!supported || !hooks.inCall()) return;
      const u8 = buf instanceof ArrayBuffer ? new Uint8Array(buf) : new Uint8Array(buf.buffer ?? buf, buf.byteOffset ?? 0);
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
      if (d.decoder.decodeQueueSize > 6 && !key) {
        // We fell behind: catch up from a fresh keyframe instead of
        // showing old frames late.
        resetDecoder(peer, track);
        return;
      }
      d.needKey = false;
      try {
        d.decoder.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp: ts, data: u8.subarray(HEADER) }));
      } catch (e) {
        console.warn("decode", e);
        resetDecoder(peer, track);
      }
    }

    return { onVideo, close, closeAll };
  }

  return { create };
})();
