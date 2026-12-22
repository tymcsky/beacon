// Beacon on a phone: one panel at a time, and Back.
//
// A narrow screen shows either the list of Beacons ("home") or what was
// picked from it. Loaded in the page's head, so nothing flashes; the
// layout itself is in phone.css.

const Phone = (() => {
  // Or low: a phone on its side.
  const NARROW = "(max-width: 760px), (max-height: 480px)";
  const root = document.documentElement;

  // Android's webview says so in its user agent.
  const on = /\bAndroid\b/.test(navigator.userAgent);
  root.classList.toggle("phone", on);
  // Computers start on the last chat, as there is room for both.
  root.classList.toggle("at-home", on);

  const narrow = () => window.matchMedia(NARROW).matches;
  // Whether the list covers the chat, so nothing in the chat is being read.
  const atHome = () => root.classList.contains("at-home") && narrow();

  // Shows what was picked from the list.
  function leaveHome() {
    root.classList.remove("at-home");
  }

  function goHome() {
    root.classList.add("at-home");
    /** @type {HTMLElement | null} */ (document.activeElement)?.blur();
    // Messages that arrive in the chat now are unread again.
    window.__TAURI__.core.invoke("set_viewing", { id: null, view: "chat" }).catch(() => {});
  }

  // Presses the button that closes something, if that something is open.
  function closeWith(panel, button) {
    const el = document.getElementById(panel);
    if (!el || el.hidden || !el.offsetParent) return false;
    document.getElementById(button).click();
    return true;
  }

  // Android's Back button (MainActivity.kt): closes the topmost thing that
  // is open. False when there is nothing left to close.
  function back() {
    const dialogs = /** @type {NodeListOf<HTMLDialogElement>} */ (document.querySelectorAll("dialog[open]"));
    if (dialogs.length) {
      dialogs[dialogs.length - 1].close();
      return true;
    }
    if (document.fullscreenElement) {
      document.exitFullscreen();
      return true;
    }
    // Menus, and a tile that fills the call, close on Escape.
    const menu = /** @type {HTMLElement | null} */ (document.querySelector(".menu:not([hidden]), .emoji-picker:not([hidden])"));
    if (menu || document.querySelector(".view-call .tiles.focused")) {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
      if (menu) menu.hidden = true;
      return true;
    }
    if (closeWith("soundboard", "sb-close") || closeWith("side-panel", "side-close")) return true;
    if (narrow() && closeWith("members", "toggle-members")) return true;
    if (!narrow() || atHome()) return false;
    goHome();
    return true;
  }

  // Bytes to send with a command. Android's webview can only send text, so
  // there they go as base64; body.rs reads both.
  function packBytes(bytes) {
    if (!on) return bytes;
    // One argument per byte, and there is a limit to those.
    const CHUNK = 0x8000;
    let text = "";
    for (let at = 0; at < bytes.length; at += CHUNK) {
      text += String.fromCharCode(...bytes.subarray(at, at + CHUNK));
    }
    return { base64: btoa(text) };
  }

  document.addEventListener("DOMContentLoaded", () => {
    document.getElementById("go-home").addEventListener("click", goHome);
  });

  return { on, atHome, leaveHome, back, packBytes };
})();

// Android calls this from outside the page's scripts.
Object.assign(window, { Phone });
