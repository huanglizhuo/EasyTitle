// The two ways that record sound (the video element's and the tab's): follow-live, the recorder, the
// content script that steers it, and the clean-up around the offscreen page.
import { test } from "node:test";
import assert from "node:assert/strict";
import "../cues.js";
import "../pick.js";
import "../settings.js";
import "../record.js";
import { createSessions } from "../session.js";
import { createTabAudio } from "../tabaudio.js";
import { subtitleView } from "../status.js";

const settle = () => new Promise((resolve) => setImmediate(resolve));
const cue = (startMs, endMs, text = "x") => ({ startMs, endMs, text });

test("follow-live: a late cue stays for its own length, at least 2 s, and not beyond 15 s", () => {
  const live = EasyFollow();
  const at = (ms) => live.active(ms).map((c) => c.text);
  live.arrive([cue(1000, 1500, "a")], 6000);
  assert.deepEqual(at(7999), ["a"]);
  assert.deepEqual(at(8000), []);
  live.arrive([cue(2000, 3000, "b"), cue(3000, 8000, "c"), cue(8000, 9000, "d")], 10000);
  assert.deepEqual(at(10000), ["c", "d"]); // the last two, for the 6 s those two span
  assert.deepEqual(at(15999), ["c", "d"]);
  assert.deepEqual(at(16000), []);
  // Older than 15 s when it arrives, or once the video has played that far.
  live.arrive([cue(10000, 11000, "e")], 26001);
  assert.deepEqual(at(26001), []);
  live.arrive([cue(30000, 40000, "f")], 54000);
  assert.deepEqual(at(55000), ["f"]);
  assert.deepEqual(at(55001), []);
  // Seeking back before it, and an older batch arriving late.
  assert.deepEqual(at(1000), []);
  live.arrive([cue(5000, 6000, "old")], 54000);
  assert.deepEqual(at(54500), ["f"]);
});

let recorders = [];
globalThis.MediaStream = class {
  constructor(tracks) {
    this.tracks = tracks;
  }
  getAudioTracks() {
    return this.tracks;
  }
  getTracks() {
    return this.tracks;
  }
};
globalThis.MediaRecorder = class {
  state = "inactive";
  constructor() {
    recorders.push(this);
  }
  start() {
    this.state = "recording";
  }
  stop() {
    this.state = "inactive";
  }
  give(length) {
    this.ondataavailable({ data: new Blob([new Uint8Array(length)]) });
  }
};
const track = () => ({
  readyState: "live",
  stop() {
    this.readyState = "ended";
  },
});

test("recorder: a new stream per start, numbered pieces, nothing without a live track", async () => {
  recorders = [];
  const source = new MediaStream([]);
  const sent = [];
  const recorder = EasyRecorder(source, (m) => sent.push(m), 4);
  recorder.start(0);
  assert.deepEqual([recorders.length, recorder.active], [0, false]);
  source.tracks.push(track());
  recorder.start(1000);
  recorders[0].give((1 << 20) + 1);
  recorder.start(5000);
  assert.equal(recorders[0].state, "inactive");
  recorders[1].give(3);
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.deepEqual(sent.map((m) => [m.stream, m.seq, m.offsetMs, m.init]), [
    [5, 0, 1000, true], [5, 1, 1000, false], [6, 0, 5000, true],
  ]);
  recorder.stop();
  assert.deepEqual([recorder.active, recorders[1].state], [false, "inactive"]);
});

