# EasyTitle 网页字幕 技术规格（Tech Spec）

- **版本**：v1.1
- **日期**：2026-12-25
- **配套文档**：[PRD](./product-spec-web-subtitles.md)、[分阶段实现计划](./implementation-plan-web-subtitles.md)
- **代码基线**：`main`（`tr-core`、`tr-desktop`；GPUI `=0.3.0`；CrispASR v0.8.60；FFmpeg 9.1；llama.cpp b13683）

文中标为「**待验证**」的内容还没有实测依据。阶段 0 的结论见[实验记录](./spike-web-subtitles.md)。

当前实现范围为阶段 0–3 且只支持 Chrome，见[实现计划 §1.4](./implementation-plan-web-subtitles.md)。文中的 Edge 内容留待以后。

---

## 1. 原则

1. **浏览器已经拿到的声音直接用**。不解析网站，不模拟登录，不重新下载播放器已有的内容。
2. **以视频时间为唯一时间基准**。每段声音、每条字幕都带绝对视频时间，因此暂停、倍速、拖动不影响已有结果。
3. **字幕显示在页面内完成**。本机程序只提供字幕数据，不决定此刻显示哪一句。
4. **不增加网络入口**。扩展与本机程序走 Native Messaging，不监听新端口。
5. **不破坏现有流程**。`Job`、`run`、`run_with_session` 和 `tr-sub` 的行为保持不变。
6. **尽量不加依赖**。扩展使用原生 JavaScript，不需要构建步骤；Rust 侧复用现有依赖与 `std::thread` + `mpsc` 模式。

## 2. 实测依据

测试机为 M5 Pro、48GB 内存。**以下数据不能代表 16GB 机型。**

### 2.1 识别与翻译

`crispasr --backend cohere_v2`，每段重新启动进程，模型文件已在系统缓存中：

| 音频长度 | nano Q8 | 2B Q8 |
|---|---:|---:|
| 5 秒 | 0.20–0.28s | 0.51s（首次 1.30s） |
| 15 秒 | 0.26–0.28s | 0.60–0.61s |
| 30 秒 | 0.37–0.38s | 0.76–0.78s |
| 内存峰值 | 0.74–0.86GB | 2.57–2.69GB |

- `llama-server` + Hy-MT3 Q8：热启动后单句 0.15–0.17s；物理占用 646MB，不含映射的 1.9GB 模型文件，后者由系统按需换入换出。冷启动约 1.2s。
- `-l auto` 能识别，但结果中的 `language` 仍是 `auto`，不会告诉我们检测到的语言。
- 一段音频通常只返回一个 segment，断句依靠词级时间戳与现有 `subtitle::parse_asr`。
- 模型作者的测试表明，对 Transcribe 2 预先做 VAD 会降低准确率。**不传 `--vad`，不剔除静音**，静音只用来选切点。

### 2.2 声音获取

| 测试 | 结果 |
|---|---|
| YouTube 点播，截取 `appendBuffer` | 开播 0.6 秒时已缓冲 0–20 秒；跳到 400 秒后，缓冲为 395–429 秒；截取的声音识别正确。广告也会被截到，播放器会多次重建缓冲对象 |
| hls.js 演示站 | 播放到 17.8 秒时已缓冲到 79.9 秒；`timestampOffset` 出现 -10，换算时必须计入 |
| 单个 FFmpeg 进程从管道读取分片 | 任意字节边界切分均可；分片 MP4 与 WebM 中途开始、向前跳、向后跳、重复初始化段都能得到正确的绝对时间，输出样本数与时间记录完全一致 |
| FFmpeg 直接读取直链 | `-ss` 定位、Referer 正常 |
| FFmpeg 通过 `-headers` 传 Cookie | 会把 Cookie 原样发给重定向后的其他主机。**因此不传 Cookie** |
| 严格 CSP + Trusted Types 页面 | `popover` + 封闭 Shadow DOM + `adoptedStyleSheets` 正常显示 |

阶段 0 补充（2026-12-25）：B站可以截取；Popover 能盖住容器全屏与 `<video>` 自身全屏。

批次四补充（2026-12-26，无头 Chrome）：

