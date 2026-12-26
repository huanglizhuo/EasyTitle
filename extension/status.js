export const PROTOCOL = 1;

export function fromMessage(status, msg) {
  if (msg?.type === "error" && msg.code === "BUSY") return { state: "busy" };
  const mismatch = msg?.type === "error" ? msg.code === "VERSION" : msg?.type === "hello" && msg.protocol !== PROTOCOL;
  if (mismatch) {
    return {
      state: "version",
      older: msg.protocol > PROTOCOL ? "extension" : "app",
      hostVersion: msg.hostVersion,
    };
  }
  if (msg?.type === "hello") return { state: "connected", hostVersion: msg.hostVersion };
  return status;
}

// Chrome reports why a native port closed only as English text in lastError.
export function fromDisconnect(status, error = "") {
  if (status.state === "busy" || status.state === "version") return status;
  if (/host not found/i.test(error)) return { state: "missing", reason: "notFound" };
  if (/forbidden/i.test(error)) return { state: "missing", reason: "forbidden" };
  if (/failed to start/i.test(error)) return { state: "missing", reason: "failed" };
  // The host exits on its own when idle, so a drop after hello is not a failure.
  return { state: "disconnected", idle: status.state === "connected" };
}

const ENABLE = "打开 EasyTitle → 高级设置 → 浏览器字幕 → 启用";

const MISSING = {
  notFound: [
    "未安装：未找到 EasyTitle",
    `请把 EasyTitle 移到「应用程序」并打开，然后${ENABLE}，再点「重试」。`,
  ],
  forbidden: [
    "未安装：EasyTitle 拒绝了本扩展的连接",
    `浏览器支持的设置与本扩展不匹配。请${ENABLE}（已启用时先停用再启用），并确认加载的是官方发布的扩展。`,
  ],
  failed: [
    "未安装：无法启动 EasyTitle 本机程序",
    `EasyTitle 可能已被移动或删除。请打开一次 EasyTitle，或${ENABLE}，再点「重试」。`,
  ],
};

export function view(status) {
  switch (status.state) {
    case "connecting":
      return { title: "正在连接 EasyTitle…", hint: "请稍候。若长时间停在这里，请在扩展管理页重新加载本扩展。" };
    case "connected":
      return {
        title: "已连接",
        hint: `EasyTitle ${status.hostVersion ?? ""} 已就绪。`,
      };
    case "missing": {
      const [title, hint] = MISSING[status.reason];
      return { title, hint, retry: true };
    }
    case "version":
      return status.older === "extension"
        ? {
            title: "版本不匹配：扩展版本过旧",
            hint: "请从 Releases 下载新版扩展，在扩展管理页重新加载。",
            retry: true,
            releases: true,
          }
        : {
            title: "版本不匹配：App 版本过旧",
            hint: "请从 Releases 下载新版 EasyTitle，替换「应用程序」里的旧版并打开一次，再点「重试」。",
            retry: true,
            releases: true,
          };
    case "busy":
      return {
        title: "被占用",
        hint: "EasyTitle 正在为另一个浏览器生成字幕。请在那个浏览器中停用本扩展或退出浏览器，再点「重试」。",
        retry: true,
      };
    default:
      return status.idle
        ? { title: "已断开连接", hint: "EasyTitle 空闲一段时间后会自动退出。需要时点「重试」即可重新连接。", retry: true }
        : { title: "未能连接 EasyTitle", hint: "本机程序启动后退出了。请打开一次 EasyTitle，再点「重试」。", retry: true };
  }
}

const SUBTITLES = {
  searching: "正在查找视频…",
  novideo: "请先播放视频",
  reload: "刷新页面后可提前生成字幕",
  waiting: "语音识别 · 正在等待声音…",
  listening: "语音识别 · 正在识别…",
  idle: "语音识别 · 正在识别…",
  drm: "该视频受版权保护，无法生成字幕",
  unsupported: "当前视频暂不支持生成字幕",
  model: "需要下载模型",
  engine: "字幕已中断",
  host: "字幕已中断",
  off: "已关闭此视频的字幕",
  tab: "无法直接读取这个视频的声音，可改用标签页声音",
  invoke: "请点击浏览器工具栏的 EasyTitle 图标打开本面板，再点「改用标签页声音」",
  same: "视频语言与字幕语言相同，已停止",
  site: "此网站不自动开启字幕",
};
const ACTIONS = {
  novideo: "重新检测", reload: "刷新", engine: "重新开启", host: "重新开启", off: "开启", same: "仍然显示字幕", site: "立即开启",
  tab: "改用标签页声音", invoke: "改用标签页声音",
};

