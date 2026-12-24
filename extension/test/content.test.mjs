import { test } from "node:test";
import assert from "node:assert/strict";
import "../cues.js";
import "../pick.js";
import { subtitleView } from "../status.js";

const cue = (startMs, endMs, text) => ({ startMs, endMs, text });

test("cues: a range is replaced as a whole and lookup is by time", () => {
  const cues = EasyCues();
  cues.replace(0, 10000, [cue(5000, 7000, "b"), cue(1000, 3000, "a")]);
  cues.replace(10000, 20000, [cue(12000, 14000, "c")]);
  const at = (ms) => cues.active(ms).map((c) => c.text);
  assert.deepEqual(at(999), []);
  assert.deepEqual(at(1000), ["a"]);
  assert.deepEqual(at(3000), []);
  cues.replace(0, 10000, [cue(1200, 3000, "A")]);
  assert.deepEqual(cues.all.map((c) => c.text), ["A", "c"]);
  assert.deepEqual(at(13999), ["c"]);
});

test("cues: a long cue stays visible behind later short ones", () => {
  const cues = EasyCues();
  cues.replace(0, 100000, [cue(0, 9000, "long"), cue(1000, 1500, "x"), cue(2000, 2500, "y")]);
  assert.deepEqual(cues.active(3000).map((c) => c.text), ["long"]);
});

test("video choice: playing first, then the larger visible area", () => {
  const list = [
    { id: 1, area: 900, playing: false },
    { id: 2, area: 100, playing: true },
    { id: 3, area: 400, playing: true },
    { id: 4, area: 0, playing: true },
  ];
  assert.equal(EasyPick.video(list).id, 3);
  assert.equal(EasyPick.video([list[0]]).id, 1);
  assert.equal(EasyPick.video([list[3]]), null);
});

test("forged hook messages are rejected", () => {
  const good = { easytitle: "hook", type: "media", stream: 1, seq: 0, offsetMs: -10000, init: true, data: new ArrayBuffer(4) };
  assert.ok(EasyPick.hookMessage(good));
  assert.equal(EasyPick.hookMessage({ ...good, extra: 1 }).extra, undefined);
  for (const bad of [
    { stream: 0 }, { stream: 1.5 }, { seq: -1 }, { offsetMs: NaN }, { offsetMs: "0" }, { init: 1 },
    { data: "AAAA" }, { data: new ArrayBuffer(0) }, { data: new ArrayBuffer((1 << 20) + 1) }, { type: "start" },
    { easytitle: "content" },
  ]) {
    assert.equal(EasyPick.hookMessage({ ...good, ...bad }), null, JSON.stringify(bad));
  }
  assert.equal(EasyPick.hookMessage({ easytitle: "hook", type: "state", state: "boom" }), null);
  assert.equal(EasyPick.hookMessage(null), null);
});

test("popup subtitle text", () => {
  const active = { tabId: 1, phase: "idle", preparedMs: 205000 };
  const show = (state, tab) => {
    const { on, button, text } = subtitleView(state, tab);
    return { on, button, text };
  };
  assert.deepEqual(show({ active }, 1), { on: true, button: "关闭字幕", text: "播放器缓冲 · 已准备到 03:25" });
  assert.deepEqual(show({ active, notes: { 2: "moved" } }, 2), { on: false, button: "开启字幕", text: "已在另一个标签页开启字幕" });
  assert.equal(show({ active: { ...active, preparedMs: null } }, 1).text, "播放器缓冲 · 正在识别…");
  for (const [phase, text, action] of [["novideo", "请先播放视频", "重新检测"], ["reload", "刷新页面后可提前生成字幕", "刷新"], ["drm", "该视频受版权保护，无法生成字幕", "知道了"]]) {
    const v = subtitleView({ active: { tabId: 1, phase } }, 1);
    assert.deepEqual([v.text, v.action], [text, action]);
  }
  assert.equal(subtitleView({ active: { ...active, behind: true } }, 1).behind, true);
});
