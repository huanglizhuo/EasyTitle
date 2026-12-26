// Usage: node extension/test/e2e/fake.mjs [path/to/easytitle-host] [case-name-filter]
// Real Chrome and extension, FAKE host (test/fake/host.mjs): no engines, no real models, no downloads.
// Screenshots go to .local/spike/phase3/shots/.
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import assert from "node:assert/strict";
import { ROOT, ID, tmp, browsers, sleep, until, launch, cleanup, attach, targets, findTarget } from "./helpers.mjs";

const filter = process.argv[3] ?? "";
const origin = `chrome-extension://${ID}/`;
const SHOTS = path.join(ROOT, ".local/spike/phase3/shots");
fs.mkdirSync(SHOTS, { recursive: true });

const fakeHost = path.join(tmp, "fake-host.sh");
fs.writeFileSync(fakeHost, `#!/bin/sh\nexec "${process.execPath}" "${path.join(ROOT, "extension/test/fake/host.mjs")}"\n`, { mode: 0o755 });

// ---------- page ----------

const media = {};
function makeMedia() {
  const source = {
    bright: "smptehdbars=s=640x360:r=25:d=60,eq=brightness=0.25:saturation=0.5",
    dark: "color=c=0x101418:s=640x360:r=25:d=60",
  };
  for (const [name, picture] of Object.entries(source)) {
    const file = path.join(tmp, name + ".mp4");
    execFileSync(path.join(ROOT, ".local/bin/ffmpeg"), [
      "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", picture, "-f", "lavfi", "-i", "sine=d=60",
      "-c:v", "libx264", "-preset", "ultrafast", "-profile:v", "baseline", "-pix_fmt", "yuv420p", "-c:a", "aac",
      "-movflags", "frag_keyframe+empty_moov+default_base_moof", file,
    ]);
    media[name] = fs.readFileSync(file);
  }
  // For a <video src>: a whole file with its length up front, so it can be seeked.
  const plain = path.join(tmp, "plain.mp4");
  execFileSync(path.join(ROOT, ".local/bin/ffmpeg"), [
    "-hide_banner", "-loglevel", "error", "-i", path.join(tmp, "dark.mp4"), "-c", "copy", "-movflags", "+faststart", plain,
  ]);
  media.plain = fs.readFileSync(plain);
}

const PLAYER = `
const video = document.querySelector("video");
const source = new MediaSource();
video.src = URL.createObjectURL(source);
source.addEventListener("sourceopen", async () => {
  const buffer = source.addSourceBuffer('video/mp4; codecs="avc1.42c01e,mp4a.40.2"');
  buffer.appendBuffer(await (await fetch("/media/" + (location.hash.slice(1) || "dark"))).arrayBuffer());
  // A video on demand has a length; without this it looks like a live stream.
  if (location.pathname === "/ended") buffer.addEventListener("updateend", () => source.endOfStream(), { once: true });
}, { once: true });`;

const VTT = "WEBVTT\n\n00:00.000 --> 00:30.000\nThe site's own <b>subtitle</b> line.\n\n00:30.000 --> 00:59.000\nThe second line.\n";

// A video that names its file directly: /file from this origin, /cross from another one without CORS.
const direct = (src) => `<!doctype html><meta charset="utf-8"><title>fake</title><body style="margin:0;background:#888"><div style="position:relative;width:640px"><video src="${src}" style="width:640px;height:360px;display:block" autoplay loop></video></div>`;

// The other side of a web call: a live stream with sound, in no file or buffer.
const CALL = `${direct("")}<script>
  const audio = new AudioContext(), out = audio.createMediaStreamDestination(), tone = audio.createOscillator();
  tone.connect(out); tone.start();
  const picture = document.createElement("canvas"); picture.getContext("2d").fillRect(0, 0, 9, 9);
  window.voice = out.stream.getAudioTracks()[0];
  const video = document.querySelector("video");
  video.removeAttribute("src");
  video.srcObject = new MediaStream([voice, ...picture.captureStream(10).getTracks()]);
</script>`;

