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
        hint: `EasyTitle ${status.hostVersion ?? ""} 已就绪。声音和字幕只在本机处理。`,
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
  reload: "刷新页面后可生成字幕（该页面在安装扩展前已打开，或浏览器不允许扩展访问）",
  waiting: "正在等待声音…",
  listening: "正在识别…",
  idle: "字幕已准备好",
  drm: "该视频受版权保护，无法生成字幕",
  unsupported: "当前视频暂不支持生成字幕",
  model: "需要下载模型：请打开 EasyTitle 准备模型，再开启字幕",
  engine: "字幕已中断，请重新开启",
  host: "字幕已中断，请重新开启",
  moved: "已在另一个标签页开启字幕",
};

const clock = (ms) => `${String(Math.floor(ms / 60000)).padStart(2, "0")}:${String(Math.floor(ms / 1000) % 60).padStart(2, "0")}`;

export function subtitleView({ active, notes } = {}, tabId) {
  const on = active?.tabId === tabId;
  const phase = on ? active.phase : notes?.[tabId];
  let text = SUBTITLES[phase] ?? "";
  const end = on && active.processed?.at(-1)?.[1];
  if (end && (phase === "listening" || phase === "idle")) text += ` · 已准备到 ${clock(end)}`;
  return { on, button: on ? "关闭字幕" : "开启字幕", text };
}
