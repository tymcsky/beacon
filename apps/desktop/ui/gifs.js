// The GIF picker: every GIF shared in your servers, searchable, with stars.
//
// There is no outside GIF service. The library is built from chat history
// already on this device, so it grows as your groups post GIFs (attached
// files and links straight to a .gif). Picking one sends it at once, as its
// own message, without uploading anything new: the message names the same
// file, which this device fetches first if it doesn't have it yet.
//
// Loaded after media.js; uses MediaUI.

const GifPicker = (() => {
  const { invoke } = window.__TAURI__.core;
  const { mediaUrl, ensure, fmtBytes } = MediaUI;

  const STARS_KEY = "beacon.gifStars";
  const AUTO_GIF = 15 * 1024 * 1024; // keep in step with media.js
  const PAGE = 60; // tiles added at a time as the grid scrolls

  const picker = $("gif-picker");
  const grid = $("gif-grid");
  const search = $("gif-search");
  const empty = $("gif-empty");
  const btn = $("gif-btn");

  let library = []; // newest first, from gif_library
  let tab = "all";
  let shown = []; // what the grid lists right now
  let rendered = 0; // how many of `shown` have tiles

  // hash -> library entry, kept so starred GIFs survive history trimming.
  let stars = {};
  try {
    stars = JSON.parse(localStorage.getItem(STARS_KEY) || "{}") || {};
  } catch {
    stars = {};
  }
  const saveStars = () => localStorage.setItem(STARS_KEY, JSON.stringify(stars));

  function el(tag, cls, text) {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  }

  // ---- opening and closing ----

  function isOpen() {
    return !picker.hidden;
  }

  async function open() {
    if (!state.current) return;
    picker.hidden = false;
    btn.classList.add("active");
    btn.setAttribute("aria-expanded", "true");
    search.value = "";
    search.focus();
    try {
      library = await invoke("gif_library");
    } catch (e) {
      library = [];
      showError(e);
    }
    // Starred entries that show up in history again get its fresher details.
    for (const g of library) {
      if (stars[g.attachment.hash]) stars[g.attachment.hash] = g;
    }
    saveStars();
    refresh();
  }

  function close() {
    if (!isOpen()) return;
    picker.hidden = true;
    btn.classList.remove("active");
    btn.setAttribute("aria-expanded", "false");
    grid.replaceChildren();
  }

  btn.addEventListener("click", (e) => {
    e.stopPropagation();
    isOpen() ? close() : open();
  });

  document.addEventListener("mousedown", (e) => {
    if (isOpen() && !picker.contains(e.target) && !btn.contains(e.target)) close();
  });

  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && isOpen()) {
      e.preventDefault();
      close();
      $("message-input").focus();
    }
  });

  for (const t of picker.querySelectorAll(".gif-tab")) {
    t.addEventListener("click", () => {
      tab = t.dataset.tab;
      for (const o of picker.querySelectorAll(".gif-tab")) {
        o.classList.toggle("active", o === t);
        o.setAttribute("aria-selected", String(o === t));
      }
      refresh();
      search.focus();
    });
  }

  // ---- searching ----

  function matches(g, words) {
    const hay = `${g.text}\n${g.author_name}`.toLowerCase();
    return words.every((w) => hay.includes(w));
  }

  let searchTimer;
  search.addEventListener("input", () => {
    clearTimeout(searchTimer);
    searchTimer = setTimeout(refresh, 120);
  });

  search.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      if (shown.length) send(shown[0]);
    } else if (e.key === "ArrowDown") {
      e.preventDefault();
      grid.querySelector(".gif-tile")?.focus();
    }
  });

  function refresh() {
    const words = search.value.toLowerCase().split(/\s+/).filter(Boolean);
    const source =
      tab === "starred"
        ? Object.values(stars).sort((a, b) => b.sent_at_ms - a.sent_at_ms)
        : library;
    shown = source.filter((g) => matches(g, words));
    grid.replaceChildren();
    grid.scrollTop = 0;
    rendered = 0;
    renderMore();

    empty.hidden = shown.length > 0;
    grid.hidden = !shown.length;
    if (!shown.length) {
      empty.textContent = words.length
        ? `No GIFs match “${search.value.trim()}”.`
        : tab === "starred"
          ? "Star a GIF to keep it here."
          : "No GIFs yet. GIFs your group posts show up here, so drop one in the chat or paste a link to a .gif.";
    }
  }

  // ---- tiles ----

  // Two columns, each filled by whichever is shorter, so GIFs keep their
  // shape without gaps.
  function columns() {
    let cols = [...grid.children];
    if (cols.length !== 2) {
      grid.replaceChildren(el("div", "gif-col"), el("div", "gif-col"));
      cols = [...grid.children];
    }
    return cols;
  }

  function renderMore() {
    const cols = columns();
    const end = Math.min(shown.length, rendered + PAGE);
    for (; rendered < end; rendered++) {
      const tile = makeTile(shown[rendered]);
      const [a, b] = cols;
      (a.offsetHeight <= b.offsetHeight ? a : b).append(tile);
    }
  }

  grid.addEventListener("scroll", () => {
    if (grid.scrollTop + grid.clientHeight > grid.scrollHeight - 400 && rendered < shown.length) {
      renderMore();
    }
  });

  // Fetches what a tile shows once it scrolls into view: the animated GIF
  // when it's small enough, its still otherwise.
  const lazy = new IntersectionObserver(
    (entries) => {
      for (const e of entries) {
        if (!e.isIntersecting) continue;
        lazy.unobserve(e.target);
        e.target._load?.();
      }
    },
    { root: grid, rootMargin: "300px 0px" },
  );

  function makeTile(g) {
    const a = g.attachment;
    const tile = el("div", "gif-tile loading");
    tile.tabIndex = 0;
    tile.setAttribute("role", "button");
    const who = g.mine ? "you" : g.author_name;
    tile.title = `Shared by ${who}${g.times > 1 ? ` · ${g.times} times` : ""} · ${fmtBytes(a.size)}`;
    tile.setAttribute("aria-label", `Send GIF ${a.name || ""} shared by ${who}`);
    const w = a.width || 4;
    const h = a.height || 3;
    tile.style.aspectRatio = `${w} / ${h}`;

    const img = el("img");
    img.alt = "";
    img.draggable = false;
    img.addEventListener("load", () => tile.classList.remove("loading"));
    tile.append(img);

    const star = el("button", "gif-star");
    star.type = "button";
    const paintStar = () => {
      const on = !!stars[a.hash];
      star.classList.toggle("on", on);
      star.title = on ? "Unstar" : "Star";
      star.setAttribute("aria-label", on ? "Unstar GIF" : "Star GIF");
    };
    paintStar();
    star.append(svgIcon("star"));
    star.addEventListener("click", (e) => {
      e.stopPropagation();
      if (stars[a.hash]) delete stars[a.hash];
      else stars[a.hash] = g;
      saveStars();
      paintStar();
      if (tab === "starred" && !stars[a.hash]) tile.remove();
    });
    tile.append(star);

    const show = (hash, mime) => (img.src = mediaUrl(hash, mime));
    const fail = () => {
      tile.classList.remove("loading");
      tile.classList.add("unavailable");
      tile.title = "Nobody who has this GIF is online right now";
    };
    tile._load = () => {
      const t = a.thumbnail;
      if (a.size <= AUTO_GIF) {
        ensure(g.server_id, a.hash, a.size, g.author_id)
          .then(() => show(a.hash, a.mime))
          .catch(() => {
            if (!t) return fail();
            ensure(g.server_id, t.hash, t.size, g.author_id).then(() => show(t.hash, t.mime), fail);
          });
      } else if (t) {
        ensure(g.server_id, t.hash, t.size, g.author_id).then(() => show(t.hash, t.mime), fail);
      } else {
        fail();
      }
    };
    lazy.observe(tile);

    tile.addEventListener("click", () => send(g));
    tile.addEventListener("keydown", (e) => {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        send(g);
      } else if (e.key.startsWith("Arrow")) {
        e.preventDefault();
        moveFocus(tile, e.key);
      }
    });
    return tile;
  }

  function moveFocus(tile, key) {
    const col = tile.parentElement;
    const cols = [...grid.children];
    const ci = cols.indexOf(col);
    const ri = [...col.children].indexOf(tile);
    let next = null;
    if (key === "ArrowDown") next = col.children[ri + 1];
    if (key === "ArrowUp") next = ri > 0 ? col.children[ri - 1] : null;
    if (key === "ArrowLeft" || key === "ArrowRight") {
      const other = cols[ci === 0 ? 1 : 0];
      // The tile in the other column nearest in height.
      const y = tile.offsetTop;
      let best = null;
      for (const c of other?.children ?? []) {
        if (!best || Math.abs(c.offsetTop - y) < Math.abs(best.offsetTop - y)) best = c;
      }
      next = best;
    }
    if (next) next.focus();
    else if (key === "ArrowUp") search.focus();
  }

  // ---- sending ----

  async function send(g) {
    const serverId = state.current;
    if (!serverId) return;
    const a = g.attachment;
    close();
    $("message-input").focus();
    try {
      // The file (and its still) must be on this device to share it.
      await ensure(g.server_id, a.hash, a.size, g.author_id);
      if (a.thumbnail) await ensure(g.server_id, a.thumbnail.hash, a.thumbnail.size, g.author_id);
    } catch {
      showError("That GIF isn't available right now: nobody who has it is online.");
      return;
    }
    const m = await call("send_message", { serverId, body: "", attachments: [a], previews: [] });
    if (m.server_id === state.current) appendMessage(m);
  }
  return { close };
})();
