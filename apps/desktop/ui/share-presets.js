// Screen share qualities, and the one picked in the share dialog.

const SharePresets = (() => {
  // Screen share presets. Bitrates are the "auto" ceilings: enough for clean
  // H.264 at that pixel rate with realtime/VBR encoding, without spending upload
  // on bits that barely show. Every watcher costs the sharer one copy (mesh), and
  // the per-peer estimator in Rust lowers each copy further when a link can't
  // take it, so these are upper bounds, not targets.
  const PRESETS = {
    "720p30": { label: "720p30", width: 1280, height: 720, fps: 30, bps: 1_500_000, hint: "motion" },
    "720p60": { label: "720p60", width: 1280, height: 720, fps: 60, bps: 2_500_000, hint: "motion" },
    "1080p30": { label: "1080p30", width: 1920, height: 1080, fps: 30, bps: 3_000_000, hint: "motion" },
    "1080p60": { label: "1080p60", width: 1920, height: 1080, fps: 60, bps: 4_500_000, hint: "motion" },
    "1440p60": { label: "1440p60", width: 2560, height: 1440, fps: 60, bps: 8_000_000, hint: "motion" },
    // Slides, code, documents: full detail, few frames. Static content costs
    // almost nothing between changes, so a low ceiling still looks sharp.
    text: { label: "1080p15 text", width: 1920, height: 1080, fps: 15, bps: 1_200_000, hint: "detail" },
  };
  const DEFAULT = "1080p60";

  function choice() {
    const q = localStorage.getItem("beacon.share.quality");
    const b = localStorage.getItem("beacon.share.bitrate");
    return {
      quality: PRESETS[q] ? q : DEFAULT,
      bitrate: b && (b === "auto" || Number(b) > 0) ? b : "auto",
    };
  }

  return { PRESETS, DEFAULT, choice };
})();
