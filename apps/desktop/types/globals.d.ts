// Globals the main window's scripts share. Each script is loaded by a plain
// <script> tag from index.html, so they all live in one global scope.

// Scripts that the Node tests also load export themselves with
// `module.exports`, which makes TypeScript treat them as modules. In the
// app they are plain globals.
declare const TileGrid: typeof import("../ui/tile-grid.js");
declare const VideoCodecs: typeof import("../ui/video_codecs.js");
declare const VideoRecv: typeof import("../ui/video_recv.js");
declare const FrameTurn: typeof import("../ui/frame-turn.js");
declare const NewMessage: typeof import("../ui/new-message.js");

// Chromium's insertable streams, not yet in TypeScript's DOM types.
declare class MediaStreamTrackProcessor<T = VideoFrame> {
  constructor(init: { track: MediaStreamTrack; maxBufferSize?: number });
  readonly readable: ReadableStream<T>;
}