const server = http.createServer((request, response) => {
  const [, kind, name] = request.url.split(/[/?#]/);
  if (kind === "call") {
    response.writeHead(200, { "content-type": "text/html" });
    return response.end(CALL);
  }
  if (kind === "file" || kind === "cross") {
    const src = kind === "file" ? "/media/plain" : `http://127.0.0.1:${server.address().port}/media/plain`;
    response.writeHead(200, { "content-type": "text/html" });
    return response.end(direct(src));
  }
  const range = kind === "media" && /bytes=(\d+)-(\d*)/.exec(request.headers.range ?? "");
  if (range) {
    const [from, to] = [Number(range[1]), Number(range[2] || media[name].length - 1)];
    response.writeHead(206, {
      "content-type": "video/mp4", "accept-ranges": "bytes",
      "content-range": `bytes ${from}-${to}/${media[name].length}`, "content-length": to - from + 1,
    });
    return response.end(media[name].subarray(from, to + 1));
  }
  const track = kind === "subtitled" ? '<track kind="subtitles" srclang="en" src="/subs.vtt">' : "";
  const [type, body] =
    kind === "media" ? ["video/mp4", media[name]]
    : kind === "player.js" ? ["text/javascript", PLAYER]
    : kind === "subs.vtt" ? ["text/vtt", VTT]
    : ["text/html", `<!doctype html><meta charset="utf-8"><title>fake</title><body style="margin:0;background:#888"><div id="player" style="position:relative;width:640px"><video style="width:640px;height:360px;display:block" muted>${track}</video><div class="player-controls" style="position:absolute;left:0;right:0;bottom:0;height:40px;background:rgba(0,0,0,.35);display:flex;align-items:center"><button type="button" style="width:40px;height:40px">play</button></div></div><script src="/player.js"></script>`];
  response.writeHead(200, { "content-type": type });
  response.end(body);
});

// ---------- browser ----------

async function open(name, { control = {}, installed = true, video = "dark", connected = true, path: route = "page", audible = false } = {}) {
  const dataDir = path.join(tmp, "data-" + name);
  fs.mkdirSync(dataDir, { recursive: true });
  const write = (next) => fs.writeFileSync(path.join(dataDir, "fake.json"), JSON.stringify(next));
  write(control);
  const browser = await launch(name, {
    dataDir,
    host: fakeHost,
    origin: installed ? origin : undefined,
    audible,
    flags: ["--autoplay-policy=no-user-gesture-required", "--window-size=900,700"],
  });
  if (connected) await browser.shows("已连接");
  const pageUrl = `http://localhost:${server.address().port}/${route}#${video}`;
  const { targetId } = await browser.send("Target.createTarget", { url: pageUrl });
  const page = await attach(browser, targetId);
  await until(`${name} video ready`, () => page.evaluate("document.querySelector('video')?.readyState >= 2"));

  let popup;
  async function openPopup() {
    await closePopup();
    await browser.send("Target.activateTarget", { targetId });
    const tab = await findTarget(browser, "tab", (u) => u === pageUrl);
    const known = new Set((await targets(browser)).map((t) => t.targetId));
    await browser.send("Extensions.triggerAction", { id: ID, targetId: tab.targetId });
    let found;
    await until("action popup", async () => {
      found = (await targets(browser)).find((t) => t.type === "page" && !known.has(t.targetId) && t.url.endsWith("/popup.html"));
      return Boolean(found);
    });
    popup = { ...(await attach(browser, found.targetId)), targetId: found.targetId };
    // Written by the script's first render, which comes after its listeners.
    await until("popup ready", () => popup.evaluate("Boolean(document.getElementById('site-name')?.textContent)"));
    await sleep(300);
  }
  async function closePopup() {
    if (popup) await browser.send("Target.closeTarget", { targetId: popup.targetId }).catch(() => {});
    popup = undefined;
    await sleep(200);
  }
  const ui = (expression) => popup.evaluate(expression);
  const click = (id) => ui(`document.getElementById('${id}').click()`);
  const says = (text) =>
    until(`${name}: popup says ${text}`, async () => {
      const now = await ui("document.querySelector('main').innerText");
      return now.includes(text) || now;
    });
  const choose = (field, value) =>
    ui(`(() => { const e = document.querySelector('[name=${field}]'); e.value = ${JSON.stringify(value)}; e.dispatchEvent(new Event('input', { bubbles: true })); })()`);

  async function capture(session, file, clip) {
    const { data } = await browser.send("Page.captureScreenshot", { format: "png", clip, captureBeyondViewport: Boolean(clip) }, session);
    fs.writeFileSync(path.join(SHOTS, file + ".png"), Buffer.from(data, "base64"));
  }
  // The panel in light and dark.
  async function shot(file) {
    for (const scheme of ["light", "dark"]) {
      await browser.send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value: scheme }] }, popup.sessionId);
      await sleep(150);
      const height = await ui("document.body.scrollHeight");
      // Page by page: an action popup cannot capture beyond its own window or override its size.
      const view = await ui("innerHeight");
      for (let top = 0, n = 1; top < height - 2; top += view, n++) {
        const y = await ui(`(scrollTo(0, ${top}), scrollY)`);
        await sleep(150);
        await capture(popup.sessionId, `panel-${file}-${scheme}${height > view + 2 ? "-" + n : ""}`);
        if (y < top) break;
      }
    }
  }
  const pageShot = (file) => capture(page.sessionId, `overlay-${file}`, { x: 0, y: 0, width: 640, height: 360, scale: 1 });

  const log = () =>
    fs.readFileSync(path.join(dataDir, "log.jsonl"), "utf8").trim().split("\n").map((line) => JSON.parse(line));
  const sent = (type) => log().filter((m) => m.type === type);
  const push = (msg) => fs.appendFileSync(path.join(dataDir, "push.jsonl"), JSON.stringify({ session: "$session", ...msg }) + "\n");

  const isolated = (expression) => page.evaluate(expression, { isolated: true });
  const overlay = () => isolated("(({ text = '', translation = '' } = {}) => ({ text, translation }))(EasyContent.current()?.overlay)");
  const shows = (text, translation) =>
    until(`${name}: overlay ${text}|${translation}`, async () => {
      const now = await overlay();
      return (now.text === text && now.translation === translation) || now;
    });
  const boxOf = (selector) =>
    isolated(`chrome.dom.openOrClosedShadowRoot(document.querySelector('[popover]')).querySelector('${selector}').getBoundingClientRect().toJSON()`);

  // The in-player button and the notice on the video; null while nothing of ours is on the page.
  const button = () =>
    isolated(`(() => {
      const host = document.querySelector('[popover]');
      if (!host) return null;
      const root = chrome.dom.openOrClosedShadowRoot(host);
      const wrap = document.querySelector('[data-easytitle-toggle]') || root.querySelector('[data-easytitle-toggle]');
      const btn = wrap && chrome.dom.openOrClosedShadowRoot(wrap).querySelector('button');
      const r = btn?.getBoundingClientRect();
      return { state: btn?.dataset.state, label: btn?.getAttribute('aria-label'), notice: root.querySelector('.n').textContent,
        x: r && r.left + r.width / 2, y: r && r.top + r.height / 2 };
    })()`);
  const inState = (state, notice) =>
    until(`${name}: button ${state} "${notice ?? "*"}"`, async () => {
      const now = await button();
      return (now?.state === state && (notice === undefined || now.notice === notice)) || now;
    });
  const mouse = (type, x, y, extra) =>
    browser.send("Input.dispatchMouseEvent", { type, x, y, button: "left", clickCount: 1, ...extra }, page.sessionId);
  const press = async (x, y) => {
    await mouse("mousePressed", x, y);
    await mouse("mouseReleased", x, y);
  };
  const clickButton = async () => {
    const now = await button();
    assert.ok(now?.x, "in-player button exists");
    await press(now.x, now.y);
  };
  const ours = () => page.evaluate("document.querySelectorAll('[popover], [data-easytitle-toggle]').length");
  const count = (type, n) => until(`${name}: ${n} ${type}`, () => sent(type).length === n || sent(type).length);

  // A paused video does not start by itself.
  const offered = () =>
    until(`${name}: start offered`, () => ui("!document.getElementById('action').hidden && document.getElementById('action').textContent === '立即开启'"));

  async function start() {
    await openPopup();
    await offered();
    await click("action");
    await until("session", async () => sent("start").length > 0 && (await isolated("Boolean(EasyContent.current())")));
    await page.evaluate("document.querySelector('video').currentTime = 5");
  }

  return { browser, targetId, pageUrl, isolated, button, state: inState, mouse, press, clickButton, ours, count, offered, write, openPopup, closePopup, ui, click, says, choose, shot, pageShot, sent, push, shows, overlay, boxOf, start, page };
}

