// The Layout menu in the call controls: where the strip goes while a tile is
// focused, and a reset for tile sizes and order.
//
// Loaded before call-layout.js, which creates it; uses main.js's $.

const CallLayoutMenu = (() => {
  // stripSide(): "auto" | "side" | "bottom". setStripSide(side) changes it.
  // resetArrangement(): default tile order and sizes.
  function create({ stripSide, setStripSide, resetArrangement }) {
    const menu = $("layout-menu");
    const toggle = $("layout-toggle");

    function open(show) {
      menu.hidden = !show;
      toggle.classList.toggle("on", show);
      toggle.setAttribute("aria-expanded", String(show));
      if (!show) return;
      for (const r of menu.querySelectorAll('input[name="strip-side"]')) r.checked = r.value === stripSide();
    }

    toggle.addEventListener("click", () => open(menu.hidden));
    menu.addEventListener("change", (e) => {
      if (e.target.name === "strip-side") setStripSide(e.target.value);
    });
    $("layout-reset").addEventListener("click", () => {
      resetArrangement();
      open(false);
    });
    document.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && !menu.hidden) open(false);
    });
    // A click anywhere else closes it.
    document.addEventListener("pointerdown", (e) => {
      if (!menu.hidden && !menu.contains(e.target) && !toggle.contains(e.target)) open(false);
    });
    // The menu belongs to the call view: close it when that is hidden.
    new MutationObserver(() => {
      if ($("call").hidden && !menu.hidden) open(false);
    }).observe($("call"), { attributes: true, attributeFilter: ["hidden"] });
  }

  return { create };
})();
