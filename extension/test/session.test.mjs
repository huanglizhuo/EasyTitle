import { test } from "node:test";
import assert from "node:assert/strict";
import { buttonState, createSessions, pieces } from "../session.js";
import "../settings.js";

function setup(videos, store) {
  const sent = [];
  let ids = 0;
  const port = (tabId) => ({
    sender: { tab: { id: tabId } },
    got: [],
    closed: false,
    postMessage(msg) {
      this.got.push(msg);
    },
    disconnect() {
      this.closed = true;
    },
  });
  const ports = [];
  const config = { settings: EasySettings.valid(), ready: [], missing: false, host: true, time: 0, waits: 0, probes: 0, sites: {}, cues: false };
  const sessions = createSessions({
    send: (msg) => sent.push(msg),
    async probe(tabId) {
      config.probes++;
      for (const video of videos[tabId] ?? []) {
        const p = port(tabId);
        ports.push(p);
        sessions.candidate(p, video);
      }
      return videos[tabId] !== undefined;
    },
    wait: async (ms) => {
      if (ms === 1000) config.waits++;
    },
    host: () => config.host,
    missing: () => config.missing,
    site: async (tabId) => config.sites[tabId] ?? "",
    now: () => config.time,
    uuid: () => "s" + ++ids,
    changed() {},
    settings: () => config.settings,
    ready: (asr, mode) => config.ready.includes(`${asr}/${mode}`),
    cues: () => config.cues,
    store,
  });
  return { sessions, sent, ports, config };
}

// Playing means audible unless `loud: false` says muted.
const video = (area, playing, extra = {}) => ({ area, playing, loud: playing, ...extra });
const settle = () => new Promise((resolve) => setImmediate(resolve));
const types = (sent) => sent.map((m) => [m.type, m.session]);

test("on by default: the audible video of the frames gets a session", async () => {
  assert.equal(EasySettings.valid().enabled, true);
  const { sessions, sent, ports } = setup({ 1: [video(500, false), video(100, true)] });
  await sessions.follow(1);
  assert.deepEqual(sent, [{ type: "start", session: "s1", source: "auto", target: "zh", mode: "bilingual", asr: "2b", durationMs: undefined }]);
  assert.equal(ports[0].closed, true);
  assert.deepEqual(ports[1].got, [{ type: "start" }]);
  sessions.fromContent(ports[1], { type: "media", stream: 1, seq: 0, offsetMs: 0, init: true, data: "AA==", session: "forged" });
  sessions.fromContent(ports[0], { type: "playback" });
  assert.equal(sent.length, 2);
  assert.equal(sent[1].session, "s1");
  // Looking again at the same tab does nothing.
  await sessions.follow(1);
  assert.equal(ports.length, 2);
});

test("host messages reach only the current session", async () => {
  const { sessions, ports } = setup({ 1: [video(1, true)] });
  await sessions.follow(1);
  sessions.fromHost({ type: "cues", session: "old", cues: [] });
  sessions.fromHost({ type: "cues", session: "s1", from: 0, to: 1, cues: [] });
  sessions.fromHost({ type: "status", session: "s1", phase: "idle", processed: [] });
  sessions.fromHost({ type: "resend", session: "s1", stream: 3 });
  assert.deepEqual(ports[0].got.map((m) => m.type), ["start", "cues", "state", "replay"]);
  assert.equal(sessions.state().active.phase, "idle");
});

test("A → B → A: the session moves to whichever tab plays aloud", async () => {
  const videos = { 1: [video(1, true)], 2: [video(1, false)] };
  const { sessions, sent, ports } = setup(videos);
  await sessions.follow(1);
  // B is paused: A's session keeps running, untouched.
  await sessions.follow(2);
  assert.equal(sent.length, 1);
  assert.equal(ports[0].got.length, 1);
  assert.equal(sessions.state().active.tabId, 1);
  assert.equal(ports[1].closed, true);
  assert.deepEqual(sessions.state().notes, {});
  videos[2] = [video(1, true)];
  await sessions.follow(2);
  assert.equal(ports[0].got.at(-1).type, "end");
  await sessions.follow(1);
  assert.deepEqual(types(sent), [["start", "s1"], ["stop", "s1"], ["start", "s2"], ["stop", "s2"], ["start", "s3"]]);
  sessions.close(1);
  assert.equal(sent.at(-1).type, "stop");
  assert.deepEqual(sessions.state(), { active: null, notes: {} });
});