const clock = (ms) => `${String(Math.floor(ms / 60000)).padStart(2, "0")}:${String(Math.floor(ms / 1000) % 60).padStart(2, "0")}`;

export function subtitleView({ active, notes } = {}, tabId, enabled) {
  if (!enabled) return { on: false, button: "开启字幕", text: "", action: "", behind: false, warning: "" };
  const on = active?.tabId === tabId;
  const phase = on ? active.phase : notes?.[tabId];
  let text = SUBTITLES[phase] ?? "";
  let action = on ? "" : (ACTIONS[phase] ?? "");
  if (on && (phase === "listening" || phase === "idle") && Number.isFinite(active.preparedMs)) {
    text = `语音识别 · 已准备到 ${clock(active.preparedMs)}`;
  }
  if (on && active.source === "track" && ["waiting", "listening", "idle"].includes(phase)) {
    text = Number.isFinite(active.preparedMs) ? `网站字幕 · 已准备到 ${clock(active.preparedMs)}` : "网站字幕 · 正在读取…";
  }
  if (on && active.live) text = `${text}${text && " · "}跟播模式，字幕会晚几秒`;
  if (!on && !phase) {
    text = active ? "字幕正在另一个标签页继续；播放此页视频后会自动切换过来" : "播放视频后自动开启字幕（静音的视频除外）";
    action = "立即开启";
  }
  return {
    on,
    button: "关闭字幕",
    text,
    action,
    behind: on && Boolean(active.behind),
    warning: on && active.noTranslate ? "翻译无法启动，只显示原文" : "",
  };
}

const gb = (bytes) => `${(bytes / 1e9).toFixed(2)} GB`;

// Whether a `models` reply answers for this choice: it lists exactly what asr + mode need.
export function modelsFor(models, { asr, mode }) {
  const ids = models?.items?.map((item) => item.id) ?? [];
  return ids.includes(asr) && ids.includes("mt") === (mode !== "original");
}

function failure({ code, needBytes, freeBytes }) {
  if (code === "OFFLINE") return "无法连接网络，请检查网络后重试。";
  if (code === "DISK_FULL") {
    const short = Number.isFinite(needBytes - freeBytes)
      ? `还缺 ${gb(Math.max(0, needBytes - freeBytes))}（需要 ${gb(needBytes)}，可用 ${gb(freeBytes)}）。`
      : "";
    return `磁盘空间不足。${short}请腾出空间后重试。`;
  }
  if (code === "CANCELLED") return "下载已取消。";
  if (code === "CHECKSUM") return "下载的文件校验未通过，请重新下载。";
  return "下载失败，请稍后重试。";
}

// The model box of the popup, or null when there is nothing to ask of the user.
export function modelView(models, settings) {
  if (!models?.items || models.state === "ready") return null;
  // A running download is shown whatever is selected now, so it can be watched and cancelled.
  if (models.state !== "downloading" && !modelsFor(models, settings)) return null;
  const items = models.items.map((i) => `${i.name} · ${gb(i.bytes)}${i.ready ? " · 已下载" : ""}`);
  const need = models.items.reduce((sum, i) => sum + (i.ready ? 0 : i.bytes), 0);
  if (models.state === "downloading") {
    const done = models.doneBytes ?? 0;
    const total = models.totalBytes || need;
    return { title: "正在下载模型", items, done, total, text: `${gb(done)} / ${gb(total)}`, button: "取消", action: "cancel" };
  }
  const failed = models.state === "failed";
  return {
    title: `需要下载模型（${gb(need)}）`,
    items,
    text: failed ? failure(models) : "",
    button: failed ? "重新下载" : "下载",
    action: "download",
  };
}
