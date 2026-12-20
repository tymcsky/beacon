// The in-game overlay: who's in the call, lit up while they talk. The main
// window sends the call's state through Rust; this page only draws it.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const list = document.getElementById("people");

// No webview right-click menu (back, refresh, inspect) on the overlay.
document.addEventListener("contextmenu", (e) => e.preventDefault());

function render(view) {
  const corner = view?.corner ?? "top-left";
  document.body.classList.toggle("bottom", corner.startsWith("bottom"));
  document.body.classList.toggle("right", corner.endsWith("right"));
  let members = view?.members ?? [];
  if (view?.only_speaking) members = members.filter((m) => m.speaking);
  list.replaceChildren(
    ...members.map((m) => {
      const li = document.createElement("li");
      li.className = "person" + (m.speaking ? " speaking" : "");
      const av = document.createElement("span");
      av.className = "avatar";
      av.style.setProperty("--hue", m.hue);
      if (m.photo) av.style.backgroundImage = `url("${m.photo}")`;
      else av.textContent = m.initials;
      const name = document.createElement("span");
      name.className = "name";
      name.textContent = m.name;
      li.append(av, name);
      if (m.muted) {
        const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
        svg.setAttribute("class", "muted-icon");
        const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
        use.setAttribute("href", "#i-mic-off");
        svg.append(use);
        li.append(svg);
      }
      return li;
    }),
  );
}

listen("overlay:state", ({ payload }) => render(payload));
invoke("overlay_state").then(render).catch(() => {});
