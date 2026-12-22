// Camera frames with their turn applied to the pixels.
//
// Some phones give frames as the sensor sees them, sideways, with a note
// (`rotation`) of how to turn them. A <video> follows the note, but an
// encoder squeezes the sideways pixels into the upright size and leaves the
// note out of the stream, and it refuses frames once the note changes.
//
// Loaded before video_send.js, which uses it.

const FrameTurn = (() => {
  // A canvas that turns one track's frames, kept between them.
  function create() {
    let canvas = null;
    let ctx = null;

    // The frame as it should be seen. Closes the one it got if it makes
    // another.
    function apply(frame) {
      if (!frame.rotation && !frame.flip) return frame;
      const { displayWidth: width, displayHeight: height, timestamp } = frame;
      if (!canvas || canvas.width !== width || canvas.height !== height) {
        canvas = new OffscreenCanvas(width, height);
        ctx = canvas.getContext("2d", { alpha: false });
      }
      // Drawing follows the note.
      ctx.drawImage(frame, 0, 0, width, height);
      frame.close();
      return new VideoFrame(canvas, { timestamp });
    }

    return { apply };
  }

  return { create };
})();

if (typeof module !== "undefined") module.exports = FrameTurn;
