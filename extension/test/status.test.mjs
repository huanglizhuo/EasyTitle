import { test } from "node:test";
import assert from "node:assert/strict";
import { fromMessage, fromDisconnect, view, subtitleView } from "../status.js";

const connecting = { state: "connecting" };
const connected = fromMessage(connecting, { type: "hello", protocol: 1, hostVersion: "0.1.0" });

test("hello connects", () => {
  assert.deepEqual(connected, { state: "connected", hostVersion: "0.1.0" });
  assert.equal(view(connected).title, "已连接");
});

test("lastError text selects the missing reason", () => {
  const cases = {
    "Specified native messaging host not found.": "notFound",
    "Access to the specified native messaging host is forbidden.": "forbidden",
    "Failed to start native messaging host.": "failed",
  };
  for (const [error, reason] of Object.entries(cases)) {
    const status = fromDisconnect(connecting, error);
    assert.deepEqual(status, { state: "missing", reason });
    assert.match(view(status).title, /^未安装/);
  }
});

test("version mismatch names the older side", () => {
  const error = { type: "error", code: "VERSION", retryable: false, hostVersion: "9" };
  assert.equal(fromMessage(connecting, { ...error, protocol: 2 }).older, "extension");
  assert.equal(fromMessage(connecting, { ...error, protocol: 0 }).older, "app");
  assert.equal(fromMessage(connecting, { type: "hello", protocol: 2 }).state, "version");
  assert.match(view(fromMessage(connecting, { ...error, protocol: 2 })).title, /扩展版本过旧/);
  assert.match(view(fromMessage(connecting, { ...error, protocol: 0 })).title, /App 版本过旧/);
});

test("busy and version survive the host exiting", () => {
  const busy = fromMessage(connecting, { type: "error", code: "BUSY", retryable: true });
  assert.equal(view(busy).title, "被占用");
  assert.equal(fromDisconnect(busy, "Native host has exited."), busy);
  const old = fromMessage(connecting, { type: "error", code: "VERSION", protocol: 2 });
  assert.equal(fromDisconnect(old, "Native host has exited."), old);
});

test("idle exit after hello is not presented as a failure", () => {
  const idle = fromDisconnect(connected, "Native host has exited.");
  assert.deepEqual(idle, { state: "disconnected", idle: true });
  assert.equal(view(idle).title, "已断开连接");
  assert.equal(view(fromDisconnect(connecting, "Native host has exited.")).title, "未能连接 EasyTitle");
});

test("unrelated messages keep the status", () => {
  assert.equal(fromMessage(connected, { type: "models" }), connected);
});

test("the switch is off: only the button to turn it on", () => {
  const state = { active: { tabId: 1, phase: "idle" }, notes: { 1: "engine" } };
  const { on, button, text, action } = subtitleView(state, 1, false);
  assert.deepEqual([on, button, text, action], [false, "开启字幕", "", ""]);
});

test("why a tab has no subtitles, and what can be done about it", () => {
  const show = (state) => {
    const { on, button, text, action } = subtitleView(state, 1, true);
    assert.deepEqual([on, button], [false, "关闭字幕"]);
    return [text, action];
  };
  for (const [note, text, action] of [
    ["novideo", "请先播放视频", "重新检测"],
    ["reload", "刷新页面后可提前生成字幕", "刷新"],
    ["engine", "字幕已中断", "重新开启"],
    ["host", "字幕已中断", "重新开启"],
    ["drm", "该视频受版权保护，无法生成字幕", ""],
    ["unsupported", "当前视频暂不支持生成字幕", ""],
    ["model", "需要下载模型", ""],
    ["off", "已关闭此视频的字幕", "开启"],
    ["same", "视频语言与字幕语言相同，已停止", "仍然显示字幕"],
    ["site", "此网站不自动开启字幕", "立即开启"],
  ]) {
    assert.deepEqual(show({ active: { tabId: 2, phase: "idle" }, notes: { 1: note } }), [text, action]);
  }
  assert.deepEqual(show({ active: null, notes: {} }), ["播放视频后自动开启字幕（静音的视频除外）", "立即开启"]);
  assert.deepEqual(show(undefined), ["播放视频后自动开启字幕（静音的视频除外）", "立即开启"]);
  assert.deepEqual(show({ active: { tabId: 2, phase: "searching" } }), ["字幕正在另一个标签页继续；播放此页视频后会自动切换过来", "立即开启"]);
  assert.equal(subtitleView({ active: { tabId: 1, phase: "searching" } }, 1, true).text, "正在查找视频…");
});
