// Tells friends how large we show their video. Their app sends a small
// picture for a small tile, and none while we can't see it (Beacon is
// minimized, or shows text chat or another server).

const CallSizes = (() => {
  const st = CallState;
  const TRACKS = ["camera", "screen"];

  // `tiles`: call.js's map of "id:person" | "id:screen" -> tile element.
  function create({ tiles }) {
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
    if (!Phone.on) window.__TAURI__.event.listen("tauri://resize", async () => {
      minimized = await window.__TAURI__.window.getCurrentWindow().isMinimized().catch(() => false);
      sizesChanged();
    });

    return {
      changed: sizesChanged,
      // Forget what we asked for, e.g. after leaving or when someone leaves.
      clear: () => askedSize.clear(),
      forget: (peer) => TRACKS.forEach((t) => askedSize.delete(`${peer}:${t}`)),
    };
  }

  return { create };
})();
