import { view, subtitleView, modelView } from "./status.js";

const $ = (id) => document.getElementById(id);
const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
const stored = await chrome.storage.local.get(["settings", "noticeSeen"]);
let settings = EasySettings.valid(stored.settings);
let port;
let last = { state: "connecting" };
let modelAction = "";

function render() {
  const v = view(last);
  $("title").textContent = v.title;
  $("hint").textContent = v.hint;
  // A working connection is not news; #title is still written, it is how the state can be read.
  $("title").hidden = $("hint").hidden = last.state === "connected";
  $("retry").hidden = !v.retry;
  $("releases").hidden = !v.releases;

  const s = subtitleView(last.subtitles, tab?.id, settings.enabled);
  const connected = last.state === "connected";
  const m = connected ? modelView(last.models, settings) : null;
  const on = s.on;
  $("toggle").textContent = s.button;
  $("subtitle").textContent = m && s.text === "需要下载模型" ? "" : s.text;
  $("warning").textContent = s.warning;
  $("action").textContent = s.action;
  $("action").hidden = !s.action || (!connected && !["重新开启", "刷新", "开启", "仍然显示字幕", "改用标签页声音"].includes(s.action));
  // What the message asks for is the main button; the master switch steps back.
  $("toggle").classList.toggle("secondary", !$("action").hidden);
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

  $("site-row").hidden = !site;
  $("site-name").textContent = site;
  $("site").checked = !settings.blockedSites.includes(site);
}
const site = EasySettings.site(tab?.url);

const form = $("settings");
for (const [name, list] of [["source", EasySettings.SOURCES], ["target", EasySettings.TARGETS]]) {
  form.elements[name].append(...list.map(([code, label]) => new Option(label, code)));
}
function fill() {
  for (const [key, value] of Object.entries(settings)) {
    const field = form.elements[key];
    if (!field) continue;
    if (field.type === "checkbox") field.checked = Boolean(value);
    else field.value = value;
  }
}
function save(changes) {
  settings = EasySettings.valid({ ...settings, ...changes });
  fill();
  chrome.storage.local.set({ settings });
  render();
}
fill();
form.addEventListener("input", (event) => {
  const { name, value, type, checked } = event.target;
  save({ [name]: type === "checkbox" ? checked : type === "range" ? Number(value) : value });
});
form.addEventListener("submit", (event) => event.preventDefault());
// The shortcut and dragging on the video write settings too; a stale copy here must not undo them.
chrome.storage.onChanged.addListener((changes, area) => {
  if (area !== "local" || !changes.settings) return;
  settings = EasySettings.valid(changes.settings.newValue);
  fill();
  render();
});
$("site").addEventListener("change", () => {
  const others = settings.blockedSites.filter((name) => name !== site);
  save({ blockedSites: $("site").checked ? others : [...others, site] });
});
chrome.commands.getAll().then((commands) => {
  $("shortcut").textContent = commands.find((c) => c.name === "cycle")?.shortcut || "未设置";
});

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
$("toggle").addEventListener("click", () => save({ enabled: !settings.enabled }));
$("models-button").addEventListener("click", () => port.postMessage({ type: modelAction }));
$("nano").addEventListener("click", () => save({ asr: "nano" }));
$("action").addEventListener("click", () => {
  if ($("action").textContent === "刷新") chrome.tabs.reload(tab.id);
  else port.postMessage({ type: "start", ...($("action").textContent === "改用标签页声音" && { tab: true }) });
});
render();
open();
