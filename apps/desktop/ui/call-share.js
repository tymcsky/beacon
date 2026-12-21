// The screen share dialog: quality, upload per watcher, and sharing the
// screen's sound. Opened by the call's share button.

const CallShare = (() => {
  const st = CallState;
  const { local, SHARE_PRESETS, DEFAULT_SHARE, shareChoice } = VideoSend;
  const startTrack = VideoSend.start;

  function updateShareNote() {
    const preset = SHARE_PRESETS[$("share-quality").value] || SHARE_PRESETS[DEFAULT_SHARE];
    const choice = $("share-bitrate").value;
    const bps = choice === "auto" ? VideoSend.autoCeiling(preset.bps) : Number(choice);
    const watchers = st.peers.size;
    let note = `Up to ${mbps(bps)} of upload per friend watching. Peer-to-peer means each watcher gets their own copy`;
    note += watchers > 1 ? `, so ${watchers} watching can use up to ${mbps(bps * watchers)}.` : ".";
    note += " Beacon lowers it for anyone whose connection can't keep up, and sends nothing to people who aren't watching.";
    if (choice !== "auto" && bps > VideoSend.autoCeiling(preset.bps) * 1.5) {
      note += ` That's well above the ${mbps(VideoSend.autoCeiling(preset.bps))} this quality needs, so most of it buys little.`;
    } else if (choice !== "auto" && bps < VideoSend.autoCeiling(preset.bps) * 0.5) {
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

  return { open: openShareDialog, updateNote: updateShareNote };
})();
