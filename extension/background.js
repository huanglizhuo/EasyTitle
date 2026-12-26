import { PROTOCOL, fromMessage, fromDisconnect, modelsFor } from "./status.js";
import { createSessions } from "./session.js";
import "./settings.js";

const HOST = "com.easytitle.host";
const popups = new Set();
let port = null;
let status = { state: "connecting" };
let models = null; // the host's last `models` message
let settings = EasySettings.valid();
const loaded = chrome.storage.local.get("settings").then((stored) => {
  settings = EasySettings.valid(stored.settings);
});

function publish(next) {
  status = next;
  for (const popup of popups) popup.postMessage(snapshot());
}

const snapshot = () => ({ ...status, subtitles: sessions.state(), models });

// `download` only ever comes from the popup button; `status` is free to ask at any time.
function askModels(action = "status") {
  if (status.state !== "connected") return;
  port?.postMessage({ type: "models", action, asr: settings.asr, mode: settings.mode });
}

function drop() {
  port?.disconnect();
  port = null;
  models = null;
  sessions.hostGone();
}

const sessions = createSessions({
  // Nothing is queued here: without a port there is no session to feed.
  send: (msg) => port?.postMessage(msg),
  // For a session about to start. Only the user retries a host that turned us away.
  host(force) {
    if (port) return true;
    if (!force && ["missing", "version", "busy"].includes(status.state)) return false;
    connect();
    return true;
  },
  loaded,
  settings: () => settings,
  ready: (asr, mode) => models?.state === "ready" && modelsFor(models, { asr, mode }),
  missing: (asr, mode) => modelsFor(models, { asr, mode }) && models.state !== "ready",
  now: () => Date.now(),
  async probe(tabId) {
    try {
      await chrome.tabs.sendMessage(tabId, { type: "probe" });
      return true;
    } catch {
      return false;
    }
  },
  wait: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
  uuid: () => crypto.randomUUID(),
  changed: () => publish(status),
});

// Subtitles go to the tab in front, which the worker looks up itself.
async function follow(force = false) {
  await loaded;
  if (!settings.enabled) return;
  const [tab] = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
  sessions.follow(/^https?:/.test(tab?.url) ? tab.id : null, force);
}

function connect() {
  drop();
  publish({ state: "connecting" });
  const native = chrome.runtime.connectNative(HOST);
  port = native;
  native.onMessage.addListener((msg) => {
    if (native !== port) return;
    if (msg.type === "models") {
      models = msg;
      sessions.sync();
      publish(status);
      if (msg.state === "ready") follow(); // a download may just have finished
      return;
    }
    publish(fromMessage(status, msg));
    if (status.state === "busy" || status.state === "version") return drop();
    sessions.fromHost(msg);
    if (msg.type === "hello") {
      loaded.then(() => askModels());
      follow();
    }
    else if (msg.code === "MODEL_MISSING") askModels();
  });
  native.onDisconnect.addListener(() => {
    const error = chrome.runtime.lastError?.message;
    if (native !== port) return;
    port = null;
    models = null;
    sessions.hostGone();
    publish(fromDisconnect(status, error));
  });
  native.postMessage({ type: "hello", protocol: PROTOCOL, extVersion: chrome.runtime.getManifest().version });
}

// Only the popup may force subtitles on: content scripts have a tab, web pages cannot connect.
function fromPopup(sender) {
  return !sender.tab && sender.id === chrome.runtime.id && sender.url === chrome.runtime.getURL("popup.html");
}

chrome.runtime.onConnect.addListener((client) => {
  if (client.name === "video" && client.sender.tab) {
    client.onMessage.addListener((msg) => {
      if (msg.type === "candidate") sessions.candidate(client, msg);
      else sessions.fromContent(client, msg);
    });
    client.onDisconnect.addListener(() => sessions.contentGone(client));
    return;
  }
  if (client.name !== "popup") return;
  popups.add(client);
  client.onDisconnect.addListener(() => popups.delete(client));
  client.onMessage.addListener((msg) => {
    if (msg === "retry") connect();
    if (!fromPopup(client.sender)) return;
    if (msg?.type === "download" || msg?.type === "cancel") return askModels(msg.type);
    if (msg?.type === "start") follow(true);
  });
  if (!port) return connect();
  client.postMessage(snapshot());
  loaded.then(() => askModels());
});

chrome.storage.onChanged.addListener((changes, area) => {
  if (area !== "local" || !changes.settings) return;
  const before = settings;
  settings = EasySettings.valid(changes.settings.newValue);
  if (before.asr !== settings.asr || before.mode !== settings.mode) askModels();
  sessions.sync();
  if (before.enabled && !settings.enabled) sessions.off();
  else if (!before.enabled && settings.enabled) follow(true);
});

chrome.tabs.onRemoved.addListener((tabId) => sessions.close(tabId));
chrome.tabs.onActivated.addListener(() => follow());
chrome.windows.onFocusChanged.addListener((windowId) => {
  if (windowId !== chrome.windows.WINDOW_ID_NONE) follow();
});
// Also covers what content.js cannot hear: videos in closed shadow roots, and unmuting.
chrome.tabs.onUpdated.addListener((tabId, changes) => {
  if (changes.audible === true) follow();
});
// Only a hint to look; it carries no authority.
chrome.runtime.onMessage.addListener((msg, sender) => {
  if (msg?.type === "playing" && sender.id === chrome.runtime.id && sender.tab) follow();
});
follow();
