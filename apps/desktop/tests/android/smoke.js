// Uses Beacon in an Android emulator like a person would: sets a name,
// makes a Beacon, writes in it, calls, turns on the camera, and checks that
// the name is still there after a restart. Fails on any error Beacon shows.
//
// Needs a build with the webview's inspector on, installed and with its
// permissions granted; see .github/workflows/android-check.yml.
//   node tests/android/smoke.js <folder for screenshots>

const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const { sentPicture } = require("./picture.js");

const APP = "app.beacon.desktop";
const PORT = 9222;
const NAME = "Android Tester";
const out = process.argv[2] ?? "android-shots";
fs.mkdirSync(out, { recursive: true });

const adb = (...args) => execFileSync("adb", args, { encoding: "utf8" }).trim();
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// Tries until `what` gives an answer.
async function until(label, what, seconds = 60) {
  const end = Date.now() + seconds * 1000;
  let last;
  while (Date.now() < end) {
    try {
      const value = await what();
      if (value) return value;
    } catch (e) {
      last = e;
    }
    await wait(500);
  }
  throw new Error(`gave up waiting for ${label}${last ? `: ${last.message}` : ""}`);
}

// Runs JavaScript in Beacon's page, over the webview's inspector.
class Page {
  static async open() {
    const pid = await until("Beacon to start", () => adb("shell", "pidof", APP));
    const target = await until("Beacon's page", async () => {
      adb("forward", `tcp:${PORT}`, `localabstract:webview_devtools_remote_${pid}`);
      const list = await (await fetch(`http://127.0.0.1:${PORT}/json`)).json();
      return list.find((t) => t.type === "page");
    });
    const page = new Page();
    page.socket = new WebSocket(target.webSocketDebuggerUrl);
    page.waiting = new Map();
    page.lastId = 0;
    page.socket.onmessage = (e) => page.heard(JSON.parse(e.data));
    await new Promise((resolve, reject) => Object.assign(page.socket, { onopen: resolve, onerror: reject }));
    await page.send("Runtime.enable");
    return page;
  }

  heard(m) {
    if (m.id) this.waiting.get(m.id)?.(m);
    else if (m.method === "Runtime.exceptionThrown") {
      const { exception, text, url, lineNumber } = m.params.exceptionDetails;
      console.log("page error:", exception?.description ?? exception?.value ?? text, `${url ?? ""}:${lineNumber}`);
    }
  }

  send(method, params = {}) {
    const id = ++this.lastId;
    return new Promise((resolve) => {
      this.waiting.set(id, resolve);
      this.socket.send(JSON.stringify({ id, method, params }));
    });
  }

  async run(js) {
    const { result } = await this.send("Runtime.evaluate", { expression: js, awaitPromise: true, returnByValue: true });
    if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description ?? "script failed");
    return result.result.value;
  }

  until(label, js, seconds) {
    return until(label, () => this.run(js), seconds);
  }

  // A real tap where the element is, so something covering it is noticed.
  // It waits for the element to stay put, e.g. while the keyboard opens.
  async tap(selector) {
    const at = await this.until(selector, `(async () => {
      const el = [...document.querySelectorAll(${JSON.stringify(selector)})].find((e) => e.offsetParent && !e.disabled);
      if (!el) return null;
      el.scrollIntoView({ block: "nearest" });
      const before = el.getBoundingClientRect();
      await new Promise((resolve) => setTimeout(resolve, 300));
      const r = el.getBoundingClientRect();
      if (r.x !== before.x || r.y !== before.y) throw new Error("still moving");
      const x = r.x + r.width / 2, y = r.y + r.height / 2;
      const top = document.elementFromPoint(x, y);
      if (!el.contains(top)) throw new Error("covered by " + (top?.id || top?.className));
      return { x, y };
    })()`, 20);
    await this.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [at] });
    await this.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
  }

  async type(selector, text) {
    await this.tap(selector);
    await this.run(`document.querySelector(${JSON.stringify(selector)}).select()`);
    await this.send("Input.insertText", { text });
    // The keyboard can take a second to open, and moves everything when it does.
    await until("the keyboard", () => adb("shell", "dumpsys", "input_method").includes("mInputShown=true"));
  }

  async noError(after) {
    const shown = await this.run(`$("error").hidden ? "" : $("error").textContent`);
    if (shown) throw new Error(`after ${after}, Beacon said: ${shown}`);
  }
}

let shots = 0;
function shoot(name) {
  const file = path.join(out, `${++shots}-${name}.png`);
  fs.writeFileSync(file, execFileSync("adb", ["exec-out", "screencap", "-p"], { maxBuffer: 1 << 26 }));
  console.log("ok:", name);
}

