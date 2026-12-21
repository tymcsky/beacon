// Color themes: the list behind the Settings picker. Each id matches a
// :root[data-theme] block in themes.css ("ember" is the base in styles.css).
// The swatch colors are only for the picker previews.
//
// Loaded in <head> so the saved theme is set before the first paint.
(() => {
  const KEY = "beacon.theme";
  const THEMES = [
    { id: "ember", name: "Ember", side: "#0c0c0e", main: "#131316", text: "#ededf0", accent: "#d4874f" },
    { id: "midnight", name: "Midnight", side: "#0a0d14", main: "#0f1320", text: "#e6eaf5", accent: "#5b8def" },
    { id: "lagoon", name: "Lagoon", side: "#0a1012", main: "#0e1618", text: "#e4f0ef", accent: "#3cc0b0" },
    { id: "grape", name: "Grape", side: "#0e0b14", main: "#14101c", text: "#ece8f5", accent: "#a07ef0" },
    { id: "rose", name: "Rose", side: "#120c0e", main: "#191114", text: "#f3e9ec", accent: "#e9799b" },
    { id: "mono", name: "OLED", side: "#000000", main: "#0a0a0a", text: "#f0f0f0", accent: "#e8e8e8" },
    { id: "daylight", name: "Daylight", side: "#ebebef", main: "#f7f7f9", text: "#1a1a1f", accent: "#c2622a" },
  ];

  const valid = (id) => THEMES.some((t) => t.id === id);

  function apply(id) {
    if (!valid(id)) id = "ember";
    if (id === "ember") delete document.documentElement.dataset.theme;
    else document.documentElement.dataset.theme = id;
    return id;
  }

  let current = apply(localStorage.getItem(KEY));

  function render(picker) {
    picker.replaceChildren(
      ...THEMES.map((t) => {
        const b = document.createElement("button");
        b.type = "button";
        b.className = "theme-swatch";
        b.setAttribute("role", "radio");
        b.setAttribute("aria-checked", String(t.id === current));
        b.dataset.theme = t.id;

        const preview = document.createElement("span");
        preview.className = "preview";
        const side = document.createElement("i");
        side.style.background = t.side;
        const main = document.createElement("span");
        main.className = "main";
        main.style.background = t.main;
        const line = document.createElement("i");
        line.className = "line";
        line.style.background = t.text;
        const dot = document.createElement("i");
        dot.className = "dot";
        dot.style.background = t.accent;
        main.append(line, dot);
        preview.append(side, main);

        const label = document.createElement("span");
        label.textContent = t.name;
        b.append(preview, label);
        return b;
      }),
    );
  }

  window.addEventListener("DOMContentLoaded", () => {
    const picker = document.getElementById("theme-picker");
    if (!picker) return;
    render(picker);
    // Applies and saves right away, like the device pickers below it.
    picker.addEventListener("click", (e) => {
      const b = /** @type {HTMLElement | null} */ (/** @type {Element} */ (e.target).closest(".theme-swatch"));
      if (!b) return;
      current = apply(b.dataset.theme);
      if (current === "ember") localStorage.removeItem(KEY);
      else localStorage.setItem(KEY, current);
      for (const s of /** @type {HTMLCollectionOf<HTMLElement>} */ (picker.children)) s.setAttribute("aria-checked", String(s.dataset.theme === current));
    });
  });
})();
