// Usage: node extension/test/e2e/connect.mjs [path/to/easytitle-host]
import { spawn, execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";

const ROOT = fileURLToPath(new URL("../../..", import.meta.url));
const EXT = path.join(ROOT, "extension");
const HOST = path.resolve(process.argv[2] ?? path.join(ROOT, "target/debug/easytitle-host"));
const CHROME = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
const ID = "nogkcefmdnddloilemonfkijpblddhaf";

if (!fs.existsSync(HOST)) {
  console.error(`host binary not found: ${HOST}`);
  process.exit(1);
}

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "et-e2e-"));
const browsers = [];
const hostPids = new Set();
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function until(what, check, ms = 15000) {
  const end = Date.now() + ms;
  let last;
  while (Date.now() < end) {
    last = await check();
    if (last === true) return;
    await sleep(100);
  }
  throw new Error(`timed out: ${what}; last: ${JSON.stringify(last)}`);
}

const alive = (pid) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
};

// Only processes descending from our own browsers count; other hosts on this machine are not ours.
function trackHosts(root) {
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
        if (row.command.includes(HOST)) hostPids.add(row.pid);
      }
    }
  }
}

async function launch(name, { dataDir, origin }) {
  const profile = path.join(tmp, name);
  fs.mkdirSync(path.join(profile, "NativeMessagingHosts"), { recursive: true });
  if (origin) {
    fs.writeFileSync(
      path.join(profile, "NativeMessagingHosts/com.easytitle.host.json"),
      JSON.stringify({
        name: "com.easytitle.host",
        description: "EasyTitle web subtitles",
        path: HOST,
        type: "stdio",
        allowed_origins: [origin],
      }),
    );
  }
  const child = spawn(
    CHROME,
    [
      "--headless=new", `--user-data-dir=${profile}`, "--no-first-run", "--no-default-browser-check",
      "--use-mock-keychain", "--mute-audio", "--remote-debugging-pipe", "--enable-unsafe-extension-debugging",
      "about:blank",
    ],
    { stdio: ["ignore", "ignore", "ignore", "pipe", "pipe"], env: { ...process.env, TR_DATA_DIR: dataDir } },
  );
  const exited = new Promise((r) => child.once("exit", r));
  const wait = new Map();
  let buffer = "";
  let next = 0;
  child.stdio[4].setEncoding("utf8");
  child.stdio[4].on("data", (data) => {
    buffer += data;
    let end;
    while ((end = buffer.indexOf("\0")) >= 0) {
      const msg = JSON.parse(buffer.slice(0, end));
      buffer = buffer.slice(end + 1);
      wait.get(msg.id)?.(msg);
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

  const { id } = await send("Extensions.loadUnpacked", { path: EXT });
  assert.equal(id, ID, "extension ID");
  const { targetId } = await send("Target.createTarget", { url: `chrome-extension://${ID}/popup.html` });
  const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
  const evaluate = async (expression) =>
    (await send("Runtime.evaluate", { expression, returnByValue: true }, sessionId)).result.value;
  browser.evaluate = evaluate;
  browser.shows = (title) =>
    until(`${name} shows ${title}`, async () => {
      const text = await evaluate("document.getElementById('title')?.textContent");
      return text === title || text;
    });
  return browser;
}

const origin = `chrome-extension://${ID}/`;
const dir = (name) => path.join(tmp, "data-" + name);

const cases = {
  async "no manifest → 未安装"() {
    const b = await launch("none", { dataDir: dir("none") });
    await b.shows("未安装：未找到 EasyTitle");
  },
  async "wrong allowed_origins → not connected"() {
    const b = await launch("wrong", { dataDir: dir("wrong"), origin: `chrome-extension://${"a".repeat(32)}/` });
    await b.shows("未安装：EasyTitle 拒绝了本扩展的连接");
  },
  async "real host → 已连接, worker restart, second browser → 被占用, retry"() {
    const first = await launch("first", { dataDir: dir("shared"), origin });
    await first.shows("已连接");
    trackHosts(first.child.pid);
    assert.equal(hostPids.size, 1, "host process of the first browser");

    const [oldPid] = hostPids;
    const { targetInfos } = await first.send("Target.getTargets");
    const worker = targetInfos.find((t) => t.type === "service_worker" && t.url.includes(ID));
    await first.send("Target.closeTarget", { targetId: worker.targetId });
    await until("host of the stopped worker exits", () => !alive(oldPid));
    await first.shows("已连接");
    trackHosts(first.child.pid);
    assert.equal(hostPids.size, 2, "a new host after the worker restart");

    const second = await launch("second", { dataDir: dir("shared"), origin });
    await second.shows("被占用");

    await first.close();
    await until("first host exits", () => [...hostPids].every((pid) => !alive(pid)));
    await second.evaluate("document.getElementById('retry').click()");
    await second.shows("已连接");
    await second.close();
  },
};

let failed = false;
try {
  const names = Object.keys(cases);
  const results = await Promise.allSettled(names.map((name) => cases[name]()));
  results.forEach((r, i) => {
    failed ||= r.status === "rejected";
    console.log(r.status === "fulfilled" ? `ok   ${names[i]}` : `FAIL ${names[i]}: ${r.reason.message}`);
  });
  await Promise.all(browsers.map((b) => b.close()));
  await until("no host process remains", () => [...hostPids].every((pid) => !alive(pid)), 5000);
  console.log(`ok   no host process remains (${hostPids.size} tracked)`);
} catch (error) {
  failed = true;
  console.log(`FAIL ${error.message}`);
} finally {
  await Promise.all(browsers.map((b) => b.close().catch(() => b.child.kill("SIGKILL"))));
  for (const pid of hostPids) if (alive(pid)) process.kill(pid, "SIGKILL");
  fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
}
process.exit(failed ? 1 : 0);