// content.js against a page reduced to what it touches. `press`, `notices` come from the overlay.
async function contentPage() {
  const notices = [];
  globalThis.EasyOverlay = () => ({
    state() {}, follow() {}, clear() {}, destroy: () => notices.push("destroyed"), restyle() {}, update() {}, plain() {},
    notice: (line) => line && notices.push(line),
  });
  globalThis.HTMLElement = class {};
  globalThis.HTMLMediaElement = class extends EventTarget {};
  globalThis.HTMLVideoElement = class extends HTMLMediaElement {};
  const video = Object.assign(new HTMLVideoElement(), {
    currentSrc: "https://a.test/v.mp4", srcObject: null, mediaKeys: null, isConnected: true, paused: false, ended: false,
    seeking: false, readyState: 4, playbackRate: 1, currentTime: 3, duration: 60, muted: false, volume: 1, textTracks: [],
    media: [],
    getBoundingClientRect: () => ({ left: 0, top: 0, right: 640, bottom: 360 }),
    checkVisibility: () => true,
    querySelectorAll: () => [],
    captureStream() {
      const stream = new MediaStream([track()]);
      this.media.push(stream);
      return stream;
    },
  });
  let onMessage;
  const port = {
    sent: [], disconnected: false,
    onMessage: { addListener: (f) => (port.receive = f) },
    onDisconnect: { addListener: (f) => (port.drop = f) },
    postMessage(m) {
      if (port.disconnected) throw new Error("Attempting to use a disconnected port object");
      port.sent.push(m);
    },
    disconnect: () => (port.disconnected = true),
  };
  Object.assign(globalThis, {
    innerWidth: 1000, innerHeight: 800, location: { href: "https://a.test/" },
    addEventListener() {},
    window: { postMessage() {} },
    document: { addEventListener() {}, querySelectorAll: () => [video] },
    chrome: {
      dom: { openOrClosedShadowRoot: () => null },
      storage: { local: { get: async () => ({}) }, onChanged: { addListener() {} } },
      runtime: {
        id: "me", sendMessage: async () => {}, connect: () => port,
        onMessage: { addListener: (f) => (onMessage = f) },
      },
    },
  });
  await import("../content.js");
  const probe = () => onMessage({ type: "probe" }, {}, () => {});
  const unpark = () => onMessage({ type: "unpark" }, {}, () => {}); // a parked button keeps a timer
  return { video, port, probe, unpark, notices };
}

test("content: recording restarts on seek, pause and rate, and ends with its tracks", async () => {
  recorders = [];
  const { video, port, probe, unpark, notices } = await contentPage();
  probe();
  assert.equal(port.sent[0].record, true);
  port.receive({ type: "start" });
  assert.ok(port.sent.some((m) => m.type === "recording"));
  const running = () => recorders.filter((r) => r.state === "recording").length;
  assert.deepEqual([recorders.length, running()], [1, 1]);
  const event = (type, changes) => {
    Object.assign(video, changes);
    video.dispatchEvent(new Event(type));
  };
  event("seeking", { seeking: true });
  assert.equal(running(), 0);
  event("seeked", { seeking: false, currentTime: 30 });
  assert.deepEqual([recorders.length, running()], [2, 1]);
  event("playing", {}); // already running: no new stream
  assert.equal(recorders.length, 2);
  event("pause", { paused: true });
  assert.equal(running(), 0);
  event("playing", { paused: false });
  assert.deepEqual([recorders.length, running()], [3, 1]);
  event("ratechange", { playbackRate: 2 });
  assert.equal(running(), 0);
  assert.equal(notices.at(-1), "跟播模式只支持 1 倍速");
  event("ratechange", { playbackRate: 1 });
  assert.deepEqual([recorders.length, running()], [4, 1]);
  port.receive({ type: "replay" });
  assert.deepEqual([recorders.length, running()], [5, 1]);
  port.receive({ type: "end" });
  assert.deepEqual([running(), video.media[0].tracks[0].readyState, port.disconnected], [0, "ended", true]);
  event("playing", {});
  assert.equal(recorders.length, 5);

  // The tab's sound: a worker that goes away must not leave the overlay behind.
  Object.assign(port, { disconnected: false, sent: [] });
  probe();
  port.receive({ type: "start", tab: true });
  assert.ok(port.sent.some((m) => m.type === "record" && m.on));
  notices.length = 0;
  port.disconnected = true;
  port.drop();
  assert.deepEqual(notices, ["destroyed"]);

  // A player in a worker is recorded. A call is not: its own tracks would be stopped with the recording.
  globalThis.MediaSourceHandle = class {};
  const candidate = (source) => {
    Object.assign(port, { disconnected: false, sent: [] });
    video.srcObject = source;
    probe();
    return port.sent[0];
  };
  assert.deepEqual([candidate(new MediaSourceHandle()).problem, port.sent[0].record], [undefined, true]);
  assert.equal(candidate(new MediaStream([track()])).problem, "unsupported");
  const captured = video.media.length;
  port.receive({ type: "start" });
  const problem = port.sent.at(-1).problem;
  unpark();
  assert.deepEqual([problem, video.media.length], ["unsupported", captured]);
});