const CUE = { startMs: 0, endMs: 30000, text: "The mountains in this region are covered with snow all year round." };
const TRANSLATED = { ...CUE, translation: "这个地区的山脉终年覆盖着积雪。" };
const cues = (...list) => ({ type: "cues", from: 0, to: 30000, cues: list });
const status = (extra) => ({ type: "status", phase: "listening", processed: [[0, 205000]], preparedMs: 205000, behind: false, language: "en", ...extra });

const cases = {
  async "live MSE: a stream without a length keeps to the player's buffers"() {
    const tab = await open("live-mse");
    assert.equal(await tab.page.evaluate("Number.isFinite(document.querySelector('video').duration) && document.querySelector('video').duration < 1e6"), false);
    await tab.start();
    await until("media", () => tab.sent("media").length > 0);
    const [start] = tab.sent("start");
    assert.deepEqual([start.live, start.durationMs ?? null], [undefined, null]);
    assert.equal(await tab.isolated("EasyContent.current().recorder === null"), true, "nothing is recorded");
  },

  async "recorded: a same-origin file is recorded as it plays and follows live"() {
    const tab = await open("file", { path: "file" });
    await tab.openPopup();
    await until("session", async () => tab.sent("start").length === 1 && (await tab.isolated("Boolean(EasyContent.current()?.media)")));
    assert.equal(tab.sent("start")[0].live, true);
    const streams = () => [...new Set(tab.sent("media").map((m) => m.stream))];
    await until("media", () => tab.sent("media").length >= 2);
    const [first] = tab.sent("media");
    assert.deepEqual([first.stream, first.seq, first.init, first.offsetMs >= 0], [1, 0, true, true]);

    // A cue that is already over still shows, and nothing says "behind".
    await tab.page.evaluate("document.querySelector('video').currentTime = 20");
    await until("a new stream after the seek", () => streams().length >= 2 || streams());
    const last = () => tab.sent("media").at(-1);
    assert.ok(last().offsetMs >= 20000, `offset ${last().offsetMs}`);
    tab.push({ type: "cues", from: 20000, to: 20500, cues: [{ ...TRANSLATED, startMs: 20000, endMs: 20500 }] });
    await sleep(100);
    tab.push(status({ behind: true }));
    await tab.shows(CUE.text, TRANSLATED.translation);
    await tab.says("跟播模式，字幕会晚几秒");
    assert.equal(await tab.ui("document.getElementById('behind').hidden"), true);
    assert.match((await tab.button()).label, /跟播模式，字幕会晚几秒/);
    await tab.shot("10-follow");
    await tab.closePopup();

    await tab.page.evaluate("document.querySelector('video').playbackRate = 2");
    await tab.state("on", "");
    await tab.shows("", "").catch(() => {});
    await sleep(2500); // past the cue's two seconds
    const still = tab.sent("media").length;
    await tab.state("on", "跟播模式只支持 1 倍速");
    await sleep(1500);
    assert.equal(tab.sent("media").length, still, "nothing is recorded at 2x");
    const before = streams().length;
    await tab.page.evaluate("document.querySelector('video').playbackRate = 1");
    await until("recording again", () => streams().length > before);

    await tab.isolated("globalThis.kept = EasyContent.current().media.getTracks()");
    await tab.clickButton();
    await tab.count("stop", 1);
    await sleep(500);
    assert.deepEqual(await tab.isolated("[...new Set(kept.map((t) => t.readyState))]"), ["ended"]);
    const after = tab.sent("media").length;
    await sleep(1500);
    assert.equal(tab.sent("media").length, after);
  },

  async "a web call is left alone: not transcribed, and its sound survives"() {
    const tab = await open("call", { path: "call" });
    await until("playing", () => tab.page.evaluate("!document.querySelector('video').paused"));
    await tab.openPopup();
    await tab.says("当前视频暂不支持生成字幕");
    await tab.closePopup();
    assert.equal(tab.sent("start").length + tab.sent("media").length, 0);
    assert.equal(await tab.page.evaluate("voice.readyState"), "live");
  },

  async "recorded: another origin's file needs the tab's sound, taken only when asked and always given back"() {
    const tab = await open("cross", { path: "cross", audible: true });
    const offscreen = async () => (await targets(tab.browser)).filter((t) => t.type !== "tab" && t.url.endsWith("/offscreen.html")).length;
    const captured = () =>
      tab.browser.send("Runtime.evaluate", {
        expression: "chrome.tabCapture.getCapturedTabs().then((list) => list.filter((t) => t.status === 'active').length)",
        awaitPromise: true, returnByValue: true,
      }, tab.browser.session).then((r) => r.result.value);
    const gone = () => until("offscreen page closed", async () => (await offscreen()) === 0 || offscreen());

    // By itself: captureStream is refused and the button offers the tab's sound.
    await tab.state("tab", "点击改用标签页声音");
    await tab.pageShot("button-tab");
    assert.equal(await offscreen(), 0, "never by itself");
    // The extension has not been invoked on this tab yet: the click cannot capture, and says what will.
    await tab.clickButton();
    await tab.state("invoke", "请先点击工具栏的 EasyTitle 图标，再点这里改用标签页声音");
    assert.equal(await offscreen(), 0);
    assert.equal(tab.sent("media").length, 0);

    const starts = tab.sent("start").length;
    await tab.openPopup();
    await tab.says("改用标签页声音");
    await tab.shot("10-tab");
    await tab.click("action");
    await until("tab session", () => tab.sent("start").length === starts + 1);
    assert.equal(tab.sent("start").at(-1).live, true);
    await until("tab media", () => tab.sent("media").length >= 3);
    assert.equal(await offscreen(), 1);
    await tab.says("跟播模式，字幕会晚几秒");
    await tab.closePopup();
    const streams = () => new Set(tab.sent("media").map((m) => m.stream)).size;
    const before = streams();
    await tab.page.evaluate("document.querySelector('video').currentTime = 30");
    await until("a new stream after the seek", () => streams() > before);
    await until("offset after the seek", () => tab.sent("media").at(-1).offsetMs >= 30000);

    const quiet = async () => {
      await gone();
      assert.equal(await captured(), 0, "no capture left");
      const after = tab.sent("media").length;
      await sleep(1500);
      assert.equal(tab.sent("media").length, after);
    };
    // Off by the button.
    let stops = tab.sent("stop").length;
    await tab.clickButton();
    await tab.count("stop", stops + 1);
    await quiet();

    // Invoked already: from "off" the sound is refused again, then the button itself can take it.
    const again = async () => {
      await tab.clickButton();
      await tab.state("tab");
      await tab.clickButton();
      await until("tab capture again", async () => (await offscreen()) === 1);
      await until("session on the page", () => tab.isolated("Boolean(EasyContent.current())"));
    };
    await again();

    // Another tab in front.
    stops = tab.sent("stop").length;
    const other = await tab.browser.send("Target.createTarget", { url: "about:blank" });
    await tab.count("stop", stops + 1);
    await quiet();
    await tab.browser.send("Target.closeTarget", { targetId: other.targetId });
    await tab.browser.send("Target.activateTarget", { targetId: tab.targetId });
    await tab.state("tab");
    assert.equal(await offscreen(), 0, "not carried back by itself");
    await tab.clickButton();
    await until("tab capture", async () => (await offscreen()) === 1);
    await until("session on the page", () => tab.isolated("Boolean(EasyContent.current())"));

    // The same page going to another address.
    stops = tab.sent("stop").length;
    await tab.page.evaluate("history.pushState(null, '', '/cross?next')");
    await tab.count("stop", stops + 1);
    await gone();

    await tab.state("tab").catch(() => {});
    await until("button back", async () => (await tab.button())?.state === "tab");
    await tab.clickButton();
    await until("tab capture", async () => (await offscreen()) === 1);
    stops = tab.sent("stop").length;
    await tab.browser.send("Target.closeTarget", { targetId: tab.targetId });
    await tab.count("stop", stops + 1);
    await gone();
  },

  async "reuse: the site's own track is read and no sound is asked for; kept subtitles come back"() {
    const site = await open("track", { path: "subtitled" });
    const mode = () => site.page.evaluate("document.querySelector('video').textTracks[0].mode");
    assert.equal(await mode(), "disabled");
    await site.start();
    await site.count("cues", 1);
    const [given] = site.sent("cues");
    assert.deepEqual([given.from, given.to, given.language, given.cues.map((c) => c.text)],
      [0, 59000, "en", ["The site's own subtitle line.", "The second line."]]);
    await site.shows("The site's own subtitle line.", "");
    assert.equal(await mode(), "hidden");
    await site.openPopup();
    await site.says("网站字幕 · 已准备到 00:59");
    await site.shot("9-track");
    await sleep(1500);
    assert.equal(site.sent("media").length, 0, "no sound while the track is in use");
    await site.click("toggle");
    await until("track mode restored", async () => (await mode()) === "disabled" || mode());

    const tab = await open("kept", { path: "ended" });
    await until("length known", () => tab.page.evaluate("Number.isFinite(document.querySelector('video').duration)"));
    await tab.start();
    tab.push(cues(TRANSLATED));
    tab.push(status());
    await tab.shows(CUE.text, TRANSLATED.translation);
    await tab.closePopup();
    await tab.clickButton(); // off
    await tab.count("stop", 1);
    await tab.shows("", "");
    await tab.clickButton();
    await tab.shows(CUE.text, TRANSLATED.translation);
    const types = tab.sent("cues").length;
    assert.equal(types, 1, "given back once, one range");
  },

  async "not installed, busy"() {
    const none = await open("none", { installed: false, connected: false });
    await none.openPopup();
    await none.says("未找到 EasyTitle");
    await none.shot("1-not-installed");
    const busy = await open("busy", { control: { hello: "busy" }, connected: false });
    await busy.openPopup();
    await busy.says("正在为另一个浏览器生成字幕");
  },

  async "models: nothing downloads by itself; progress survives closing the panel; every failure; cancel"() {
    const tab = await open("models", { control: { have: [], downloadMs: 8000 } });
    // launch() already opened popup.html once, in a tab of its own.
    await tab.browser.evaluate("chrome.storage.local.remove('noticeSeen')");
    await tab.openPopup();
    await tab.says("需要下载模型（4.22 GB）");
    await tab.says("只在本机处理；请只对有权观看的内容使用");
    // The switch stays usable, but asking to start gets nothing without the models.
    assert.equal(await tab.ui("document.getElementById('toggle').disabled"), false);
    await tab.offered();
    await tab.click("action");
    await sleep(1000);
    assert.equal(tab.sent("start").length, 0, "no session without models");
    await tab.state("model", "需要下载模型，点击查看");
    await tab.pageShot("button-model");
    await tab.shot("2-needs-models");
    await tab.choose("mode", "original");
    await tab.says("需要下载模型（2.31 GB）");
    await tab.choose("mode", "bilingual");
    await tab.says("需要下载模型（4.22 GB）");

    for (const [code, text] of [["OFFLINE", "无法连接网络"], ["DISK_FULL", "还缺 3.02 GB"], ["CHECKSUM", "校验未通过"], ["DOWNLOAD_FAILED", "下载失败"]]) {
      tab.write({ have: [], fail: code });
      await tab.click("models-button");
      await tab.says(text);
      await tab.says("重新下载");
      if (code === "DISK_FULL") await tab.shot("6-error-disk-full");
    }
    tab.write({ have: [], downloadMs: 8000 });
    await tab.click("models-button");
    await tab.says("正在下载模型");
    await tab.click("models-button"); // 取消
    await tab.says("下载已取消");

    await tab.click("models-button");
    await tab.says("正在下载模型");
    const value = () => tab.ui("document.getElementById('models-progress').value");
    await sleep(1200);
    const before = await value();
    await tab.shot("3-downloading");
    await tab.closePopup();
    await sleep(1500);
    await tab.openPopup();
    await tab.says("正在下载模型");
    assert.ok((await value()) > before, "progress went on while the panel was closed");
    assert.equal(await tab.ui("document.getElementById('notice').hidden"), true, "the notice shows once");
    await until("downloaded", () => tab.ui("document.getElementById('models').hidden"), 15000);
    await tab.offered();
    await tab.shot("4-ready");
    assert.deepEqual(tab.sent("models").filter((m) => m.action === "download").length, 6, "one per click");
    assert.equal(tab.sent("models").filter((m) => m.action === "cancel").length, 1);
  },

  async "running: status, behind → nano download → configure, settings mid-session, errors"() {
    const tab = await open("running", { control: { have: ["2b", "mt"], downloadMs: 1500 } });
    await sleep(500);
    assert.equal(await tab.ours(), 0, "a muted video shows nothing");
    const untouched = await tab.page.evaluate("document.getElementById('player').outerHTML");
    await tab.start();
    await tab.state("preparing", "正在准备字幕…");
    await tab.pageShot("button-preparing");
    assert.deepEqual(
      (({ source, target, mode, asr }) => ({ source, target, mode, asr }))(tab.sent("start")[0]),
      { source: "auto", target: "zh", mode: "bilingual", asr: "2b" },
    );
    tab.push(cues(TRANSLATED));
    tab.push(status());
    await tab.state("on", "");
    await tab.pageShot("button-on");
    await tab.openPopup();
    await tab.says("语音识别 · 已准备到 03:25");
    assert.equal(await tab.ui("document.querySelector('main').innerText.includes('已就绪')"), false);
    assert.equal(await tab.ui("document.getElementById('title').hidden"), true);
    assert.equal(await tab.ui("document.getElementById('site-name').textContent"), "localhost");
    await until("shortcut listed", () => tab.ui("document.getElementById('shortcut').textContent !== ''"));
    await tab.shot("5-running");
    await tab.ui("document.querySelector('details').open = true");
    await tab.shot("5-running-more");

    await tab.choose("source", "en");
    await tab.choose("target", "ja");
    await tab.choose("mode", "translation");
    await until("configure", () => tab.sent("configure").length === 3);
    await tab.shows("", TRANSLATED.translation); // the earlier cue is still there
    await tab.choose("mode", "bilingual");
    await tab.choose("target", "zh");
    await tab.shows(CUE.text, TRANSLATED.translation);

    tab.push(status({ behind: true }));
    await tab.says("字幕暂时落后");
    await tab.shot("6-behind");
    await tab.state("behind");
    await tab.pageShot("button-behind");
    assert.equal(tab.sent("configure").some((m) => m.asr), false, "never switches by itself");
    await tab.click("nano");
    await tab.says("需要下载模型（0.50 GB）");
    assert.equal(await tab.ui("document.getElementById('behind').hidden"), true);
    await sleep(500);
    assert.equal(tab.sent("configure").some((m) => m.asr), false, "nano is missing");
    assert.equal(tab.sent("models").some((m) => m.action === "download"), false);
    await tab.click("models-button");
    await until("configure asr", () => tab.sent("configure").some((m) => m.asr === "nano"), 10000);
    assert.equal(tab.sent("start").length, 1, "same session throughout");
    await tab.shows(CUE.text, TRANSLATED.translation);

    tab.push({ type: "error", code: "ENGINE_FAILED", retryable: false });
    await tab.says("字幕已中断");
    await tab.says("重新开启");
    await tab.shot("6-error-engine");
    await tab.state("engine", "字幕生成出错，点击重试");
    await tab.pageShot("button-engine");
    await tab.closePopup();
    await tab.clickButton();
    await tab.count("start", 2);
    await tab.state("preparing");

    // Blocking the site stops at once and leaves the page as it was; asking by hand still works.
    await tab.openPopup();
    const stops = tab.sent("stop").length;
    await tab.click("site");
    await tab.count("stop", stops + 1);
    await tab.says("此网站不自动开启字幕");
    await tab.shot("8-site");
    await until("page restored", async () => (await tab.ours()) === 0);
    assert.equal(await tab.page.evaluate("document.getElementById('player').outerHTML"), untouched);
    await tab.click("action");
    await tab.count("start", 3);
    await tab.click("toggle"); // the master switch
    await until("page restored after switch off", async () => (await tab.ours()) === 0);
    assert.equal(await tab.page.evaluate("document.getElementById('player').outerHTML"), untouched);
  },

  async "overlay: translation arrives without moving the original; modes; styles"() {
    for (const video of ["dark", "bright"]) {
      const tab = await open("overlay-" + video, { video });
      await tab.start();
      await tab.openPopup();
      for (const order of ["translation", "original"]) {
        await tab.choose("order", order);
        tab.push(cues(CUE));
        await tab.shows(CUE.text, "");
        await sleep(200);
        const before = await tab.boxOf(".o");
        if (order === "translation") await tab.pageShot(`${video}-bilingual-untranslated`);
        tab.push(cues(TRANSLATED));
        await tab.shows(CUE.text, TRANSLATED.translation);
        const after = await tab.boxOf(".o");
        assert.deepEqual(after, before, `original moved (${order} on top)`);
        const translated = await tab.boxOf(".t");
        assert.ok(order === "translation" ? translated.bottom <= after.top : translated.top >= after.bottom, `${order} on top`);
        assert.ok(translated.height > 0 && translated.bottom <= 360, "translation inside the video");
        await tab.pageShot(`${video}-bilingual-${order}-on-top`);
        console.log(`  ${video}, ${order} on top: original at y=${before.y.toFixed(2)} h=${before.height.toFixed(2)} before and y=${after.y.toFixed(2)} h=${after.height.toFixed(2)} after`);
      }
      await tab.choose("mode", "original");
      await tab.shows(CUE.text, "");
      await tab.pageShot(`${video}-original`);
      await tab.choose("mode", "translation");
      await tab.shows("", TRANSLATED.translation);
      await tab.pageShot(`${video}-translation`);
      tab.push(cues(CUE));
      await tab.shows("", "");

      await tab.choose("mode", "bilingual");
      await tab.choose("order", "translation");
      tab.push(cues(TRANSLATED));
      await tab.shows(CUE.text, TRANSLATED.translation);
      const style = async () => ({ box: await tab.boxOf(".t") });
      const medium = await style();
      await tab.choose("size", "large");
      await until("large", async () => (await style()).box.height > medium.box.height);
      await tab.choose("position", "30");
      await until("raised", async () => (await style()).box.bottom < medium.box.bottom - 80);
      await tab.choose("transparency", "100");
      await sleep(200);
      await tab.pageShot(`${video}-large-raised-transparent`);
      if (video === "dark") {
        await tab.choose("size", "medium");
        // Same language as the target: the session ends and the button says so.
        tab.push(status({ language: "zh" }));
        await tab.count("stop", 1);
        await tab.state("same", "视频语言与字幕语言相同，点击仍然显示");
        await tab.pageShot("button-same");
        await tab.openPopup();
        await tab.says("视频语言与字幕语言相同，已停止");
        await tab.says("仍然显示字幕");
        await tab.shot("7-same");
        await tab.closePopup();
        await tab.clickButton();
        await tab.count("start", 2);
        // Asked for: it does not stop again, and the original shows though only the translation was wanted.
        await tab.openPopup();
        await tab.choose("mode", "translation");
        tab.push(cues(CUE));
        await tab.shows("", "");
        tab.push(status({ language: "zh" }));
        await tab.shows(CUE.text, "");
        assert.equal(tab.sent("stop").length, 1, "no second stop");
        tab.push(status());
        await tab.shows("", "");
        tab.push({ type: "error", code: "TRANSLATE_FAILED", retryable: true });
        await tab.shows(CUE.text, "");
        await tab.says("翻译无法启动，只显示原文");
        await tab.shot("6-error-translate");
      }
    }
  },

  async "player toggle button: ends and restarts the session, drag handle, popup setting, fallback"() {
    const tab = await open("player-toggle", { video: "dark" });
    await tab.start();
    tab.push(cues(TRANSLATED));
    await tab.shows(CUE.text, TRANSLATED.translation);
    await tab.closePopup();

    assert.equal(await tab.page.evaluate("document.querySelectorAll('[popover]').length"), 1);
    const buttonState = () => tab.page.evaluate(`(() => {
      const root = chrome.dom.openOrClosedShadowRoot(document.querySelector('[popover]'));
      const wrap = document.querySelector('[data-easytitle-toggle]') || root.querySelector('[data-easytitle-toggle]');
      if (!wrap) return null;
      const wr = chrome.dom.openOrClosedShadowRoot(wrap);
      const btn = wr.querySelector('button');
      const img = wr.querySelector('img');
      const iconLoaded = img.complete && img.naturalWidth > 0;
      const r = btn.getBoundingClientRect();
      const v = document.querySelector('video').getBoundingClientRect();
      const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
      const inBar = Boolean(wrap.parentElement?.closest('.player-controls') || wrap.parentElement?.matches('.player-controls, .custom-ctrl-bottom-right'));
      const bar = wrap.parentElement?.getBoundingClientRect();
      return { width: r.width, inBar, iconLoaded,
        hitHost: hit === wrap || hit === document.querySelector('[popover]'),
        inVideo: r.left >= v.left && r.right <= v.right && r.top >= v.top && r.bottom <= v.bottom,
        bottomHalf: r.top >= v.top + v.height * 0.5, leftHalf: r.left <= v.left + v.width * 0.5,
        barRightInside: bar ? bar.right >= r.right && bar.left <= r.left : null };
    })()`, { isolated: true });
    // Off really ends the session and keeps the button; on again is a new one.
    let sessions = 1;
    const offAndOn = async () => {
      await tab.clickButton();
      await tab.count("stop", sessions);
      await tab.state("off");
      await tab.shows("", "");
      assert.equal(await tab.page.evaluate("Boolean(EasyContent.current())", { isolated: true }), false);
      await tab.clickButton();
      await tab.count("start", ++sessions);
      await until("session on the page", () => tab.page.evaluate("Boolean(EasyContent.current())", { isolated: true }));
      tab.push(cues(TRANSLATED));
      await tab.shows(CUE.text, TRANSLATED.translation);
    };

    const initial = await buttonState();
    assert.ok(initial && initial.inBar && initial.iconLoaded && initial.inVideo && initial.hitHost, JSON.stringify(initial));
    assert.ok(initial.barRightInside && initial.width === 32, "inside control bar rect");

    await tab.clickButton();
    await tab.count("stop", 1);
    await tab.state("off", "");
    assert.equal((await tab.button()).label, "开启此视频的字幕");
    await tab.pageShot("button-off");
    // Neither pausing and playing nor looking again brings it back.
    await tab.page.evaluate("(async () => { const v = document.querySelector('video'); v.pause(); await v.play(); })()");
    await sleep(1000);
    assert.equal(tab.sent("start").length, 1);
    await tab.openPopup();
    await tab.says("已关闭此视频的字幕");
    await tab.shot("9-off");
    await tab.closePopup();
    await tab.clickButton();
    await tab.count("start", ++sessions);
    await until("session on the page", () => tab.page.evaluate("Boolean(EasyContent.current())", { isolated: true }));
    tab.push(cues(TRANSLATED));
    await tab.shows(CUE.text, TRANSLATED.translation);
    await tab.page.evaluate("document.querySelector('video').pause()");

    // Clicks on the subtitle text reach the player.
    const centre = async () => {
      const box = await tab.boxOf(".o");
      return { x: box.x + box.width / 2, y: box.y + box.height / 2 };
    };
    await tab.page.evaluate("window.clicks = 0; document.querySelector('video').addEventListener('click', () => clicks++)");
    let at = await centre();
    await tab.press(at.x, at.y);
    assert.equal(await tab.page.evaluate("clicks"), 1, "click went through the subtitles");

    // The handle appears under the pointer; dragging it moves the subtitles and saves only the position.
    await tab.mouse("mouseMoved", at.x, at.y, { button: "none" });
    const grip = await tab.boxOf(".grip");
    assert.ok(grip.width > 0, "handle shown");
    await tab.pageShot("drag-handle");
    const stored = () => tab.isolated("chrome.storage.local.get('settings').then((s) => s.settings ?? {})");
    await tab.isolated("chrome.storage.local.set({ settings: { size: 'large' } })");
    await sleep(300);
    at = await tab.boxOf(".grip");
    const [x, y] = [at.x + at.width / 2, at.y + at.height / 2];
    await tab.mouse("mousePressed", x, y);
    await tab.mouse("mouseMoved", x, y - 72, { buttons: 1 });
    await tab.mouse("mouseReleased", x, y - 72);
    await until("position saved", async () => {
      const now = await stored();
      return now.position === 20 || now;
    });
    assert.equal((await stored()).size, "large");
    assert.equal(await tab.page.evaluate("clicks"), 1, "the handle keeps its clicks");
    await tab.isolated("chrome.storage.local.set({ settings: {} })");
    await tab.page.evaluate("document.querySelector('video').play()");

    // Popup setting hides and restores the in-player switch, without hiding subtitles themselves.
    await tab.openPopup();
    assert.equal(await tab.ui("document.querySelector('[name=inVideoToggle]')?.checked"), true, "checkbox on by default");
    await tab.ui("document.querySelector('[name=inVideoToggle]').click()");
    await until("switch removed from DOM", async () => (await buttonState()) === null);
    await tab.shows(CUE.text, TRANSLATED.translation);
    await tab.ui("document.querySelector('[name=inVideoToggle]').click()");
    await until("switch back in control bar", async () => (await buttonState())?.inBar === true);
    await tab.closePopup();

    // Fullscreen container: button travels with the player control bar and stays clickable.
    await tab.page.evaluate("document.body.requestFullscreen()", { gesture: true });
    await sleep(500);
    assert.ok((await buttonState())?.inBar, "switch stays in controls under fullscreen");
    await offAndOn();
    await tab.page.evaluate("document.exitFullscreen()");
    await sleep(400);

    // Player without a discoverable custom control bar: low-profile fallback at bottom-left, never top-right.
    await tab.page.evaluate("document.querySelector('.player-controls').remove()");
    await until("fallback bottom-left switch", async () => {
      const s = await buttonState();
      return (s && !s.inBar && s.bottomHalf && s.leftHalf && s.inVideo) || s;
    });
    await offAndOn();

    // A generic control group class is found by the heuristic and the switch moves into it.
    await tab.page.evaluate(`(() => {
      const bar = document.createElement('div');
      bar.className = 'custom-ctrl-bottom-right';
      bar.style.cssText = 'position:absolute;right:0;bottom:0;height:40px;width:260px;display:flex';
      document.getElementById('player').append(bar);
    })()`);
    await until("moves into heuristic control bar", async () => (await buttonState())?.inBar === true);
  },
};

let failed = false;
try {
  makeMedia();
  await new Promise((r) => server.listen(0, r));
  const names = Object.keys(cases).filter((name) => name.includes(filter));
  const results = await Promise.allSettled(names.map((name) => cases[name]()));
  results.forEach((r, i) => {
    failed ||= r.status === "rejected";
    console.log(r.status === "fulfilled" ? `ok   ${names[i]}` : `FAIL ${names[i]}: ${r.reason.stack}`);
  });
  await Promise.all(browsers.map((b) => b.close()));
} catch (error) {
  failed = true;
  console.log(`FAIL ${error.stack}`);
} finally {
  await cleanup();
  server.close();
}
process.exit(failed ? 1 : 0);
