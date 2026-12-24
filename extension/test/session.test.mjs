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
  const config = { settings: EasySettings.valid(), ready: [] };
  const sessions = createSessions({
    send: (msg) => sent.push(msg),
    async probe(tabId) {
      for (const video of videos[tabId] ?? []) {
        const p = port(tabId);
        ports.push(p);
        sessions.candidate(p, video);
      }
      return videos[tabId] !== undefined;
    },
    wait: async () => {},
    uuid: () => "s" + ++ids,
    changed() {},
    settings: () => config.settings,
    ready: (asr, mode) => config.ready.includes(`${asr}/${mode}`),
  });
  return { sessions, sent, ports, config };
}

const video = (area, playing, extra = {}) => ({ area, playing, ...extra });

test("enable picks one frame and starts a session", async () => {
  const { sessions, sent, ports } = setup({ 1: [video(500, false), video(100, true)] });
  await sessions.enable(1);
  assert.deepEqual(sent, [{ type: "start", session: "s1", source: "auto", target: "zh", mode: "bilingual", asr: "2b", durationMs: undefined }]);
  assert.equal(ports[0].closed, true);
  assert.deepEqual(ports[1].got, [{ type: "start" }]);
  sessions.fromContent(ports[1], { type: "media", stream: 1, seq: 0, offsetMs: 0, init: true, data: "AA==", session: "forged" });
  sessions.fromContent(ports[0], { type: "playback" });
  assert.equal(sent.length, 2);
  assert.equal(sent[1].session, "s1");
});

test("host messages reach only the current session", async () => {
  const { sessions, ports } = setup({ 1: [video(1, true)] });
  await sessions.enable(1);
  sessions.fromHost({ type: "cues", session: "old", cues: [] });
  sessions.fromHost({ type: "cues", session: "s1", from: 0, to: 1, cues: [] });
  sessions.fromHost({ type: "status", session: "s1", phase: "idle", processed: [] });
  sessions.fromHost({ type: "resend", session: "s1", stream: 3 });
  assert.deepEqual(ports[0].got.map((m) => m.type), ["start", "cues", "replay"]);
  assert.equal(sessions.state().active.phase, "idle");
});

test("another tab takes over, and the first is told", async () => {
  const { sessions, sent, ports } = setup({ 1: [video(1, true)], 2: [video(1, true)] });
  await sessions.enable(1);
  await sessions.enable(2);
  assert.deepEqual(sent.map((m) => [m.type, m.session]), [["start", "s1"], ["stop", "s1"], ["start", "s2"]]);
  assert.equal(ports[0].got.at(-1).type, "end");
  assert.deepEqual(sessions.state().notes, { 1: "moved" });
  sessions.disable(2);
  assert.equal(sent.at(-1).type, "stop");
  assert.equal(sessions.state().active, null);
});

test("a gone video stops the session and the next probe starts a new one", async () => {
  const { sessions, sent, ports } = setup({ 1: [video(1, true)] });
  await sessions.enable(1);
  sessions.fromContent(ports[0], { type: "gone" });
  assert.equal(sessions.state().active.phase, "searching");
  await sessions.probe();
  assert.deepEqual(sent.map((m) => m.type), ["start", "stop", "start"]);
  sessions.contentGone(ports[1]);
  assert.equal(sent.at(-1).type, "stop");
});

test("DRM, no video and an unreachable page never start a session", async () => {
  const { sessions, sent } = setup({ 1: [video(1, true, { problem: "drm" })], 2: [] });
  for (const [tab, phase] of [[1, "drm"], [2, "novideo"], [3, "reload"]]) {
    await sessions.enable(tab);
    assert.equal(sessions.state().active.phase, phase);
  }
  assert.deepEqual(sent, []);
});

test("fatal host errors switch the tab off", async () => {
  const { sessions } = setup({ 1: [video(1, true)] });
  await sessions.enable(1);
  sessions.fromHost({ type: "error", code: "BAD_MESSAGE" });
  assert.ok(sessions.state().active);
  sessions.fromHost({ type: "error", code: "MODEL_MISSING", session: "s1" });
  assert.deepEqual(sessions.state(), { active: null, notes: { 1: "model" } });
});

test("settings changed mid-session send configure with only the changes, no new session", async () => {
  const { sessions, sent, ports, config } = setup({ 1: [video(1, true)] });
  const set = (changes) => {
    config.settings = EasySettings.valid({ ...config.settings, ...changes });
    sessions.sync();
  };
  await sessions.enable(1);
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
  await sessions.enable(1);
  config.settings = EasySettings.valid({ mode: "bilingual" });
  sessions.sync();
  assert.equal(sent.length, 1);
  config.ready = ["2b/bilingual"];
  sessions.sync();
  assert.deepEqual(sent.at(-1), { type: "configure", session: "s1", mode: "bilingual" });
});

test("status fields, same language and a failed translator", async () => {
  const { sessions, ports } = setup({ 1: [video(1, true)] });
  await sessions.enable(1);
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
