// Shared by the e2e scripts: a throwaway Chrome driven over the CDP pipe, and our host processes.
import { spawn, execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";

export const ROOT = fileURLToPath(new URL("../../..", import.meta.url));
export const EXT = path.join(ROOT, "extension");
export const HOST = path.resolve(process.argv[2] || path.join(ROOT, "target/debug/easytitle-host"));
export const ID = "nogkcefmdnddloilemonfkijpblddhaf";
const CHROME = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";

if (!fs.existsSync(HOST)) {
  console.error(`host binary not found: ${HOST}`);
  process.exit(1);
}

export const tmp = (fs.mkdirSync(path.join(ROOT, ".local"), { recursive: true }), fs.mkdtempSync(path.join(ROOT, ".local/e2e-")));
export const browsers = [];
export const hostPids = new Set();
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export async function until(what, check, ms = 15000) {
  const end = Date.now() + ms;
  let last;
  while (Date.now() < end) {
    last = await check();
    if (last === true) return;
    await sleep(100);
  }
  throw new Error(`timed out: ${what}; last: ${JSON.stringify(last)}`);
}

export const alive = (pid) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
};

// Only processes descending from our own browsers count; other hosts on this machine are not ours.
export function trackHosts(root) {
  const rows = execFileSync("ps", ["-axww", "-o", "pid=,ppid=,command="], { encoding: "utf8" })
    .split("\n")
    .map((line) => line.match(/^\s*(\d+)\s+(\d+)\s+(.*)$/))
    .filter(Boolean)
    .map((m) => ({ pid: +m[1], ppid: +m[2], command: m[3] }));
  const tree = new Set([root]);
  for (let grew = true; grew; ) {
    grew = false;
    for (const row of rows) {
      if (tree.has(row.ppid) && !tree.has(row.pid)) {
        tree.add(row.pid);
        grew = true;
        if (row.command.includes(HOST) || row.command.includes("fake/host.mjs")) hostPids.add(row.pid);
      }
    }
  }
}

export async function launch(name, { dataDir, origin, host = HOST, flags = [], beforeLoad, headed = false, audible = false }) {
  const profile = path.join(tmp, name);
  fs.mkdirSync(path.join(profile, "NativeMessagingHosts"), { recursive: true });
  if (origin) {
    fs.writeFileSync(
      path.join(profile, "NativeMessagingHosts/com.easytitle.host.json"),
      JSON.stringify({
        name: "com.easytitle.host",
        description: "EasyTitle web subtitles",
        path: host,
        type: "stdio",
        allowed_origins: [origin],
      }),
    );
  }
  const child = spawn(
    CHROME,
    [
      ...(headed ? [] : ["--headless=new"]), `--user-data-dir=${profile}`, "--no-first-run", "--no-default-browser-check",
      "--use-mock-keychain",
      // --mute-audio also keeps tabs.audible false; a null output device is silent and does not.
      audible ? "--disable-audio-output" : "--mute-audio", "--remote-debugging-pipe", "--enable-unsafe-extension-debugging",
      ...flags, "about:blank",
    ],
    { stdio: ["ignore", "ignore", "ignore", "pipe", "pipe"], env: { ...process.env, TR_DATA_DIR: dataDir } },
  );
  const exited = new Promise((r) => child.once("exit", r));
  const wait = new Map();
  const listeners = new Set();
  let buffer = "";
  let next = 0;
  child.stdio[4].setEncoding("utf8");
  child.stdio[4].on("data", (data) => {
    buffer += data;
    let end;
    while ((end = buffer.indexOf("\0")) >= 0) {
      const msg = JSON.parse(buffer.slice(0, end));
      buffer = buffer.slice(end + 1);
      if (msg.id) wait.get(msg.id)?.(msg);
      else for (const listener of listeners) listener(msg);
    }
  });
  child.stdio[3].on("error", () => {});
  const send = (method, params = {}, sessionId) =>
    new Promise((resolve, reject) => {
      const id = ++next;
      const timer = setTimeout(() => reject(new Error(`CDP timeout: ${method}`)), 10000);
      wait.set(id, (msg) => {
        clearTimeout(timer);
        wait.delete(id);
        msg.error ? reject(new Error(`${method}: ${msg.error.message}`)) : resolve(msg.result);
      });
      child.stdio[3].write(JSON.stringify({ id, method, params, sessionId }) + "\0");
    });
  const browser = {
    child,
    send,
    listeners,
    async close() {
      if (child.exitCode !== null || child.signalCode !== null) return;
      trackHosts(child.pid);
      send("Browser.close").catch(() => {});
      const timer = setTimeout(() => child.kill("SIGKILL"), 5000);
      await exited;
      clearTimeout(timer);
    },
  };
  browsers.push(browser);

  await beforeLoad?.(browser);
  const { id } = await send("Extensions.loadUnpacked", { path: EXT });
  assert.equal(id, ID, "extension ID");
  const { targetId } = await send("Target.createTarget", { url: `chrome-extension://${ID}/popup.html` });
  const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
  const evaluate = async (expression) =>
    (await send("Runtime.evaluate", { expression, returnByValue: true }, sessionId)).result.value;
  browser.evaluate = evaluate;
  browser.session = sessionId; // for expressions that must be awaited
  browser.shows = (title) =>
    until(`${name} shows ${title}`, async () => {
      const text = await evaluate("document.getElementById('title')?.textContent");
      return text === title || text;
    });
  return browser;
}

export async function cleanup() {
  await Promise.all(browsers.map((b) => b.close().catch(() => b.child.kill("SIGKILL"))));
  for (const pid of hostPids) if (alive(pid)) process.kill(pid, "SIGKILL");
  fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
}

export async function attach(browser, targetId) {
  const { sessionId } = await browser.send("Target.attachToTarget", { targetId, flatten: true });
  const contexts = [];
  browser.listeners.add((msg) => {
    if (msg.sessionId === sessionId && msg.method === "Runtime.executionContextCreated") contexts.push(msg.params.context);
  });
  await browser.send("Runtime.enable", {}, sessionId);
  async function evaluate(expression, { isolated = false, gesture = false } = {}) {
    const context = isolated ? contexts.findLast((c) => c.auxData?.type === "isolated" && c.origin.includes(ID)) : null;
    if (isolated && !context) throw new Error("no content script context");
    const { result, exceptionDetails } = await browser.send(
      "Runtime.evaluate",
      { expression, returnByValue: true, awaitPromise: true, userGesture: gesture, contextId: context?.id },
      sessionId,
    );
    if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
    return result.value;
  }
  return { sessionId, evaluate };
}

export const targets = async (browser) => (await browser.send("Target.getTargets", { filter: [{}] })).targetInfos;

export async function findTarget(browser, type, match) {
  let found;
  await until(`${type} target`, async () => {
    found = (await targets(browser)).find((t) => t.type === type && match(t.url));
    return Boolean(found);
  });
  return found;
}
