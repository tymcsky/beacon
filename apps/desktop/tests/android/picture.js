// Scripts smoke.js runs in Beacon's page to check the pixels of the video it
// sends, by decoding them again as a friend's app would.

// Shared by both: a picture's average colours in a small grid, whatever its
// size, so a squeezed or sideways copy differs a lot.
const LOOK = `
  const look = (source) => {
    const c = new OffscreenCanvas(8, 8);
    const x = c.getContext("2d");
    x.drawImage(source, 0, 0, 8, 8);
    return x.getImageData(0, 0, 8, 8).data;
  };
  const difference = (a, b) => a.reduce((sum, v, i) => sum + Math.abs(v - b[i]), 0) / (a.length * 0.75);
  const soon = (promise, what) =>
    Promise.race([promise, new Promise((_, no) => setTimeout(() => no(new Error("no " + what)), 15000))]);
`;

// Our camera's next keyframe, decoded, beside our own preview.
const sentPicture = `(async () => {
  ${LOOK}
  const HEADER = 11; // video_outbox.js
  const t = VideoSend.local.camera;
  const video = [...document.querySelectorAll(".tile.mine video")].find((v) => v.videoWidth);
  const push = t.outbox.push;
  let decoder;
  try {
    return await soon(new Promise((resolve, reject) => {
      let preview;
      decoder = new VideoDecoder({
        output: (frame) => {
          resolve({
            sent: frame.displayWidth > frame.displayHeight ? "wide" : "tall",
            shown: video.videoWidth > video.videoHeight ? "wide" : "tall",
            size: frame.displayWidth + "x" + frame.displayHeight,
            difference: Math.round(difference(look(frame), preview)),
          });
          frame.close();
        },
        error: reject,
      });
      decoder.configure({ codec: t.config.codec, optimizeForLatency: true });
      let started = false;
      t.outbox.push = function (buf) {
        push.call(this, buf);
        const [, flags] = buf;
        if (flags & 2 || (!started && !(flags & 1)) || decoder.state !== "configured") return;
        if (!started) preview = look(video);
        started = true;
        const type = flags & 1 ? "key" : "delta";
        decoder.decode(new EncodedVideoChunk({ type, timestamp: performance.now() * 1000, data: buf.subarray(HEADER) }));
      };
      VideoSend.setBitrate("camera", "full", 1_000_000); // as if watched
      VideoSend.forceKey("camera", "full");
    }), "decoded picture");
  } finally {
    t.outbox.push = push;
    if (decoder.state !== "closed") decoder.close();
  }
})()`;

// A frame as some phones give it: sideways pixels and a note to turn them.
// Upright it is red above blue.
const turnedPicture = `(async () => {
  // Webviews before Chromium 137 have no such notes, so nothing to turn.
  if (!("rotation" in VideoFrame.prototype)) return "not a thing in this webview, " + navigator.userAgent.match(/Chrome.[0-9]+/);
  ${LOOK}
  const sensor = new OffscreenCanvas(1280, 720);
  const x = sensor.getContext("2d");
  x.fillStyle = "red";
  x.fillRect(0, 0, 640, 720);
  x.fillStyle = "blue";
  x.fillRect(640, 0, 640, 720);
  const frame = FrameTurn.create().apply(new VideoFrame(sensor, { timestamp: 0, rotation: 90 }));
  if (frame.rotation || frame.displayWidth !== 720 || frame.displayHeight !== 1280) {
    throw new Error("the frame wasn't turned: " + frame.displayWidth + "x" + frame.displayHeight);
  }
  const shown = look(frame);
  frame.close();
  const red = (col, row) => shown[(row * 8 + col) * 4] > 128;
  if (!red(0, 0) || !red(7, 0) || red(0, 7) || red(7, 7)) throw new Error("the frame's pixels weren't turned");
  return "720x1280, pixels too";
})()`;

module.exports = { sentPicture, turnedPicture };
