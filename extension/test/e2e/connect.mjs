// Usage: node extension/test/e2e/connect.mjs [path/to/easytitle-host]
import path from "node:path";
import assert from "node:assert/strict";
import { ID, tmp, browsers, hostPids, until, alive, trackHosts, launch, cleanup } from "./helpers.mjs";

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
  await cleanup();
}
process.exit(failed ? 1 : 0);