| 测试 | 结果 |
|---|---|
| `video.captureStream()` | 同源文件得到实时音轨；静音、调音量不影响取到的声音；换 `src` 会新增音轨，播完音轨结束；跨域无 CORS 的文件调用时抛 `SecurityError`，加密视频抛 `NotSupportedError`；Worker 中的 MSE 可用 |
| `chrome.tabCapture` | 只有真正触发过扩展（工具栏图标等）才给流；页面内按钮和 `chrome.action.openPopup()` 都不算。授权在同源跳转后保留，跨源跳转后失效 |
| `MediaRecorder` 的 WebM | host 现有的解码参数可直接使用，位置为 `offsetMs` 加时间戳 |
| 没有有限时长的 MSE 直播 | 现有播放器缓冲路径可用 |

**待验证**：真实网站的直播、扬声器声音（需人耳）、16GB 机型延迟、YouTube 连续播放（全新临时 profile 约 60 秒后停播，与扩展无关）。

---

## 3. 架构

```text
网页（每个 frame）
  hook.js（MAIN）         截取 appendBuffer，保留最近的声音数据
     │ postMessage
  content.js（ISOLATED）  找视频、取时间、显示字幕、读取平台字幕、录视频声音
     │ runtime Port
扩展
  background.js（SW）     会话管理、转发消息
  offscreen.js            只在标签页声音模式使用（录标签页声音）
  popup                   开关、设置、模型下载、导出
     │ Native Messaging（stdin/stdout）
EasyTitle.app/Contents/MacOS/easytitle-host
  解码 → 视频时间轴 PCM → 切段 → 识别 → 翻译 → 字幕
     ├─ ffmpeg（会话期间常驻，从管道读取）
     ├─ crispasr（每段一个进程）
     └─ llama-server（复用 TranslatorSession）
```

### 3.1 处理流水线放在 `easytitle-host` 中

`easytitle-host` 由浏览器启动，直接完成全部处理，不转发给桌面 App。这样不需要 App 常驻、App 唤醒、第二层进程通信，也不需要改动 App 的退出逻辑。

代价及处理：

| 代价 | 处理 |
|---|---|
| Chrome 与 Edge 各启动一个 host | 用 `std::fs::File::try_lock` 锁定 `data_dir()/web-host.lock`，第二个返回 `BUSY` |
| App 正在跑文件队列时会多一份引擎 | 首版接受；16GB 机型的影响在阶段 6 测量 |
| 浏览器关闭时 host 随之退出 | 正是期望行为 |

### 3.2 生命周期

- 扩展在字幕会话即将开始或打开面板时调用 `connectNative`。未安装、版本不匹配或被占用时，自动开始不会反复重连，由用户在面板中重试。连接存在期间，service worker 不会因空闲被关闭。
- 没有会话 5 分钟后，host 自行退出，`llama-server` 一并退出。
- stdin 读到 EOF 时，host 立即取消任务、终止并回收全部子进程。
- host 被强制结束时，`llama-server` 可能残留。host 在 `llama-server` 启动时（加载模型之前）就把 PID 与可执行文件路径写入 `data_dir()/web-host.pid`，下次启动时核对路径一致后清理。

### 3.3 目录

```text
crates/
  core/                 现有库，小幅增加接口（§7）
  web-host/             新增，二进制名 easytitle-host
    src/main.rs         消息收发、会话、生命周期
    src/protocol.rs     消息类型
    src/audio.rs        FFmpeg 管道与 PCM 时间轴
    src/chunk.rs        切段（纯逻辑）
    src/pipeline.rs     识别与翻译调度
    src/direct.rs       直链模式与地址检查
  app/                  模型选择、浏览器支持的启用与移除
extension/              可直接「加载已解压」，无构建步骤
  manifest.json
  hook.js  content.js  overlay.js  cues.js  record.js
  background.js  offscreen.html  offscreen.js  tabaudio.js
  popup.html  popup.js  popup.css
  sites/youtube.js  sites/bilibili.js
  test/*.test.mjs       用 node --test 运行，不打进发布包
```

---

## 4. 扩展

### 4.1 Manifest

```json
{
  "manifest_version": 3,
  "name": "EasyTitle 网页字幕",
  "version": "0.1.0",
  "minimum_chrome_version": "116",
  "key": "<固定公钥>",
  "permissions": ["nativeMessaging", "storage", "activeTab", "scripting", "tabCapture", "offscreen"],
  "host_permissions": ["http://*/*", "https://*/*"],
  "background": { "service_worker": "background.js" },
  "action": { "default_popup": "popup.html" },
  "content_scripts": [
    { "matches": ["http://*/*", "https://*/*"], "js": ["hook.js"],
      "run_at": "document_start", "all_frames": true, "world": "MAIN" },
    { "matches": ["http://*/*", "https://*/*"], "js": ["pick.js", "cues.js", "settings.js", "overlay.js", "record.js", "content.js"],
      "run_at": "document_start", "all_frames": true }
  ]
}
```

