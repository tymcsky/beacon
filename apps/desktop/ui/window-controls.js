// Beacon's own title bar. The system one is turned off (decorations: false
// in tauri.conf.json), so the top bar and the logo move the window, a
// double-click there maximizes it, and the buttons at the top right
// minimize, maximize and close it. Close asks the window to close, so it
// still goes to the tray like the system button did.

const WindowControls = (() => {
  // Pressing one of these starts its own action, never a window drag.
  const INTERACTIVE = "button, a, input, select, textarea, label, [contenteditable], [role='button'], [tabindex]";

  // Whether a press on `target` should move the window: it is inside an
  // area marked data-window-drag and not on something you can click.
  function startsDrag(target) {
    if (!target || typeof target.closest !== "function") return false;
    return target.closest("[data-window-drag]") !== null && target.closest(INTERACTIVE) === null;
  }

  function init() {
    const win = window.__TAURI__.window.getCurrentWindow();
    const maxBtn = document.getElementById("window-max");

    document.getElementById("window-min").addEventListener("click", () => win.minimize());
    maxBtn.addEventListener("click", () => win.toggleMaximize());
    document.getElementById("window-close").addEventListener("click", () => win.close());

    document.addEventListener("mousedown", (e) => {
      if (e.button !== 0 || !startsDrag(e.target)) return;
      e.preventDefault();
      if (e.detail === 2) win.toggleMaximize();
      else win.startDragging();
    });

    // Show restore or maximize to match the window's state.
    async function syncMaximized() {
      const max = await win.isMaximized().catch(() => false);
      const label = max ? "Restore" : "Maximize";
      maxBtn.title = label;
      maxBtn.setAttribute("aria-label", label);
      maxBtn.querySelector("use").setAttribute("href", max ? "#i-win-restore" : "#i-win-max");
    }
    win.onResized(syncMaximized);
    syncMaximized();
  }

  if (typeof window !== "undefined" && window.__TAURI__ && !Phone.on) init();

  return { startsDrag };
})();

if (typeof module !== "undefined") module.exports = WindowControls;
