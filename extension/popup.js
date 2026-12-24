import { view, subtitleView, modelView } from "./status.js";

const $ = (id) => document.getElementById(id);
const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
const stored = await chrome.storage.local.get(["settings", "noticeSeen"]);
let settings = EasySettings.valid(stored.settings);
let port;
let last = { state: "connecting" };
let on = false;
let modelAction = "";

function render() {
  const v = view(last);
  $("title").textContent = v.title;
  $("hint").textContent = v.hint;
  $("retry").hidden = !v.retry;
  $("releases").hidden = !v.releases;

  const s = subtitleView(last.subtitles, tab?.id);
  const connected = last.state === "connected";
  const m = connected ? modelView(last.models, settings) : null;
  on = s.on;
  $("toggle").textContent = s.button;
  $("toggle").hidden = !connected && !on;
  $("toggle").disabled = !on && Boolean(m);
  $("subtitle").textContent = m && s.text === "需要下载模型" ? "" : s.text;
  $("warning").textContent = s.warning;
  $("action").textContent = s.action;
  $("action").hidden = !s.action;
  $("behind").hidden = !s.behind || settings.asr === "nano";

  $("models").hidden = !m;
  if (m) {
    $("models-title").textContent = m.title;
    $("models-items").replaceChildren(...m.items.map((text) => Object.assign(document.createElement("li"), { textContent: text })));
    $("models-progress").hidden = m.total === undefined;
    if (m.total !== undefined) Object.assign($("models-progress"), { max: m.total, value: m.done });
    $("models-text").textContent = m.text;
    $("models-button").textContent = m.button;
    $("models-button").classList.toggle("secondary", m.action === "cancel");
    modelAction = m.action;
  }
  $("settings").hidden = !connected && !on;
}

const form = $("settings");
for (const [name, list] of [["source", EasySettings.SOURCES], ["target", EasySettings.TARGETS]]) {
  form.elements[name].append(...list.map(([code, label]) => new Option(label, code)));
}
function fill() {
  for (const [key, value] of Object.entries(settings)) form.elements[key].value = value;
}
function save(changes) {
  settings = EasySettings.valid({ ...settings, ...changes });
  fill();
  chrome.storage.local.set({ settings });
  render();
}
fill();
form.addEventListener("input", (event) => {
  const { name, value, type } = event.target;
  save({ [name]: type === "range" ? Number(value) : value });
});
form.addEventListener("submit", (event) => event.preventDefault());

if (!stored.noticeSeen) {
  $("notice").hidden = false;
  chrome.storage.local.set({ noticeSeen: true });
}

// The service worker can be restarted at any time; reconnecting makes it rebuild the status.
function open() {
  port = chrome.runtime.connect({ name: "popup" });
  port.onMessage.addListener((status) => {
    last = status;
    render();
  });
  port.onDisconnect.addListener(open);
}

$("retry").addEventListener("click", () => port.postMessage("retry"));
$("toggle").addEventListener("click", () => port.postMessage({ type: on ? "disable" : "enable", tabId: tab.id }));
$("models-button").addEventListener("click", () => port.postMessage({ type: modelAction }));
$("nano").addEventListener("click", () => save({ asr: "nano" }));
$("action").addEventListener("click", () => {
  const label = $("action").textContent;
  if (label === "刷新") chrome.tabs.reload(tab.id);
  else port.postMessage({ type: label === "知道了" ? "disable" : "recheck", tabId: tab.id });
});
open();
