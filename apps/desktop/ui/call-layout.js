// How the call's tiles are laid out: focus one tile, drag tiles around.
//
// Clicking a tile focuses it: it takes most of the call view and everyone
// else moves to a strip beside it. Dragging a tile moves it; in focus mode,
// dropping a strip tile on the big one (or the big one on a strip tile)
// swaps which one is focused. All of it only changes what you see.
//
// Loaded before call.js, which creates one of these for its tile box and
// hands over its tile elements; uses main.js's $.

const CallLayout = (() => {
  // box: the #tiles element. tiles: Map of tile key -> element, owned by
  // call.js. wantedTiles(): the tiles the call shows, in default order.
  // render(): redraws the call.
  function create({ box, tiles, wantedTiles, render }) {
    const layout = { focus: null, order: null }; // order: tile keys, once you've dragged
    let strip = null; // the column of other tiles while one is focused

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
      // Slide the other tiles into their new places instead of jumping.
      const before = new Map();
      for (const [k, el] of tiles) if (k !== key) before.set(el, el.getBoundingClientRect());
      render();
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

    // A picture of the tile that follows the pointer while the real one waits
    // in the layout. Video can't be cloned, so draw its current frame.
    function dragGhost(el) {
      const r = el.getBoundingClientRect();
      const ghost = el.cloneNode(true);
      ghost.classList.remove("speaking", "focus");
      ghost.classList.add("drag-ghost");
      ghost.removeAttribute("tabindex");
      ghost.querySelector(".tile-actions")?.remove();
      const src = el.querySelectorAll("video, canvas");
      ghost.querySelectorAll("video, canvas").forEach((node, i) => {
        const from = src[i];
        const c = document.createElement("canvas");
        c.width = from.videoWidth || from.width || 1;
        c.height = from.videoHeight || from.height || 1;
        try {
          c.getContext("2d").drawImage(from, 0, 0, c.width, c.height);
        } catch {
          // nothing to draw yet
        }
        if (from.classList.contains("mirror")) c.style.transform = "scaleX(-1)";
        node.replaceWith(c);
      });
      Object.assign(ghost.style, { left: `${r.left}px`, top: `${r.top}px`, width: `${r.width}px`, height: `${r.height}px` });
      document.body.append(ghost);
      return ghost;
    }

    let drag = null;

    function onTileDown(e) {
      if (e.button !== 0 || drag) return;
      if (e.target.closest(".tile-actions, .tile-paused, button, input")) return;
      const el = e.currentTarget;
      drag = { el, key: el.dataset.key, x: e.clientX, y: e.clientY, moved: false, ghost: null, drop: null };
      el.setPointerCapture(e.pointerId);
      el.addEventListener("pointermove", onTileMove);
      el.addEventListener("pointerup", onTileUp);
      el.addEventListener("lostpointercapture", onTileUp);
    }

    function setDropTarget(el) {
      if (drag.drop === el) return;
      drag.drop?.classList.remove("drop-target");
      drag.drop = el;
      el?.classList.add("drop-target");
    }

    function onTileMove(e) {
      if (!drag) return;
      const dx = e.clientX - drag.x;
      const dy = e.clientY - drag.y;
      if (!drag.moved) {
        if (Math.hypot(dx, dy) < 6) return;
        drag.moved = true;
        drag.ghost = dragGhost(drag.el);
        drag.el.classList.add("drag-source");
        box.classList.add("dragging");
      }
      drag.ghost.style.transform = `translate(${dx}px, ${dy}px) scale(1.03)`;

      const over = document.elementFromPoint(e.clientX, e.clientY)?.closest("#tiles .tile");
      if (!over || over === drag.el || over.getAnimations().length) {
        if (!over || over !== drag.drop) setDropTarget(null);
        return;
      }
      // Between the focused tile and the strip: swap focus when dropped.
      const focus = layout.focus;
      if (focus && (over.dataset.key === focus || drag.key === focus)) {
        setDropTarget(over);
        return;
      }
      setDropTarget(null);
      moveTile(drag.key, over.dataset.key);
    }

    function onTileUp(e) {
      if (!drag || (e.type === "pointerup" && e.button !== 0)) return;
      const d = drag;
      drag = null;
      d.el.removeEventListener("pointermove", onTileMove);
      d.el.removeEventListener("pointerup", onTileUp);
      d.el.removeEventListener("lostpointercapture", onTileUp);
      if (!d.moved) {
        if (e.type === "pointerup") toggleFocus(d.key);
        return;
      }
      box.classList.remove("dragging");
      d.drop?.classList.remove("drop-target");
      if (d.drop && e.type === "pointerup") {
        setFocus(d.key === layout.focus ? d.drop.dataset.key : d.key);
      }
      d.el.classList.remove("drag-source");
      // Settle the picture into the tile's place, then drop it.
      const from = d.ghost.getBoundingClientRect();
      const to = d.el.getBoundingClientRect();
      d.ghost
        .animate(
          [
            { transform: d.ghost.style.transform, opacity: 1 },
            {
              transform: `translate(${to.left - parseFloat(d.ghost.style.left)}px, ${to.top - parseFloat(d.ghost.style.top)}px) scale(${to.width / (from.width / 1.03)}, ${to.height / (from.height / 1.03)})`,
              opacity: 0,
            },
          ],
          { duration: 160, easing: "cubic-bezier(0.2, 0, 0, 1)" },
        )
        .finished.finally(() => d.ghost.remove());
    }

    document.addEventListener("keydown", (e) => {
      if (e.key !== "Escape" || !layout.focus || $("call").hidden) return;
      if (document.querySelector("dialog[open]") || e.target.closest?.("input, textarea")) return;
      setFocus(null);
    });

    // Put each wanted tile's element where it belongs: the focused one first,
    // the others in the strip beside it, or all of them in the grid.
    function place(want) {
      if (layout.focus && !want.some((w) => w.key === layout.focus)) layout.focus = null;
      const focus = layout.focus;
      box.classList.toggle("focused", !!focus);
      if (focus && !strip) {
        strip = document.createElement("div");
        strip.className = "tile-strip";
      }
      let inBox = focus ? 1 : 0;
      let inStrip = 0;
      for (const w of want) {
        const el = tiles.get(w.key);
        el.classList.toggle("focus", w.key === focus);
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
        strip.hidden = inStrip === 0;
      } else strip?.remove();
    }

    // Leaving the call forgets the layout.
    function reset() {
      layout.focus = null;
      layout.order = null;
    }

    return { setFocus, toggleFocus, arrange, place, reset, onTileDown, focused: () => layout.focus };
  }

  return { create };
})();