const start = () => adb("shell", "am", "start", "-W", "-n", `${APP}/.MainActivity`);

async function setName(page) {
  await page.until("our own name", `Boolean(state.me)`);
  await page.until("the welcome screen", `$("empty").offsetParent !== null`);
  shoot("first start");
  await page.tap("#go-home");
  await page.tap("#me");
  await page.type("#name-input", NAME);
  shoot("settings");
  await page.tap("#name-form button[type=submit]");
  await page.until("the new name", `$("me-name").textContent === ${JSON.stringify(NAME)}`);
  await page.noError("changing the name");
}

async function chat(page) {
  await page.tap("#add-server");
  await page.type("#create-name", "Smoke test");
  await page.tap("#create-form button[type=submit]");
  await page.until("the new Beacon", `$("server-name").textContent === "Smoke test"`);
  await page.type("#message-input", "hello from Android");
  shoot("typing");
  await page.tap("#send");
  await page.until("the message", `$("messages").textContent.includes("hello from Android")`);
  await page.noError("sending a message");
  shoot("chat");
}

async function videoCall(page) {
  await page.tap("#go-home");
  shoot("list");
  await page.tap(".channel + .channel"); // Voice & video
  await page.tap("#join-call");
  await page.until("the call", `!$("call").hidden`);
  await page.noError("joining the call");
  shoot("call");
  await page.tap("#call"); // the buttons hide by themselves
  await page.tap('[data-ctrl="cam"]');
  await page.until("our own picture", `[...document.querySelectorAll(".tile video")].some((v) => v.videoWidth && !v.paused)`);
  await page.noError("turning on the camera");
  shoot("camera");
  // The shape we send is the shape of the picture, however the phone is held.
  const fits = `(() => {
    const { width, height, frameSize } = VideoSend.local.camera;
    const [w, h] = frameSize.split("x").map(Number);
    return w && Math.abs(width / height - w / h) < 0.05 ? width + "x" + height : "";
  })()`;
  console.log("upright, the camera sends", await page.until("the camera's shape", fits));
  await arrives(page, "upright");
  await page.tap(".tile-flip");
  await page.until("the other camera", `Camera.facesAway(VideoSend.local.camera.track) && !VideoSend.local.camera.flipping`);
  await page.noError("switching cameras");
  await wait(2000);
  shoot("back camera");
  adb("shell", "settings", "put", "system", "accelerometer_rotation", "0");
  adb("shell", "settings", "put", "system", "user_rotation", "1");
  await page.until("the phone to turn", `innerWidth > innerHeight`);
  await wait(3000);
  console.log("on its side, the camera sends", await page.until("the camera's shape", fits));
  await arrives(page, "on its side");
  shoot("on its side");
  adb("shell", "settings", "put", "system", "user_rotation", "0");
  if (!adb("shell", "dumpsys", "activity", "services", APP).includes("CallService")) {
    throw new Error("no service keeps the call going in the background");
  }
}

// A friend who decodes what we send sees what our own preview shows. The
// emulator's scene moves, so a few tries are allowed.
async function arrives(page, how) {
  let last;
  for (let i = 0; i < 5; i++) {
    last = await page.run(sentPicture);
    console.log(`${how}, a friend gets`, JSON.stringify(last));
    if (last.difference < 25 && last.sent === last.shown) return;
  }
  throw new Error(`${how}, what we send doesn't look like the preview`);
}

// Pictures and video go to Rust as text on Android: a blank one, which has
// no QR code in it, shows that they arrive.
async function bytes(page) {
  const found = await page.run(`(() => {
    const picture = new Uint8Array(4 + 64 * 64);
    picture[0] = picture[2] = 64;
    return invoke("read_qr", Phone.packBytes(picture));
  })()`);
  if (found !== null) throw new Error(`read a QR code in a blank picture: ${found}`);
}

async function main() {
  start();
  let page = await Page.open();
  await setName(page);
  await bytes(page);
  await chat(page);
  await videoCall(page);

  adb("shell", "am", "force-stop", APP);
  start();
  page = await Page.open();
  await page.until("the name after a restart", `state.me?.name === ${JSON.stringify(NAME)}`);
  await page.until("the Beacon after a restart", `state.servers.length === 1`);
  shoot("after a restart");
}

main().then(
  () => process.exit(0),
  (e) => {
    console.error("FAILED:", e.message);
    shoot("failure");
    process.exit(1);
  },
);
