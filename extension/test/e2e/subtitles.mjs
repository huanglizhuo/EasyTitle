// Usage: node extension/test/e2e/subtitles.mjs [path/to/easytitle-host] [case-name-filter]
// Real Chrome, real host, real models. Media is made at run time with `say` and ffmpeg.
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import assert from "node:assert/strict";
import { ROOT, ID, tmp, browsers, hostPids, sleep, until, alive, trackHosts, launch, cleanup, attach, targets, findTarget } from "./helpers.mjs";

const FFMPEG = path.join(ROOT, ".local/bin/ffmpeg");
const filter = process.argv[3] ?? "";
const origin = `chrome-extension://${ID}/`;

// ---------- media ----------

const RATE = 16000;
const SETS = {
  first: [
    "Apples are growing on the old tree behind my house.",
    "Bicycles should always stop when the traffic light turns red.",
    "Children like to play in the park after school.",
    "Doctors recommend drinking plenty of water every day.",
    "Elephants can remember places for many years.",
    "Farmers begin their work before the sun comes up.",
    "Guitars need to be tuned before every concert.",
    "Heavy rain is expected across the country tonight.",
    "Islands in the north are very cold during winter.",
    "Journalists asked the minister several difficult questions.",
    "Kittens usually sleep for most of the afternoon.",
    "Lemons make this fish taste much better.",
  ],
  second: [
    "Mountains in this region are covered with snow.",
    "Nurses at the hospital work very long shifts.",
    "Oranges from the market were sweet and fresh.",
    "Painters finished the kitchen on Friday morning.",
  ],
};
const GAP = 6;
const FIRST_AT = 2;

const ffmpeg = (args, input) =>
  execFileSync(FFMPEG, ["-hide_banner", "-loglevel", "error", "-y", ...args], { input, maxBuffer: 1 << 28 });

// One sentence every GAP seconds; the recorded start is where its speech really begins.
function speech(name) {
  const sentences = SETS[name];
  const total = (FIRST_AT + sentences.length * GAP) * RATE;
  const track = new Int16Array(total);
  const truth = sentences.map((text, i) => {
    const aiff = path.join(tmp, `${name}-${i}.aiff`);
    execFileSync("say", ["-v", "Samantha", "-o", aiff, text]);
    const raw = ffmpeg(["-i", aiff, "-ac", "1", "-ar", String(RATE), "-f", "s16le", "-"]);
    const pcm = new Int16Array(raw.buffer, raw.byteOffset, raw.length / 2);
    const from = pcm.findIndex((v) => Math.abs(v) > 300);
    const clip = pcm.subarray(from, from + (GAP - 1) * RATE);
    const at = FIRST_AT + i * GAP;
    track.set(clip, at * RATE);
    return { key: text.split(" ")[0].toLowerCase(), at };
  });
  const file = path.join(tmp, `${name}.s16`);
  fs.writeFileSync(file, Buffer.from(track.buffer));
  return { file, truth, seconds: total / RATE };
}

function splitMp4(data) {
  const boxes = [];
  for (let at = 0; at < data.length; ) {
    const size = data.readUInt32BE(at);
    boxes.push({ type: data.toString("latin1", at + 4, at + 8), at, size });
    at += size;
  }
  const starts = [0];
  for (const b of boxes) if (b.type === "moof") starts.push(b.at);
  return starts;
}

function splitWebm(data) {
  const starts = [0];
  const cluster = Buffer.from("1f43b675", "hex");
  for (let at = data.indexOf(cluster); at >= 0; at = data.indexOf(cluster, at + 4)) starts.push(at);
  return starts;
}

const media = {}; // name -> { bytes, cuts: [init, fragment...], mime }
function encode(name, mime, args) {
  const file = path.join(tmp, name);
  ffmpeg([...args, file]);
  const data = fs.readFileSync(file);
  const starts = name.endsWith(".webm") ? splitWebm(data) : splitMp4(data);
  starts.push(data.length);
  media[name] = { data, parts: starts.slice(0, -1).map((s, i) => [s, starts[i + 1]]), mime };
}

