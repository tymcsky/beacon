// What you attach before sending: photos, GIFs and videos picked, pasted or
// dropped, link previews for URLs you type, and the tray that shows them
// above the composer. Uploads start as soon as a file is added.
//
// Loaded after media.js, whose helpers it uses.

const MediaComposer = (() => {
  const { invoke } = window.__TAURI__.core;
  const { mediaUrl, fmtBytes, kindOf, findUrls } = MediaUI;

  const MAX_BYTES = 100 * 1024 * 1024; // keep in step with MAX_ATTACHMENT_BYTES
  const MAX_ATTACHMENTS = 10;
  const MAX_PREVIEWS = 3;
  const THUMB_SIDE = 720; // longest side of a thumbnail, in pixels
  const SMALL_IMAGE = 250 * 1024; // photos this small skip the thumbnail

  // ---- composing ----

  // Files waiting to go out with the next message.
  // { id, file, kind, url, state: "reading" | "ready" | "error", job, att }
  let pending = [];
  // url -> { state: "loading" | "ready" | "error", preview }
  const previews = new Map();
  const dismissed = new Set();
  let nextId = 1;

  function loadImage(src) {
    return new Promise((resolve, reject) => {
      const img = new Image();
      img.onload = () => resolve(img);
      img.onerror = () => reject(new Error("could not read the image"));
      img.src = src;
    });
  }

  function loadVideo(src) {
    return new Promise((resolve, reject) => {
      const v = document.createElement("video");
      v.muted = true;
      v.preload = "auto";
      v.playsInline = true;
      v.onloadeddata = () => {
        // A frame a little way in is more telling than a black first one.
        v.currentTime = Math.min(1, (v.duration || 0) / 3);
      };
      v.onseeked = () => resolve(v);
      v.onerror = () => reject(new Error("could not read the video"));
      v.src = src;
    });
  }

  function toJpeg(source, w, h) {
    const s = Math.min(1, THUMB_SIDE / Math.max(w, h));
    const c = document.createElement("canvas");
    c.width = Math.max(1, Math.round(w * s));
    c.height = Math.max(1, Math.round(h * s));
    const ctx = c.getContext("2d");
    ctx.fillStyle = "#1b1b1f";
    ctx.fillRect(0, 0, c.width, c.height);
    ctx.drawImage(source, 0, 0, c.width, c.height);
    return new Promise((resolve) =>
      c.toBlob((b) => resolve(b && { blob: b, width: c.width, height: c.height }), "image/jpeg", 0.8),
    );
  }

  async function upload(serverId, blob) {
    const bytes = new Uint8Array(await blob.arrayBuffer());
    return invoke("add_media", Phone.packBytes(bytes), { headers: { "x-server-id": serverId } });
  }

  // Reads a picked file: its size, a thumbnail, then hands both to the
  // node. Returns the attachment to send.
  async function prepare(serverId, p) {
    const { file, kind } = p;
    let width = 0, height = 0, duration_ms = 0, thumb = null;
    try {
      if (kind === "video") {
        const v = await loadVideo(p.url);
        width = v.videoWidth;
        height = v.videoHeight;
        duration_ms = Math.round((v.duration || 0) * 1000);
        thumb = await toJpeg(v, width, height);
      } else {
        const img = await loadImage(p.url);
        width = img.naturalWidth;
        height = img.naturalHeight;
        const big = file.size > SMALL_IMAGE || Math.max(width, height) > THUMB_SIDE * 1.5;
        if (kind === "gif" ? file.size > SMALL_IMAGE : big) thumb = await toJpeg(img, width, height);
      }
    } catch {
      // Still sendable, just without a preview: the feed shows a placeholder.
      if (kind !== "video") throw new Error(`${file.name} isn't an image Beacon can show`);
    }
    if (thumb) p.thumbUrl = URL.createObjectURL(thumb.blob);
    const [main, small] = await Promise.all([upload(serverId, file), thumb ? upload(serverId, thumb.blob) : null]);
    return {
      hash: main.hash,
      size: main.size,
      name: file.name || (kind === "video" ? "video" : "image"),
      mime: file.type,
      width,
      height,
      duration_ms,
      thumbnail: small && {
        hash: small.hash,
        size: small.size,
        mime: "image/jpeg",
        width: thumb.width,
        height: thumb.height,
      },
    };
  }

  function addFiles(files) {
    const serverId = state.current;
    if (!serverId) return;
    for (const file of files) {
      if (pending.length >= MAX_ATTACHMENTS) {
        showError(`You can send up to ${MAX_ATTACHMENTS} files at once`);
        break;
      }
      if (!/^(image|video)\//.test(file.type) || file.type === "image/svg+xml") {
        showError(`${file.name || "That file"} isn't a photo, GIF or video`);
        continue;
      }
      if (file.size > MAX_BYTES) {
        showError(`${file.name} is ${fmtBytes(file.size)}. Files can be at most 100 MB.`);
        continue;
      }
      const p = {
        id: nextId++,
        file,
        kind: kindOf(file.type),
        url: URL.createObjectURL(file),
        state: "reading",
        server: serverId,
      };
      p.job = prepare(serverId, p).then(
        (att) => {
          p.att = att;
          p.state = "ready";
          renderTray();
        },
        (e) => {
          p.state = "error";
          showError(e);
          removePending(p.id);
        },
      );
      pending.push(p);
    }
    renderTray();
    $("message-input").focus();
  }

  function removePending(id) {
    const p = pending.find((x) => x.id === id);
    if (p) {
      URL.revokeObjectURL(p.url);
      if (p.thumbUrl) URL.revokeObjectURL(p.thumbUrl);
    }
    pending = pending.filter((x) => x.id !== id);
    renderTray();
  }

  function renderTray() {
    const media = $("pending-media");
    media.replaceChildren();
    for (const p of pending) {
      const tile = el("div", `pending-item ${p.kind} ${p.state}`);
      tile.title = `${p.file.name} · ${fmtBytes(p.file.size)}`;
      if (p.kind === "video") {
        if (p.thumbUrl) {
          const img = el("img");
          img.src = p.thumbUrl;
          img.alt = "";
          tile.append(img);
        }
        const play = el("span", "media-play sm");
        play.append(svgIcon("play"));
        tile.append(play);
      } else {
        const img = el("img");
        img.src = p.url;
        img.alt = "";
        tile.append(img);
        if (p.kind === "gif") tile.append(el("span", "media-chip", "GIF"));
      }
      if (p.state === "reading") tile.append(el("span", "pending-spinner"));
      const name = el("span", "pending-name", fmtBytes(p.file.size));
      tile.append(name);
      const x = el("button", "pending-remove");
      x.type = "button";
      x.title = "Remove";
      x.setAttribute("aria-label", `Remove ${p.file.name}`);
      x.append(svgIcon("x"));
      x.addEventListener("click", () => removePending(p.id));
      tile.append(x);
      media.append(tile);
    }
    media.hidden = !pending.length;

    const list = $("pending-previews");
    list.replaceChildren();
    for (const url of activeUrls()) {
      const entry = previews.get(url);
      if (!entry || entry.state === "error") continue;
      const row = el("div", "pending-preview" + (entry.state === "loading" ? " loading" : ""));
      if (entry.state === "loading") {
        row.append(el("span", "pending-spinner sm"), el("span", "link-site", `Getting a preview of ${new URL(url).host}…`));
      } else {
        const p = entry.preview;
        if (p.image) {
          const img = el("img", "pending-preview-img");
          img.alt = "";
          // Our own preview image is already on this device.
          img.src = mediaUrl(p.image.hash, p.image.mime);
          row.append(img);
        }
        const text = el("div", "link-text");
        text.append(el("div", "link-site", p.direct ? `${p.site_name} · ${p.image.mime === "image/gif" ? "GIF" : "Image"}` : p.site_name));
        if (p.title) text.append(el("div", "link-title", p.title));
        row.append(text);
      }
      const x = el("button", "pending-remove");
      x.type = "button";
      x.title = "Remove preview";
      x.setAttribute("aria-label", "Remove preview");
      x.append(svgIcon("x"));
      x.addEventListener("click", () => {
        dismissed.add(url);
        renderTray();
      });
      row.append(x);
      list.append(row);
    }
    list.hidden = !list.childElementCount;
    $("composer-tray").hidden = media.hidden && list.hidden;
    $("send").disabled = !state.current;
  }

  // Links in the composer that should get previews.
  function activeUrls() {
    return findUrls($("message-input").value)
      .filter((u) => !dismissed.has(u))
      .slice(0, MAX_PREVIEWS);
  }

  let typingTimer;
  $("message-input").addEventListener("input", () => {
    clearTimeout(typingTimer);
    typingTimer = setTimeout(requestPreviews, 500);
    renderTray();
  });

  function requestPreviews() {
    const serverId = state.current;
    if (!serverId) return;
    for (const url of activeUrls()) {
      if (previews.has(url)) continue;
      previews.set(url, { state: "loading" });
      invoke("link_preview", { serverId, url }).then(
        (preview) => previews.set(url, { state: "ready", preview }),
        () => previews.set(url, { state: "error" }), // just no preview
      ).finally(renderTray);
    }
    renderTray();
  }

  // What the next message sends: waits for files still being read in.
  async function takeOutgoing() {
    const serverId = state.current;
    const mine = pending.filter((p) => p.server === serverId);
    await Promise.all(mine.map((p) => p.job));
    const ready = mine.filter((p) => p.state === "ready");
    const urls = activeUrls().filter((u) => previews.get(u)?.state === "ready");
    return {
      attachments: ready.map((p) => p.att),
      previews: urls,
      sent() {
        for (const p of ready) removePending(p.id);
        dismissed.clear();
        renderTray();
      },
      restore() {
        renderTray();
      },
    };
  }

  // ---- picking, pasting and dropping ----

  $("attach").addEventListener("click", () => $("file-input").click());
  $("file-input").addEventListener("change", (e) => {
    addFiles([...e.target.files]);
    e.target.value = "";
  });

  $("message-input").addEventListener("paste", (e) => {
    const files = [...(e.clipboardData?.files ?? [])];
    if (files.length) {
      e.preventDefault();
      addFiles(files);
    }
  });

  const feed = document.querySelector(".feed");
  let dragDepth = 0;
  const hasFiles = (e) => [...(e.dataTransfer?.types ?? [])].includes("Files");
  feed.addEventListener("dragenter", (e) => {
    if (!hasFiles(e) || !state.current) return;
    e.preventDefault();
    dragDepth++;
    $("drop-zone").hidden = false;
  });
  feed.addEventListener("dragover", (e) => {
    if (hasFiles(e) && state.current) e.preventDefault();
  });
  feed.addEventListener("dragleave", () => {
    if (--dragDepth <= 0) {
      dragDepth = 0;
      $("drop-zone").hidden = true;
    }
  });
  feed.addEventListener("drop", (e) => {
    if (!hasFiles(e)) return;
    e.preventDefault();
    dragDepth = 0;
    $("drop-zone").hidden = true;
    addFiles([.../** @type {DragEvent} */ (e).dataTransfer.files]);
  });

  // A different server's composer starts empty.
  function onServer() {
    for (const p of [...pending]) if (p.server !== state.current) removePending(p.id);
    dismissed.clear();
    renderTray();
  }

  return { takeOutgoing, onServer };
})();
