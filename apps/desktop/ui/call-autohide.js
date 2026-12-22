// Hides the call controls while you watch: they fade out when the pointer
// leaves the call view or rests for a moment, and come back as soon as it
// moves over the call again. They stay while the pointer or keyboard focus
// is on them, or while the soundboard or Layout menu is open.
//
// Loaded after call.js and soundboard.js; uses main.js's $.

(() => {
  // How long the pointer can rest over the call before the controls hide.
  const IDLE_MS = 2500;

  const view = $("call");
  const bar = view.querySelector(".call-controls");
  let timer = null;

  const pinned = () => bar.matches(":hover, :focus-within") || !$("soundboard").hidden || !$("layout-menu").hidden;

  function show() {
    view.classList.remove("controls-hidden");
    clearTimeout(timer);
    timer = setTimeout(hide, IDLE_MS);
  }

  function hide() {
    clearTimeout(timer);
    if (view.hidden) return;
    // Wait for whatever keeps them up to end.
    if (pinned()) timer = setTimeout(hide, IDLE_MS);
    else view.classList.add("controls-hidden");
  }

  view.addEventListener("pointermove", show);
  view.addEventListener("pointerdown", show);
  // Lifting a finger isn't leaving.
  view.addEventListener("pointerleave", (e) => e.pointerType === "mouse" && hide());
  bar.addEventListener("focusin", show);
  // Joining (or coming back to) the call shows them for a moment.
  new MutationObserver(() => {
    if (!view.hidden) show();
  }).observe(view, { attributes: true, attributeFilter: ["hidden"] });
})();