// `chrome` as far as tabaudio.js goes; `hold` keeps getMediaStreamId waiting until released.
function tabApi() {
  const api = { pages: 0, most: 0, told: [], hold: null, refuse: false };
  Object.assign(api, {
    tabCapture: {
      async getMediaStreamId() {
        await api.hold;
        if (api.refuse) throw new Error("Extension has not been invoked for the current page");
        return "stream";
      },
    },
    offscreen: {
      async createDocument() {
        assert.equal(api.pages, 0, "never two");
        api.most = Math.max(api.most, ++api.pages);
      },
      async closeDocument() {
        if (!api.pages) throw new Error("no document");
        api.pages = 0;
      },
    },
    runtime: { sendMessage: async (m) => (api.told.push(m), true) },
  });
  return api;
}

test("tab audio: stop while starting, start twice, refusal and a page left over leave nothing", async () => {
  const api = tabApi();
  api.pages = 1; // from a worker that was restarted
  const audio = createTabAudio(api);
  await settle();
  assert.equal(api.pages, 0);

  let release;
  api.hold = new Promise((resolve) => (release = resolve));
  const opening = audio.open(1, "a");
  await settle();
  audio.close();
  release();
  assert.equal(await opening, false);
  await settle();
  assert.deepEqual([api.pages, api.told], [0, []]);

  api.hold = null;
  const first = audio.open(1, "a");
  const second = audio.open(1, "b");
  assert.deepEqual([await first, await second], [false, true]);
  assert.deepEqual([api.pages, api.told.map((m) => m.session)], [1, ["b"]]);
  audio.record(true, 10, 20);
  await settle();
  assert.deepEqual(api.told.at(-1), { target: "offscreen", cmd: "record", session: "b", on: true, offsetMs: 10, at: 20 });
  audio.close();
  audio.record(true, 10, 20);
  await settle();
  assert.deepEqual([api.pages, api.told.length], [0, 2]);

  api.refuse = true;
  assert.equal(await audio.open(1, "c"), false);
  await settle();
  assert.equal(api.pages, 0);
});

test("offscreen page: only the worker is obeyed", async () => {
  let onMessage;
  let asked = 0;
  globalThis.chrome = {
    runtime: {
      id: "me", getURL: (p) => `chrome-extension://me/${p}`, sendMessage: async () => {},
      onMessage: { addListener: (f) => (onMessage = f) },
    },
  };
  Object.defineProperty(globalThis, "navigator", {
    configurable: true,
    value: { mediaDevices: { getUserMedia: () => (asked++, Promise.reject(new Error("test"))) } },
  });
  await import("../offscreen.js");
  const open = { target: "offscreen", cmd: "open", streamId: "x", session: "s" };
  for (const sender of [
    { id: "other" },
    { id: "me", tab: { id: 1 } },
    { id: "me", url: "chrome-extension://me/popup.html" },
  ]) {
    onMessage(open, sender, () => {});
  }
  onMessage({ ...open, target: "popup" }, { id: "me" }, () => {});
  onMessage({ ...open, streamId: 5 }, { id: "me" }, () => {});
  assert.equal(asked, 0);
  onMessage(open, { id: "me", url: "chrome-extension://me/background.js" }, () => {});
  assert.equal(asked, 1);
});

// One tab whose video answers every look with `found`.
function world(found) {
  const sent = [];
  const calls = [];
  const ports = [];
  const config = { opens: true };
  let ids = 0;
  const sessions = createSessions({
    send: (m) => sent.push(m),
    async probe(tabId) {
      const port = { sender: { tab: { id: tabId } }, got: [], postMessage: (m) => port.got.push(m), disconnect() {} };
      ports.push(port);
      sessions.candidate(port, { area: 1, playing: true, loud: true, ...found });
      return true;
    },
    wait: async () => {},
    host: () => true,
    missing: () => false,
    site: async () => "",
    now: () => 0,
    uuid: () => "s" + ++ids,
    changed() {},
    settings: () => EasySettings.valid(),
    ready: () => true,
    cues: () => false,
    url: async () => "https://a.test/watch#t",
    tab: {
      open: async (tabId, session) => (calls.push(["open", tabId, session]), config.opens),
      record: (...args) => calls.push(["record", ...args]),
      close: () => calls.push(["close"]),
    },
  });
  return { sessions, sent, calls, ports, config };
}
const blocked = { problem: "tab", record: true };

async function captured(w = world(blocked)) {
  await w.sessions.follow(1, "tab");
  await settle();
  return w;
}