test("a muted video needs force", async () => {
  const { sessions, sent } = setup({ 1: [video(1, true, { loud: false })] });
  await sessions.follow(1);
  assert.deepEqual([sent.length, sessions.state()], [0, { active: null, notes: {} }]);
  await sessions.follow(1, true);
  assert.equal(sent.length, 1);
});

test("rapid switching starts only the final tab; a second look only adds force", async () => {
  const videos = { 1: [video(1, true)], 2: [video(1, true)], 3: [video(1, true, { loud: false })] };
  const { sessions, sent, ports, config } = setup(videos);
  await Promise.all([sessions.follow(1), sessions.follow(2), sessions.follow(3), sessions.follow(3, true)]);
  assert.equal(config.probes, 3);
  assert.deepEqual(types(sent), [["start", "s1"]]);
  assert.equal(sessions.state().active.tabId, 3);
  assert.deepEqual(ports.map((p) => p.closed), [true, true, false]);
});

test("off() during a look starts nothing, and clears the notes", async () => {
  const { sessions, sent, ports, config } = setup({ 1: [video(1, true, { problem: "drm" })], 2: [video(1, true)] });
  await sessions.follow(1);
  const looking = sessions.follow(2);
  config.settings = EasySettings.valid({ enabled: false });
  sessions.off();
  await looking;
  assert.deepEqual([sent, sessions.state(), ports[1].closed], [[], { active: null, notes: {} }, true]);
});

test("a gone video is looked for at once; the next one found gets a session", async () => {
  const { sessions, sent, ports, config } = setup({ 1: [video(1, true)] });
  await sessions.follow(1);
  sessions.fromContent(ports[0], { type: "gone" });
  assert.equal(sessions.state().active.phase, "searching");
  await settle();
  assert.deepEqual(sent.map((m) => m.type), ["start", "stop", "start"]);
  sessions.contentGone(ports[1]);
  await settle();
  assert.deepEqual(sent.map((m) => m.type), ["start", "stop", "start", "stop", "start"]);
});

test("the search gives up after 10 attempts, even in a background tab", async () => {
  const videos = { 1: [video(1, true)], 2: [] };
  const { sessions, sent, ports, config } = setup(videos);
  await sessions.follow(1);
  await sessions.follow(2);
  videos[1] = [video(1, false)];
  config.probes = 0;
  sessions.fromContent(ports[0], { type: "gone" });
  await settle();
  assert.deepEqual([config.probes, config.waits], [10, 9]);
  assert.deepEqual(sessions.state(), { active: null, notes: {} });
  assert.deepEqual(sent.map((m) => m.type), ["start", "stop"]);
});

test("a problem ends the search with its note; a content problem does not poll", async () => {
  const videos = { 1: [video(1, true)] };
  const { sessions, ports, config } = setup(videos);
  await sessions.follow(1);
  videos[1] = [video(1, true, { problem: "unsupported" })];
  config.probes = 0;
  sessions.fromContent(ports[0], { type: "gone" });
  await settle();
  assert.deepEqual([config.probes, sessions.state()], [1, { active: null, notes: { 1: "unsupported" } }]);
  videos[1] = [video(1, true)];
  await sessions.follow(1);
  config.probes = 0;
  sessions.fromContent(ports.at(-1), { type: "problem", problem: "drm" });
  await settle();
  assert.deepEqual([config.probes, sessions.state()], [0, { active: null, notes: { 1: "drm" } }]);
});