function makeMedia() {
  const fmp4 = ["-f", "mp4", "-movflags", "frag_keyframe+empty_moov+default_base_moof", "-frag_duration", "2000000"];
  const picture = (seconds) => ["-f", "lavfi", "-i", `color=c=darkgreen:s=160x90:r=25:d=${seconds}`];
  const h264 = ["-c:v", "libx264", "-preset", "ultrafast", "-profile:v", "baseline", "-pix_fmt", "yuv420p", "-g", "50"];
  const out = {};
  for (const name of Object.keys(SETS)) {
    const s = (out[name] = speech(name));
    const pcm = ["-f", "s16le", "-ar", String(RATE), "-ac", "1", "-i", s.file];
    const aac = ["-c:a", "aac", "-ar", "48000", "-b:a", "96k"];
    encode(`${name}-a.mp4`, 'audio/mp4; codecs="mp4a.40.2"', [...pcm, ...aac, ...fmp4]);
    encode(`${name}-v.mp4`, 'video/mp4; codecs="avc1.42c01e"', [...picture(s.seconds), ...h264, ...fmp4]);
    encode(`${name}-muxed.mp4`, 'video/mp4; codecs="avc1.42c01e,mp4a.40.2"', [...picture(s.seconds), ...pcm, ...h264, ...aac, ...fmp4]);
    encode(`${name}-a.webm`, 'audio/webm; codecs="opus"', [...pcm, "-c:a", "libopus", "-ar", "48000", "-f", "webm", "-dash", "1", "-cluster_time_limit", "2000"]);
    encode(`${name}-v.webm`, 'video/webm; codecs="vp8"', [...picture(s.seconds), "-c:v", "libvpx", "-g", "50", "-f", "webm", "-dash", "1", "-cluster_time_limit", "2000"]);
  }
  return out;
}

// ---------- site ----------

// A small MSE player. `?a=first-a.mp4&v=first-v.mp4`; &lazy=1 buffers only near the playhead,
// &abort=1 also calls abort() on a seek, as many players do.
const PLAYER = `
const query = new URLSearchParams(location.search);
window.errors = [];
addEventListener("error", (e) => errors.push(String(e.message)));
window.load = async function (video, names) {
  const source = new MediaSource();
  video.src = URL.createObjectURL(source);
  await new Promise((r) => source.addEventListener("sourceopen", r, { once: true }));
  const tracks = await Promise.all(names.map(async (name) => {
    const meta = await (await fetch("/meta/" + name)).json();
    const data = await (await fetch("/media/" + name)).arrayBuffer();
    return { ...meta, data, buffer: source.addSourceBuffer(meta.mime), done: new Set() };
  }));
  const append = (t, i) => new Promise((resolve, reject) => {
    t.buffer.addEventListener("updateend", resolve, { once: true });
    try { t.buffer.appendBuffer(t.data.slice(...t.parts[i])); } catch (e) { errors.push(e.message); reject(e); }
  });
  let filling = false;
  async function fill() {
    if (filling) return;
    filling = true;
    for (const t of tracks) {
      if (!t.done.has(0)) { await append(t, 0); t.done.add(0); }
      for (let i = 1; i < t.parts.length; i++) {
        const start = (i - 1) * 2;
        const near = !query.get("lazy") || (start + 2 > video.currentTime - 2 && start < video.currentTime + 14);
        if (near && !t.done.has(i)) { await append(t, i); t.done.add(i); }
      }
    }
    filling = false;
  }
  await fill();
  if (query.get("lazy")) {
    video.addEventListener("timeupdate", fill);
    video.addEventListener("seeking", () => {
      if (query.get("abort")) for (const t of tracks) if (!t.buffer.updating) t.buffer.abort();
      fill();
    });
  }
};
`;
const BOOT = `load(document.querySelector("video"), [query.get("a"), query.get("v")].filter(Boolean));`;
// Makes the hook's own bookkeeping throw on every call.
const BREAK = `for (const key of ["get", "set", "has"]) WeakMap.prototype[key] = () => { throw new Error("broken on purpose"); };`;

const html = (body) =>
  `<!doctype html><meta charset="utf-8"><title>e2e</title><body style="margin:0;background:#222">${body}`;
const VIDEO = `<video controls style="width:640px;height:360px;display:block"></video>`;

// The first set's sentences as the site's own subtitles, at the times they are spoken.
const vtt = () =>
  "WEBVTT\n\n" + SETS.first.map((text, i) => {
    const time = (s) => `00:${String(Math.floor(s / 60)).padStart(2, "0")}:${String(s % 60).padStart(2, "0")}.000`;
    const at = FIRST_AT + i * GAP;
    return `${time(at)} --> ${time(at + GAP - 1)}\n${text}`;
  }).join("\n\n") + "\n";

