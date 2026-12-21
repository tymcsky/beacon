// Writes a line to Beacon's log file, since the webview's console can't be
// seen in the app. Loaded after main.js, before the scripts that log.

function uiLog(level, message) {
  window.__TAURI__.core.invoke("ui_log", { level, message: String(message) }).catch(() => {});
}
