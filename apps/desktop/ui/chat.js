// Replies, @mentions, edits, reactions, pins and search.
//
// main.js draws each message, then calls ChatUI.decorate() to add what this
// file owns: the quote of the message it replies to, mention highlights,
// "(edited)", reactions and the pin note. Hovering a message shows a small
// toolbar to react, reply, edit (your own) and pin. The node sends
// `chat:update` with a message's new state when anyone edits, reacts to or
// pins it, and ChatUI.update() redraws those parts in place.

const ChatUI = (() => {
  const QUICK = ["👍", "😂", "🔥"];
  const EMOJI = [
    "👍", "👎", "😂", "🤣", "😭", "😅", "🔥", "❤️", "💀", "😮", "😢", "😡",
    "🎉", "👀", "🙏", "💯", "🤔", "😎", "🥲", "🫡", "👏", "🙌", "💪", "🤝",
    "✅", "❌", "⭐", "🏆", "🎮", "🕹️", "🍕", "🍿", "☕", "🍻", "🚀", "💤",
    "😴", "🤡", "🐐", "🧠", "👑", "🤯", "😬", "🙃", "😏", "🥶", "🤬", "🫠",
  ];
  const RECENT_KEY = "beacon.recentReactions";

  const shown = new Map(); // message id -> its latest dto, in the current feed
  let replyTo = null; // { id, name } while composing a reply
  const picked = new Map(); // lowercased name -> id, picked from the @ list
  let panel = null; // "search" | "pins" while the side panel is open
  let scope = "server";

  const el = (tag, cls, text) => {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  };

  // ---- people ----

  // Everyone who can be mentioned in the current server, except you.
  function people() {
    const out = new Map();
    for (const [id, p] of state.members) if (p.name) out.set(id, p.name);
    const roster = state.roster?.id === state.current ? state.roster.members : [];
    for (const m of roster) if (m.joined && !out.has(m.id)) out.set(m.id, m.name);
    out.delete(state.me?.id);
    return [...out].map(([id, name]) => ({ id, name }));
  }

  function nameOf(id) {
    if (id === state.me?.id) return state.me.name;
    return (
      state.members.get(id)?.name ??
      state.roster?.members.find((m) => m.id === id)?.name ??
      `#${String(id).slice(0, 6)}`
    );
  }

  // Their name if this device knows it, else null.
  function knownName(id) {
    const name = nameOf(id);
    return name.startsWith("#") && !state.members.has(id) ? null : name;
  }

  const escapeRe = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

  // True when `body` has "@name" with nothing word-like right after it.
  function hasAt(body, name) {
    if (!name) return false;
    const re = new RegExp(`(^|[^\\p{L}\\p{N}])@${escapeRe(name)}(?![\\p{L}\\p{N}_])`, "iu");
    return re.test(body);
  }

  // Ids of the people `body` mentions: those picked from the @ list, and
  // anyone else whose name is typed after an @.
  function mentionIds(body, keep = []) {
    const ids = new Set();
    for (const [name, id] of picked) if (hasAt(body, name)) ids.add(id);
    for (const p of people()) if (hasAt(body, p.name)) ids.add(p.id);
    for (const id of keep) if (hasAt(body, nameOf(id))) ids.add(id);
    return [...ids];
  }

  // ---- drawing a message ----

  function replyQuote(r) {
    const q = el("button", "reply-quote");
    q.type = "button";
    q.append(svgIcon("reply"));
    if (r.found) {
      q.append(newAvatar(r.author_id, r.author_name, "xs"));
      q.append(el("span", "reply-author", r.author_name));
      const text = r.quote || (r.media ? "Photo or video" : "");
      q.append(el("span", "reply-text" + (r.quote ? "" : " muted"), text));
      q.title = "Jump to the message";
    } else {
      q.append(el("span", "reply-text muted", "A message that hasn't synced here yet"));
      q.disabled = true;
    }
    q.addEventListener("click", () => jump(r.id));
    return q;
  }

  // Wraps @mentions in the text (not inside links) so they stand out.
  function highlightMentions(body, m) {
    const names = new Set(["everyone", "here"]);
    for (const id of m.mentions ?? []) names.add(nameOf(id));
    for (const p of people()) names.add(p.name);
    if (state.me?.name) names.add(state.me.name);
    const list = [...names].filter(Boolean).sort((a, b) => b.length - a.length);
    if (!list.length) return;
    const re = new RegExp(`@(${list.map(escapeRe).join("|")})(?![\\p{L}\\p{N}_])`, "giu");
    const walker = document.createTreeWalker(body, NodeFilter.SHOW_TEXT);
    const nodes = [];
    while (walker.nextNode()) if (!walker.currentNode.parentElement.closest("a")) nodes.push(walker.currentNode);
    for (const node of nodes) {
      const text = node.nodeValue;
      re.lastIndex = 0;
      if (!re.test(text)) continue;
      re.lastIndex = 0;
      const frag = document.createDocumentFragment();
      let last = 0;
      for (const match of text.matchAll(re)) {
        const prev = text[match.index - 1];
        if (prev && /[\p{L}\p{N}]/u.test(prev)) continue;
        frag.append(text.slice(last, match.index));
        const who = match[1].toLowerCase();
        const span = el("span", "mention", match[0]);
        const mine = state.me?.name?.toLowerCase() === who;
        if (mine || who === "everyone" || who === "here") span.classList.add("me");
        frag.append(span);
        last = match.index + match[0].length;
      }
      frag.append(text.slice(last));
      node.replaceWith(frag);
    }
  }

  // Draws the message text the same way main.js does, without media.
  function renderBody(m) {
    const tmp = el("div");
    if (typeof MediaUI !== "undefined") MediaUI.renderMessage({ ...m, attachments: [] }, tmp);
    else if (m.body) tmp.append(el("div", "body", m.body));
    return tmp.querySelector(".body");
  }

  function reactionsRow(m) {
    const row = el("div", "reactions");
    for (const r of m.reactions ?? []) {
      const b = el("button", "reaction" + (r.mine ? " mine" : ""));
      b.type = "button";
      b.append(el("span", "reaction-emoji", r.emoji), el("span", "reaction-count", String(r.by.length)));
      const names = r.by.map(nameOf);
      b.title = `${names.slice(0, 10).join(", ")}${names.length > 10 ? ` and ${names.length - 10} more` : ""} reacted with ${r.emoji}`;
      b.setAttribute("aria-pressed", String(r.mine));
      b.addEventListener("click", () => react(m, r.emoji, !r.mine));
      row.append(b);
    }
    const add = el("button", "reaction add");
    add.type = "button";
    add.title = "Add a reaction";
    add.setAttribute("aria-label", "Add a reaction");
    add.append(svgIcon("smile"));
    add.addEventListener("click", (e) => openPicker(e.currentTarget, m));
    row.append(add);
    return row;
  }

  // Adds this file's parts to a message main.js just drew.
  function decorate(li, m) {
    shown.set(m.id, m);
    li.dataset.id = m.id;
    li.classList.toggle("mentioned", !!m.mentions_me);
    li.classList.toggle("pinned", !!m.pinned);
    const content = li.querySelector(".content");
    if (!content) return;
    if (m.reply_to) {
      li.classList.add("is-reply");
      content.prepend(replyQuote(m.reply_to));
    }
    const body = content.querySelector(".body");
    if (body) highlightMentions(body, m);
    if (m.edited_at_ms) {
      const tag = el("span", "edited", "(edited)");
      tag.title = `Edited ${fmtTime(m.edited_at_ms)}`;
      if (body) body.append(" ", tag);
      else content.querySelector(".meta")?.append(tag);
    }
    if (m.pinned) {
      const note = el("div", "pin-note");
      const who = knownName(m.pinned.by_id);
      note.append(svgIcon("pin"), who ? `Pinned by ${who}` : "Pinned");
      content.append(note);
    }
    if (m.reactions?.length) content.append(reactionsRow(m));
  }

  // Puts `node` right below the name and time, or first if there are none.
  function placeAfterMeta(content, node) {
    const meta = content.querySelector(".meta");
    if (meta) meta.after(node);
    else content.prepend(node);
  }

  // Redraws a message's text, reply, reactions and pin after it changed.
  function update(m) {
    if (m.server_id !== state.current) return;
    const li = /** @type {HTMLElement | null} */ (document.querySelector(`#messages li[data-id="${CSS.escape(m.id)}"]`));
    if (!li) return;
    if (li.querySelector(".edit-box")) {
      // Being edited here: keep the box, apply the rest once it closes.
      shown.set(m.id, m);
      li.dataset.pending = "1";
      return;
    }
    const content = li.querySelector(".content");
    for (const x of content.querySelectorAll(".reply-quote, .reactions, .pin-note, .edited")) x.remove();
    const old = content.querySelector(".body");
    const fresh = renderBody(m);
    if (old && fresh) old.replaceWith(fresh);
    else if (old) old.remove();
    else if (fresh) placeAfterMeta(content, fresh);
    decorate(li, m);
  }

  // ---- actions ----

  const react = safe(async (m, emoji, on) => {
    closePicker();
    if (on) rememberEmoji(emoji);
    const dto = await call("react", { serverId: m.server_id, messageId: m.id, emoji, on });
    update(dto);
  });

  const setPinned = safe(async (m, pinned) => {
    const dto = await call("set_pinned", { serverId: m.server_id, messageId: m.id, pinned });
    update(dto);
    if (panel === "pins") refreshPanel();
  });

  function setReply(m) {
    replyTo = { id: m.id, name: m.author_name };
    $("reply-name").textContent = m.author_name;
    $("reply-bar").hidden = false;
    $("message-input").focus();
  }

  function clearReply() {
    replyTo = null;
    $("reply-bar").hidden = true;
  }
  $("reply-cancel").addEventListener("click", () => {
    clearReply();
    $("message-input").focus();
  });

  // What main.js sends with the composer's text. Clears the reply; call
  // restore() if sending fails.
  function takeCompose(body) {
    const taken = replyTo;
    const out = { replyTo: taken?.id ?? null, mentions: mentionIds(body), restore: () => {} };
    out.restore = () => {
      if (taken) setReply({ id: taken.id, author_name: taken.name });
    };
    clearReply();
    return out;
  }

  function startEdit(li) {
    const m = shown.get(li.dataset.id);
    if (!m || !m.mine || li.querySelector(".edit-box")) return;
    const content = li.querySelector(".content");
    const body = content.querySelector(".body");
    const form = el("form", "edit-box");
    const ta = el("textarea");
    ta.value = m.body;
    ta.maxLength = 4000;
    ta.rows = Math.min(8, m.body.split("\n").length + 1);
    ta.setAttribute("aria-label", "Edit message");
    const hint = el("div", "edit-hint", "Enter to save · Esc to cancel · Shift+Enter for a new line");
    form.append(ta, hint);
    if (body) body.hidden = true;
    if (body) body.after(form);
    else placeAfterMeta(content, form);
    ta.focus();
    ta.setSelectionRange(ta.value.length, ta.value.length);

    const close = () => {
      form.remove();
      if (body) body.hidden = false;
      if (li.dataset.pending) {
        delete li.dataset.pending;
        update(shown.get(m.id));
      }
    };
    const save = safe(async () => {
      const text = ta.value.trim();
      if (text === m.body.trim()) return close();
      if (!text && !m.attachments?.length) {
        showError("A message needs some text. Delete isn't available yet.");
        return;
      }
      ta.disabled = true;
      try {
        const dto = await call("edit_message", {
          serverId: m.server_id,
          messageId: m.id,
          body: text,
          mentions: mentionIds(text, m.mentions),
        });
        close();
        update(dto);
      } finally {
        ta.disabled = false;
      }
    });
    form.addEventListener("submit", (e) => {
      e.preventDefault();
      save();
    });
    ta.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
        e.preventDefault();
        save();
      } else if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        close();
        $("message-input").focus();
      }
    });
  }

  // ---- hover toolbar ----

  const tools = el("div", "msg-tools");
  tools.setAttribute("role", "toolbar");
  tools.setAttribute("aria-label", "Message actions");
  function toolBtn(act, label, child) {
    const b = el("button", "tool");
    b.type = "button";
    b.dataset.act = act;
    b.title = label;
    b.setAttribute("aria-label", label);
    b.append(child);
    tools.append(b);
    return b;
  }
  for (const e of QUICK) toolBtn(`quick:${e}`, `React with ${e}`, el("span", "tool-emoji", e));
  toolBtn("pick", "Add a reaction", svgIcon("smile"));
  toolBtn("reply", "Reply", svgIcon("reply"));
  const editBtn = toolBtn("edit", "Edit", svgIcon("edit"));
  const pinBtn = toolBtn("pin", "Pin message", svgIcon("pin"));

  function showTools(li) {
    const m = shown.get(li.dataset.id);
    if (!m || li.querySelector(".edit-box")) return tools.remove();
    editBtn.hidden = !m.mine;
    pinBtn.title = m.pinned ? "Unpin message" : "Pin message";
    pinBtn.setAttribute("aria-label", pinBtn.title);
    pinBtn.classList.toggle("on", !!m.pinned);
    if (tools.parentElement !== li) li.append(tools);
  }

  $("messages").addEventListener("mouseover", (e) => {
    const li = e.target.closest("li.message");
    if (li && !$("emoji-picker").contains(e.target)) showTools(li);
  });
  $("messages").addEventListener("mouseleave", () => {
    if ($("emoji-picker").hidden) tools.remove();
  });
  tools.addEventListener("click", (e) => {
    const b = e.target.closest("[data-act]");
    const li = tools.closest("li.message");
    const m = li && shown.get(li.dataset.id);
    if (!b || !m) return;
    const act = b.dataset.act;
    if (act.startsWith("quick:")) {
      const emoji = act.slice(6);
      const mine = m.reactions?.find((r) => r.emoji === emoji)?.mine;
      react(m, emoji, !mine);
    } else if (act === "pick") openPicker(b, m);
    else if (act === "reply") setReply(m);
    else if (act === "edit") startEdit(li);
    else if (act === "pin") setPinned(m, !m.pinned);
  });
  // Double-click your own message to edit it.
  $("messages").addEventListener("dblclick", (e) => {
    const li = e.target.closest("li.message.mine");
    if (li && !e.target.closest("a, button, video, img, .edit-box")) startEdit(li);
  });

  // ---- emoji picker ----

  function recentEmoji() {
    try {
      return JSON.parse(localStorage.getItem(RECENT_KEY) || "[]").filter((e) => typeof e === "string").slice(0, 8);
    } catch {
      return [];
    }
  }
  function rememberEmoji(e) {
    const list = [e, ...recentEmoji().filter((x) => x !== e)].slice(0, 8);
    localStorage.setItem(RECENT_KEY, JSON.stringify(list));
  }

  let pickerFor = null;
  function openPicker(anchor, m) {
    const box = $("emoji-picker");
    if (!box.hidden && pickerFor === m.id) return closePicker();
    pickerFor = m.id;
    box.replaceChildren();
    const section = (label, list) => {
      if (!list.length) return;
      box.append(el("div", "emoji-label", label));
      const grid = el("div", "emoji-grid");
      for (const e of list) {
        const b = el("button", "emoji", e);
        b.type = "button";
        b.title = e;
        const mine = m.reactions?.find((r) => r.emoji === e)?.mine;
        if (mine) b.classList.add("mine");
        b.addEventListener("click", () => react(shown.get(m.id) ?? m, e, !mine));
        grid.append(b);
      }
      box.append(grid);
    };
    section("Recent", recentEmoji());
    section("Reactions", EMOJI);
    box.hidden = false;
    const r = anchor.getBoundingClientRect();
    const w = box.offsetWidth;
    const h = box.offsetHeight;
    const left = Math.max(8, Math.min(window.innerWidth - w - 8, r.right - w));
    const top = r.top - h - 6 > 8 ? r.top - h - 6 : Math.min(window.innerHeight - h - 8, r.bottom + 6);
    box.style.left = `${left}px`;
    box.style.top = `${top}px`;
    box.querySelector("button")?.focus();
  }
  function closePicker() {
    $("emoji-picker").hidden = true;
    pickerFor = null;
  }
  document.addEventListener("mousedown", (e) => {
    if (!$("emoji-picker").hidden && !/** @type {Element} */ (e.target).closest("#emoji-picker, .reaction.add, .msg-tools [data-act=pick]")) closePicker();
  });

  // ---- @ autocomplete in the composer ----

  const input = $("message-input");
  const list = $("mention-list");
  let options = [];
  let active = 0;

  // The "@query" being typed right before the caret, if any.
  function mentionQuery() {
    const upto = input.value.slice(0, input.selectionStart ?? input.value.length);
    const match = upto.match(/(^|\s)@([^\s@]{0,32})$/u);
    return match ? { query: match[2], start: upto.length - match[2].length - 1 } : null;
  }

  function closeMentions() {
    list.hidden = true;
    options = [];
  }

  function renderMentions() {
    const q = mentionQuery();
    if (!q || !state.current) return closeMentions();
    const needle = q.query.toLowerCase();
    const all = [
      ...people(),
      { id: "everyone", name: "everyone", note: "Everyone in this Beacon" },
      { id: "here", name: "here", note: "Everyone in this Beacon" },
    ];
    options = all
      .filter((p) => p.name.toLowerCase().includes(needle))
      .sort((a, b) => Number(!a.name.toLowerCase().startsWith(needle)) - Number(!b.name.toLowerCase().startsWith(needle)))
      .slice(0, 8);
    if (!options.length) return closeMentions();
    active = Math.min(active, options.length - 1);
    list.replaceChildren();
    options.forEach((p, i) => {
      const li = el("li", "mention-option" + (i === active ? " active" : ""));
      li.setAttribute("role", "option");
      li.setAttribute("aria-selected", String(i === active));
      if (p.note) li.append(el("span", "mention-at", "@"));
      else li.append(newAvatar(p.id, p.name, "xs"));
      li.append(el("span", "mention-name", p.name));
      if (p.note) li.append(el("span", "mention-note", p.note));
      li.addEventListener("mousedown", (e) => {
        e.preventDefault();
        choose(i);
      });
      list.append(li);
    });
    list.hidden = false;
  }

  function choose(i) {
    const p = options[i];
    const q = mentionQuery();
    if (!p || !q) return closeMentions();
    const before = input.value.slice(0, q.start);
    const after = input.value.slice(input.selectionStart);
    const text = `@${p.name} `;
    input.value = before + text + after.replace(/^\s+/, "");
    const caret = before.length + text.length;
    input.setSelectionRange(caret, caret);
    if (!p.note) picked.set(p.name.toLowerCase(), p.id);
    closeMentions();
    input.focus();
  }

  input.addEventListener("input", () => {
    active = 0;
    renderMentions();
    if (!input.value) picked.clear();
  });
  input.addEventListener("blur", () =>
    setTimeout(() => {
      if (document.activeElement !== input) closeMentions();
    }, 100),
  );
  input.addEventListener("keydown", (e) => {
    if (!list.hidden && options.length) {
      if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        e.preventDefault();
        active = (active + (e.key === "ArrowDown" ? 1 : options.length - 1)) % options.length;
        renderMentions();
        return;
      }
      if ((e.key === "Enter" || e.key === "Tab") && !e.isComposing) {
        e.preventDefault();
        choose(active);
        return;
      }
      if (e.key === "Escape") {
        e.preventDefault();
        closeMentions();
        return;
      }
    }
    if (e.key === "Escape" && replyTo) {
      e.preventDefault();
      clearReply();
    } else if (e.key === "ArrowUp" && !input.value) {
      // Up in an empty composer edits your last message.
      const mine = [...document.querySelectorAll("#messages li.message.mine")].pop();
      if (mine) {
        e.preventDefault();
        startEdit(mine);
        mine.scrollIntoView({ block: "nearest" });
      }
    }
  });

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
        setPinned(m, false);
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

  document.addEventListener("keydown", (e) => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f" && state.current) {
      e.preventDefault();
      if (panel !== "search") openPanel("search");
      else $("search-input").select();
    } else if (e.key === "Escape") {
      if (!$("emoji-picker").hidden) closePicker();
      else if (panel && !document.querySelector("dialog[open]") && document.activeElement !== input) closePanel();
    }
  });

  // ---- events ----

  listen("chat:update", ({ payload: m }) => {
    update(m);
    if (panel === "pins" && m.server_id === state.current) refreshPanel();
  });

  // Called by main.js when the shown server changes.
  function onServer(id) {
    shown.clear();
    picked.clear();
    clearReply();
    closeMentions();
    closePicker();
    tools.remove();
    if (!id) closePanel();
    else if (panel) refreshPanel();
  }

  return { decorate, update, takeCompose, onServer, mentionIds };
})();
