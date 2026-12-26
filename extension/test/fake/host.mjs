// Test-only stand-in for easytitle-host: the phase 3 protocol, no engines.
// Everything is steered through files in $TR_DATA_DIR:
//   fake.json   {have?: ["2b","mt"], fail?: code, downloadMs?: n, hello?: "busy"|"version"}
// `cues` are sent straight back, as the host does with ones it was given.
//   push.jsonl  messages sent to the extension as they are appended; "$session" is filled in
//   log.jsonl   what the extension sent (media payloads left out)
import fs from "node:fs";
import path from "node:path";

const dir = process.env.TR_DATA_DIR;
const file = (name) => path.join(dir, name);
fs.mkdirSync(dir, { recursive: true });
const control = () => (fs.existsSync(file("fake.json")) ? JSON.parse(fs.readFileSync(file("fake.json"), "utf8")) : {});

const BYTES = { "2b": 2_313_732_064, nano: 504_498_240, mt: 1_908_528_448 };
const NAMES = { "2b": "Cohere 2B", nano: "Cohere nano", mt: "翻译模型" };
let have;
let download = null; // {timer, ids, done, total}
let session = null;

function send(msg) {
  const body = Buffer.from(JSON.stringify(msg));
  const head = Buffer.alloc(4);
  head.writeUInt32LE(body.length);
  process.stdout.write(Buffer.concat([head, body]));
}

const needed = ({ asr, mode }) => (mode === "original" ? [asr] : [asr, "mt"]);
const items = (ids) => ids.map((id) => ({ id, name: NAMES[id], bytes: BYTES[id], ready: have.has(id) }));

function report(ids, extra) {
  const state = ids.every((id) => have.has(id)) ? "ready" : "missing";
  send({ type: "models", state, items: items(ids), ...extra });
}

function stopDownload() {
  clearInterval(download?.timer);
  download = null;
}

function models({ action, asr, mode }) {
  const ids = needed({ asr, mode });
  have ??= new Set(control().have ?? ["2b", "mt"]);
  if (action === "cancel") {
    const running = download?.ids ?? ids;
    stopDownload();
    return report(running, { state: "failed", code: "CANCELLED" });
  }
  const progress = () => report(download.ids, { state: "downloading", doneBytes: download.done, totalBytes: download.total });
  if (action === "download" && !download) {
    const { fail, downloadMs = 3000 } = control();
    if (fail) return report(ids, { state: "failed", code: fail, ...(fail === "DISK_FULL" && { needBytes: 4_222_260_512, freeBytes: 1_200_000_000 }) });
    const total = ids.reduce((sum, id) => sum + (have.has(id) ? 0 : BYTES[id]), 0);
    const step = Math.ceil(total / Math.max(1, downloadMs / 500));
    download = { ids, done: 0, total };
    download.timer = setInterval(() => {
      download.done = Math.min(total, download.done + step);
      if (download.done < total) return progress();
      const finished = download.ids;
      finished.forEach((id) => have.add(id));
      stopDownload();
      report(finished);
    }, 500);
  }
  if (download) progress();
  else report(ids);
}

function receive(msg) {
  const { data, ...logged } = msg;
  fs.appendFileSync(file("log.jsonl"), JSON.stringify(logged) + "\n");
  if (msg.type === "hello") {
    const { hello } = control();
    if (hello === "busy") return send({ type: "error", code: "BUSY", retryable: true });
    send({ type: "hello", protocol: hello === "version" ? 2 : 1, hostVersion: "0.0.0-fake", features: ["cues"] });
  } else if (msg.type === "models") {
    models(msg);
  } else if (msg.type === "start") {
    have ??= new Set(control().have ?? ["2b", "mt"]);
    session = msg.session;
    if (needed(msg).every((id) => have.has(id))) send({ type: "status", session, phase: "waiting", processed: [], preparedMs: null });
    else send({ type: "error", code: "MODEL_MISSING", session, retryable: false, detail: "model missing" });
  } else if (msg.type === "cues") {
    const { from, to, cues } = msg;
    send({ type: "cues", session: msg.session, from, to, cues });
    send({ type: "status", session: msg.session, phase: "idle", processed: [[from, to]], preparedMs: to, behind: false });
  } else if (msg.type === "stop") {
    session = null;
  }
}

let input = Buffer.alloc(0);
process.stdin.on("data", (chunk) => {
  input = Buffer.concat([input, chunk]);
  while (input.length >= 4 && input.length >= 4 + input.readUInt32LE(0)) {
    const end = 4 + input.readUInt32LE(0);
    receive(JSON.parse(input.subarray(4, end)));
    input = input.subarray(end);
  }
});
process.stdin.on("end", () => process.exit(0));

let pushed = 0;
setInterval(() => {
  if (!fs.existsSync(file("push.jsonl"))) return;
  const lines = fs.readFileSync(file("push.jsonl"), "utf8").split("\n").slice(0, -1);
  for (; pushed < lines.length; pushed++) send(JSON.parse(lines[pushed].replaceAll("$session", session)));
}, 50);
