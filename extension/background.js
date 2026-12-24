import { PROTOCOL, fromMessage, fromDisconnect, modelsFor } from "./status.js";
import { createSessions } from "./session.js";
import "./settings.js";

const HOST = "com.easytitle.host";
const popups = new Set();
let port = null;
let status = { state: "connecting" };
let ticking = 0;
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
  send(msg) {
    // Nothing is queued here: without a port there is no session to feed.
    if (!port && msg.type === "start") connect();
    port?.postMessage(msg);
  },
  loaded,
  settings: () => settings,
  ready: (asr, mode) => models?.state === "ready" && modelsFor(models, { asr, mode }),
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
  changed() {
    publish(status);
    // While a tab is on without a session, look for its video once a second.
    // ponytail: enabled state dies with the worker, which the open native port keeps alive.
    const on = Boolean(sessions.state().active);
    if (on && !ticking) ticking = setInterval(sessions.probe, 1000);
    if (!on && ticking) ticking = clearInterval(ticking) ?? 0;
  },
});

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
      return;
    }
    publish(fromMessage(status, msg));
    if (status.state === "busy" || status.state === "version") return drop();
    sessions.fromHost(msg);
    if (msg.type === "hello") loaded.then(() => askModels());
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

// Only the popup may switch subtitles on: content scripts have a tab, web pages cannot connect.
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
    if (!Number.isInteger(msg?.tabId)) return;
    if (msg.type === "enable") {
      if (!port) connect();
      sessions.enable(msg.tabId);
    } else if (msg.type === "disable") {
      sessions.disable(msg.tabId);
    } else if (msg.type === "recheck") {
      sessions.probe();
    }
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
});

chrome.tabs.onRemoved.addListener((tabId) => sessions.disable(tabId));
