// Dragging in the call's tile layout: moving a tile, resizing it from its
// corner, and resizing the strip beside a focused tile. call-layout.js owns
// the layout; this only turns pointer movement into its changes.
//
// Loaded before call-layout.js.

const CallLayoutDrag = (() => {
  // How far the pointer moves before a press on a tile becomes a drag.
  const DRAG_START_PX = 6;

  // Follows one pointer from a pointerdown until it is let go, on `el`.
  function follow(down, el, { move, end }) {
    el.setPointerCapture(down.pointerId);
    const onMove = (e) => move(e);
    const onEnd = () => {
      el.removeEventListener("pointermove", onMove);
      el.removeEventListener("pointerup", onEnd);
      el.removeEventListener("lostpointercapture", onEnd);
      end();
    };
    el.addEventListener("pointermove", onMove);
    el.addEventListener("pointerup", onEnd);
    el.addEventListener("lostpointercapture", onEnd);
  }

  // ctx: the layout's state and the changes it allows; see call-layout.js.
  function create(ctx) {
    const { box, layout, setFocus, toggleFocus, moveTile } = ctx;

    // ---- moving a tile ----

    // A picture of the tile that follows the pointer while the real one waits
    // in the layout. Video can't be cloned, so draw its current frame.
    function dragGhost(el) {
      const r = el.getBoundingClientRect();
      const ghost = el.cloneNode(true);
      ghost.classList.remove("speaking", "focus");
      ghost.classList.add("drag-ghost");
      ghost.removeAttribute("tabindex");
      ghost.querySelectorAll(".tile-actions, .tile-grip").forEach((n) => n.remove());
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
      if (e.target.closest(".tile-actions, .tile-paused, .tile-grip, button, input")) return;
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
        if (Math.hypot(dx, dy) < DRAG_START_PX) return;
        drag.moved = true;
        drag.ghost = dragGhost(drag.el);
        drag.el.classList.add("drag-source");
        box.classList.add("dragging");
      }
      drag.ghost.style.transform = `translate(${dx}px, ${dy}px) scale(1.03)`;

      const over = /** @type {HTMLElement | null | undefined} */ (document.elementFromPoint(e.clientX, e.clientY)?.closest("#tiles .tile"));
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

    // ---- resizing a tile from its corner ----

    // The tile's span follows the pointer in whole cells.
    function onGripDown(e) {
      const g = ctx.grid();
      if (e.button !== 0 || drag || !g || layout.focus) return;
      e.preventDefault();
      e.stopPropagation();
      const grip = e.currentTarget;
      const el = grip.closest(".tile");
      const start = el.getBoundingClientRect();
      const cells = (px, cell, max) => Math.max(1, Math.min(max, Math.round((px + g.gap) / (cell + g.gap))));
      ctx.lockGrid(true);
      el.classList.add("resizing");
      box.classList.add("resizing");
      follow(e, grip, {
        move(m) {
          ctx.setSpan(el.dataset.key, {
            w: cells(start.width + m.clientX - e.clientX, g.cellWidth, g.cols),
            h: cells(start.height + m.clientY - e.clientY, g.cellHeight, ctx.maxRows),
          });
        },
        end() {
          el.classList.remove("resizing");
          box.classList.remove("resizing");
          ctx.lockGrid(false);
        },
      });
    }

    // ---- resizing the strip ----

    function onHandleDown(e) {
      if (e.button !== 0 || drag) return;
      e.preventDefault();
      const handle = e.currentTarget;
      const below = ctx.stripBelow();
      box.classList.add("resizing-strip");
      follow(e, handle, {
        move(m) {
          const r = box.getBoundingClientRect();
          ctx.setStripSize(below ? r.bottom - m.clientY : r.right - m.clientX, false);
        },
        end() {
          box.classList.remove("resizing-strip");
          ctx.savePrefs();
        },
      });
    }

    return { onTileDown, onGripDown, onHandleDown };
  }

  return { create };
})();
