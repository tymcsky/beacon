// Hands our encoded video frames to Rust, in order: a frame may depend on
// the one before. Frames encoded while a hand-off is under way wait and go
// together in the next one. One IPC call per frame takes a few milliseconds
// on Windows, which capped a 60 fps share (plus its small version and the
// camera) well below 60.
//
// Loaded after log.js, before video_send.js.

class Outbox {
  // Each frame in a hand-off is prefixed with its length (u32, little
  // endian); Rust's call/outgoing.rs reads them back.
  static LEN_PREFIX = 4;

  constructor(kind) {
    this.kind = kind; // for the log
    this.waiting = [];
    this.sending = 0; // frames in the hand-off under way
    this.busy = false;
    this.failed = false;
    this.handOffs = 0; // since takeStats
    this.handOffMs = 0;
  }

  // Frames not yet with Rust.
  get backlog() {
    return this.waiting.length + this.sending;
  }

  push(frame) {
    this.waiting.push(frame);
    if (!this.busy) this.flush();
  }

  async flush() {
    this.busy = true;
    while (this.waiting.length) {
      const frames = this.waiting;
      this.waiting = [];
      this.sending = frames.length;
      const start = performance.now();
      try {
        await window.__TAURI__.core.invoke("video_frames", Phone.packBytes(Outbox.pack(frames)));
      } catch (e) {
        // Usually nothing (we just left), but say so once per track, or a
        // broken send path is invisible.
        if (!this.failed) {
          this.failed = true;
          uiLog("error", `${this.kind} frames can't reach the network: ${e?.message || e}`);
        }
      }
      this.handOffs++;
      this.handOffMs += performance.now() - start;
      this.sending = 0;
    }
    this.busy = false;
  }

  static pack(frames) {
    const total = frames.reduce((n, f) => n + Outbox.LEN_PREFIX + f.length, 0);
    const out = new Uint8Array(total);
    const view = new DataView(out.buffer);
    let at = 0;
    for (const f of frames) {
      view.setUint32(at, f.length, true);
      out.set(f, at + Outbox.LEN_PREFIX);
      at += Outbox.LEN_PREFIX + f.length;
    }
    return out;
  }

  // How many hand-offs there were since the last call, and how long they
  // took on average.
  takeStats() {
    const stats = { count: this.handOffs, avgMs: this.handOffs ? this.handOffMs / this.handOffs : 0 };
    this.handOffs = 0;
    this.handOffMs = 0;
    return stats;
  }
}