- `key` 让「加载已解压」的扩展在每台电脑上得到相同 ID，host manifest 的 `allowed_origins` 才能写死。仓库只存公钥；生成时的私钥不提交。
- 不申请 `cookies`、`webRequest`、`declarativeNetRequest`。
- Chrome 116 是 service worker 取得标签页音频流并交给 offscreen document 的最低版本。

### 4.2 `hook.js`：截取播放器声音

包装以下方法，全部先记录、再调用原方法，任何内部异常都不能影响播放：

| 方法 | 记录 |
|---|---|
| `URL.createObjectURL` | `MediaSource` 与 blob 地址的对应关系 |
| `MediaSource.addSourceBuffer` | MIME 与所属 `MediaSource` |
| `SourceBuffer.changeType` | 新 MIME，视为新的数据流 |
| `SourceBuffer.appendBuffer` | 数据副本、当时的 `timestampOffset` |

规则：

- 有独立音频缓冲时只取音频；只有音视频合并的缓冲时才取它。
- 每个缓冲保留初始化段和最近 16MB 数据，供中途开始或切回标签页时回放。没有字幕会话时，数据不离开 MAIN world。
- 淘汰旧数据时必须从完整分片的边界开始保留。append 可能被任意切分，因此按内容查找边界：WebM 找 Cluster 并核对其 Timestamp，MP4 找 `moof` 并核对 `mfhd` 与后续 box。找不到时，从开启时刻的下一个完整分片开始。
- `mode === "sequence"` 时不截取，提示无法读取。`srcObject`（播放器在 Worker 中运行的 `MediaSourceHandle`）和不是 `blob:` 的地址没有可截取的缓冲，按 §4.6 录音。
- `encrypted` 事件或 `video.mediaKeys` 非空时，报告 `DRM`，停止截取并丢弃已保留的数据。`encrypted` 在初始化段写入之后才触发，`mediaKeys` 更早，两者都要检查。

MAIN world 与页面共享环境，页面可以伪造这些消息。下游一律把数据当作不可信媒体处理（§9）。

### 4.3 `content.js`：视频与时间

- 选择可见面积最大且正在播放的 `<video>`。查找封闭 Shadow DOM 使用 `chrome.dom.openOrClosedShadowRoot()`，不改写 `attachShadow`。
- 用 `video.currentSrc` 与 `hook.js` 上报的 blob 地址匹配，只发送当前视频的数据。这同时排除广告与预加载视频使用的其他 `MediaSource`。
- 直接读取 `video.currentTime`，不做时钟推算。
- `play`、`pause`、`seeking`、`ratechange` 时立即上报播放状态，播放中每秒上报一次，用于安排识别先后。
- `currentSrc` 变化、`emptied` 或页面内跳转时，结束旧会话。随后最多 10 秒内，对同一标签页的新视频自动开始新会话。
- 视频开始播放时，向 `background.js` 发送 `playing` 提示。提示只触发一次检查，当前标签页由 `background.js` 自己查询。封闭 Shadow DOM 中的媒体事件传不到 `document`，由 `tabs.onUpdated` 的 `audible` 补上。
- 多个 frame 都有视频时，由 `background.js` 选择可见面积最大、正在播放的一个。

### 4.4 数据转发

- `postMessage` 用 Transferable 传 `ArrayBuffer` 副本；经扩展消息和 Native Messaging 时使用 base64。128kbps 音频编码后约为每秒 21KB。
- 单条数据不超过 1MB，超出则切开。Native Messaging 限制为：发往 host 的单条消息 64MiB，host 发出的单条消息 1MB。
- 使用序号；host 发现缺号时丢弃该数据流并要求从初始化段重发。

### 4.5 平台字幕

已实现：`<video>` 的 `textTracks` 中 `subtitles` / `captions` 轨。

