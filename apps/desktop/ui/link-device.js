// Settings > App & updates > Link another device: a computer shows a
// one-time code, as text and as a QR code; the new device pastes it, or
// scans it with a phone's camera, and becomes the same account.

(() => {
  const dialog = $("link-dialog");
  const go = $("link-go");
  const video = /** @type {HTMLVideoElement} */ ($("link-camera"));
  // Every link code starts with this (beacon-net's devices.rs).
  const PREFIX = "beaconlink";
  // Pictures are shrunk to this before looking for a code in them. A code
  // has up to about 90 squares across, so each still gets several pixels.
  const SCAN_SIZE = 640;
  const SCAN_EVERY_MS = 200;

  const isCode = (text) => text.trim().toLowerCase().startsWith(PREFIX);

  /** @type {MediaStream | null} */
  let camera = null;

  async function open() {
    $("link-code").value = "";
    $("link-input").value = "";
    $("link-copy").disabled = true;
    $("link-qr").hidden = true;
    go.disabled = true;
    dialog.showModal();
    // Waits for a home relay, so the other device can reach us from anywhere.
    const code = await call("link_code");
    $("link-code").value = code;
    $("link-copy").disabled = false;
    // Capitals and digits alone make a much smaller QR code.
    draw(await call("qr_code", { text: code.toUpperCase() }));
  }

  function draw({ width, dark }) {
    const canvas = /** @type {HTMLCanvasElement} */ ($("link-qr"));
    // Whole pixels per square, so their edges stay sharp.
    const scale = Math.max(2, Math.ceil((260 * devicePixelRatio) / width));
    canvas.width = canvas.height = width * scale;
    canvas.hidden = false;
    const ctx = canvas.getContext("2d");
    ctx.fillStyle = getComputedStyle(canvas).color;
    dark.forEach((on, i) => {
      if (on) ctx.fillRect((i % width) * scale, Math.floor(i / width) * scale, scale, scale);
    });
  }

  // ---- scanning ----

  async function scan() {
    const button = $("link-scan");
    button.disabled = true;
    try {
      camera = await navigator.mediaDevices.getUserMedia({
        audio: false,
        video: { facingMode: "environment", width: { ideal: 1280 }, height: { ideal: 1280 } },
      });
    } catch {
      showError("Beacon can't use the camera. Allow it in your phone's settings, or paste the code instead.");
      return;
    } finally {
      button.disabled = false;
    }
    // Closed while Android was asking about the camera.
    if (!dialog.open) return stopScan();
    video.srcObject = camera;
    $("link-scanner").hidden = false;
    button.hidden = true;
    await video.play().catch(() => {});
    look(camera);
  }

  // Looks at one picture after another until one has a link code in it.
  async function look(stream) {
    const canvas = document.createElement("canvas");
    while (camera === stream) {
      const picture = snapshot(canvas);
      const text = picture && (await invoke("read_qr", Phone.packBytes(picture)).catch(() => null));
      if (camera !== stream) return;
      if (text && isCode(text)) {
        stopScan();
        $("link-input").value = text.toLowerCase();
        go.disabled = false;
        go.focus();
        return;
      }
      await new Promise((resolve) => setTimeout(resolve, SCAN_EVERY_MS));
    }
  }

  // The middle of the camera's picture in greys, as qr.rs reads it. Null
  // until the camera has one.
  function snapshot(canvas) {
    const side = Math.min(video.videoWidth, video.videoHeight);
    if (!side) return null;
    const size = Math.min(side, SCAN_SIZE);
    canvas.width = canvas.height = size;
    const ctx = canvas.getContext("2d", { willReadFrequently: true });
    ctx.drawImage(video, (video.videoWidth - side) / 2, (video.videoHeight - side) / 2, side, side, 0, 0, size, size);
    const rgba = ctx.getImageData(0, 0, size, size).data;
    const out = new Uint8Array(4 + size * size);
    const view = new DataView(out.buffer);
    view.setUint16(0, size, true);
    view.setUint16(2, size, true);
    for (let i = 0; i < size * size; i++) {
      out[4 + i] = (rgba[i * 4] * 77 + rgba[i * 4 + 1] * 150 + rgba[i * 4 + 2] * 29) >> 8;
    }
    return out;
  }

  function stopScan() {
    camera?.getTracks().forEach((t) => t.stop());
    camera = null;
    video.srcObject = null;
    $("link-scanner").hidden = true;
    $("link-scan").hidden = false;
  }

  // ---- buttons ----

  $("link-open").addEventListener("click", safe(open));
  $("empty-link").addEventListener("click", safe(open));
  $("link-scan").addEventListener("click", safe(scan));
  dialog.addEventListener("close", stopScan);

  $("link-copy").addEventListener("click", async () => {
    await navigator.clipboard.writeText($("link-code").value).catch(() => {});
    $("link-copy").textContent = "Copied";
    setTimeout(() => ($("link-copy").textContent = "Copy code"), 1500);
  });

  $("link-input").addEventListener("input", () => {
    go.disabled = !isCode($("link-input").value);
  });

  $("link-form").addEventListener("submit", safe(async (e) => {
    e.preventDefault();
    const code = $("link-input").value.trim();
    if (!code) return;
    go.disabled = true;
    go.textContent = "Linking…";
    try {
      // Beacon restarts as soon as this succeeds.
      await call("link_device", { code });
    } finally {
      go.disabled = false;
      go.textContent = "Link and restart";
    }
  }));
})();
