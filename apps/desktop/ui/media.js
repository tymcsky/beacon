// Photos, GIFs, videos and link previews in the text chat.
//
// Media travels peer to peer: a message only names each file by hash, and
// the bytes are fetched from friends who have them when the feed shows
// them. To keep that cheap, the feed loads small thumbnails as they scroll
// into view, plays GIFs inline once they are here, and fetches full-size
// photos and videos only when they are opened.
//
// Loaded after main.js; exposes MediaUI for it. What you attach before
// sending is in media-composer.js.

const MediaUI = (() => {
  const { invoke, convertFileSrc } = window.__TAURI__.core;

  const AUTO_GIF = 15 * 1024 * 1024; // GIFs up to this size play inline on their own
  const URL_RE = /\bhttps?:\/\/[^\s<>"'`]+/gi;

  const base = convertFileSrc("", "beacon-media");
  const mediaUrl = (hash, mime) => `${base}${hash}?t=${encodeURIComponent(mime || "")}`;

  // ---- helpers ----

  function fmtBytes(n) {
    if (n < 1024) return `${n} B`;
    if (n < 1024 * 1024) return `${Math.round(n / 1024)} KB`;
    return `${(n / (1024 * 1024)).toFixed(n < 10 * 1024 * 1024 ? 1 : 0)} MB`;
  }

  function fmtDuration(ms) {
    const s = Math.round(ms / 1000);
    return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
  }

  const kindOf = (mime) =>
    mime === "image/gif" ? "gif" : mime.startsWith("video/") ? "video" : "image";

  // Links in messages open in the default browser, never inside Beacon.
  // Links that look like a way to deliver malware or fake a site ask first.
  function openLink(url) {
    const why = linkRisk(url);
    if (!why) {
      invoke("open_link", { url }).catch(showError);
      return;
    }
    const dlg = /** @type {HTMLDialogElement} */ (document.getElementById("open-link-dialog"));
    document.getElementById("link-why").textContent = why;
    document.getElementById("link-url").textContent = url;
    const ok = document.getElementById("confirm-link");
    const go = () => {
      dlg.close();
      invoke("open_link", { url }).catch(showError);
    };
    ok.addEventListener("click", go, { once: true });
    dlg.addEventListener("close", () => ok.removeEventListener("click", go), { once: true });
    dlg.showModal();
  }

  // File types that run code, or archives that usually carry it.
  const RISKY_FILE =
    /\.(exe|msi|msix|msixbundle|appx|appxbundle|bat|cmd|com|scr|pif|cpl|dll|sys|ps1|psm1|vbs|vbe|js|jse|wsf|wsh|hta|jar|lnk|url|reg|msc|iso|img|vhd|vhdx|zip|rar|7z|cab|apk|dmg|pkg|deb|rpm|sh|appimage|run|bin)$/i;

  // Why a link deserves a second look, or "" if it doesn't.
  function linkRisk(raw) {
    let u;
    try {
      u = new URL(raw);
    } catch {
      return "This link looks malformed.";
    }
    const host = u.hostname;
    let file = "";
    try {
      file = decodeURIComponent(u.pathname.split("/").pop() || "");
    } catch {
      file = u.pathname.split("/").pop() || "";
    }
    if (RISKY_FILE.test(file)) {
      return `It downloads "${file}", a kind of file that can install or run programs on your computer. Only open it if you trust the person who sent it and expected this file.`;
    }
    if (/^\d+\.\d+\.\d+\.\d+$/.test(host) || host.startsWith("[")) {
      return "It points to a bare IP address instead of a named website, which is common for malware downloads.";
    }
    if (host.split(".").some((part) => part.startsWith("xn--"))) {
      return "Its address uses look-alike characters, so it may not be the site it appears to be.";
    }
    if (u.protocol === "http:" && /(login|signin|sign-in|account|password|verify|wallet)/i.test(u.href)) {
      return "It asks for account details over an unencrypted connection.";
    }
    return "";
  }

  // The real host of a link, to show beside text the sender chose.
  function hostOf(url) {
    try {
      return new URL(url).hostname.replace(/^www\./, "");
    } catch {
      return "";
    }
  }

  function trimUrl(url) {
    // Leave trailing punctuation out of a link, unless it closes a bracket
    // that the link opened (e.g. Wikipedia links).
    const count = (c) => url.split(c).length - 1;
    while (/[.,!?:;'")\]]$/.test(url)) {
      const last = url.at(-1);
      if (last === ")" && count("(") >= count(")")) break;
      if (last === "]" && count("[") >= count("]")) break;
      url = url.slice(0, -1);
    }
    return url;
  }

  function findUrls(text) {
    const out = [];
    for (const m of text.matchAll(URL_RE)) {
      const url = trimUrl(m[0]);
      if (!out.includes(url)) out.push(url);
    }
    return out;
  }

  function linkify(text) {
    const frag = document.createDocumentFragment();
    let last = 0;
    for (const m of text.matchAll(URL_RE)) {
      const url = trimUrl(m[0]);
      frag.append(text.slice(last, m.index));
      const a = el("a", "link", url);
      a.href = url;
      a.title = url;
      frag.append(a);
      last = m.index + url.length;
    }
    frag.append(text.slice(last));
    return frag;
  }

  // Every link click goes through openLink. Middle and Ctrl/Shift clicks
  // too: left to the webview, they would open the page in a new window
  // inside Beacon instead of the browser.
  function onLinkClick(e) {
    const a = e.target.closest("a[href]");
    if (!a) return;
    e.preventDefault();
    if (e.type === "auxclick" && e.button !== 1) return;
    if (/^https?:/i.test(a.getAttribute("href"))) openLink(a.href);
  }
  document.addEventListener("click", onLinkClick);
  document.addEventListener("auxclick", onLinkClick);
  // Dragging a link out could drop it somewhere that runs it.
  document.addEventListener("dragstart", (e) => {
    if (/** @type {Element} */ (e.target).closest?.("a[href]")) e.preventDefault();
  });

  // ---- fetching ----

  // hash -> Promise that resolves once the blob is on this device.
  const ready = new Map();
  // Hashes known to be on this device.
  const have = new Set();
  // hash -> Set of elements showing its download progress.
  const progressEls = new Map();

  function ensure(serverId, hash, size, authorId) {
    let p = ready.get(hash);
    if (!p) {
      p = invoke("fetch_media", { serverId, hash, size, authorId }).then(() => have.add(hash), (e) => {
        ready.delete(hash); // so it can be retried
        throw e;
      });
      ready.set(hash, p);
    }
    return p;
  }

  function trackProgress(hash, bar) {
    if (!progressEls.has(hash)) progressEls.set(hash, new Set());
    progressEls.get(hash).add(bar);
  }

  window.__TAURI__.event.listen("media:progress", ({ payload: p }) => {
    const bars = progressEls.get(p.hash);
    if (!bars) return;
    const pct = p.size ? Math.min(100, (100 * p.received) / p.size) : 0;
    for (const bar of bars) {
      if (!bar.isConnected) {
        bars.delete(bar);
        continue;
      }
      bar.hidden = false;
      bar.style.setProperty("--pct", `${pct}%`);
      bar.title = `${fmtBytes(p.received)} of ${fmtBytes(p.size)}`;
      const label = bar.parentElement?.querySelector(".media-loading");
      if (label) label.textContent = `${fmtBytes(p.received)} of ${fmtBytes(p.size)}`;
    }
  });

  // Loads media only once it scrolls near the visible part of the feed.
  // Each item's loader is kept here until it comes into view.
  const loaders = new WeakMap();
  const lazy = new IntersectionObserver(
    (entries) => {
      for (const e of entries) {
        if (!e.isIntersecting) continue;
        lazy.unobserve(e.target);
        loaders.get(e.target)?.();
      }
    },
    { root: document.getElementById("messages"), rootMargin: "600px 0px" },
  );

  // ---- rendering in the feed ----

  // Fits w×h into a box, keeping the aspect ratio.
  function fit(w, h, maxW, maxH) {
    if (!w || !h) return [maxW, Math.round(maxW * 0.5625)];
    const s = Math.min(1, maxW / w, maxH / h);
    return [Math.max(80, Math.round(w * s)), Math.max(60, Math.round(h * s))];
  }

  function showFailed(item, retry) {
    item.classList.add("failed");
    item.querySelector(".media-status")?.remove();
    const status = el("div", "media-status");
    const btn = el("button", "media-retry");
    btn.type = "button";
    btn.append(svgIcon("retry"), el("span", "", "Not available right now. Retry"));
    btn.title = "Nobody who has this is online. Try again later.";
    btn.addEventListener("click", (e) => {
      e.stopPropagation();
      item.classList.remove("failed");
      status.remove();
      retry();
    });
    status.append(btn);
    item.append(status);
  }

  // One photo, GIF or video. `a` is the attachment, `m` the message.
  // `onOpen` replaces what a click does once it has loaded.
  /**
   * @param {any} m
   * @param {any} a
   * @param {{ single?: boolean, direct?: boolean, onOpen?: () => void }} [opts]
   */
  function mediaItem(m, a, { single, direct, onOpen } = {}) {
    const kind = kindOf(a.mime);
    const item = el("button", `media-item ${kind}`);
    item.type = "button";
    item.dataset.hash = a.hash;
    const label = a.name || (kind === "video" ? "Video" : kind === "gif" ? "GIF" : "Photo");
    item.setAttribute("aria-label", `${label}, ${fmtBytes(a.size)}`);
    item.title = `${label} · ${fmtBytes(a.size)}`;
    const w = a.width || a.thumbnail?.width;
    const h = a.height || a.thumbnail?.height;
    if (single) {
      const [bw, bh] = fit(w, h, direct ? 360 : 420, 320);
      item.style.width = `${bw}px`;
      item.style.height = `${bh}px`;
    }

    const img = el("img");
    img.alt = "";
    img.decoding = "async";
    img.hidden = true;
    img.addEventListener("load", () => {
      img.hidden = false;
      item.classList.add("loaded");
    });
    item.append(img);

    const bar = el("div", "media-progress");
    bar.hidden = true;
    item.append(bar, el("span", "media-loading", `Getting ${fmtBytes(a.size)} from friends`));

    if (kind === "video") {
      const play = el("span", "media-play");
      play.append(svgIcon("play"));
      item.append(play);
      if (a.duration_ms) item.append(el("span", "media-chip", fmtDuration(a.duration_ms)));
    } else if (kind === "gif") {
      item.append(el("span", "media-chip", "GIF"));
    }

    const thumb = a.thumbnail;
    const author = m.author_id;
    const server = m.server_id;
    const show = (hash, mime) => {
      img.src = mediaUrl(hash, mime);
    };
    const loadFull = (onDone) => {
      trackProgress(a.hash, bar);
      item.classList.add("loading");
      ensure(server, a.hash, a.size, author)
        .then(() => {
          bar.hidden = true;
          item.classList.remove("loading");
          onDone();
        })
        .catch(() => {
          bar.hidden = true;
          item.classList.remove("loading");
          showFailed(item, () => loadFull(onDone));
        });
    };

    // What shows in the feed: the thumbnail if there is one, else the
    // file itself. GIFs then swap in the animated file when small enough.
    loaders.set(item, () => {
      const still = thumb ?? (kind === "video" ? null : a);
      const afterStill = () => {
        if (kind === "gif" && a.size <= AUTO_GIF && still !== a) {
          loadFull(() => show(a.hash, a.mime));
          item.classList.add("playing");
        }
      };
      if (!still) {
        item.classList.add("no-thumb");
        return;
      }
      const go = () =>
        ensure(server, still.hash, still.size, author)
          .then(() => {
            show(still.hash, still.mime);
            afterStill();
          })
          .catch(() => showFailed(item, go));
      go();
    });
    lazy.observe(item);

    item.addEventListener("click", () => {
      if (item.classList.contains("failed") || item.classList.contains("loading")) return;
      if (kind === "video") {
        // Fetch the whole video, then play it in place.
        loadFull(() => {
          const v = el("video", "media-video");
          v.controls = true;
          v.autoplay = true;
          v.playsInline = true;
          v.src = mediaUrl(a.hash, a.mime);
          v.style.width = item.style.width || "100%";
          v.style.height = item.style.height || "auto";
          item.replaceWith(v);
        });
      } else if (kind === "gif" && !item.classList.contains("playing")) {
        item.classList.add("playing");
        loadFull(() => show(a.hash, a.mime));
      } else if (onOpen) {
        onOpen();
      } else {
        openLightbox(m, a);
      }
    });
    return item;
  }

  function attachmentsBlock(m) {
    const n = m.attachments.length;
    const wrap = el("div", `attachments${n === 1 ? " single" : ` grid n${Math.min(n, 4)}`}`);
    for (const a of m.attachments) wrap.append(mediaItem(m, a, { single: n === 1 }));
    return wrap;
  }

  function previewCard(m, p) {
    if (p.direct && p.image) {
      const wrap = el("div", "attachments single");
      wrap.append(mediaItem(m, p.image, { single: true, direct: true }));
      return wrap;
    }
    const card = el("div", "link-card" + (p.image && p.large_image ? " large" : ""));
    const text = el("div", "link-text");
    // The site name comes from the sender, so it could claim to be any
    // site: show where the link really goes beside it.
    const host = hostOf(p.url);
    const site = p.site_name && p.site_name.toLowerCase() !== host.toLowerCase()
      ? `${p.site_name} · ${host}`
      : host || p.site_name;
    if (site) text.append(el("div", "link-site", site));
    if (p.title) {
      const t = el("a", "link-title", p.title);
      t.href = p.url;
      t.title = p.url;
      text.append(t);
    }
    if (p.description) text.append(el("div", "link-desc", p.description));
    card.append(text);
    if (p.image) {
      // Clicking a page's small image opens the page, like the title does.
      const onOpen = p.large_image ? undefined : () => openLink(p.url);
      const item = mediaItem(m, p.image, { single: !!p.large_image, onOpen });
      item.classList.add("link-image");
      card.append(item);
    }
    return card;
  }

  // Fills a message's content: text, media, then link previews.
  function renderMessage(m, content) {
    const atts = m.attachments ?? [];
    const previews = m.previews ?? [];
    let body = m.body ?? "";
    // A message that is only a link to a GIF or image shows just the media.
    if (previews.length === 1 && previews[0].direct && body.trim() === previews[0].url) body = "";
    if (body) {
      const b = el("div", "body");
      b.append(linkify(body));
      content.append(b);
    }
    if (atts.length) content.append(attachmentsBlock(m));
    for (const p of previews) content.append(previewCard(m, p));
  }

  // ---- lightbox ----

  function openLightbox(m, a) {
    const box = document.getElementById("lightbox-body");
    box.replaceChildren();
    const img = el("img");
    img.alt = a.name || "";
    const shown = a.thumbnail ?? a;
    // Show the still at once, then the full photo when it is here.
    if (have.has(shown.hash)) img.src = mediaUrl(shown.hash, shown.mime);
    box.append(img);
    const bar = el("div", "media-progress lightbox-progress");
    bar.hidden = true;
    box.append(bar);
    trackProgress(a.hash, bar);
    ensure(m.server_id, a.hash, a.size, m.author_id)
      .then(() => {
        bar.hidden = true;
        img.src = mediaUrl(a.hash, a.mime);
      })
      .catch((e) => {
        bar.hidden = true;
        showError(e);
      });
    const cap = document.getElementById("lightbox-caption");
    cap.textContent = [a.name, a.width && a.height ? `${a.width}×${a.height}` : "", fmtBytes(a.size)]
      .filter(Boolean)
      .join(" · ");
    /** @type {HTMLDialogElement} */ (document.getElementById("lightbox")).showModal();
  }

  document.getElementById("lightbox").addEventListener("click", (e) => {
    const t = /** @type {Element} */ (e.target);
    if (t.id === "lightbox" || t.id === "lightbox-body") /** @type {HTMLDialogElement} */ (e.currentTarget).close();
  });

  return { renderMessage, mediaUrl, fmtBytes, kindOf, findUrls };
})();