let otherPort;
function serve(request, response) {
  const url = new URL(request.url, "http://x");
  const reply = (type, body, headers = {}) => {
    response.writeHead(200, { "content-type": type, ...headers });
    response.end(body);
  };
  const [, kind, name] = url.pathname.split("/");
  if (kind === "media") return reply("application/octet-stream", media[name].data);
  if (kind === "meta") return reply("application/json", JSON.stringify({ mime: media[name].mime, parts: media[name].parts }));
  if (kind === "player.js") return reply("text/javascript", PLAYER);
  if (kind === "boot.js") return reply("text/javascript", BOOT);
  if (kind === "subs.vtt") return reply("text/vtt", vtt());
  const scripts = `<script src="/player.js"></script><script src="/boot.js"></script>`;
  if (kind === "page") return reply("text/html", html(VIDEO + scripts));
  // The video names its file directly: there are no buffers to read, its sound is recorded as it plays.
  if (kind === "file") return reply("text/html", html(VIDEO.replace("<video", `<video src="/media/first-muxed.mp4"`)));
  if (kind === "csp") {
    return reply("text/html", html(VIDEO + scripts), {
      "content-security-policy": "default-src 'none'; script-src 'self'; connect-src 'self'; media-src blob:; style-src 'none'",
    });
  }
  if (kind === "subtitled") {
    const track = `<track kind="subtitles" srclang="en" src="/subs.vtt"></video>`;
    return reply("text/html", html(VIDEO.replace("</video>", track) + scripts));
  }
  if (kind === "broken") return reply("text/html", html(`<script>${BREAK}</script>` + VIDEO + scripts));
  if (kind === "frame") {
    return reply("text/html", html(`<iframe style="width:660px;height:380px;border:0" allow="autoplay; fullscreen" src="http://127.0.0.1:${otherPort}/page${url.search}"></iframe>`));
  }
  response.writeHead(404).end();
}

// ---------- browser ----------

let ports;
const url = (route, query) => `http://localhost:${ports[0]}/${route}?${new URLSearchParams(query)}`;

// A browser with one page; `start()` and `toggle()` click buttons in the real action popup of that tab.
async function open(name, pageUrl, { frame = false, beforeExtension = false, headed = false, audible = false } = {}) {
  let targetId;
  const create = async (browser) => {
    // A tab, not a new window: headless Chrome refuses fullscreen in the latter.
    ({ targetId } = await browser.send("Target.createTarget", { url: pageUrl }));
    await browser.send("Target.activateTarget", { targetId });
  };
  const hasMedia = (page) =>
    until(`${name} page has media`, () => page.evaluate("document.querySelector('video')?.readyState >= 2"));
  const browser = await launch(name, {
    dataDir: path.join(tmp, "data-" + name),
    origin,
    flags: ["--autoplay-policy=no-user-gesture-required", "--window-size=1000,800"],
    beforeLoad: beforeExtension
      ? async (browser) => {
          await create(browser);
          // Otherwise the page may only open once the extension is there, or load its video behind the panel's tab.
          await hasMedia(await attach(browser, targetId));
        }
      : undefined,
    headed,
    audible,
  });
  await browser.shows("已连接");
  trackHosts(browser.child.pid);
  if (!targetId) await create(browser);
  const top = await attach(browser, targetId);
  let page = top;
  if (frame) page = await attach(browser, (await findTarget(browser, "iframe", (u) => u.includes("127.0.0.1"))).targetId);
  await hasMedia(page);

  let popup;
  async function popupText() {
    if (!popup) await openPopup();
    return popup.evaluate("document.getElementById('subtitle').textContent + '|' + document.getElementById('toggle').textContent");
  }
  async function toggle() {
    await openPopup();
    await popup.evaluate("document.getElementById('toggle').click()");
  }
  // A paused video does not start by itself: "立即开启".
  async function start() {
    await openPopup();
    await until("start offered", async () => {
      const label = await popup.evaluate("document.getElementById('action').hidden ? '' : document.getElementById('action').textContent");
      return label === "立即开启" || label;
    });
    await popup.evaluate("document.getElementById('action').click()");
  }
  async function openPopup() {
    await browser.send("Target.activateTarget", { targetId });
    const tab = await findTarget(browser, "tab", (u) => u === pageUrl);
    const known = new Set((await targets(browser)).map((t) => t.targetId));
    await browser.send("Extensions.triggerAction", { id: ID, targetId: tab.targetId });
    let found;
    await until("action popup", async () => {
      found = (await targets(browser)).find((t) => t.type === "page" && !known.has(t.targetId) && t.url.endsWith("/popup.html"));
      return Boolean(found);
    });
    popup = await attach(browser, found.targetId);
    await until("popup ready", () => popup.evaluate("document.getElementById('title')?.textContent === '已连接' && document.getElementById('toggle').textContent !== ''"));
    await sleep(200);
  }
  const says = (text, ms) =>
    until(`${name}: popup says ${text}`, async () => {
      const now = await popupText();
      return now.includes(text) || now;
    }, ms);
  const isolated = (expression) => page.evaluate(expression, { isolated: true });
  const overlay = () => isolated("({ text: EasyContent.current()?.overlay.text ?? '' })");
  // A real mouse click: fullscreen wants a user gesture, and headed Chrome is what users run.
  async function fullscreen(selector) {
    await browser.send("Target.activateTarget", { targetId });
    await page.evaluate(`addEventListener("click", (e) => { e.stopPropagation(); e.preventDefault(); document.querySelector("${selector}").requestFullscreen(); }, { capture: true, once: true })`);
    for (const type of ["mousePressed", "mouseReleased"]) {
      await browser.send("Input.dispatchMouseEvent", { type, x: 100, y: 100, button: "left", clickCount: 1 }, page.sessionId);
    }
    await until(`${selector} fullscreen`, () => page.evaluate(`document.fullscreenElement === document.querySelector("${selector}")`));
  }

  async function choose(field, value) {
    await openPopup();
    await popup.evaluate(`(() => { const e = document.querySelector('[name=${field}]'); e.value = '${value}'; e.dispatchEvent(new Event('input', { bubbles: true })); })()`);
  }

  return { choose, fullscreen, browser, targetId, page, start, toggle, says, popupText, isolated, overlay };
}

