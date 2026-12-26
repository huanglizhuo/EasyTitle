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
}

const PLAYER = `
const video = document.querySelector("video");
const source = new MediaSource();
video.src = URL.createObjectURL(source);
source.addEventListener("sourceopen", async () => {
  const buffer = source.addSourceBuffer('video/mp4; codecs="avc1.42c01e,mp4a.40.2"');
  buffer.appendBuffer(await (await fetch("/media/" + (location.hash.slice(1) || "dark"))).arrayBuffer());
}, { once: true });`;

const server = http.createServer((request, response) => {
  const [, kind, name] = request.url.split(/[/?#]/);
  const [type, body] =
    kind === "media" ? ["video/mp4", media[name]]
    : kind === "player.js" ? ["text/javascript", PLAYER]
    : ["text/html", `<!doctype html><meta charset="utf-8"><title>fake</title><body style="margin:0;background:#888"><video style="width:640px;height:360px;display:block" muted></video><script src="/player.js"></script>`];
  response.writeHead(200, { "content-type": type });
  response.end(body);
});

// ---------- browser ----------

async function open(name, { control = {}, installed = true, video = "dark", connected = true } = {}) {
  const dataDir = path.join(tmp, "data-" + name);
  fs.mkdirSync(dataDir, { recursive: true });
  const write = (next) => fs.writeFileSync(path.join(dataDir, "fake.json"), JSON.stringify(next));
  write(control);
  const browser = await launch(name, {
    dataDir,
    host: fakeHost,
    origin: installed ? origin : undefined,
    flags: ["--autoplay-policy=no-user-gesture-required", "--window-size=900,700"],
  });
  if (connected) await browser.shows("已连接");
  const pageUrl = `http://localhost:${server.address().port}/page#${video}`;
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
    await until("popup ready", () => popup.evaluate("document.getElementById('toggle')?.textContent !== ''"));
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

  return { browser, offered, write, openPopup, closePopup, ui, click, says, choose, shot, pageShot, sent, push, shows, overlay, boxOf, start, page };
}

const CUE = { startMs: 0, endMs: 30000, text: "The mountains in this region are covered with snow all year round." };
const TRANSLATED = { ...CUE, translation: "这个地区的山脉终年覆盖着积雪。" };
const cues = (...list) => ({ type: "cues", from: 0, to: 30000, cues: list });
const status = (extra) => ({ type: "status", phase: "listening", processed: [[0, 205000]], preparedMs: 205000, behind: false, language: "en", ...extra });

const cases = {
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
    await tab.start();
    assert.deepEqual(
      (({ source, target, mode, asr }) => ({ source, target, mode, asr }))(tab.sent("start")[0]),
      { source: "auto", target: "zh", mode: "bilingual", asr: "2b" },
    );
    tab.push(cues(TRANSLATED));
    tab.push(status());
    await tab.openPopup();
    await tab.says("播放器缓冲 · 已准备到 03:25");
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
        // Same language as the target: nothing will be translated, so the original must show.
        await tab.choose("mode", "translation");
        tab.push(cues(CUE));
        await tab.shows("", "");
        tab.push(status({ language: "zh" }));
        await tab.shows(CUE.text, "");
        tab.push(status());
        await tab.shows("", "");
        tab.push({ type: "error", code: "TRANSLATE_FAILED", retryable: true });
        await tab.shows(CUE.text, "");
        await tab.says("翻译无法启动，只显示原文");
        await tab.shot("6-error-translate");
      }
    }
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
