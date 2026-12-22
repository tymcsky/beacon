// Photographs the UI in a plain Chromium, with mock-tauri.js standing in for
// the Rust side, so a UI change can be reviewed without building the app.
//
//   node apps/desktop/tests/ui/preview/shoot.js [out-dir] [scene ...]
//
// PHONE=1 takes them as an Android phone would show them.
//
// Needs Playwright (`npm i -g playwright` or any copy `require` can find);
// it is not one of this package's dependencies because `npm run check`
// doesn't need a browser. Scenes are listed in SCENES below.

const path = require("node:path");
const fs = require("node:fs");
const { chromium } = require("playwright");

const UI = path.resolve(__dirname, "../../../ui");
const MOCK = fs.readFileSync(path.join(__dirname, "mock-tauri.js"), "utf8");

// A photo for every media hash: a soft gradient picked from the hash, so
// avatars, server icons and attachments all look different.
function photo(hash) {
  let h = 0;
  for (const c of hash) h = (h * 31 + c.charCodeAt(0)) % 360;
  return `<svg xmlns="http://www.w3.org/2000/svg" width="1600" height="900" viewBox="0 0 160 90">
<defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1">
<stop offset="0" stop-color="hsl(${h} 70% 55%)"/><stop offset="1" stop-color="hsl(${(h + 60) % 360} 70% 30%)"/>
</linearGradient></defs><rect width="160" height="90" fill="url(#g)"/>
<circle cx="120" cy="30" r="18" fill="hsl(${(h + 30) % 360} 80% 75% / .5)"/>
<path d="M0 90 L50 45 L80 70 L110 40 L160 90 Z" fill="hsl(${h} 40% 15% / .6)"/></svg>`;
}

// A 2x2 PNG and a second of silence, for scenes that attach files.
const PNG = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAFklEQVR4nGNk+M/AwMDAxMDAwMDAAAANHQEDasKb6QAAAABJRU5ErkJggg==",
  "base64",
);
const WAV = (() => {
  const rate = 8000;
  const b = Buffer.alloc(44 + rate);
  b.write("RIFF", 0);
  b.writeUInt32LE(36 + rate, 4);
  b.write("WAVEfmt ", 8);
  b.writeUInt32LE(16, 16);
  b.writeUInt16LE(1, 20);
  b.writeUInt16LE(1, 22);
  b.writeUInt32LE(rate, 24);
  b.writeUInt32LE(rate, 28);
  b.writeUInt16LE(1, 32);
  b.writeUInt16LE(8, 34);
  b.write("data", 36);
  b.writeUInt32LE(rate, 40);
  b.fill(128, 44);
  return b;
})();

// Each scene opens the app in some state, then does a few clicks.
const SCENES = {
  // On a phone the list covers the chat it opened with.
  "chat": async (page) => (await page.evaluate(() => Phone.atHome())) && page.click('.channel >> nth=0'),
  "chat-dm": async (page) => page.click(".server.dm >> nth=0"),
  "dm-request": async (page) => page.click(".server.dm >> nth=1"),
  "home": async (page) => page.evaluate(() => document.documentElement.classList.add("at-home")),
  "status-menu": async (page) => page.click("#me-status-btn"),
  "search": async (page) => {
    await page.click("#open-search");
    await page.keyboard.type("tonight");
    await page.keyboard.press("Enter");
  },
  "pins": async (page) => page.click("#open-pins"),
  "member-menu": async (page) => {
    if (!(await page.isVisible("#members"))) await page.click("#toggle-members");
    await page.click(".member-list .member >> nth=2");
  },
  "invite": async (page) => page.click("#invite"),
  "new-beacon": async (page) => page.click("#add-server"),
  "new-message": async (page) => page.keyboard.press("Control+K"),
  "settings": async (page) => page.click("#me"),
  ...Object.fromEntries(
    ["appearance", "voice", "video", "overlay", "notifications", "app"].map((pane) => [
      `settings-${pane}`,
      async (page) => (await page.click("#me"), page.click(`.prefs-nav [data-pane="${pane}"]`)),
    ]),
  ),
  "remove-device": async (page) => {
    await page.click("#me");
    await page.click('.prefs-nav [data-pane="app"]');
    await page.locator("#device-list").scrollIntoViewIfNeeded();
    await page.click("#device-list .btn");
  },
  "devices": async (page) => {
    await page.click("#me");
    await page.click('.prefs-nav [data-pane="app"]');
    await page.locator(".prefs-pane:not([hidden]) > :last-child").scrollIntoViewIfNeeded();
  },
  "link": async (page) => (await page.click("#me"), await page.click('.prefs-nav [data-pane="app"]'), page.click("#link-open")),
  "server-settings": async (page) => page.click("#server-options"),
  "call-lobby": async (page) => setView(page, "call"),
  "call-elsewhere": { scene: { callElsewhere: true }, run: async (page) => setView(page, "call") },
  "in-call": { scene: { inCall: true }, run: async (page) => setView(page, "call") },
  "soundboard": { scene: { inCall: true }, run: async (page) => (await setView(page, "call"), page.click("#sb-toggle")) },
  "call-settings": { scene: { inCall: true }, run: async (page) => (await setView(page, "call"), page.click('.ctrl[data-ctrl="settings"]')) },
  "empty": { scene: { empty: true }, run: async () => {} },
  "daylight": { theme: "daylight", run: async () => {} },
  "daylight-call": { theme: "daylight", scene: { inCall: true }, run: async (page) => setView(page, "call") },
  "composer": async (page) => {
    await page.setInputFiles("#file-input", [
      { name: "clip.png", mimeType: "image/png", buffer: PNG },
      { name: "map.png", mimeType: "image/png", buffer: PNG },
    ]);
    await page.click("#message-input");
    await page.keyboard.type("look at this https://example.com/trailer");
    await page.waitForTimeout(900);
  },
  "reply-mention": async (page) => {
    await page.hover("#messages li.message >> nth=-2");
    await page.click('#messages .msg-tools [data-act="reply"]');
    await page.keyboard.type("sure @Ma");
  },
  "reply": async (page) => {
    await page.hover("#messages li.message >> nth=-2");
    await page.click('#messages .msg-tools [data-act="reply"]');
    await page.keyboard.type("sure");
  },
  "emoji-picker": async (page) => {
    await page.hover("#messages li.message >> nth=-1");
    await page.click('#messages .msg-tools [data-act="pick"]');
  },
  "soundboard-add": {
    scene: { inCall: true },
    run: async (page) => {
      await setView(page, "call");
      await page.click("#sb-toggle");
      await page.setInputFiles("#sb-file", { name: "victory.wav", mimeType: "audio/wav", buffer: WAV });
    },
  },
  "overlay": { page: "overlay.html", size: { width: 420, height: 260 }, run: async () => {} },
  "update": { scene: { update: true }, run: async () => {} },
};

