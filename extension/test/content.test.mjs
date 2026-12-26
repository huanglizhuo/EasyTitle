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

test("video choice: audible, then playing, then the larger visible area", () => {
  const list = [
    { id: 1, area: 900, playing: false },
    { id: 2, area: 100, playing: true },
    { id: 3, area: 400, playing: true },
    { id: 4, area: 0, playing: true },
  ];
  assert.equal(EasyPick.video(list).id, 3);
  assert.equal(EasyPick.video([list[0]]).id, 1);
  assert.equal(EasyPick.video([list[3]]), null);
  assert.equal(EasyPick.video(list.map((v) => ({ ...v, loud: v.id === 2 }))).id, 2);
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
    const { on, button, text } = subtitleView(state, tab, true);
    return { on, button, text };
  };
  assert.deepEqual(show({ active }, 1), { on: true, button: "关闭字幕", text: "语音识别 · 已准备到 03:25" });
  assert.deepEqual(show({ active }, 2), { on: false, button: "关闭字幕", text: "字幕正在另一个标签页继续；播放此页视频后会自动切换过来" });
  assert.equal(show({ active: { ...active, preparedMs: null } }, 1).text, "语音识别 · 正在识别…");
  assert.equal(subtitleView({ active: { ...active, behind: true } }, 1, true).behind, true);
});

test("subtitle track: the video's language, else showing, default, first; the target language last", () => {
  const t = (language, extra = {}) => ({ track: { kind: "subtitles", mode: "disabled", language, ...extra }, default: false });
  const zh = t("zh-CN", { mode: "showing" });
  const fr = t("fr");
  const de = { ...t("de"), default: true };
  const en = t("en-US", { kind: "captions" });
  const chapters = t("en", { kind: "chapters", mode: "showing" });
  const pick = (list, source = "auto") => EasyPick.track(list, source, "zh");
  assert.equal(pick([chapters, zh, fr, de, en]), de.track);
  assert.equal(pick([zh, fr, en]), fr.track);
  assert.equal(pick([zh, fr, t("es", { mode: "showing" })]).language, "es");
  assert.equal(pick([zh, de, en], "en"), en.track);
  assert.equal(pick([zh, fr], "ja"), null);
  assert.equal(pick([chapters, zh]), zh.track);
  assert.equal(pick([chapters]), null);
});

test("subtitle track: cues are read as bounded plain text, exact repeats dropped", () => {
  const cue = (startTime, endTime, text) => ({ startTime, endTime, text });
  const rich = { startTime: 3, endTime: 4, getCueAsHTML: () => ({ textContent: " bold " }) };
  const got = EasyPick.lines([
    rich, cue(1, 2, "a"), cue(1, 2, "a"), cue(2, 2, "empty range"), cue(NaN, 2, "x"), cue(-1, 2, "x"), cue(5, 6, "  "),
    cue(7, 8, "y".repeat(2001)), cue(9, 10, "half \ud800"),
  ]);
  assert.deepEqual(got.map((c) => [c.startMs, c.endMs, c.text.length > 100 ? c.text.length : c.text]), [
    [1000, 2000, "a"], [3000, 4000, "bold"], [7000, 8000, 2000], [9000, 10000, "half \ufffd"],
  ]);
});

test("the status line says where the subtitles come from", () => {
  const active = { tabId: 1, phase: "idle", preparedMs: 205000, behind: false, source: "track" };
  assert.equal(subtitleView({ active }, 1, true).text, "网站字幕 · 已准备到 03:25");
});
