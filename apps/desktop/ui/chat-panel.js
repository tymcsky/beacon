// The side panel beside the feed: searching messages and the pinned list,
// and jumping to a message from either.

const ChatPanel = (() => {
  let panel = null; // "search" | "pins" while the side panel is open
  let scope = "server";

  // Set by chat.js: pin or unpin a message.
  let hooks = { setPinned: (_m, _pinned) => {} };

  // ---- jumping to a message ----

  function flash(li) {
    li.scrollIntoView({ block: "center", behavior: "smooth" });
    li.classList.remove("flash");
    void li.offsetWidth;
    li.classList.add("flash");
    setTimeout(() => li.classList.remove("flash"), 2000);
  }

  function jump(id) {
    const li = document.querySelector(`#messages li[data-id="${CSS.escape(id)}"]`);
    if (li) flash(li);
    else showError("That message is older than what's loaded here.");
  }

  const jumpTo = safe(async (m) => {
    if (m.server_id !== state.current || state.view !== "chat") await selectServer(m.server_id, "chat");
    jump(m.id);
  });

  // ---- side panel: search and pins ----

  function setScope(s) {
    scope = s;
    for (const b of $("search-scope").querySelectorAll("[data-scope]")) {
      b.setAttribute("aria-checked", String(b.dataset.scope === s));
    }
  }

  function openPanel(mode) {
    if (!state.current) return;
    if (panel === mode) return closePanel();
    panel = mode;
    $("app").classList.add("panel-open");
    $("side-panel").hidden = false;
    $("side-title").textContent = mode === "search" ? "Search" : "Pinned messages";
    $("search-form").hidden = mode !== "search";
    $("search-scope").hidden = mode !== "search";
    $("open-search").setAttribute("aria-pressed", String(mode === "search"));
    $("open-pins").setAttribute("aria-pressed", String(mode === "pins"));
    if (mode === "search") {
      $("search-input").focus();
      $("search-input").select();
    }
    refreshPanel();
  }

  function closePanel() {
    panel = null;
    $("app").classList.remove("panel-open");
    $("side-panel").hidden = true;
    $("open-search").setAttribute("aria-pressed", "false");
    $("open-pins").setAttribute("aria-pressed", "false");
  }

  function resultItem(m, terms) {
    const li = el("li", "result");
    const head = el("div", "result-head");
    head.append(newAvatar(m.author_id, m.author_name, "xs"), el("span", "author", m.author_name), el("time", null, fmtTime(m.sent_at_ms)));
    if (m.server_id !== state.current) {
      const s = state.servers.find((x) => x.id === m.server_id);
      if (s) head.append(el("span", "result-server", s.name));
    }
    const body = el("div", "result-body");
    const text = m.body || (m.attachments?.length ? `${m.attachments.length} attachment${m.attachments.length === 1 ? "" : "s"}` : "");
    // Highlights the words searched for.
    const words = terms.filter((t) => !t.includes(":")).map(escapeRe);
    if (words.length) {
      const re = new RegExp(`(${words.join("|")})`, "giu");
      let last = 0;
      for (const match of text.matchAll(re)) {
        body.append(text.slice(last, match.index), el("mark", null, match[0]));
        last = match.index + match[0].length;
      }
      body.append(text.slice(last));
    } else {
      body.textContent = text;
    }
    li.append(head, body);
    if (panel === "pins") {
      const unpin = el("button", "icon-btn sm result-unpin");
      unpin.type = "button";
      unpin.title = "Unpin";
      unpin.setAttribute("aria-label", "Unpin");
      unpin.append(svgIcon("x"));
      unpin.addEventListener("click", (e) => {
        e.stopPropagation();
        hooks.setPinned(m, false);
      });
      li.append(unpin);
    }
    li.tabIndex = 0;
    li.addEventListener("click", () => jumpTo(m));
    li.addEventListener("keydown", (e) => {
      if (e.key === "Enter") jumpTo(m);
    });
    return li;
  }

  let searchSeq = 0;
  const refreshPanel = safe(async () => {
    const out = $("side-results");
    const seq = ++searchSeq;
    const server = state.current;
    let results = [];
    let empty = "";
    let terms = [];
    $("search-help").hidden = panel !== "search";
    if (panel === "pins") {
      results = await call("pinned_messages", { serverId: server });
      empty = "Nothing is pinned yet. Hover a message and click the pin to keep it here for everyone.";
    } else if (panel === "search") {
      const query = $("search-input").value.trim();
      terms = query.toLowerCase().split(/\s+/).filter(Boolean);
      if (query) {
        results = await call("search_messages", { serverId: scope === "all" ? null : server, query });
        empty = "No messages match.";
      }
      $("search-help").hidden = !!query;
    }
    if (seq !== searchSeq) return;
    out.replaceChildren();
    if (!results.length && empty) out.append(el("li", "side-empty", empty));
    if (results.length && panel === "search") {
      const n = results.length;
      out.append(el("li", "side-count", `${n === 200 ? "200+" : n} result${n === 1 ? "" : "s"}`));
    }
    for (const m of results) out.append(resultItem(m, terms));
  });

  let searchTimer;
  $("search-input").addEventListener("input", () => {
    clearTimeout(searchTimer);
    searchTimer = setTimeout(refreshPanel, 180);
  });
  $("search-form").addEventListener("submit", (e) => {
    e.preventDefault();
    refreshPanel();
  });
  $("search-scope").addEventListener("click", (e) => {
    const b = e.target.closest("[data-scope]");
    if (!b) return;
    setScope(b.dataset.scope);
    refreshPanel();
  });
  $("open-search").addEventListener("click", () => openPanel("search"));
  $("open-pins").addEventListener("click", () => openPanel("pins"));
  $("side-close").addEventListener("click", closePanel);

  // Ctrl+F: opens search, or selects what's typed if it's already open.
  function focusSearch() {
    if (panel !== "search") openPanel("search");
    else $("search-input").select();
  }

  return {
    isOpen: () => !!panel,
    close: closePanel,
    focusSearch,
    jump,
    refreshPins: () => panel === "pins" && refreshPanel(),
    // A message changed: the pinned list may have too.
    onUpdate: (m) => panel === "pins" && m.server_id === state.current && refreshPanel(),
    onServer: (id) => (!id ? closePanel() : panel && refreshPanel()),
    connect: (h) => (hooks = h),
  };
})();
