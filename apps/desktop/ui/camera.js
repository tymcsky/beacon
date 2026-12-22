// The camera: its quality presets, the one picked in Settings, and opening
// it. video_send.js encodes what it sees.

const Camera = (() => {
  // Webcam presets, picked in Settings. Like the screen's, the bitrates are
  // "auto" ceilings, and a camera steps down in resolution as the bitrate
  // drops (see setBitrate). A camera that can't do the preset gives its
  // closest mode.
  const PRESETS = {
    "360p30": { width: 640, height: 360, fps: 30, bps: 500_000 },
    "480p30": { width: 854, height: 480, fps: 30, bps: 800_000 },
    "720p30": { width: 1280, height: 720, fps: 30, bps: 1_500_000 },
    "720p60": { width: 1280, height: 720, fps: 60, bps: 2_500_000 },
    "1080p30": { width: 1920, height: 1080, fps: 30, bps: 3_000_000 },
    "1080p60": { width: 1920, height: 1080, fps: 60, bps: 4_500_000 },
  };
  const DEFAULT = "720p30";

  function choice() {
    const q = localStorage.getItem("beacon.camera.quality");
    const b = localStorage.getItem("beacon.camera.bitrate");
    return {
      quality: PRESETS[q] ? q : DEFAULT,
      bitrate: b && (b === "auto" || Number(b) > 0) ? b : "auto",
    };
  }

  // A phone's cameras: "user" on the front, "environment" on the back.
  const FACING_KEY = "beacon.camera.facing";

  /** @param {{ width: number, height: number, fps: number }} preset */
  async function open(preset) {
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
    const facing = Phone.on ? { facingMode: localStorage.getItem(FACING_KEY) ?? "user" } : {};
    return navigator.mediaDevices.getUserMedia({ audio: false, video: { ...video, ...facing } });
  }

  // Whether a camera looks away from the person, so it isn't shown mirrored.
  function facesAway(track) {
    return track.getSettings().facingMode === "environment";
  }

  // Makes the camera on the other side the one that opens next.
  function pickOtherSide(track) {
    localStorage.setItem(FACING_KEY, facesAway(track) ? "user" : "environment");
    localStorage.removeItem("beacon.camera");
  }

  return { PRESETS, choice, open, facesAway, pickOtherSide };
})();