test("DRM, no video and an unreachable page never start a session", async () => {
  const { sessions, sent } = setup({ 1: [video(1, true, { problem: "drm" })], 2: [] });
  for (const [tab, note] of [[1, "drm"], [2, "novideo"], [3, "reload"]]) {
    await sessions.follow(tab, true);
    assert.equal(sessions.state().notes[tab], note);
    assert.equal(sessions.state().active, null);
  }
  // Without force there is nothing to say about an empty page.
  await sessions.follow(2);
  assert.equal(sessions.state().notes[2], undefined);
  assert.deepEqual(sent, []);
});

test("an engine failure is not restarted automatically, but is with force", async () => {
  const videos = { 1: [video(1, true)] };
  const { sessions, sent, ports } = setup(videos);
  await sessions.follow(1);
  sessions.fromHost({ type: "error", code: "ENGINE_FAILED", session: "s1" });
  assert.deepEqual(ports[0].got.at(-1), { type: "end", problem: "engine" });
  assert.deepEqual(sessions.state(), { active: null, notes: { 1: "engine" } });
  videos[1] = [video(1, true, { problem: "engine" })]; // what content.js now reports
  sent.length = 0;
  await sessions.follow(1);
  assert.deepEqual([sent, sessions.state().notes], [[], { 1: "engine" }]);
  await sessions.follow(1, true);
  assert.equal(sent.at(-1).type, "start");
  for (const problem of ["drm", "unsupported"]) {
    videos[2] = [video(1, true, { problem })];
    await sessions.follow(2, true);
    assert.equal(sessions.state().notes[2], problem);
  }
  assert.equal(sent.length, 1);
});

test("fatal host errors end the session", async () => {
  const { sessions, ports } = setup({ 1: [video(1, true)] });
  await sessions.follow(1);
  sessions.fromHost({ type: "error", code: "BAD_MESSAGE" });
  assert.ok(sessions.state().active);
  sessions.fromHost({ type: "error", code: "MODEL_MISSING", session: "s1" });
  assert.deepEqual(ports[0].got.at(-1), { type: "end", problem: "model" });
  assert.deepEqual(sessions.state(), { active: null, notes: { 1: "model" } });
});

test("a missing model or a refused host starts nothing and leaves the other session", async () => {
  const videos = { 1: [video(1, true)], 2: [video(1, true)] };
  const { sessions, sent, config } = setup(videos);
  config.missing = true;
  await sessions.follow(1);
  assert.deepEqual([sent, sessions.state()], [[], { active: null, notes: { 1: "model" } }]);
  config.missing = false;
  await sessions.follow(1);
  config.missing = true;
  await sessions.follow(2);
  assert.deepEqual([sent.length, sessions.state().active.tabId, sessions.state().notes], [1, 1, { 2: "model" }]);
  config.missing = false;
  config.host = false;
  await sessions.follow(2);
  assert.deepEqual([sent.length, sessions.state().active.tabId], [1, 1]);
});

test("five minutes paused ends the session without a note", async () => {
  const { sessions, sent, ports, config } = setup({ 1: [video(1, true)] });
  await sessions.follow(1);
  const playback = (paused, time) => {
    config.time = time;
    sessions.fromContent(ports[0], { type: "playback", mediaMs: 0, rate: 1, paused });
  };
  playback(true, 1000);
  playback(true, 300000);
  playback(false, 300001); // playing resets the clock
  playback(true, 400000);
  playback(true, 699999);
  assert.ok(sessions.state().active);
  playback(true, 700000);
  assert.deepEqual(sessions.state(), { active: null, notes: {} });
  assert.equal(sent.at(-1).type, "stop");
  assert.deepEqual(ports[0].got.at(-1), { type: "end" });
});

test("losing the host notes only a tab that had a session", async () => {
  const videos = { 1: [video(1, true)] };
  const { sessions, ports } = setup(videos);
  await sessions.follow(1);
  sessions.hostGone();
  assert.deepEqual(sessions.state(), { active: null, notes: { 1: "host" } });
  await sessions.follow(1);
  videos[1] = [];
  sessions.fromContent(ports.at(-1), { type: "gone" });
  sessions.hostGone(); // while searching
  await settle();
  assert.deepEqual(sessions.state(), { active: null, notes: {} });
});