// Records every change of the on-screen text together with the video time it happened at.
const SAMPLER = `(() => {
  globalThis.seen = [];
  let last = "";
  clearInterval(globalThis.sampler);
  globalThis.sampler = setInterval(() => {
    const run = EasyContent.current();
    const text = run?.overlay.text ?? "";
    if (text === last) return;
    const fresh = text.split("\\n").filter((line) => line && !last.split("\\n").includes(line));
    last = text;
    const video = run?.video;
    for (const line of fresh) seen.push({ line, at: video.currentTime, rate: video.playbackRate, playing: !video.paused && !video.seeking });
  }, 10);
})()`;

const word = (line) => line.toLowerCase().match(/[a-z]+/)?.[0];

// Cues that start a sentence, against the time the sentence really starts.
function errors(seen, truth) {
  return seen.filter((s) => s.playing).flatMap((s) => {
    const sentence = truth.find((t) => t.key === word(s.line));
    return sentence ? [{ key: sentence.key, rate: s.rate, expected: sentence.at, got: +s.at.toFixed(3), error: +(s.at - sentence.at).toFixed(3) }] : [];
  });
}

const VIDEO_JS = "document.querySelector('video')";

async function ready(tab, seconds = 30) {
  await tab.says("已准备到", 60000);
  await until("prepared far enough", async () => {
    const [, m, s] = (await tab.popupText()).match(/已准备到 (\d+):(\d+)/) ?? [];
    return +m * 60 + +s >= seconds || tab.popupText();
  }, 60000);
}

// Plays from `from` to `to` and returns what was shown.
async function play(tab, from, to, rate) {
  await tab.page.evaluate(`${VIDEO_JS}.pause(); ${VIDEO_JS}.currentTime = ${from}; ${VIDEO_JS}.playbackRate = ${rate};`);
  await sleep(300);
  await tab.isolated(SAMPLER);
  await tab.page.evaluate(`${VIDEO_JS}.play()`);
  await until(`played to ${to}s`, () => tab.page.evaluate(`${VIDEO_JS}.currentTime >= ${to} || ${VIDEO_JS}.currentTime`), ((to - from) / rate + 20) * 1000);
  const seen = await tab.isolated("seen");
  await tab.page.evaluate(`${VIDEO_JS}.pause()`);
  return seen;
}

function checkSync(label, list, expected) {
  console.log(`  ${label}: ${list.map((e) => `${e.key}@${e.expected}s ${e.error >= 0 ? "+" : ""}${e.error}`).join(", ") || "no cues matched"}`);
  assert.ok(list.length >= expected, `${label}: only ${list.length} of ${expected} sentence cues seen`);
  const worst = Math.max(...list.map((e) => Math.abs(e.error)));
  assert.ok(worst <= 0.5, `${label}: worst sync error ${worst} s`);
}

const nothingLeft = (tab) =>
  tab.page.evaluate(`document.querySelectorAll('[popover], track').length`);

// ---------- cases ----------

