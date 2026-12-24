import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";

const HOOK = fs.readFileSync(new URL("../hook.js", import.meta.url), "utf8");

const box = (type, payload = 8) => {
  const out = Buffer.alloc(8 + payload, type.charCodeAt(0));
  out.writeUInt32BE(out.length, 0);
  out.write(type, 4);
  return out;
};
const fragment = (payload = 32) => Buffer.concat([box("moof"), box("mdat", payload)]);
const INIT = Buffer.concat([box("ftyp"), box("moov", 64)]);

// Runs the real hook.js against minimal stand-ins for the MSE classes.
function page() {
  const posted = [];
  let onMessage;
  class MediaSource {
    sourceBuffers = [];
    listeners = {};
    addSourceBuffer() {
      const buffer = new SourceBuffer();
      this.sourceBuffers.push(buffer);
      return buffer;
    }
    addEventListener(type, fn) {
      this.listeners[type] = fn;
    }
  }
  class SourceBuffer {
    mode = "segments";
    timestampOffset = 0;
    appended = [];
    appendBuffer(data) {
      if (this.full) throw new Error("QuotaExceededError");
      this.appended.push(data);
    }
    abort() {}
    changeType() {}
  }
  let onEncrypted;
  class HTMLMediaElement {
    setMediaKeys() {}
  }
  const document = { addEventListener: (type, fn) => (onEncrypted = fn) };
  let n = 0;
  const URL = { createObjectURL: () => "blob:" + ++n };
  const window = {
    postMessage: (msg) => posted.push(msg),
    addEventListener: (type, fn) => (onMessage = fn),
  };
  const context = vm.createContext({ window, MediaSource, SourceBuffer, URL, ArrayBuffer, Uint8Array, WeakRef, HTMLMediaElement, document });
  vm.runInContext(HOOK, context);
  const source = new MediaSource();
  const url = URL.createObjectURL(source);
  const video = new HTMLMediaElement();
  return {
    video,
    encrypted: () => onEncrypted({ target: video }),
    context,
    source,
    url,
    posted,
    say: (cmd) => onMessage({ source: window, data: { easytitle: "content", cmd, url } }),
    // Bytes of each stream as the host would receive them.
    streams() {
      const out = new Map();
      for (const m of posted.filter((m) => m.type === "media")) {
        const s = out.get(m.stream) ?? out.set(m.stream, { init: [], media: [], offsetMs: m.offsetMs, seqs: [] }).get(m.stream);
        s.seqs.push(m.seq);
        (m.init ? s.init : s.media).push(Buffer.from(m.data));
      }
      for (const s of out.values()) {
        assert.deepEqual(s.seqs, s.seqs.map((_, i) => i), "seq counts from 0");
        s.init = Buffer.concat(s.init);
        s.media = Buffer.concat(s.media);
      }
      return [...out.values()];
    },
  };
}

const AUDIO = 'audio/mp4; codecs="mp4a.40.2"';

test("init split over several appends, then media", () => {
  const p = page();
  const buffer = p.source.addSourceBuffer(AUDIO);
  buffer.appendBuffer(INIT.subarray(0, 3));
  buffer.appendBuffer(INIT.subarray(3, 30));
  buffer.appendBuffer(INIT.subarray(30));
  const media = fragment();
  buffer.appendBuffer(media.subarray(0, 5));
  buffer.appendBuffer(media.subarray(5));
  assert.equal(p.posted.length, 0, "nothing leaves before content asks");
  p.say("capture");
  const [s] = p.streams();
  assert.deepEqual(s.init, INIT);
  assert.deepEqual(s.media, media);
});