async function data(page, key) {
  return page.evaluate((k) => k.split(".").reduce((o, p) => o[p], window.__mockData), key);
}

async function setView(page, view) {
  await page.evaluate((v) => localStorage.setItem("beacon.view", v), view);
  await page.reload();
  await page.waitForTimeout(600);
}

const PHONE = {
  viewport: { width: 393, height: 800 },
  deviceScaleFactor: 2,
  isMobile: true,
  hasTouch: true,
  userAgent: "Mozilla/5.0 (Linux; Android 16; Pixel 9) AppleWebKit/537.36 Chrome/140.0.0.0 Mobile Safari/537.36",
};
// These start from the list of Beacons; a phone shows the rest without it.
const FROM_HOME = /^(home|chat|dm-|settings|status-menu|new-beacon|devices|remove-device|link|empty)/;

async function shoot(browser, name, out, size) {
  const def = SCENES[name];
  const { scene = {}, theme, run, page: html = "index.html", size: fixed } = typeof def === "function" ? { run: def } : def;
  if (fixed) size = fixed;
  const phone = !!process.env.PHONE && !fixed;
  const page = await browser.newPage(phone ? PHONE : { viewport: size, deviceScaleFactor: 1 });
  page.on("pageerror", (e) => console.error(`[${name}] ${e.message}`));
  // The same moment every run, so two runs' pictures can be compared.
  await page.clock.setFixedTime(new Date("2026-12-18T19:30:00"));
  await page.addInitScript(`window.__BEACON_SCENE__ = ${JSON.stringify(scene)};\n${MOCK}`);
  if (theme) await page.addInitScript(`localStorage.setItem("beacon.theme", ${JSON.stringify(theme)})`);
  await page.route(/^http:\/\/beacon-media\.localhost\//, (route) => {
    const hash = new URL(route.request().url()).pathname.slice(1);
    route.fulfill({ contentType: "image/svg+xml", body: photo(hash || "0") });
  });
  await page.goto("file://" + path.join(UI, html));
  await page.waitForTimeout(600);
  if (phone && !FROM_HOME.test(name)) {
    const leave = () => document.documentElement.classList.remove("at-home");
    await page.evaluate(leave);
    page.on("load", () => page.evaluate(leave));
  }
  await run(page);
  await page.waitForTimeout(400);
  const file = path.join(out, `${name}${phone ? "-phone" : size.width < 1000 ? "-narrow" : ""}.png`);
  await page.screenshot({ path: file });
  await page.close();
  return file;
}

(async () => {
  const [out = "ui-preview", ...names] = process.argv.slice(2);
  fs.mkdirSync(out, { recursive: true });
  const browser = await chromium.launch();
  const sizes = [{ width: 1440, height: 900 }];
  if (process.env.NARROW) sizes.push({ width: 900, height: 700 });
  for (const name of names.length ? names : Object.keys(SCENES)) {
    for (const size of sizes) console.log(await shoot(browser, name, out, size));
  }
  await browser.close();
})();
