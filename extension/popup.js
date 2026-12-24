import { view, subtitleView } from "./status.js";

const title = document.getElementById("title");
const hint = document.getElementById("hint");
const retry = document.getElementById("retry");
const releases = document.getElementById("releases");
const toggle = document.getElementById("toggle");
const subtitle = document.getElementById("subtitle");
const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
let port;
let on = false;

function render(status) {
  const v = view(status);
  title.textContent = v.title;
  hint.textContent = v.hint;
  retry.hidden = !v.retry;
  releases.hidden = !v.releases;
  const s = subtitleView(status.subtitles, tab?.id);
  on = s.on;
  toggle.textContent = s.button;
  toggle.hidden = status.state !== "connected" && !on;
  subtitle.textContent = s.text;
}

// The service worker can be restarted at any time; reconnecting makes it rebuild the status.
function open() {
  port = chrome.runtime.connect({ name: "popup" });
  port.onMessage.addListener(render);
  port.onDisconnect.addListener(open);
}

retry.addEventListener("click", () => port.postMessage("retry"));
toggle.addEventListener("click", () => port.postMessage({ type: on ? "disable" : "enable", tabId: tab.id }));
open();
