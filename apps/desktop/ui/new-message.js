// "New message": search everyone from your Beacons and start a direct
// message with them. Opens from the + beside "Direct messages", or with
// Ctrl+K from anywhere.

const NewMessage = (() => {
  // People whose name or shared Beacons contain the query, those whose name
  // starts with it first. Keeps the given order otherwise (online first).
  function match(people, query) {
    const q = query.trim().toLowerCase();
    if (!q) return people;
    const hits = people.filter(
      (p) => p.name.toLowerCase().includes(q) || p.servers.some((s) => s.toLowerCase().includes(q)),
    );
    const starts = (p) => p.name.toLowerCase().startsWith(q);
    return [...hits.filter(starts), ...hits.filter((p) => !starts(p))];
  }

  // The line under a name: what they're doing, else online or offline.
  function subLine(p) {
    if (!p.status) return "Offline";
    return statusLine(p.status) || "Online";
  }

  if (typeof document === "undefined") return { match, subLine };

  const dialog = /** @type {HTMLDialogElement} */ (document.getElementById("new-message"));
  const input = /** @type {HTMLInputElement} */ (document.getElementById("new-message-search"));
  const list = document.getElementById("new-message-list");
  let people = [];
  let shown = [];
  let selected = 0;

  function row(p, i) {
    const li = document.createElement("li");
    li.className = "nm-row" + (i === selected ? " selected" : "");
    li.id = `nm-${i}`;
    li.setAttribute("role", "option");
    li.setAttribute("aria-selected", String(i === selected));
    const wrap = document.createElement("span");
    wrap.className = "avatar-wrap";
    wrap.append(newAvatar(p.id, p.name), presenceDot(p.status));
    const text = document.createElement("div");
    text.className = "nm-text";
    const name = document.createElement("div");
    name.className = "nm-name";
    name.textContent = p.name;
    const sub = document.createElement("div");
    sub.className = "nm-sub" + (p.status?.game ? " playing" : "");
    sub.textContent = subLine(p);
    text.append(name, sub);
    const where = document.createElement("span");
    where.className = "nm-where";
    where.textContent = p.servers.join(" · ");
    li.append(wrap, text, where);
    li.addEventListener("mousemove", () => select(i));
    li.addEventListener("click", () => pick(i));
    return li;
  }

  function label(text) {
    const li = document.createElement("li");
    li.className = "nm-label";
    li.setAttribute("role", "presentation");
    li.textContent = text;
    return li;
  }

  function empty(text) {
    const li = document.createElement("li");
    li.className = "nm-empty";
    li.textContent = text;
    return li;
  }

  function render() {
    shown = match(people, input.value);
    selected = Math.min(selected, Math.max(0, shown.length - 1));
    const items = [];
    if (!people.length) items.push(empty("Join a Beacon to find people to message."));
    else if (!shown.length) items.push(empty(`No one matches “${input.value.trim()}”.`));
    const online = shown.filter((p) => p.status).length;
    shown.forEach((p, i) => {
      if (i === 0 && online) items.push(label(`Online — ${online}`));
      if (i === online) items.push(label(`Offline — ${shown.length - online}`));
      items.push(row(p, i));
    });
    list.replaceChildren(...items);
    if (shown.length) input.setAttribute("aria-activedescendant", `nm-${selected}`);
    else input.removeAttribute("aria-activedescendant");
  }

  function select(i) {
    if (i === selected || i < 0 || i >= shown.length) return;
    list.querySelector(`#nm-${selected}`)?.classList.remove("selected");
    list.querySelector(`#nm-${selected}`)?.setAttribute("aria-selected", "false");
    selected = i;
    const li = list.querySelector(`#nm-${i}`);
    li?.classList.add("selected");
    li?.setAttribute("aria-selected", "true");
    li?.scrollIntoView({ block: "nearest" });
    input.setAttribute("aria-activedescendant", `nm-${i}`);
  }

  function pick(i) {
    const p = shown[i];
    if (!p) return;
    dialog.close();
    openDm(p.id);
  }

  async function open() {
    if (dialog.open) return;
    input.value = "";
    selected = 0;
    people = [];
    list.replaceChildren();
    dialog.showModal();
    input.focus();
    people = await call("people");
    render();
  }

  // The + beside "Direct messages" in the sidebar.
  function button() {
    const b = document.createElement("button");
    b.className = "icon-btn section-add";
    b.title = "New message (Ctrl+K)";
    b.setAttribute("aria-label", "New message");
    b.append(svgIcon("plus"));
    b.addEventListener("click", open);
    return b;
  }

  input.addEventListener("input", () => {
    selected = 0;
    render();
  });
  input.addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown") select(selected + 1);
    else if (e.key === "ArrowUp") select(selected - 1);
    else if (e.key === "Enter") pick(selected);
    else return;
    e.preventDefault();
  });
  document.addEventListener("keydown", (e) => {
    if (!(e.ctrlKey || e.metaKey) || e.altKey || e.key.toLowerCase() !== "k") return;
    e.preventDefault();
    if (dialog.open) dialog.close();
    else open();
  });

  return { open, button, match, subLine };
})();

if (typeof module !== "undefined") module.exports = NewMessage;
