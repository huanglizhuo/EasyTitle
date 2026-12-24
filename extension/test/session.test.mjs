import { test } from "node:test";
import assert from "node:assert/strict";
import { createSessions } from "../session.js";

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
  });
  return { sessions, sent, ports };
}

const video = (area, playing, extra = {}) => ({ area, playing, ...extra });

test("enable picks one frame and starts a session", async () => {
  const { sessions, sent, ports } = setup({ 1: [video(500, false), video(100, true)] });
  await sessions.enable(1);
  assert.deepEqual(sent, [{ type: "start", session: "s1", source: "auto", durationMs: undefined }]);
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
