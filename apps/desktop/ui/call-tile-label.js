// What each call tile's label shows (name, muted, the connection badge and
// stats), and how loud each person is, only for us.

const CallTileLabel = (() => {
  const st = CallState;

  // Set by call.js: redraw the whole call, or only its tiles.
  let hooks = { render: () => {}, renderTiles: () => {} };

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
    hooks.render();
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
      hooks.renderTiles();
    });
    return b;
  }

  /**
   * @param {HTMLElement} el
   * @param {{ name: string, muted: boolean, localMuted?: boolean, peer?: any }} label
   */
  function fillLabel(el, { name, muted, localMuted, peer }) {
    // Tiles re-render on every speaking change: rebuild only when something
    // shown changed, so the badge's tooltip stays up while hovered.
    const key = JSON.stringify([name, muted, localMuted, st.showStats, peer && [peer.relayed, peer.rtt, peer.quality, peer.state]]);
    if (el.dataset.label === key) return;
    el.dataset.label = key;
    const label = el.querySelector(".tile-label");
    label.replaceChildren();
    if (muted) label.append(svgIcon("mic-off", "muted"));
    if (localMuted) {
      const i = svgIcon("volume-off", "local-muted");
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

  return {
    peerVolume,
    applyPeerVolume,
    setPeerVolume,
    fillLabel,
    connect: (h) => (hooks = h),
  };
})();