let truth;
const cases = {
  async "default on: follows the active tab"() {
    const a = await open("follow", url("page", { a: "first-a.mp4", v: "first-v.mp4" }), { audible: true });
    const { browser } = a;
    // No popup at all, not even the tab launch() used to check the connection.
    const panel = () => targets(browser).then((all) => all.find((t) => t.type === "page" && t.url.endsWith("/popup.html")));
    await browser.send("Target.closeTarget", { targetId: (await panel()).targetId });
    const bUrl = url("page", { a: "second-a.mp4", v: "second-v.mp4" });
    const { targetId: bId } = await browser.send("Target.createTarget", { url: bUrl });
    const bPage = await attach(browser, bId);
    await until("page b has media", () => bPage.evaluate("document.querySelector('video')?.readyState >= 2"));
    const activate = (targetId) => browser.send("Target.activateTarget", { targetId });
    const tabs = { A: a.page, B: bPage };
    const inContent = (page, expression) => page.evaluate(expression, { isolated: true });
    const running = async () => {
      let out = "";
      for (const [name, page] of Object.entries(tabs)) if (await inContent(page, "Boolean(EasyContent.current())")) out += name;
      return out;
    };
    const overlays = (page) => page.evaluate("document.querySelectorAll('[popover]').length");
    const onlyIn = (name, ms = 30000) =>
      until(`session only in ${name || "no tab"}`, async () => {
        const now = await running();
        return now === name || now;
      }, ms);
    const video = (page, code) => page.evaluate(`(() => { const v = ${VIDEO_JS}; ${code} })()`);

    await activate(a.targetId);
    await video(a.page, "v.loop = true; v.muted = true; v.play()");
    await sleep(4000);
    assert.equal(await running(), "", "a muted video starts nothing");
    await video(a.page, "v.muted = false");
    await onlyIn("A");
    await until("a cue in A", async () => Boolean((await inContent(a.page, "EasyContent.current()?.overlay.text"))) || "no text", 90000);

    await activate(bId);
    await sleep(3000);
    assert.equal(await running(), "A", "a paused video elsewhere leaves A alone");
    await video(bPage, "v.loop = true; v.play()");
    await onlyIn("B");
    assert.equal(await overlays(a.page), 0);
    await activate(a.targetId);
    await onlyIn("A");
    assert.equal(await overlays(bPage), 0);

    await a.toggle();
    await onlyIn("");
    await activate(bId);
    await video(bPage, "v.pause(); return v.play()");
    await sleep(3000);
    assert.deepEqual([await running(), await overlays(a.page), await overlays(bPage)], ["", 0, 0], "stays off");
    await a.toggle();
    await onlyIn("A");
  },

  async "same-origin mp4 file: recorded as it plays, subtitles follow live"() {
    const tab = await open("file", url("file", {}));
    await tab.start();
    await until("recording", () => tab.isolated("Boolean(EasyContent.current()?.recorder)"));
    await tab.page.evaluate(`${VIDEO_JS}.currentTime = 0`);
    await tab.isolated(SAMPLER);
    await tab.page.evaluate(`${VIDEO_JS}.play()`);
    await tab.says("跟播模式，字幕会晚几秒", 60000);
    await until("played", () => tab.page.evaluate(`${VIDEO_JS}.currentTime >= 62 || ${VIDEO_JS}.currentTime`), 90000);
    const late = errors(await tab.isolated("seen"), truth.first.truth);
    console.log(`  behind the speech: ${late.map((e) => `${e.key} +${e.error}`).join(", ") || "no cues matched"}`);
    assert.ok(late.length >= 5, `only ${late.length} sentences shown`);
    for (const e of late) assert.ok(e.error > 0 && e.error <= 15 + GAP, `${e.key} ${e.error} s`);
    await tab.toggle();
    await until("nothing left after disabling", async () => (await nothingLeft(tab)) === 0);
  },

  async "bilingual: translation arrives under an unmoved original; target and mode changes keep earlier cues"() {
    const tab = await open("bilingual", url("page", { a: "first-a.mp4", v: "first-v.mp4" }));
    await tab.start();
    await ready(tab, 14);
    await tab.page.evaluate(`${VIDEO_JS}.currentTime = 8.5`);
    const now = () => tab.isolated("(({ text = '', translation = '' } = {}) => ({ text, translation }))(EasyContent.current()?.overlay)");
    const wait = (what, test) => until(what, async () => { const o = await now(); return test(o) ? true : o; }, 90000);
    await wait("chinese translation", (o) => /bicycles|traffic/i.test(o.text) && /[\u4e00-\u9fff]/.test(o.translation));
    const first = await now();
    console.log(`  zh: ${first.translation} / ${first.text}`);
    // Every change of the two lines, with the original's box at that moment.
    await tab.isolated(`(() => {
      globalThis.run0 = EasyContent.current();
      const span = chrome.dom.openOrClosedShadowRoot(document.querySelector('[popover]')).querySelector('.o');
      globalThis.states = [];
      let last = "";
      setInterval(() => {
        const { text, translation } = run0.overlay;
        const state = JSON.stringify({ text, translation, box: span.getBoundingClientRect().toJSON() });
        if (state !== last) states.push(JSON.parse(last = state));
      }, 10);
    })()`);
    await tab.choose("target", "ja");
    await wait("japanese translation", (o) => /[\u3040-\u30ff]/.test(o.translation));
    const states = await tab.isolated("states");
    const same = states.filter((s) => s.text === first.text);
    assert.equal(same.length, states.length, "the original line never changed or vanished");
    for (const state of same) assert.deepEqual(state.box, same[0].box, "original moved");
    console.log(`  original box unchanged over ${same.length} states, untranslated seen: ${same.some((s) => !s.translation)}`);
    await tab.choose("mode", "translation");
    await wait("translation only", (o) => !o.text && o.translation);
    await tab.choose("mode", "original");
    await wait("original only", (o) => o.text === first.text && !o.translation);
    await tab.choose("mode", "bilingual");
    await tab.choose("target", "zh");
    await wait("both again", (o) => o.text === first.text && /[\u4e00-\u9fff]/.test(o.translation));
    assert.equal(await tab.isolated("EasyContent.current() === run0"), true, "same session");
    await tab.toggle();
  },

  async "rates 0.75 / 1.5 / 2, ten seeks, disable (MP4, separate buffers, lazy player)"() {
    const tab = await open("sync", url("page", { a: "first-a.mp4", v: "first-v.mp4", lazy: 1 }));
    await tab.start();
    await ready(tab, 14);
    const t = truth.first.truth;
    checkSync("rate 0.75", errors(await play(tab, 0, 15, 0.75), t), 3);
    checkSync("rate 1.5", errors(await play(tab, 13, 40, 1.5), t), 4);
    checkSync("rate 2", errors(await play(tab, 37, 62, 2), t), 4);
    // Ten seeks, each landing 1.5 s before a sentence: forward, back, and into audio the player had not loaded.
    const landed = [];
    for (const i of [1, 10, 3, 11, 0, 7, 2, 9, 5, 8]) {
      const seen = await play(tab, t[i].at - 1.5, t[i].at + 1.5, 1);
      const hit = errors(seen, [t[i]])[0];
      landed.push(hit ?? { key: t[i].key, expected: t[i].at, error: 99, rate: 1 });
    }
    checkSync("after 10 seeks", landed, 10);

    await tab.toggle();
    await until("nothing left after disabling", async () => {
      const left = await nothingLeft(tab);
      return left === 0 || left;
    });
    assert.equal(await tab.isolated("EasyContent.current()"), null);
    assert.deepEqual(await tab.page.evaluate("errors"), []);
  },

  async "WebM (abort on seek), overlay, new source replaces old, tab close"() {
    const tab = await open("webm", url("page", { a: "first-a.webm", v: "first-v.webm", lazy: 1, abort: 1 }));
    await tab.start();
    await ready(tab, 10); // the lazy player has only loaded about 16 s
    checkSync("webm rate 1", errors(await play(tab, 0, 10, 1), truth.first.truth), 2);
    checkSync("webm after seek with abort()", errors(await play(tab, 36.5, 44, 1), truth.first.truth), 1);

    await tab.page.evaluate(`${VIDEO_JS}.currentTime = 9`);
    await until("cue while paused", async () => word((await tab.overlay()).text) === "bicycles" || tab.overlay());
    const style = await tab.isolated(`(() => {
      const host = document.querySelector('[popover]');
      const root = chrome.dom.openOrClosedShadowRoot(host);
      const span = root.querySelector('.o');
      const box = span.getBoundingClientRect();
      const video = ${VIDEO_JS}.getBoundingClientRect();
      return { open: host.matches(':popover-open'), pointer: getComputedStyle(host).pointerEvents, color: getComputedStyle(span).color,
        inside: box.top >= video.top && box.bottom <= video.bottom - 30 && box.left >= video.left && box.right <= video.right,
        pageSees: host.shadowRoot === null || undefined };
    })()`);
    assert.deepEqual({ ...style, pageSees: undefined }, { open: true, pointer: "none", color: "rgb(255, 255, 255)", inside: true, pageSees: undefined });
    assert.equal(await tab.page.evaluate("document.querySelector('[popover]').shadowRoot"), null, "closed shadow root");

    await tab.page.evaluate(`load(${VIDEO_JS}, ["second-a.webm", "second-v.webm"]).then(() => ${VIDEO_JS}.play())`);
    await sleep(100);
    assert.notEqual(word((await tab.overlay()).text), "bicycles", "old subtitles disappear at once");
    await until("a new session", () => tab.isolated("Boolean(EasyContent.current())"));
    await ready(tab, 8);
    checkSync("second source", errors(await play(tab, 0, 16, 1), truth.second.truth), 2);

    // Close while the host is busy: its ffmpeg/recogniser processes must go.
    await tab.page.evaluate(`load(${VIDEO_JS}, ["first-muxed.mp4"]).then(() => ${VIDEO_JS}.play())`);
    await until("engine processes running", async () => engines(tab.browser).length > 0 || engines(tab.browser), 30000);
    const busy = engines(tab.browser);
    await tab.browser.send("Target.closeTarget", { targetId: tab.targetId });
    const from = Date.now();
    // llama-server stays for the next session by design: until the host exits or 5 idle minutes.
    const left = () => engines(tab.browser).filter((name) => name !== "llama-server");
    await until("engine processes gone", async () => left().length === 0 || left(), 10000);
    console.log(`  ${busy.length} engine process(es) gone ${((Date.now() - from) / 1000).toFixed(1)} s after closing the tab`);
  },

  async "strict CSP, muxed MP4, second video takes over"() {
    const tab = await open("csp", url("csp", { a: "first-muxed.mp4" }));
    await tab.start();
    await ready(tab, 14);
    checkSync("csp + muxed", errors(await play(tab, 0, 10, 1), truth.first.truth), 2);
    assert.equal(await tab.isolated("getComputedStyle(chrome.dom.openOrClosedShadowRoot(document.querySelector('[popover]')).querySelector('.o')).color"), "rgb(255, 255, 255)", "styles apply under CSP");
    await tab.page.evaluate(`const v = document.createElement('video'); v.style.cssText = ''; v.width = 320; v.height = 180; document.body.prepend(v); load(v, ["second-muxed.mp4"]).then(() => v.play())`);
    await until("session follows the playing video", () => tab.isolated("EasyContent.current()?.video === document.querySelector('video')"), 20000);
    await until("cue of the second video", async () => ["mountains", "nurses", "oranges", "painters"].includes(word((await tab.overlay()).text)) || tab.overlay(), 40000);
    assert.equal(await tab.page.evaluate("document.querySelectorAll('[popover]').length"), 1);
  },

  async "popover stays over fullscreen container and fullscreen video (headed)"() {
    const tab = await open("full", url("page", { a: "first-a.mp4", v: "first-v.mp4" }), { headed: true });
    await tab.start();
    await ready(tab, 14);
    await tab.page.evaluate(`${VIDEO_JS}.currentTime = 9`);
    await until("cue", async () => (await tab.overlay()).text.includes("traffic light") || tab.overlay());
    const placed = () => tab.isolated(`(() => {
      const host = document.querySelector('[popover]');
      const box = chrome.dom.openOrClosedShadowRoot(host).querySelector('.o').getBoundingClientRect();
      const video = ${VIDEO_JS}.getBoundingClientRect();
      return { open: host.matches(':popover-open'), inside: box.width > 0 && box.top >= video.top && box.bottom <= video.bottom && box.left >= video.left && box.right <= video.right,
        videoWidth: video.width };
    })()`);
    for (const selector of ["body", "video"]) {
      await tab.fullscreen(selector);
      await sleep(1500);
      const now = await placed();
      console.log(`  fullscreen ${selector}: ${JSON.stringify(now)}`);
      assert.ok(now.open && now.inside, JSON.stringify(now));
      if (selector === "video") assert.ok(now.videoWidth > 640, "video fills the screen");
      await tab.page.evaluate("document.exitFullscreen()");
      await sleep(1500);
      assert.ok((await placed()).inside);
    }
  },

  async "ClearKey setMediaKeys: nothing leaves the page"() {
    const tab = await open("keys", url("page", { a: "first-a.mp4", v: "first-v.mp4" }));
    await tab.page.evaluate(`(async () => {
      window.sent = 0;
      addEventListener("message", (e) => { if (e.data?.easytitle === "hook" && e.data.type === "media") sent++; });
      const access = await navigator.requestMediaKeySystemAccess("org.w3.clearkey", [{ initDataTypes: ["cenc"], audioCapabilities: [{ contentType: 'audio/mp4; codecs="mp4a.40.2"' }] }]);
      await ${VIDEO_JS}.setMediaKeys(await access.createMediaKeys());
    })()`);
    await tab.start();
    await tab.says("版权保护");
    assert.equal(await tab.page.evaluate("sent"), 0);
  },

  async "cross-origin iframe"() {
    const tab = await open("frame", url("frame", { a: "first-a.mp4", v: "first-v.mp4" }), { frame: true });
    await tab.start();
    await ready(tab, 14);
    checkSync("iframe", errors(await play(tab, 0, 10, 1), truth.first.truth), 2);
  },

  async "broken hook internals leave playback alone; encrypted media is refused"() {
    const tab = await open("broken", url("broken", { a: "first-a.mp4", v: "first-v.mp4" }));
    await tab.page.evaluate(`${VIDEO_JS}.play()`);
    await until("video plays", () => tab.page.evaluate(`${VIDEO_JS}.currentTime > 2`));
    await tab.says("暂不支持");
    assert.deepEqual(await tab.page.evaluate("errors"), []);
    const before = await tab.page.evaluate(`${VIDEO_JS}.currentTime`);
    await sleep(1000);
    assert.ok((await tab.page.evaluate(`${VIDEO_JS}.currentTime`)) > before + 0.5);

    const drm = await open("drm", url("page", { a: "first-a.mp4", v: "first-v.mp4" }));
    await drm.start();
    await ready(drm, 8);
    await drm.page.evaluate(`${VIDEO_JS}.dispatchEvent(new Event('encrypted'))`);
    await drm.says("版权保护");
    // The session is over; only the button stays, to say why.
    await until("session over", () => drm.isolated("EasyContent.current() === null"));
    assert.equal(await drm.isolated("EasyContent.parked()?.problem"), "drm");
    assert.equal(await nothingLeft(drm), 1);
    assert.equal(await drm.page.evaluate("document.querySelectorAll('track').length"), 0);
  },

  async "the page's own text track: translated within 5 s, nothing recognised"() {
    const tab = await open("track", url("subtitled", { a: "first-a.mp4", v: "first-v.mp4" }));
    await tab.page.evaluate(`${VIDEO_JS}.currentTime = 9`);
    const ran = new Set();
    const watch = setInterval(() => engines(tab.browser).forEach((name) => ran.add(name)), 200);
    try {
      await tab.start();
      const from = Date.now();
      await until("translated cue from the track", async () => {
        const now = await tab.isolated("(({ text = '', translation = '' } = {}) => ({ text, translation }))(EasyContent.current()?.overlay)");
        return (now.text.includes("traffic light") && /[\u4e00-\u9fff]/.test(now.translation)) || now;
      }, 30000);
      const took = (Date.now() - from) / 1000;
      console.log(`  first translation after ${took.toFixed(1)} s`);
      assert.ok(took <= 5, `first translation took ${took} s`);
      await tab.says("网站字幕");
      await sleep(5000);
      assert.ok(!ran.has("crispasr"), `ran: ${[...ran]}`);
      assert.ok(ran.has("llama-server"), "the engine watch sees the host's children");
    } finally {
      clearInterval(watch);
    }
    await tab.toggle();
  },

  async "page opened before the extension needs a reload"() {
    const tab = await open("reload", url("page", { a: "first-a.mp4", v: "first-v.mp4" }), { beforeExtension: true });
    await tab.says("刷新");
  },
};