test("init and media in one append, and live appends continue the stream", () => {
  const p = page();
  const buffer = p.source.addSourceBuffer(AUDIO);
  p.say("capture");
  const [a, b] = [fragment(), fragment()];
  buffer.appendBuffer(Buffer.concat([INIT, a]));
  buffer.appendBuffer(INIT); // a repeated init stays in the same stream
  buffer.appendBuffer(b);
  const [s, ...rest] = p.streams();
  assert.equal(rest.length, 0);
  assert.deepEqual(s.init, INIT);
  assert.deepEqual(s.media, Buffer.concat([a, b]));
});

test("abort mid-fragment and offset change open new streams at a boundary", () => {
  const p = page();
  const buffer = p.source.addSourceBuffer(AUDIO);
  const [a, b, c] = [fragment(), fragment(), fragment()];
  buffer.appendBuffer(Buffer.concat([INIT, a, b.subarray(0, 20)]));
  buffer.abort();
  buffer.appendBuffer(c);
  buffer.timestampOffset = -10;
  buffer.appendBuffer(a);
  p.say("capture");
  const streams = p.streams();
  assert.deepEqual(streams.map((s) => s.offsetMs), [0, 0, -10000]);
  assert.deepEqual(streams[0].media, Buffer.concat([a, b.subarray(0, 16)])); // a half box header is never sent
  assert.deepEqual(streams[1].media, c);
  assert.deepEqual(streams[2].media, a);
  for (const s of streams) assert.deepEqual(s.init, INIT);
});

test("changeType and a changed init open new streams", () => {
  const p = page();
  const buffer = p.source.addSourceBuffer(AUDIO);
  const other = Buffer.concat([box("ftyp"), box("moov", 70)]);
  p.say("capture");
  buffer.appendBuffer(Buffer.concat([INIT, fragment()]));
  buffer.appendBuffer(Buffer.concat([other, fragment()]));
  buffer.changeType(AUDIO);
  buffer.appendBuffer(Buffer.concat([INIT, fragment()]));
  assert.deepEqual(p.streams().map((s) => s.init.length), [INIT.length, other.length, INIT.length]);
});

test("eviction keeps the init and at most 16 MiB, restarting at a boundary", () => {
  const p = page();
  const buffer = p.source.addSourceBuffer(AUDIO);
  buffer.appendBuffer(INIT);
  const frags = Array.from({ length: 40 }, () => fragment(1 << 20));
  // Appends that do not line up with fragments, so eviction cuts some in half.
  const all = Buffer.concat(frags);
  for (let at = 0; at < all.length; at += 700_000) buffer.appendBuffer(all.subarray(at, at + 700_000));
  p.say("capture");
  const [s] = p.streams();
  assert.deepEqual(s.init, INIT);
  assert.ok(s.media.length <= 16 << 20 && s.media.length > 13 << 20, String(s.media.length));
  assert.equal(s.media.toString("latin1", 4, 8), "moof");
  assert.deepEqual(s.media, all.subarray(all.length - s.media.length));
  assert.ok(p.posted.every((m) => !m.data || m.data.byteLength <= 1 << 20));
});

test("a resend replays everything under new stream numbers", () => {
  const p = page();
  p.source.addSourceBuffer(AUDIO).appendBuffer(Buffer.concat([INIT, fragment()]));
  p.say("capture");
  p.say("capture");
  const numbers = [...new Set(p.posted.filter((m) => m.stream).map((m) => m.stream))];
  assert.equal(numbers.length, 2);
  assert.ok(numbers[1] > numbers[0]);
});

test("webm: header up to the first cluster, unknown sizes", () => {
  const p = page();
  const buffer = p.source.addSourceBuffer('audio/webm; codecs="opus"');
  const el = (id, payload) => Buffer.concat([Buffer.from(id, "hex"), Buffer.from([0x80 | payload.length]), payload]);
  const unknown = (id) => Buffer.from(id + "01ffffffffffffff", "hex");
  const init = Buffer.concat([el("1a45dfa3", Buffer.alloc(10, 1)), unknown("18538067"), el("1654ae6b", Buffer.alloc(20, 2))]);
  const cluster = Buffer.concat([unknown("1f43b675"), el("e7", Buffer.from([0])), el("a3", Buffer.alloc(30, 3))]);
  const all = Buffer.concat([init, cluster, cluster]);
  for (let at = 0; at < all.length; at += 7) buffer.appendBuffer(all.subarray(at, at + 7));
  p.say("capture");
  const [s] = p.streams();
  assert.deepEqual(s.init, init);
  assert.deepEqual(s.media, Buffer.concat([cluster, cluster]));
});