test("settings changed mid-session send configure with only the changes, no new session", async () => {
  const { sessions, sent, ports, config } = setup({ 1: [video(1, true)] });
  const set = (changes) => {
    config.settings = EasySettings.valid({ ...config.settings, ...changes });
    sessions.sync();
  };
  await sessions.follow(1);
  set({ source: "ja", target: "en", mode: "translation", size: "large" });
  assert.deepEqual(sent.at(-1), { type: "configure", session: "s1", source: "ja", target: "en", mode: "translation" });
  set({});
  assert.equal(sent.length, 2);
  // nano is not downloaded: nothing is announced until the host says it is ready.
  set({ asr: "nano" });
  assert.equal(sent.length, 2);
  config.ready = ["nano/translation"];
  sessions.sync();
  assert.deepEqual(sent.at(-1), { type: "configure", session: "s1", asr: "nano" });
  assert.equal(ports[0].got.filter((m) => m.type === "end").length, 0);
});

test("leaving original mode waits for the translation model", async () => {
  const { sessions, sent, config } = setup({ 1: [video(1, true)] });
  config.settings = EasySettings.valid({ mode: "original" });
  await sessions.follow(1);
  config.settings = EasySettings.valid({ mode: "bilingual" });
  sessions.sync();
  assert.equal(sent.length, 1);
  config.ready = ["2b/bilingual"];
  sessions.sync();
  assert.deepEqual(sent.at(-1), { type: "configure", session: "s1", mode: "bilingual" });
});

test("status fields, same language and a failed translator", async () => {
  const { sessions, ports, config } = setup({ 1: [video(1, true)] });
  config.settings = EasySettings.valid({ source: "ja" }); // a hand-picked source never stops for "same language"
  await sessions.follow(1);
  sessions.fromHost({ type: "status", session: "s1", phase: "listening", processed: [], language: "en", behind: true, preparedMs: 5000 });
  assert.deepEqual(sessions.state().active, { tabId: 1, phase: "listening", preparedMs: 5000, behind: true, noTranslate: false });
  assert.deepEqual(ports[0].got.slice(1), [{ type: "state", state: "behind" }]);
  sessions.fromHost({ type: "status", session: "s1", phase: "listening", processed: [], language: "zh", behind: false, preparedMs: null });
  assert.deepEqual(ports[0].got.at(-2), { type: "display", plain: true });
  sessions.fromHost({ type: "status", session: "s1", phase: "idle", processed: [], language: "en" });
  assert.deepEqual(ports[0].got.at(-1), { type: "state", state: "on" });
  assert.deepEqual(ports[0].got.at(-2), { type: "display", plain: false });
  sessions.fromHost({ type: "error", code: "TRANSLATE_FAILED", session: "s1", retryable: true });
  assert.equal(sessions.state().active.noTranslate, true);
  assert.deepEqual(ports[0].got.at(-1), { type: "display", plain: true });
});

const status = (sessions, session, extra = {}) =>
  sessions.fromHost({ type: "status", session, phase: "listening", processed: [], language: "en", behind: false, preparedMs: 1, ...extra });

test("button state, sent to the page only when it changes", async () => {
  for (const [phase, preparedMs, behind, state] of [
    ["waiting", null, false, "preparing"], ["listening", null, false, "preparing"], ["listening", 0, false, "on"],
    ["idle", null, false, "on"], ["waiting", null, true, "behind"], ["listening", 9, true, "behind"], ["idle", null, true, "behind"],
  ]) assert.equal(buttonState(phase, preparedMs, behind), state);
  const { sessions, ports } = setup({ 1: [video(1, true)] });
  await sessions.follow(1);
  for (const preparedMs of [null, null, 5, 6]) status(sessions, "s1", { preparedMs });
  status(sessions, "s1", { behind: true });
  status(sessions, "s1", { behind: true });
  status(sessions, "s1", { preparedMs: null });
  assert.deepEqual(ports[0].got.filter((m) => m.type === "state").map((m) => m.state), ["on", "behind", "preparing"]);
});

