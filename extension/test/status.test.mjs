import { test } from "node:test";
import assert from "node:assert/strict";
import { fromMessage, fromDisconnect, view } from "../status.js";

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
