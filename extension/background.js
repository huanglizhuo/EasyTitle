import { PROTOCOL, fromMessage, fromDisconnect } from "./status.js";
import { createSessions } from "./session.js";

const HOST = "com.easytitle.host";
const popups = new Set();
let port = null;
let status = { state: "connecting" };
let ticking = 0;

function publish(next) {
  status = next;
  for (const popup of popups) popup.postMessage({ ...status, subtitles: sessions.state() });
}

function drop() {
  port?.disconnect();
  port = null;
  sessions.hostGone();
}

const sessions = createSessions({
  send(msg) {
    // Nothing is queued here: without a port there is no session to feed.
    if (!port && msg.type === "start") connect();
    port?.postMessage(msg);
  },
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
    publish(fromMessage(status, msg));
    if (status.state === "busy" || status.state === "version") drop();
    else sessions.fromHost(msg);
  });
  native.onDisconnect.addListener(() => {
    const error = chrome.runtime.lastError?.message;
    if (native !== port) return;
    port = null;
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
    if (!fromPopup(client.sender) || !Number.isInteger(msg?.tabId)) return;
    if (msg.type === "enable") {
      if (!port) connect();
      sessions.enable(msg.tabId);
    } else if (msg.type === "disable") {
      sessions.disable(msg.tabId);
    }
  });
  if (port) client.postMessage({ ...status, subtitles: sessions.state() });
  else connect();
});

chrome.tabs.onRemoved.addListener((tabId) => sessions.disable(tabId));