test("closed on the video: stop, stay off, start again only when asked", async () => {
  const videos = { 1: [video(1, true)] };
  const { sessions, sent, ports, config } = setup(videos);
  await sessions.follow(1);
  sessions.fromContent(ports[0], { type: "problem", problem: "off" });
  assert.deepEqual(types(sent), [["start", "s1"], ["stop", "s1"]]);
  assert.deepEqual(sessions.state(), { active: null, notes: { 1: "off" } });
  videos[1] = [video(1, true, { problem: "off" })]; // what content.js now reports
  await sessions.follow(1);
  assert.equal(sent.length, 2);
  assert.deepEqual(ports.at(-1).got, [{ type: "end", problem: "off" }]); // the button can say so
  assert.equal(ports.at(-1).closed, true);
  config.probes = 0;
  videos[1] = [video(1, false, { problem: "off" })];
  await sessions.follow(1);
  assert.deepEqual([ports.at(-1).got, sessions.state().notes], [[], { 1: "off" }]); // paused: nothing on the page
  await sessions.follow(1, "user");
  assert.equal(sent.at(-1).type, "start");
});

test("a declined video says why only when it is loud or asked for", async () => {
  const { sessions, ports, config } = setup({ 1: [video(1, true, { loud: false })], 2: [video(1, true)], 3: [video(1, true)] });
  config.missing = true;
  await sessions.follow(1);
  assert.deepEqual(ports[0].got, []);
  await sessions.follow(2);
  assert.deepEqual(ports[1].got, [{ type: "end", problem: "model" }]);
  config.missing = false;
  config.host = false;
  await sessions.follow(3);
  assert.deepEqual(ports[2].got, [{ type: "end", problem: "host" }]);
});

test("the video already speaks the target language: stop, unless asked to show it anyway", async () => {
  const videos = { 1: [video(1, true)] };
  const { sessions, sent, ports } = setup(videos);
  await sessions.follow(1);
  status(sessions, "s1", { language: "zh" });
  assert.equal(sent.at(-1).type, "stop");
  assert.deepEqual(ports[0].got.at(-1), { type: "end", problem: "same" });
  assert.deepEqual(sessions.state(), { active: null, notes: { 1: "same" } });
  videos[1] = [video(1, true, { problem: "same" })];
  await sessions.follow(1);
  assert.equal(sent.length, 2);
  // The master switch turning back on starts again, and still stops.
  await sessions.follow(1, true);
  status(sessions, "s2", { language: "zh" });
  assert.deepEqual(types(sent).slice(2), [["start", "s2"], ["stop", "s2"]]);
  // A click does not.
  await sessions.follow(1, "user");
  status(sessions, "s3", { language: "zh" });
  assert.equal(sessions.state().active.tabId, 1);
  assert.deepEqual(ports.at(-1).got.at(-1), { type: "state", state: "on" });
});

test("same language does not stop a hand-picked source or original-only subtitles", async () => {
  for (const settings of [{ source: "zh" }, { mode: "original" }]) {
    const { sessions, config } = setup({ 1: [video(1, true)] });
    config.settings = EasySettings.valid(settings);
    await sessions.follow(1);
    status(sessions, "s1", { language: "zh" });
    assert.ok(sessions.state().active, JSON.stringify(settings));
  }
});

test("a blocked site: not by itself, still on request, other tabs unaffected", async () => {
  const videos = { 1: [video(1, true)], 2: [video(1, true)] };
  const { sessions, sent, ports, config } = setup(videos);
  config.sites = { 1: "a.example", 2: "b.example" };
  config.settings = EasySettings.valid({ blockedSites: ["b.example"] });
  await sessions.follow(1);
  await sessions.follow(2);
  assert.deepEqual([sent.length, sessions.state().active.tabId, sessions.state().notes], [1, 1, { 2: "site" }]);
  assert.deepEqual(ports.at(-1).got, []); // nothing on a blocked page
  await sessions.block(["b.example"]);
  assert.equal(sessions.state().active.tabId, 1);
  await sessions.follow(2, "user");
  assert.equal(sessions.state().active.tabId, 2);
  // Blocking the site of the running session stops it at once, with nothing left on the page.
  await sessions.block(["b.example"]);
  assert.deepEqual([sessions.state().active, sessions.state().notes[2]], [null, "site"]);
  assert.deepEqual(ports.at(-1).got.at(-1), { type: "end" });
});