test("audio-only buffers win over muxed; video-only is ignored", () => {
  const p = page();
  const video = p.source.addSourceBuffer('video/mp4; codecs="avc1.42e01e"');
  const muxed = p.source.addSourceBuffer('video/mp4; codecs="avc1.42e01e,mp4a.40.2"');
  video.appendBuffer(Buffer.concat([INIT, fragment(1)]));
  muxed.appendBuffer(Buffer.concat([INIT, fragment(2)]));
  p.say("capture");
  assert.equal(p.streams()[0].media.length, fragment(2).length);
  p.say("stop");
  p.posted.length = 0;
  p.source.addSourceBuffer(AUDIO).appendBuffer(Buffer.concat([INIT, fragment(3)]));
  p.say("capture");
  assert.deepEqual(p.streams().map((s) => s.media.length), [fragment(3).length]);
});

test("player calls are untouched; rejected appends are not recorded", () => {
  const p = page();
  const buffer = p.source.addSourceBuffer(AUDIO);
  const data = Buffer.concat([INIT, fragment()]);
  buffer.full = true;
  assert.throws(() => buffer.appendBuffer(data), /QuotaExceededError/);
  buffer.full = false;
  buffer.appendBuffer(data);
  assert.equal(buffer.appended[0], data, "same argument reaches the original");
  buffer.appendBuffer("garbage"); // a type the copy cannot handle still reaches the player
  assert.equal(buffer.appended.length, 2);
  p.say("capture");
  assert.equal(p.streams()[0].media.length, fragment().length);
});

test("sequence mode and unknown sources are reported; sourceclose drops data", () => {
  const p = page();
  const buffer = p.source.addSourceBuffer(AUDIO);
  buffer.appendBuffer(Buffer.concat([INIT, fragment()]));
  p.source.listeners.sourceclose();
  p.say("capture");
  assert.deepEqual(p.streams(), []);
  const q = page();
  const seq = q.source.addSourceBuffer(AUDIO);
  seq.mode = "sequence";
  seq.appendBuffer(INIT);
  q.say("capture");
  assert.equal(q.posted.at(-1).state, "unsupported");
});

test("broken internals are reported and never reach the player", () => {
  const p = page();
  vm.runInContext('WeakMap.prototype.get = () => { throw new Error("broken"); }', p.context);
  const buffer = p.source.addSourceBuffer(AUDIO);
  buffer.appendBuffer(INIT);
  assert.equal(buffer.appended.length, 1);
  p.say("capture");
  assert.equal(p.posted.at(-1).state, "unsupported");
});

test("DRM: nothing kept or sent once keys or `encrypted` are seen", () => {
  for (const [name, protect] of [
    ["setMediaKeys before src", (p) => { p.video.setMediaKeys({}); p.video.src = p.url; }],
    ["setMediaKeys after src", (p) => { p.video.src = p.url; p.video.setMediaKeys({}); }],
    ["encrypted after the init", (p) => { p.video.src = p.url; p.encrypted(); }],
  ]) {
    const p = page();
    const buffer = p.source.addSourceBuffer(AUDIO);
    buffer.appendBuffer(INIT);
    protect(p);
    buffer.appendBuffer(fragment());
    p.say("capture");
    assert.deepEqual(p.streams(), [], name);
    assert.equal(p.posted.at(-1).state, "drm", name);
    assert.equal(buffer.appended.length, 2, name);
  }
});