- 指定了视频语言时只用该语言的轨（只比主语言），没有则照常识别。否则先排除与字幕语言相同的轨（只有这种轨时仍使用），依次取正在显示的、标为默认的、第一条。
- 把 `mode` 设为 `hidden` 读取 `cues`，最多等 2 秒；没有内容就识别。会话结束、页面卸载时恢复原值；页面自己改过的不覆盖。
- 读到的字幕以 `cues` 消息发给 host，仅做翻译；本次会话不请求播放器声音。之后条数增加就重发。
- DRM 视频不启动。设置 `platform`（默认开）可关掉。

YouTube、B站不使用标准字幕轨，**未适配**。阶段 0 中未登录时 YouTube 返回空内容，B站列表为空；登录后是否可行**待验证**。

同一视频的识别结果保存在 `chrome.storage.session`（只在内存），键为标签页、去掉 `#` 的 frame 地址、时长（秒），上限 50 个；新会话用 `cues` 发回 host。直播不保存。

### 4.6 标签页声音

没有播放器缓冲可读时（直接指向媒体文件、`srcObject` 为 `MediaSourceHandle`）边播边录，称为**跟播**。按顺序使用两种方式：

1. **`video.captureStream()`**（`content.js`）：不需要权限和点击。跨域且无 CORS 时抛 `SecurityError`，转第 2 种。
2. **`chrome.tabCapture`**：按钮显示「点击改用标签页声音」。只有用户触发过扩展，Chrome 才给流：在面板点「改用标签页声音」、快捷键，或先点过工具栏图标后再点页面内按钮；否则按钮提示先点工具栏图标。`background.js` 取得流编号，`offscreen.js` 取得音频流并**接回扬声器**，否则标签页会静音。绝不自动开始；切换标签页、关闭、跳转到别的地址、出现加密视频、停止或 App 断开时，关闭 offscreen 页面。

两种方式共用 `record.js`：`MediaRecorder` 输出 `audio/webm;codecs=opus`，每秒一段，走 `media` 消息。每段连续的 1 倍速播放是一个新的 `stream`，`offsetMs` 为开始时的 `video.currentTime`；暂停、缓冲、拖动时停止。倍速不为 1 时不录，提示「跟播模式只支持 1 倍速」。

`srcObject` 为实时 `MediaStream`（网页通话等）时不录，报告不支持：`captureStream()` 返回的就是原音轨，结束录音会让通话断声；通话内容也不应未经用户要求就被转写。

DRM 视频两种方式都不用，内容脚本和后台各自检查；页面上任何视频受保护时也不取标签页声音。

字幕产出时声音已经播完。当前时间没有字幕时，显示最近到达的最后两条，时长为其自身时长且不少于 2 秒，结束超过 15 秒的不显示。回看已处理位置时按正常时间显示。

### 4.7 字幕显示

- 一个 `div[popover=manual]` 挂在 `document.documentElement`，内部为封闭 Shadow DOM，样式用 `adoptedStyleSheets`，文本只用 `textContent`。
- 位置按 `video.getBoundingClientRect()` 计算，用 `ResizeObserver`、`scroll`、`fullscreenchange` 更新；`pointer-events: none`。
- `fullscreenchange` 时执行 `hidePopover()` 再 `showPopover()`，让字幕回到浏览器顶层的最上方。
- 阶段 0 已确认两种全屏都能盖住，不需要其他显示方式。
- 用 `requestVideoFrameCallback` 刷新，暂停与拖动时由事件触发。查找当前字幕用二分法。
- 刷新失败不影响播放；关闭字幕时移除全部节点与监听。

---

## 5. 通信协议

### 5.1 Native Messaging

host 名为 `com.easytitle.host`。App 在用户点「启用」时写入 manifest：

| 浏览器 | 位置（`~/Library/Application Support/` 之下） |
|---|---|
| Chrome | `Google/Chrome/NativeMessagingHosts/com.easytitle.host.json` |
| Edge | `Microsoft Edge/NativeMessagingHosts/com.easytitle.host.json` |

```json
{
  "name": "com.easytitle.host",
  "description": "EasyTitle web subtitles",
  "path": "/Applications/EasyTitle.app/Contents/MacOS/easytitle-host",
  "type": "stdio",
  "allowed_origins": ["chrome-extension://<固定 ID>/"]
}
```

- `path` 必须是绝对路径。App 每次启动时，若 manifest 已启用且路径不符，则更新。
- 带隔离标记的 App 若直接从下载目录运行，macOS 可能把它放到随机的临时路径。App 发现自身路径包含 `/AppTranslocation/` 时拒绝启用，并提示先移到「应用程序」。
- host 的 stdout 只能输出协议数据，日志一律写 stderr。

