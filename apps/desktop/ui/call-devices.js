// Voice and video settings: microphone, speakers, camera and its quality,
// upload limit, noise suppression and echo cancellation.

const CallDevices = (() => {
  const { local, CAMERA_PRESETS, cameraChoice } = VideoSend;
  const stopTrack = VideoSend.stop;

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
        await CallUI.toggleTrack("camera");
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
    const bps = bitrate === "auto" ? VideoSend.autoCeiling(preset.bps) : Number(bitrate);
    let note = `Up to ${mbps(bps)} of upload per friend watching. Beacon lowers it when a connection can't keep up.`;
    if (bps < VideoSend.autoCeiling(preset.bps) * 0.5) note += " That's tight for this quality: expect blur when you move.";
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

  const relayInput = $("share-relay-input");
  relayInput.checked = localStorage.getItem("beacon.share.relay") === "1";
  const applyShareRelay = () => invoke("set_share_relay", { on: relayInput.checked }).catch(() => {});
  relayInput.addEventListener("change", () => {
    localStorage.setItem("beacon.share.relay", relayInput.checked ? "1" : "0");
    applyShareRelay();
  });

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

  // Saved choices, sent to Rust before any call starts.
  async function applySaved() {
    await applyAudioDevices().catch(() => {});
    if (!nsInput.checked) await call("set_noise_suppression", { on: false }).catch(() => {});
    if (!aecInput.checked) await call("set_echo_cancellation", { on: false }).catch(() => {});
    await applyUploadLimit();
    await applyShareRelay();
  }

  return { applySaved, load: loadDeviceSettings };
})();