test("the session's tab moving to a blocked site is not restarted there", async () => {
  const { sessions, sent, ports, config } = setup({ 1: [video(1, true)] });
  await sessions.follow(1);
  config.sites = { 1: "b.example" };
  config.settings = EasySettings.valid({ blockedSites: ["b.example"] });
  sessions.fromContent(ports[0], { type: "gone" });
  await settle();
  assert.deepEqual([sent.map((m) => m.type), sessions.state()], [["start", "stop"], { active: null, notes: { 1: "site" } }]);
});

test("shortcut: bilingual, translation, off, bilingual", async () => {
  const videos = { 1: [video(1, true)] };
  const { sessions, ports, config } = setup(videos);
  assert.deepEqual(sessions.cycle(1), { start: true, mode: undefined }); // no session here: as "open on this tab"
  await sessions.follow(1);
  for (const [mode, next] of [["bilingual", "translation"], ["original", "bilingual"]]) {
    config.settings = EasySettings.valid({ mode });
    assert.deepEqual(sessions.cycle(1), { mode: next });
  }
  config.settings = EasySettings.valid({ mode: "translation" });
  assert.deepEqual(sessions.cycle(1), {});
  assert.deepEqual(ports[0].got.at(-1), { type: "off" });
  sessions.fromContent(ports[0], { type: "problem", problem: "off" });
  assert.deepEqual(sessions.cycle(1), { start: true, mode: "bilingual" });
});

// chrome.storage.session, as far as session.js uses it.
function memory() {
  const data = {};
  const copy = (v) => JSON.parse(JSON.stringify(v));
  return {
    data,
    async get(key) {
      if (key === null) return copy(data);
      return key in data ? { [key]: copy(data[key]) } : {};
    },
    async set(items) {
      Object.assign(data, copy(items));
    },
    async remove(keys) {
      for (const key of [keys].flat()) delete data[key];
    },
    async clear() {
      for (const key of Object.keys(data)) delete data[key];
    },
  };
}

const PAGE = "https://example.test/watch?v=1";
const KEY = `cues:1:120:${PAGE}`;
const film = video(1, true, { page: PAGE, durationMs: 120400 });
const kept = { startMs: 1000, endMs: 2000, text: "hello", translation: "你好" };

// One session that recognised `kept` in 0..60 s, then ended.
async function recognised(store = memory(), extra = {}) {
  const s = setup({ 1: [{ ...film, ...extra }] }, store);
  s.config.cues = true;
  await s.sessions.follow(1);
  s.sessions.fromHost({ type: "cues", session: "s1", from: 0, to: 30000, cues: [kept] });
  s.sessions.fromHost({ type: "status", session: "s1", phase: "idle", processed: [[0, 60000]], language: "en" });
  return s;
}

// Lets the storage writes finish, then starts over in a new worker.
async function again(store, settings = {}, cues = true) {
  await settle();
  const s = setup({ 1: [film] }, store);
  s.config.cues = cues;
  s.config.settings = { ...s.config.settings, ...settings };
  await s.sessions.follow(1);
  return s;
}

test("kept subtitles: saved when the session ends, given back before any media", async () => {
  const store = memory();
  const first = await recognised(store);
  assert.deepEqual(store.data, {});
  first.sessions.hostGone();
  await settle();
  assert.deepEqual(store.data[KEY].processed, [[0, 60000]]);
  const second = await again(store);
  assert.deepEqual(second.sent.map((m) => m.type), ["start", "cues"]);
  assert.deepEqual(second.sent[1], { type: "cues", session: "s1", from: 0, to: 60000, language: "en", cues: [kept] });
  assert.deepEqual(second.ports[0].got, [{ type: "start", tracks: true }]);
});