test("tab sound: only on the click that asks for it, and the refusal says what to do", async () => {
  const w = world(blocked);
  for (const force of [false, true, "user"]) await w.sessions.follow(1, force);
  assert.deepEqual([w.sent, w.calls], [[], []]);
  w.config.opens = false;
  await captured(w);
  assert.deepEqual(w.sessions.state(), { active: null, notes: { 1: "invoke" } });
  assert.deepEqual(w.ports.at(-1).got, [{ type: "end", problem: "invoke" }]);
  assert.deepEqual(w.calls.map((c) => c[0]), ["open", "close"]);
  // The shortcut then asks for the tab's sound.
  assert.deepEqual(w.sessions.cycle(1), { start: true, mode: undefined, tab: true });
});

test("tab sound: never with protected video, asked for or not", async () => {
  for (const found of [{ problem: "drm", record: true }, { ...blocked, protected: true }]) {
    const w = await captured(world(found));
    assert.deepEqual([w.sent, w.calls, w.sessions.state().notes], [[], [], { 1: "drm" }]);
  }
  const w = await captured();
  w.sessions.protect(2);
  assert.equal(w.sessions.state().active.tabId, 1);
  w.sessions.protect(1);
  assert.deepEqual([w.sessions.state().active, w.calls.at(-1)], [null, ["close"]]);
});

test("tab sound: media and record messages are checked before they go on", async () => {
  const w = await captured();
  assert.equal(w.sent[0].live, true);
  assert.deepEqual(w.ports[0].got, [{ type: "start", tab: true }]);
  const media = { from: "offscreen", session: "s1", type: "media", stream: 1, seq: 0, offsetMs: 0, init: true, data: "AA==" };
  w.sessions.fromTab(media);
  assert.deepEqual(w.sent.at(-1), { type: "media", session: "s1", stream: 1, seq: 0, offsetMs: 0, init: true, data: "AA==" });
  for (const bad of [
    { session: "s0" }, { type: "start" }, { stream: 0 }, { seq: -1 }, { offsetMs: "0" }, { offsetMs: 1e12 },
    { init: 1 }, { data: "" }, { data: 5 }, { data: "A".repeat(1500000) },
  ]) {
    w.sessions.fromTab({ ...media, ...bad });
  }
  assert.equal(w.sent.length, 2);
  for (const msg of [{ on: 1 }, { on: true, offsetMs: NaN, at: 1 }, { on: true, offsetMs: 1 }]) {
    w.sessions.fromContent(w.ports[0], { type: "record", ...msg });
  }
  w.sessions.fromContent(w.ports[0], { type: "record", on: true, offsetMs: 5, at: 6 });
  w.sessions.fromContent(w.ports[0], { type: "record", on: false });
  assert.deepEqual(w.calls.slice(1), [["record", true, 5, 6], ["record", false]]);
  // Behind is the normal thing here.
  w.sessions.fromHost({ type: "status", session: "s1", phase: "idle", behind: true, processed: [] });
  assert.deepEqual([w.sessions.state().active.behind, w.sessions.state().active.live], [false, true]);
});

test("tab sound: every way out closes the capture", async () => {
  const ways = {
    switch: (w) => w.sessions.follow(2),
    navigation: (w) => w.sessions.moved(1, "https://a.test/other"),
    closed: (w) => w.sessions.close(1),
    off: (w) => w.sessions.off(),
    ended: (w) => w.sessions.fromTab({ session: "s1", type: "ended" }),
    content: (w) => w.sessions.contentGone(w.ports[0]),
    host: (w) => w.sessions.fromHost({ type: "error", code: "ENGINE_FAILED", session: "s1" }),
  };
  for (const [name, way] of Object.entries(ways)) {
    const w = await captured();
    w.sessions.moved(1, "https://a.test/watch#later"); // only the fragment changed
    assert.equal(w.calls.filter((c) => c[0] === "close").length, 0, name);
    way(w);
    assert.ok(w.calls.some((c) => c[0] === "close"), name);
  }
});

test("panel text for the tab's sound and follow-live", () => {
  const view = (notes) => subtitleView({ notes: { 1: notes } }, 1, true);
  assert.equal(view("tab").action, "改用标签页声音");
  assert.equal(view("invoke").action, "改用标签页声音");
  assert.match(view("invoke").text, /工具栏的 EasyTitle 图标/);
  const active = { tabId: 1, phase: "idle", preparedMs: null, live: true };
  assert.match(subtitleView({ active }, 1, true).text, /跟播模式，字幕会晚几秒$/);
});
