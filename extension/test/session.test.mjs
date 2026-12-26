import { test } from "node:test";
import assert from "node:assert/strict";
import { createSessions } from "../session.js";
import "../settings.js";

function setup(videos) {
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
  const config = { settings: EasySettings.valid(), ready: [], missing: false, host: true, time: 0, waits: 0, probes: 0 };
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
    now: () => config.time,
    uuid: () => "s" + ++ids,
    changed() {},
    settings: () => config.settings,
    ready: (asr, mode) => config.ready.includes(`${asr}/${mode}`),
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
  assert.deepEqual(ports[0].got.map((m) => m.type), ["start", "cues", "replay"]);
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
  assert.deepEqual(ports[0].got.at(-1), { type: "end" });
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
  const { sessions, ports } = setup({ 1: [video(1, true)] });
  await sessions.follow(1);
  sessions.fromHost({ type: "status", session: "s1", phase: "listening", processed: [], language: "en", behind: true, preparedMs: 5000 });
  assert.deepEqual(sessions.state().active, { tabId: 1, phase: "listening", preparedMs: 5000, behind: true, noTranslate: false });
  assert.equal(ports[0].got.length, 1);
  sessions.fromHost({ type: "status", session: "s1", phase: "listening", processed: [], language: "zh", behind: false, preparedMs: null });
  assert.deepEqual(ports[0].got.at(-1), { type: "display", plain: true });
  sessions.fromHost({ type: "status", session: "s1", phase: "idle", processed: [], language: "en" });
  assert.deepEqual(ports[0].got.at(-1), { type: "display", plain: false });
  sessions.fromHost({ type: "error", code: "TRANSLATE_FAILED", session: "s1", retryable: true });
  assert.equal(sessions.state().active.noTranslate, true);
  assert.deepEqual(ports[0].got.at(-1), { type: "display", plain: true });
});