test("kept subtitles: a new target drops translations, a new video language drops all", async () => {
  const store = memory();
  (await recognised(store)).sessions.hostGone();
  const other = await again(store, { target: "ja" });
  assert.deepEqual(other.sent[1].cues, [{ startMs: 1000, endMs: 2000, text: "hello" }]);
  const spoken = await again(store, { source: "fr" });
  assert.deepEqual(spoken.sent.map((m) => m.type), ["start"]);
  await settle();
  assert.deepEqual(store.data, {});
});

test("kept subtitles: nothing goes to a host without the feature, nothing of a live stream is kept", async () => {
  const store = memory();
  (await recognised(store)).sessions.hostGone();
  const old = await again(store, {}, false);
  assert.deepEqual(old.sent.map((m) => m.type), ["start"]);
  assert.deepEqual(old.ports[0].got, [{ type: "start" }]);
  const live = memory();
  (await recognised(live, { durationMs: undefined })).sessions.hostGone();
  await settle();
  assert.deepEqual(live.data, {});
});

test("kept subtitles: 50 videos, the oldest goes; a closed tab and the master switch clear them", async () => {
  const store = memory();
  for (let i = 0; i < 50; i++) store.data[`cues:2:9:https://old.test/${i}`] = { at: -100 + i };
  const s = await recognised(store);
  s.sessions.hostGone();
  await settle();
  assert.equal(Object.keys(store.data).length, 50);
  assert.equal("cues:2:9:https://old.test/0" in store.data, false);
  s.sessions.close(2);
  await settle();
  assert.deepEqual(Object.keys(store.data), [KEY]);
  s.sessions.off();
  await settle();
  assert.deepEqual(store.data, {});
});

test("kept subtitles: a full store is emptied once", async () => {
  const store = memory();
  store.data.other = 1;
  const set = store.set;
  let failures = 1;
  store.set = async (items) => {
    if (failures-- > 0) throw new Error("QUOTA_BYTES");
    return set(items);
  };
  (await recognised(store)).sessions.hostGone();
  await settle();
  assert.deepEqual(Object.keys(store.data), [KEY]);
});

test("a track session: cues go to the host, are not kept, and the popup is told", async () => {
  const store = memory();
  const s = setup({ 1: [{ ...film, problem: "unsupported", track: true }] }, store);
  s.config.cues = true;
  await s.sessions.follow(1);
  const port = s.ports[0];
  const line = { startMs: 0, endMs: 1000, text: "a" };
  s.sessions.fromContent(port, { type: "tracks", to: -1, language: "en", cues: [line] });
  s.sessions.fromContent(port, { type: "tracks", to: 5000, language: "../x", cues: [line] });
  assert.deepEqual(s.sent.slice(1), [{ type: "cues", session: "s1", from: 0, to: 5000, cues: [line] }]);
  assert.equal(s.sessions.state().active.source, "track");
  s.sessions.fromHost({ type: "status", session: "s1", phase: "idle", processed: [[0, 5000]] });
  s.sessions.off();
  await settle();
  assert.deepEqual(store.data, {});
});

test("changing the preference for site subtitles starts the session over", async () => {
  const s = setup({ 1: [video(1, true)] });
  await s.sessions.follow(1);
  s.config.settings = { ...s.config.settings, platform: false };
  s.sessions.sync();
  await settle();
  assert.deepEqual(types(s.sent), [["start", "s1"], ["stop", "s1"], ["start", "s2"]]);
});

test("a long list of cues is split into adjoining ranges", () => {
  const cues = Array.from({ length: 20002 }, (_, i) => ({ startMs: Math.floor(i / 2), endMs: 99999, text: "x" }));
  const got = pieces(0, 100000, cues);
  assert.deepEqual(got.map((p) => [p.from, p.to, p.cues.length]), [[0, 10000, 20000], [10000, 100000, 2]]);
});
