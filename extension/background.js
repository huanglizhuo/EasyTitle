import { PROTOCOL, fromMessage, fromDisconnect } from "./status.js";

const HOST = "com.easytitle.host";
const popups = new Set();
let port = null;
let status = { state: "connecting" };

function publish(next) {
  status = next;
  for (const popup of popups) popup.postMessage(status);
}

function drop() {
  port?.disconnect();
  port = null;
}

function connect() {
  drop();
  publish({ state: "connecting" });
  const native = chrome.runtime.connectNative(HOST);
  port = native;
  native.onMessage.addListener((msg) => {
    if (native !== port) return;
    publish(fromMessage(status, msg));
    if (status.state === "busy" || status.state === "version") drop();
  });
  native.onDisconnect.addListener(() => {
    const error = chrome.runtime.lastError?.message;
    if (native !== port) return;
    port = null;
    publish(fromDisconnect(status, error));
  });
  native.postMessage({ type: "hello", protocol: PROTOCOL, extVersion: chrome.runtime.getManifest().version });
}

chrome.runtime.onConnect.addListener((popup) => {
  if (popup.name !== "popup") return;
  popups.add(popup);
  popup.onDisconnect.addListener(() => popups.delete(popup));
  popup.onMessage.addListener((msg) => {
    if (msg === "retry") connect();
  });
  if (port) popup.postMessage(status);
  else connect();
});
