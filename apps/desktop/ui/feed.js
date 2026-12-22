// The text feed: drawing messages, keeping track of what's been read, and
// sending from the composer.

// "Nov 21", or "Nov 21, 2025" for another year.
function fmtDay(ms) {
  const d = new Date(ms);
  const year = d.getFullYear() === new Date().getFullYear() ? undefined : "numeric";
  return d.toLocaleDateString([], { month: "short", day: "numeric", year });
}

// "7:57 PM" today, "Yesterday 7:57 PM", else "Nov 21, 7:57 PM".
function fmtTime(ms) {
  const d = new Date(ms);
  const time = d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  const yesterday = new Date();
  yesterday.setDate(yesterday.getDate() - 1);
  if (d.toDateString() === new Date().toDateString()) return time;
  if (d.toDateString() === yesterday.toDateString()) return `Yesterday ${time}`;
  return `${fmtDay(ms)}, ${time}`;
}

function nearBottom(el) {
  return el.scrollHeight - el.scrollTop - el.clientHeight < 80;
}

// Where the feed was left: at its end, which it keeps to, or not.
let atEnd = true;
// The "New messages" divider, until the feed has been shown at it.
/** @type {HTMLElement | null} */
let landOn = null;

// Brings the divider into view, or else the newest message. While the feed
// is hidden (behind a phone's list, or the call) nothing can scroll, so this
// waits until it shows.
function landFeed() {
  const list = $("messages");
  if (!list.clientHeight) return;
  if (landOn) landOn.scrollIntoView({ block: "center" });
  else if (atEnd) list.scrollTop = list.scrollHeight;
  landOn = null;
}

$("messages").addEventListener("scroll", () => {
  if ($("messages").clientHeight) atEnd = nearBottom($("messages"));
});
// Also when it gets shorter: a phone's keyboard, or a taller composer.
new ResizeObserver(landFeed).observe($("messages"));

function appendMessage(m) {
  if (state.seen.has(m.id)) return;
  state.seen.add(m.id);
  const list = $("messages");
  const stick = nearBottom(list) || m.mine;

  // Messages arrive in order except when history syncs in: put an older
  // message in its place instead of at the end.
  let before = null;
  for (let el = list.lastElementChild; el; el = el.previousElementSibling) {
    if (Number(el.dataset.time) <= m.sent_at_ms) break;
    before = el;
  }

  const li = document.createElement("li");
  li.className = "message" + (m.mine ? " mine" : "") + (m.mentions_me ? " mention" : "");
  li.dataset.time = m.sent_at_ms;
  li.dataset.author = m.author_id;
  li.dataset.id = m.id;
  noteMember(m);

  const prev = before ? before.previousElementSibling : list.lastElementChild;
  // A reply always shows who sent it, under the quote.
  const grouped =
    !m.reply_to &&
    prev &&
    prev.dataset.author === m.author_id &&
    m.sent_at_ms - Number(prev.dataset.time) < 5 * 60 * 1000;
  const content = document.createElement("div");
  content.className = "content";
  if (!grouped) {
    li.append(newAvatar(m.author_id, m.author_name));
    const head = document.createElement("div");
    head.className = "meta";
    const name = document.createElement("span");
    name.className = "author";
    name.textContent = m.author_name;
    name.title = m.author_id;
    const time = document.createElement("time");
    time.textContent = fmtTime(m.sent_at_ms);
    time.dateTime = new Date(m.sent_at_ms).toISOString();
    head.append(name, time);
    content.append(head);
  } else {
    li.classList.add("grouped");
    const t = document.createElement("time");
    t.className = "gutter-time";
    t.textContent = new Date(m.sent_at_ms).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
    li.append(t);
  }
  // Text (with links), then photos, GIFs, videos and link previews.
  if (typeof MediaUI !== "undefined") {
    MediaUI.renderMessage(m, content);
  } else {
    const body = document.createElement("div");
    body.className = "body";
    body.textContent = m.body;
    content.append(body);
  }
  li.append(content);
  // Replies, mentions, edits, reactions and pins.
  if (typeof ChatUI !== "undefined") ChatUI.decorate(li, m);

  list.insertBefore(li, before);
  if (stick) list.scrollTop = list.scrollHeight;
  if (m.mine && currentDm()?.id === m.server_id) {
    clearTimeout(timers.delivery);
    timers.delivery = setTimeout(renderDelivery, 0);
  }
}

// When this device last showed each server's feed, for the "New" divider.
const readKey = (id) => `beacon.read.${id}`;
function markRead(id) {
  if (!id || Phone.atHome()) return;
  localStorage.setItem(readKey(id), String(Date.now()));
  invoke("mark_read", { id }).catch(() => {});
}

async function loadMessages() {
  const list = $("messages");
  list.replaceChildren();
  state.seen.clear();
  state.members.clear();
  if (state.me) state.members.set(state.me.id, { name: state.me.name, last: 0 });
  renderMembers();
  if (!state.current) return;
  const id = state.current;
  const msgs = await call("messages", { serverId: id });
  if (state.current !== id) return;
  const lastRead = Number(localStorage.getItem(readKey(id)) || 0);
  let firstNew = null;
  for (const m of msgs) {
    if (!firstNew && lastRead && m.sent_at_ms > lastRead && !m.mine) {
      // Goes in before the message, which then starts a new group.
      firstNew = document.createElement("li");
      firstNew.className = "divider";
      firstNew.textContent = "New messages";
      firstNew.dataset.time = m.sent_at_ms - 1;
      list.append(firstNew);
    }
    appendMessage(m);
  }
  if (state.view === "chat") markRead(id);
  if (currentDm()) renderDelivery();
  else loadRoster();
  landOn = firstNew;
  atEnd = true;
  landFeed();
}

$("composer").addEventListener("submit", safe(async (e) => {
  e.preventDefault();
  const input = $("message-input");
  const body = input.value.trim();
  const server = state.current;
  if (!server) return;
  // Attachments that are still being read in finish first.
  const media = typeof MediaComposer !== "undefined" ? await MediaComposer.takeOutgoing() : null;
  if (!body && !media?.attachments.length) return;
  input.value = "";
  // What it replies to and who it mentions.
  const extra = typeof ChatUI !== "undefined" ? ChatUI.takeCompose(body) : null;
  try {
    const m = await call("send_message", {
      serverId: server,
      body,
      attachments: media?.attachments ?? [],
      previews: media?.previews ?? [],
      replyTo: extra?.replyTo ?? null,
      mentions: extra?.mentions ?? [],
    });
    media?.sent();
    if (m.server_id === state.current) appendMessage(m);
  } catch {
    input.value = body; // keep the text and media so it can be retried
    media?.restore();
    extra?.restore();
  }
}));
