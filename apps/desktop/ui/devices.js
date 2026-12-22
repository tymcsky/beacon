// Settings > Your devices: the devices on this account, and removing one
// that was lost or sold.

/** @param {{ this: boolean, seen_ms: number | null, leaving: boolean }} d */
function deviceNote(d) {
  if (d.this) return "This device";
  if (d.leaving) return "Removed · signs out the next time it's online";
  return d.seen_ms ? `Last seen ${fmtDay(d.seen_ms)} at ${fmtTime(d.seen_ms)}` : "Not seen from here yet";
}

function deviceRow(d) {
  const li = document.createElement("li");
  li.className = "member" + (d.leaving ? " left" : "");
  const text = document.createElement("div");
  text.className = "member-text";
  const name = document.createElement("div");
  name.className = "member-name";
  name.textContent = d.name || "Unnamed device";
  const sub = document.createElement("div");
  sub.className = "member-sub";
  sub.textContent = deviceNote(d);
  text.append(name, sub);
  li.append(text);
  if (!d.this && !d.leaving) {
    const actions = document.createElement("div");
    actions.className = "member-actions";
    const remove = document.createElement("button");
    remove.type = "button";
    remove.className = "btn sm danger-outline";
    remove.textContent = "Remove";
    remove.addEventListener("click", () => confirmRemoveDevice(d));
    actions.append(remove);
    li.append(actions);
  }
  return li;
}

const loadDevices = safe(async () => {
  const devices = await call("our_devices");
  $("device-list").replaceChildren(...devices.map(deviceRow));
});

function confirmRemoveDevice(d) {
  askFirst({
    title: `Remove ${d.name || "that device"}?`,
    text: "It signs out and erases its messages and its copy of your account, now or the next time it's online. This can't be undone. Someone who already copied your account off it could still use it.",
    ok: "Remove",
    danger: true,
    run: async () => {
      await call("remove_device", { deviceId: d.id });
      await loadDevices();
    },
  });
}
