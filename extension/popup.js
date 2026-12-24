import { view } from "./status.js";

const title = document.getElementById("title");
const hint = document.getElementById("hint");
const retry = document.getElementById("retry");
const releases = document.getElementById("releases");
let port;

function render(status) {
  const v = view(status);
  title.textContent = v.title;
  hint.textContent = v.hint;
  retry.hidden = !v.retry;
  releases.hidden = !v.releases;
}

// The service worker can be restarted at any time; reconnecting makes it rebuild the status.
function open() {
  port = chrome.runtime.connect({ name: "popup" });
  port.onMessage.addListener(render);
  port.onDisconnect.addListener(open);
}

retry.addEventListener("click", () => port.postMessage("retry"));
open();