// Children of this browser's host only; the other cases run their own hosts in parallel.
function engines(browser) {
  const rows = execFileSync("ps", ["-axww", "-o", "pid=,ppid=,command="], { encoding: "utf8" })
    .split("\n")
    .map((line) => line.match(/^\s*(\d+)\s+(\d+)\s+(.*)$/))
    .filter(Boolean);
  const parent = new Map(rows.map((m) => [+m[1], +m[2]]));
  const ours = (pid) => pid > 1 && (pid === browser.child.pid || ours(parent.get(pid)));
  return rows.filter((m) => hostPids.has(+m[2]) && ours(+m[2])).map((m) => path.basename(m[3].split(" ")[0]));
}

let failed = false;
const servers = [http.createServer(serve), http.createServer(serve)];
const started = Date.now();
try {
  ports = await Promise.all(servers.map((s) => new Promise((r) => s.listen(0, () => r(s.address().port)))));
  otherPort = ports[1];
  truth = makeMedia();
  const names = Object.keys(cases).filter((name) => name.includes(filter));
  // These go first, one by one: a 5 s limit that is one user's wait, and a window that needs the focus.
  const single = names.filter((name) => /within 5 s|headed/.test(name));
  const rest = names.filter((name) => !single.includes(name));
  names.splice(0, names.length, ...single, ...rest);
  const results = [];
  let next = 0;
  const work = async (end) => {
    while (next < end) {
      const at = next++;
      [results[at]] = await Promise.allSettled([cases[names[at]]()]);
    }
  };
  await work(single.length);
  // Each brings its own Chrome and engines; all of them at once starve each other into timeouts.
  await Promise.all([1, 2, 3, 4].map(() => work(names.length)));
  results.forEach((r, i) => {
    failed ||= r.status === "rejected";
    console.log(r.status === "fulfilled" ? `ok   ${names[i]}` : `FAIL ${names[i]}: ${r.reason.message}`);
  });
  for (const browser of browsers) trackHosts(browser.child.pid);
  await Promise.all(browsers.map((b) => b.close()));
  await until("no host process remains", () => [...hostPids].every((pid) => !alive(pid)), 10000);
  console.log(`ok   no host process remains (${hostPids.size} tracked); ${((Date.now() - started) / 1000).toFixed(0)} s`);
} catch (error) {
  failed = true;
  console.log(`FAIL ${error.stack}`);
} finally {
  await cleanup();
  for (const server of servers) server.close();
}
process.exit(failed ? 1 : 0);