### 5.2 扩展 → host

| `type` | 字段 | 说明 |
|---|---|---|
| `hello` | `protocol`, `extVersion` | 第一条消息 |
| `models` | `action`: `status`/`download`/`cancel`，`asr`, `mode` | 模型状态与下载，不需要会话。`mode` 为 `original` 时不含翻译模型 |
| `start` | `session`, `source`, `target`, `mode`, `asr`: `2b`/`nano`，`durationMs?`，`live?` | 开始会话，自动结束旧会话。`live` 表示声音边播边录：不报落后，不按 `durationMs` 收尾，连续语音最长 8 秒一段 |
| `media` | `session`, `stream`, `seq`, `offsetMs`, `init`, `data` | MSE 数据，或录下的 WebM |
| `url` | `session`, `url`, `referer` | 直链 |
| `cues` | `session`, `from`, `to`, `language?`, `cues[]`: `{startMs, endMs, text, translation?}` | `from..to` 的字幕已经有了（网站字幕轨或之前会话保存的）。仅当 host 的 `hello` 含 `cues` 时发送 |
| `playback` | `session`, `mediaMs`, `rate`, `paused` | 播放状态 |
| `configure` | `session`, 变更的 `asr`/`source`/`target`/`mode` | 识别模型与来源语言从下一段起生效；目标语言与模式保留已识别的文字，译文由近及远重做。所需模型缺失时整条不生效 |
| `export` | `session`, `format`, `mode` | 导出 |
| `stop` | `session` | 结束 |

### 5.3 host → 扩展

| `type` | 字段 | 说明 |
|---|---|---|
| `hello` | `protocol`, `hostVersion`, `features?` | `protocol` 不同则要求更新；`features` 列出协议 1 之外支持的能力，目前只有 `cues` |
| `models` | `state`: `ready`/`missing`/`downloading`/`failed`，`items`: `[{id, name, bytes, ready}]`，`doneBytes?`, `totalBytes?`, `code?`, `needBytes?`, `freeBytes?` | 每个 `models` 请求的回复；下载中至多每秒两次。`items` 只列当前选择需要的模型 |
| `status` | `session`, `phase`, `processed`: `[[from,to]…]`, `behind`, `language`, `preparedMs` | 状态变化时发送，至多每秒一次。`language` 为已锁定或指定的语言；`preparedMs` 为播放位置所在连续就绪范围的终点 |
| `cues` | `session`, `from`, `to`, `cues[]` | **整体替换**该时间范围内的字幕 |
| `resend` | `session`, `stream` | 要求从初始化段重发 |
| `exported` | `session`, `part`, `last`, `text`, `processed`, `skipped` | 单条不超过 1MB |
| `error` | `code`, `session?`, `retryable`, `detail` | `detail` 不含网址与字幕文本 |

- 字幕格式：`{startMs, endMs, text, translation?}`。
- 同一范围先发原文，译文完成后再次发送该范围。整体替换使重复或重试都安全。
- 收到的 `cues` 整条校验：`0 ≤ from < to ≤ 100 小时`；最多 20 000 条；原文与译文各不超过 2 000 字符；`startMs < endMs`，开始时间在 `[from, to)` 内。任何一项不合格回 `BAD_MESSAGE`，全部不收。空白条丢弃。扩展超过 20 000 条或约 4 MB 时分成范围相接的多条消息。
- host 把这段记为已处理，不再识别；回送时每段最长 60 秒。
- 拖动进度条不作废结果，因为每条字幕都是绝对时间；只有切换视频才换 `session`。旧 `session` 的消息直接丢弃。

错误码：`VERSION`、`BUSY`、`BAD_MESSAGE`、`MODEL_MISSING`、`DRM`、`UNSUPPORTED_MEDIA`、`URL_BLOCKED`、`ENGINE_FAILED`、`TRANSLATE_FAILED`（每个会话至多一次，原文字幕继续）。

下载失败不走 `error`，由 `models` 的 `code` 表示：`OFFLINE`、`DISK_FULL`、`CANCELLED`、`CHECKSUM`、`DOWNLOAD_FAILED`。

---

## 6. host 处理流水线

### 6.1 解码与时间轴

每个数据流一个 FFmpeg 进程：

