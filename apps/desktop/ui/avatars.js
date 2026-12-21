// Avatars, initials and icons: how people and Beacons look wherever they
// appear (sidebar, feed, members, call tiles).

function initials(name) {
  const words = name.trim().split(/\s+/).filter(Boolean);
  return (words.length > 1 ? words[0][0] + words[1][0] : name.slice(0, 2)).toUpperCase();
}

// A stable hue per id, so a person or server keeps its color everywhere.
function hue(id) {
  let h = 0;
  for (const c of String(id)) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  return h % 360;
}

// Profile photos are JPEGs this device re-encoded itself (see avatar.rs),
// served from the media store.
const photoBase = window.__TAURI__.core.convertFileSrc("", "beacon-media");
const photoUrl = (hash) => `${photoBase}${hash}?t=image%2Fjpeg`;

// Shows a person's photo if they have one, else their initials. Remembers
// who it is for, so refreshAvatars() can update it when the photo changes.
function avatar(el, id, name) {
  el.dataset.avatarId = id;
  el.dataset.avatarName = name ?? "";
  el.style.setProperty("--hue", String(hue(id)));
  const photo = state.avatars.get(id);
  el.classList.toggle("photo", !!photo);
  if (photo) {
    el.textContent = "";
    el.style.backgroundImage = `url("${photoUrl(photo)}")`;
  } else {
    el.textContent = name ? initials(name) : "";
    el.style.removeProperty("background-image");
  }
  return el;
}

// Repaints every avatar of `id` on screen, and call tiles' backdrops.
function refreshAvatars(id) {
  const sel = `[data-avatar-id="${CSS.escape(id)}"]`;
  for (const el of /** @type {NodeListOf<HTMLElement>} */ (document.querySelectorAll(`.avatar${sel}`))) avatar(el, id, el.dataset.avatarName);
  for (const el of document.querySelectorAll(`.tile${sel}`)) tilePhoto(el, id);
}

// A call tile shows a dimmed, blurred copy of the person's photo behind
// their avatar while their camera is off.
function tilePhoto(el, id) {
  el.dataset.avatarId = id;
  const photo = state.avatars.get(id);
  el.classList.toggle("has-photo", !!photo);
  if (photo) el.style.setProperty("--photo", `url("${photoUrl(photo)}")`);
  else el.style.removeProperty("--photo");
}

function setAvatar(id, hash) {
  if (hash) state.avatars.set(id, hash);
  else state.avatars.delete(id);
  refreshAvatars(id);
}

function newAvatar(id, name, cls = "") {
  const el = document.createElement("span");
  el.className = "avatar " + cls;
  el.setAttribute("aria-hidden", "true");
  return avatar(el, id, name);
}

// An icon from the sprite in index.html; `cls` adds classes such as "sm".
function svgIcon(name, cls = "") {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("class", cls ? `icon ${cls}` : "icon");
  svg.setAttribute("aria-hidden", "true");
  const use = document.createElementNS(ns, "use");
  use.setAttribute("href", `#i-${name}`);
  svg.append(use);
  return svg;
}

// Swaps the icon inside a button, e.g. "mic" for "mic-off".
function setIcon(btn, name) {
  btn.querySelector("use").setAttribute("href", "#i-" + name);
}
