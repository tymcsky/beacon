// How the call's tiles are laid out. Only changes what you see.
//
// Grid: tiles pack into 16:9 cells (TileGrid picks how many fit across).
// A screenshare you watch starts 2x2 cells, everything else 1x1; drag a
// tile's corner to give it more or fewer cells, and drag the tile itself to
// move it. A screenshare you don't watch always stays one cell.
//
// Focus: clicking a tile makes it fill the call view, with everyone else in
// a strip beside it, or below it on a tall or narrow window (a vertical
// monitor). The Layout menu can pin the strip to either side, and the edge
// between the two can be dragged. Dropping a strip tile on the focused one
// swaps them.
//
// Loaded after tile-grid.js, call-layout-drag.js and call-layout-menu.js,
// and before call.js, which creates one of these for its tile box. Uses
// main.js's $.

const CallLayout = (() => {
  const PREFS_KEY = "beacon.callLayout";
  const STRIP_SIDES = ["auto", "side", "bottom"];
  // Under this width the strip goes below on "auto", as it did before.
  const NARROW = 720;
  // The strip can take between this and most of the call view.
  const MIN_STRIP = 96;
  const MAX_STRIP_SHARE = 0.7;
  // The strip's share of the height when below, unless there is more room.
  const DEFAULT_STRIP_BELOW = 0.18;
  // Tallest a tile can be made, in cells.
  const MAX_SPAN_ROWS = 4;
  const ONE = { w: 1, h: 1 };

  function loadPrefs() {
    const prefs = { strip: "auto", stripSize: { side: null, bottom: null } };
    try {
      const saved = JSON.parse(localStorage.getItem(PREFS_KEY));
      if (STRIP_SIDES.includes(saved?.strip)) prefs.strip = saved.strip;
      for (const k of ["side", "bottom"]) {
        const f = saved?.stripSize?.[k];
        if (typeof f === "number" && f > 0 && f <= MAX_STRIP_SHARE) prefs.stripSize[k] = f;
      }
    } catch {
      // unset or damaged: defaults
    }
    return prefs;
  }

  // A screenshare you watch starts large: 2x2 cells, or 1x2 for a screen
  // that is taller than wide. Everything else starts at one cell.
  function defaultSpan(w) {
    if (!w.screen || w.mine || !w.watched) return ONE;
    const info = w.peer?.state.screen;
    return info && info.height > info.width ? { w: 1, h: 2 } : { w: 2, h: 2 };
  }

  // A screenshare you don't watch shows only "Click to watch": keep it small.
  const fixedSize = (w) => !!w.screen && !w.mine && !w.watched;

  // box: the #tiles element. tiles: Map of tile key -> element, owned by
  // call.js. wantedTiles(): the tiles the call shows, in default order.
  // render(): redraws the call. resized(): tiles changed size on screen.
  function create({ box, tiles, wantedTiles, render, resized }) {
    const layout = {
      focus: null,
      order: null, // tile keys, once you've dragged
      spans: new Map(), // tile key -> { w, h } you picked
      locked: null, // grid geometry held still while a corner is dragged
      prefs: loadPrefs(),
    };
    let shown = []; // the wanted tiles, as last placed
    let grid = null; // { cols, rows, cellWidth, cellHeight, gap } of the shown grid
    let shownSig = "";
    let strip = null; // the column (or row) of other tiles while one is focused
    let handle = null; // the edge between the focused tile and the strip

    const spanOf = (w) => (fixedSize(w) ? ONE : (layout.spans.get(w.key) ?? defaultSpan(w)));

    function setFocus(key) {
      if (layout.focus === key) return;
      layout.focus = key;
      render();
      if (key) tiles.get(key)?.focus({ preventScroll: true });
    }

    function toggleFocus(key) {
      setFocus(layout.focus === key ? null : key);
    }

    // The tiles we want, in the order you dragged them into. Tiles you haven't
    // placed yet (someone joined, a share started) keep their default spot.
    function arrange(want) {
      if (!layout.order) return want;
      const pos = new Map(layout.order.map((k, i) => [k, i]));
      const out = want.filter((w) => pos.has(w.key)).sort((a, b) => pos.get(a.key) - pos.get(b.key));
      want.forEach((w, i) => {
        if (!pos.has(w.key)) out.splice(Math.min(i, out.length), 0, w);
      });
      return out;
    }

    function moveTile(key, target) {
      const keys = arrange(wantedTiles()).map((w) => w.key);
      const from = keys.indexOf(key);
      const to = keys.indexOf(target);
      if (from < 0 || to < 0 || from === to) return;
      keys.splice(from, 1);
      keys.splice(to, 0, key);
      layout.order = keys;
      slideInto(key, render);
    }

    // Slide the other tiles into their new places instead of jumping.
    function slideInto(still, change) {
      const before = new Map();
      for (const [k, el] of tiles) if (k !== still) before.set(el, el.getBoundingClientRect());
      change();
      for (const [el, r] of before) {
        const n = el.getBoundingClientRect();
        const dx = r.left - n.left;
        const dy = r.top - n.top;
        if (!dx && !dy) continue;
        el.animate([{ transform: `translate(${dx}px, ${dy}px)` }, { transform: "none" }], {
          duration: 180,
          easing: "cubic-bezier(0.2, 0, 0, 1)",
        });
      }
    }

    function setSpan(key, span) {
      const w = shown.find((t) => t.key === key);
      if (!w || fixedSize(w)) return;
      const was = spanOf(w);
      if (was.w === span.w && was.h === span.h) return;
      layout.spans.set(key, span);
      slideInto(key, render);
    }

    // One cell bigger or smaller each way, from the keyboard.
    function growSpan(key, by) {
      const w = shown.find((t) => t.key === key);
      if (!w || !grid) return;
      const s = TileGrid.clampSpan(spanOf(w), grid.cols);
      const clamp = (n, max) => Math.max(1, Math.min(max, n + by));
      setSpan(key, { w: clamp(s.w, grid.cols), h: clamp(s.h, MAX_SPAN_ROWS) });
    }

    function resetSpan(key) {
      if (layout.spans.delete(key)) slideInto(key, render);
    }

    // Hold the grid's columns and cell size still while a corner is dragged,
    // so the cells under the pointer don't change size as the tile grows.
    function lockGrid(on) {
      layout.locked = on ? grid : null;
      if (!on) render();
    }

    // ---- placing tiles ----

    // Put each wanted tile's element where it belongs: the focused one first,
    // the others in the strip, or all of them in the grid.
    function place(want) {
      shown = want;
      const focused = want.find((w) => w.key === layout.focus);
      if (!focused || fixedSize(focused)) layout.focus = null;
      const focus = layout.focus;
      box.classList.toggle("focused", !!focus);
      if (focus && !strip) makeStrip();
      let inBox = focus ? 1 : 0;
      let inStrip = 0;
      for (const w of want) {
        const el = tiles.get(w.key);
        addGrip(el);
        el.classList.toggle("focus", w.key === focus);
        el.classList.toggle("fixed-size", fixedSize(w));
        if (w.key === focus) {
          if (box.firstElementChild !== el) box.prepend(el);
        } else if (focus) {
          if (strip.children[inStrip] !== el) strip.insertBefore(el, strip.children[inStrip] ?? null);
          inStrip++;
        } else {
          if (box.children[inBox] !== el) box.insertBefore(el, box.children[inBox] ?? null);
          inBox++;
        }
      }
      if (focus) {
        if (box.children[1] !== strip) box.insertBefore(strip, box.children[1] ?? null);
        if (box.children[2] !== handle) box.insertBefore(handle, box.children[2] ?? null);
        strip.hidden = handle.hidden = inStrip === 0;
      } else {
        strip?.remove();
        handle?.remove();
      }
      fitLayout();
    }

    function makeStrip() {
      strip = document.createElement("div");
      strip.className = "tile-strip";
      handle = document.createElement("div");
      handle.className = "strip-handle";
      handle.title = "Drag to resize. Double-click to reset.";
      handle.addEventListener("pointerdown", (e) => dragging.onHandleDown(e));
      handle.addEventListener("dblclick", () => setStripSize(null));
    }

    function addGrip(el) {
      if (el.querySelector(".tile-grip")) return;
      const grip = document.createElement("div");
      grip.className = "tile-grip";
      grip.title = "Drag to resize. Double-click to reset.";
      grip.addEventListener("pointerdown", (e) => dragging.onGripDown(e));
      grip.addEventListener("dblclick", (e) => {
        e.stopPropagation();
        resetSpan(el.dataset.key);
      });
      el.append(grip);
    }

    // Size the grid or the strip to the box as it is now.
    function fitLayout() {
      if (layout.focus) fitStrip();
      else fitGrid();
      const sig = JSON.stringify([layout.focus, grid, box.style.getPropertyValue("--strip-size"), box.className]);
      if (sig !== shownSig) {
        shownSig = sig;
        resized();
      }
    }

    function fitGrid() {
      for (const p of ["--strip-size", "grid-template-columns", "grid-auto-rows"]) box.style.removeProperty(p);
      box.classList.remove("strip-below");
      if (!shown.length) return;
      const gap = parseFloat(getComputedStyle(box).columnGap) || 0;
      const spans = shown.map(spanOf);
      const g = layout.locked ?? { ...TileGrid.fit({ width: box.clientWidth, height: box.clientHeight, gap, spans }), gap };
      grid = g;
      box.style.gridTemplateColumns = `repeat(${g.cols}, ${g.cellWidth}px)`;
      box.style.gridAutoRows = `${g.cellHeight}px`;
      shown.forEach((w, i) => {
        const s = TileGrid.clampSpan(spans[i], g.cols);
        const el = tiles.get(w.key);
        el.style.gridColumn = `span ${s.w}`;
        el.style.gridRow = `span ${s.h}`;
      });
    }

    const stripBelow = () =>
      layout.prefs.strip === "bottom" ||
      (layout.prefs.strip === "auto" && (box.clientHeight > box.clientWidth || box.clientWidth < NARROW));

    function fitStrip() {
      grid = null;
      box.style.removeProperty("grid-template-columns");
      box.style.removeProperty("grid-auto-rows");
      for (const el of tiles.values()) {
        el.style.removeProperty("grid-column");
        el.style.removeProperty("grid-row");
      }
      const below = stripBelow();
      box.classList.toggle("strip-below", below);
      strip.style.removeProperty("grid-template-columns");
      strip.style.removeProperty("grid-auto-rows");
      if (below) fitStripBelow();
      else {
        const share = layout.prefs.stripSize.side;
        const width = Math.min(share * box.clientWidth, MAX_STRIP_SHARE * box.clientWidth);
        if (share) box.style.setProperty("--strip-size", `${Math.round(Math.max(MIN_STRIP, width))}px`);
        else box.style.removeProperty("--strip-size");
      }
    }

    // Below the focused tile, the strip gets the height a 16:9 picture leaves
    // free (on a vertical monitor, a lot of it), and its tiles
    // form a small grid of their own.
    function fitStripBelow() {
      const gap = parseFloat(getComputedStyle(box).rowGap) || 0;
      const room = box.clientHeight;
      const share = layout.prefs.stripSize.bottom;
      const free = room - (box.clientWidth * 9) / 16 - gap;
      const size = share ? share * room : Math.max(DEFAULT_STRIP_BELOW * room, free);
      const height = Math.round(Math.max(MIN_STRIP, Math.min(size, room * MAX_STRIP_SHARE)));
      box.style.setProperty("--strip-size", `${height}px`);
      const spans = shown.filter((w) => w.key !== layout.focus).map(() => ONE);
      if (!spans.length) return;
      const g = TileGrid.fit({ width: box.clientWidth, height, gap, spans });
      strip.style.gridTemplateColumns = `repeat(${g.cols}, ${g.cellWidth}px)`;
      strip.style.gridAutoRows = `${g.cellHeight}px`;
    }

    // px: how far the strip reaches from its edge of the box, or null for
    // the default size.
    function setStripSize(px, save = true) {
      const below = stripBelow();
      const room = below ? box.clientHeight : box.clientWidth;
      layout.prefs.stripSize[below ? "bottom" : "side"] =
        px === null || room <= 0 ? null : Math.max(MIN_STRIP, Math.min(room * MAX_STRIP_SHARE, px)) / room;
      if (save) savePrefs();
      fitLayout();
    }

    function setStripSide(side) {
      if (!STRIP_SIDES.includes(side)) return;
      layout.prefs.strip = side;
      savePrefs();
      fitLayout();
    }

    function savePrefs() {
      localStorage.setItem(PREFS_KEY, JSON.stringify(layout.prefs));
    }

    // ---- wiring ----

    const dragging = CallLayoutDrag.create({
      box,
      layout,
      grid: () => grid,
      maxRows: MAX_SPAN_ROWS,
      setFocus,
      toggleFocus,
      moveTile,
      setSpan,
      lockGrid,
      stripBelow,
      setStripSize,
      savePrefs,
    });

    new ResizeObserver(fitLayout).observe(box);

    document.addEventListener("keydown", (e) => {
      if (e.key !== "Escape" || !layout.focus || $("call").hidden) return;
      if (document.querySelector("dialog[open]") || /** @type {Element} */ (e.target).closest?.("input, textarea")) return;
      if (!$("layout-menu").hidden) return;
      setFocus(null);
    });

    // + and - on a tile in the grid give it a cell more or less each way.
    box.addEventListener("keydown", (e) => {
      const el = e.target.closest?.(".tile");
      if (!el || layout.focus || e.ctrlKey || e.altKey || e.metaKey) return;
      const by = { "+": 1, "=": 1, "-": -1 }[e.key];
      if (!by) return;
      e.preventDefault();
      growSpan(el.dataset.key, by);
    });

    // Leaving the call forgets where tiles were; the strip settings stay.
    function reset() {
      layout.focus = null;
      layout.order = null;
      layout.spans.clear();
    }

    // Put tiles back in their default order and sizes.
    function resetArrangement() {
      layout.order = null;
      layout.spans.clear();
      render();
    }

    CallLayoutMenu.create({ stripSide: () => layout.prefs.strip, setStripSide, resetArrangement });

    return { setFocus, toggleFocus, arrange, place, reset, onTileDown: dragging.onTileDown, focused: () => layout.focus };
  }

  return { create };
})();