```text
ffmpeg -hide_banner -nostats -loglevel info -copyts
  -probesize 32768 -analyzeduration 0 -fflags nobuffer
  -protocol_whitelist pipe -format_whitelist mov,matroska -i pipe:0
  -map 0:a:0 -vn -af aresample=16000,ashowinfo -ac 1
  -f s16le -flush_packets 1 pipe:1
```

- stdout 是连续 PCM；stderr 中 `ashowinfo` 的 `pts`（整数，比 `pts_time` 精确）与 `nb_samples` 按顺序给出每批样本的时间。两者对应，得到「视频时间 → PCM」。
- 视频时间 = `pts_time` + 该数据的 `timestampOffset`。
- `timestampOffset` 或编码变化时，用保存的初始化段重启 FFmpeg。拖动进度条不需要重启。
- 不使用现有 `ffmpeg_args` 中的 `first_pts=0`，它会丢掉绝对时间。不使用 `ffprobe`，安装包中没有它。
- 已处理或已在队列中的时间范围直接跳过，避免播放器切换音质时重复识别。
- PCM 约每秒 32KB，识别后即释放。未识别数据超过 30 分钟时，丢弃离播放位置最远的部分。

这组参数已用截取到的 YouTube（WebM）与 hls.js 演示站（分片 MP4）数据跑通。后者首帧为 10.02 秒，加上 -10 的 `timestampOffset` 后归零。HLS 清单作为输入时被拒绝。

### 6.2 切段

`chunk.rs` 为纯函数，输入 PCM 能量、可用范围和播放位置，输出下一段：

| 情况 | 目标长度 |
|---|---|
| 会话第一段，或跳到新位置 | 5–8 秒 |
| 正常提前处理 | 15 秒，允许 8–25 秒 |
| 跟播（`live`） | 全部按首段的长度切，最长 8 秒 |

- 在允许范围内选能量最低的位置作为切点；没有明显停顿则在最大长度处切开。
- 若本段最后一条字幕不是完整句子，且后面还有连续声音，就暂不发布，从这句开头并入下一段。合并后最长 30 秒，超出则直接发布。
- 播放位置已接近时，未完句也要发布，之后由范围替换修正。
- 本段在一个词的中间结束时，识别器会漏掉这个词，下一段又从半个词开始（实测「Bicycles」变成「Vehicles」）。所以本段结尾有声音时，把最后 1.5 秒内停顿之后的部分留给下一段；没有停顿则无法避免。
- 停顿之后的首词，识别器偶尔把起点标到停顿里（实测早 2 秒）。字幕起点落在静音上时，移到真正出声的位置。
- 中文、日文声音中的拉丁单词会被识别器拆成几块，按该段完整文字重新合并。在 `parse_asr` 中处理，本地文件字幕与已有识别缓存同样生效。
- 数值是初始值，根据阶段 0 与阶段 6 的测量调整。

### 6.3 调度

- 识别并发固定为 1。每次选离播放位置最近、尚未处理的声音，先向后找，再补前面。
- 拖动后，若正在识别的段落与新位置无关且新位置已有数据，取消当前任务。
- 识别线程与翻译线程分开，识别不等待翻译。翻译也优先处理靠近播放位置的句子。
- `behind` 判定：即将播放的 3 秒没有就绪，并持续 10 秒。只看原文，不看译文。跟播会话从不判为落后。
- 某段引擎失败时重试一次，仍失败则跳过并记录为未处理范围，不中断会话。连续失败 3 段则结束会话。

### 6.4 语言

- 用户指定语言时直接使用。
- 自动检测时，每段先使用 `-l auto`。现有 `detect_lang` 能从文字判断中日韩；连续两段一致后锁定。拉丁字母语言无法由它区分，继续用 `auto`。
- 不使用 `crispasr --lid-backend`：阶段 0 中它没有改变输出。
- 静音或纯音乐时 `crispasr` 返回一个空文字的 segment，按「没有人声」处理，不算失败。
- 识别出的语言与目标语言相同时不翻译。
- 只翻译播放位置前后 5 分钟内的句子，拖动后窗口随之移动。

### 6.5 翻译

- 先把同一句的多条字幕合并，再翻译，然后按原字幕的时间分配译文。切分优先落在标点后，不切断词；中文、日文用系统的 `CFStringTokenizer` 分词。
- 用 Hy-MT3 官方的「背景信息」提示格式带上前两句原文，只翻译当前句。阶段 0 的固定样本中它能消除歧义，且不增加耗时。
- 译文含换行、与上一句译文相同或多出标签时，改用单句提示重译一次。
- 单句失败时重试一次；仍失败则只显示原文。

### 6.6 直链

仅处理 `video.currentSrc` 为 `http(s)` 的单个媒体文件。HLS 与 DASH 清单不走这条路。

- 从播放位置开始，用 `-ss` 读取，领先播放位置 60 秒时暂停读取。
- 地址检查：只允许 `http`、`https`；拒绝解析到回环、私有、链路本地及其他非公网地址的主机。
- 重定向由 host 用 `ureq` 逐跳解析并检查，最多 5 跳；FFmpeg 使用 `-max_redirects 0`。
- FFmpeg 使用 `-protocol_whitelist http,https,tcp,tls` 与媒体容器白名单，不含 `file`、`hls`。
- 只带 `Referer`，拒绝含 CR/LF 的值。**不带 Cookie**。
- 任何失败都转标签页声音。

直链读取**尚未实现**；直接指向文件的视频目前按 §4.6 边播边录。

检查与实际连接之间，DNS 结果仍可能变化。影响限于对内网地址发起一次媒体读取，结果只会成为该页面上的字幕，首版接受此残余风险。

### 6.7 导出

host 在内存中保存当前会话的字幕，用现有 `subtitle::render` 生成文本，面板用 Blob 下载。

- 只包含已处理字幕。`译文`和`双语`模式下，若有字幕还没译完，先补译，补译失败的计入 `skipped`。
- 文件名：`<标题> [00.00-12.34].srt`；范围不连续时用 `[部分]`，面板列出具体范围。
- 跟播时字幕时间同样是 `video.currentTime`。

---

## 7. `tr-core` 改动

全部为新增接口或内部抽取，不改 `Job`。

| 文件 | 改动 |
|---|---|
| `models.rs` | 新增 `ASR_NANO_MODEL: ModelSpec`；新增 `pub enum AsrChoice { Cohere2B, CohereNano }`；新增 `ensure_asr(choice, …)`、`ensure_mt(…)` 与按选择查询状态的函数，内部复用 `ensure_one_cached` |
| `recognize.rs` | 从 `recognize_prepared` 抽出 `recognize_wav(wav, model, lang, cancel, report)`。网页字幕直接调用它，不写 `data_dir()/cache` |
| `translate.rs` | `TranslatorSession` 增加带上下文的翻译方法；原方法不变 |
| `lib.rs` | 抽出会话复用判断 `ensure_session`，供两处共用；`ensure_session_observed` 在进程启动时回报 PID；公开 `detect_lang` |
| `subtitle.rs` | 修复韩语词间空格丢失，合并中文、日文声音中被拆开的拉丁单词，本地文件字幕同样受益。首版不解析外部 VTT/SRT，平台字幕以结构化数据传入 |

nano 模型：

| 字段 | 值 |
|---|---|
| repo | `cstr/cohere-transcribe-2.0-nano-GGUF` |
| revision | `e6ea048e799a67d0d41085ccb48d72f34a6aaecb` |
| file | `cohere-transcribe-2-nano-q8_0.gguf` |
| bytes | `504498240` |
| sha256 | `190d17c4cc5eb57cea55d4b8dae41ec1c033c6f7e8a7bd1efcd526d0cc4e9037` |
| 许可证 | Apache-2.0 |

它与 2B 使用同一后端和相同参数。现有识别缓存的键包含模型文件，两种模型不会混用结果。

App 选择 nano 时，把 `ensure_asr` 返回的路径放入 `Job.asr_model`。模型引导页的大小说明随选择变化。扩展的模型选择单独保存在 `chrome.storage.local`。

---

## 8. 打包与发布

- `scripts/package-macos.sh` 增加编译、复制并签名 `easytitle-host` 到 `Contents/MacOS/`。`resolve_bin` 已会查找可执行文件所在目录，因此能直接找到同目录的三个引擎。
- 同一脚本在签名前把 `extension/`（不含测试与隐藏文件）复制到 `Contents/Resources/extension/`。App 启动时复制到数据目录的 `extension/`，内容不同时先写临时目录再整体替换；开发运行找不到 Resources 时用仓库的 `extension/`。
- host 收到协议相符的 `hello` 后，在数据目录写 `extension-seen`，内容只有扩展版本号（限长，只含数字和点）。App 在引导页打开时每秒读一次；缺失或损坏视为未连接。版本与随包扩展不同时提示重新加载。
- 新增 `scripts/package-release.sh`，生成：
  - `EasyTitle-<版本>-macos-arm64.zip`，用 `ditto -c -k --keepParent` 保留签名；
  - `SHA256SUMS`。
- App、host、扩展使用同一版本号；`protocol` 单独递增。
- 签名仍为临时签名，未经公证。安装说明需写明 macOS 的拦截步骤，不建议用户关闭 Gatekeeper。
- **许可证**：开源发布前必须在根目录加入 `LICENSE`，由仓库所有者选择。安装包附带 GPLv3 的 FFmpeg，作为独立程序调用，其许可证文本与源码获取方式必须随包提供。扩展代码自行编写，不复制 cat-catch 等 GPL 项目的代码。

---

## 9. 安全

| 风险 | 措施 |
|---|---|
| 其他扩展或网页调用 host | 浏览器只允许 `allowed_origins` 中的扩展连接；网页无法直接使用 Native Messaging |
| 网页伪造声音数据 | FFmpeg 只允许 `pipe` 协议和两种容器；限制单条大小、总量与会话时长；解析失败只结束该数据流 |
| 网页诱导开启 | 字幕默认开启，网页自动播放有声视频即可开始会话。只有当前标签页能开始，同时只有一个会话；总开关、立即开启与模型下载只能由扩展面板操作 |
| 借直链访问内网或本地文件 | §6.6 |
| Cookie 泄露 | 扩展不申请权限，协议中没有 Cookie 字段 |
| 网页诱导录下标签页声音 | Chrome 要求用户先触发扩展；页面内按钮只认真实点击；offscreen 页面只听本扩展后台的消息；后台校验它发回的类型、大小与会话 |
| 字幕文本注入页面 | 只用 `textContent` |
| 命令参数注入 | 使用参数数组；语言、模型只接受枚举值 |
| 日志泄露观看记录 | 日志不写完整网址、标题、字幕文本 |
| 磁盘残留 | 临时文件放在 `tempfile` 目录，随会话删除 |
| 发布包被替换 | Release 提供 SHA-256。没有公证时，用户只能依靠 GitHub 账号与校验值，这是已接受的限制 |

---

## 10. 测试

| 层次 | 内容 |
|---|---|
| Rust 单元 | 消息编解码与长度上限；时间轴拼接、跳变、重复范围；切段边界；调度顺序；地址检查与逐跳重定向；导出范围 |
| Rust 集成 | 用录制的 `appendBuffer` 数据驱动 `easytitle-host`，检查字幕时间；EOF、取消与强制结束后没有残留进程 |
| 扩展单元（`node --test`） | 字幕范围替换与二分查找；分片保留与淘汰；视频选择 |
| 扩展端到端 | 本地测试页：MSE、直链、跨域 iframe、全屏、严格 CSP、DRM 事件 |
| 真实站点 | 计划附录 A，手工执行并记录日期，因为网站会变化 |
| 回归 | `cargo test --locked --workspace`、`scripts/smoke-macos.sh`（需本机安装 `ffprobe`） |

测试用的站点录制数据不提交到仓库；仓库内只放自行生成的媒体。

---

## 11. 风险

| 风险 | 影响 | 应对 |
|---|---|---|
| 主要网站无法截取 MSE 声音 | 失去提前量 | 目前只提示无法读取，未自动回退到录音；若多数网站如此，按计划阶段 0 的结论调整产品承诺 |
| 播放器提前缓冲很短 | 字幕晚到 | 缩短首段；提示 nano；转跟播模式 |
| 16GB 机器上模型被反复换出 | 每段启动变慢 | 测试 `crispasr --server` 常驻；或把 nano 设为低内存时的推荐项 |
| 网站更新导致平台字幕适配失效 | 少一种快速来源 | 自动进入下一来源 |
| 包装播放器方法影响播放 | 用户无法正常看视频 | 内部异常全部捕获；保留按网站停用的开关 |
| 用户安装步骤多 | 首次使用流失 | 安装状态检查、图文说明；后续考虑公证 |
| 两方版本不一致 | 无法连接 | `hello` 检查协议版本并指明更新哪一方 |
