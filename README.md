# EasyTitle

[![SLOC](https://api.octocounts.com/badge/huanglizhuo/EasyTitle)](https://octocounts.com/github/huanglizhuo/EasyTitle)

在 Apple Silicon Mac 上本地生成字幕。Rust 和 GPUI 负责桌面界面，命令行工具 `tr-sub` 使用同一套处理流程。FFmpeg 提取 16 kHz 单声道音频，[CrispASR](https://github.com/CrispStrobe/CrispASR) 转写，[llama.cpp](https://github.com/ggml-org/llama.cpp) 在回环地址上运行翻译模型。原文模式跳过翻译。

![EasyTitle 界面截图](docs/screenshot.png)

## 功能介绍

- **完全本地运行，保护隐私**：语音识别（Cohere Transcribe 2）与翻译（Hy-MT3-1.8B）均在本机完成，不依赖云端 API；内置静态 FFmpeg 与 `llama-server`，开箱即用。
- **多语言识别与翻译**：支持自动检测及 14 种输入语言（中、英、日、韩、法、德、西等），可翻译为简体中文、英、日、韩、法、俄、泰、越等 16 种目标语言。
- **三种字幕内容与三种格式**：支持仅原文、仅译文、双语对照；导出格式支持 SRT、VTT 和 TXT。
- **批量队列与并发处理**：拖入多个视频或音频文件批量处理，后台预提取音频并完成识别，复用本地翻译服务依次生成字幕，可在高级设置调整识别并发。
- **识别缓存与断点复用**：相同源文件与识别参数自动复用已缓存的转写结果；默认模型存放在 Hugging Face 缓存目录，与 `hf download` 等工具共享，避免重复下载。
- **桌面 GUI 与命令行双入口**：既提供 GPUI 桌面应用（支持拖拽、进度展示、模型下载引导），也提供 `tr-sub` 命令行工具便于脚本集成。桌面界面默认跟随系统深浅色外观，可在标题栏右侧切换浅色或深色并自动记忆。

## 本机使用

要求 Apple Silicon Mac、macOS 13.3+、Xcode、Rust stable。应用包内置静态 FFmpeg 与 llama.cpp 的 `llama-server`（含运行所需的动态库），用户无需单独安装 Homebrew 工具；首次编译与打包需要联网下载 Cargo 依赖、CrispASR、FFmpeg 和 llama.cpp 发行包（均固定版本并校验 SHA-256）。

```sh
bash scripts/package-macos.sh
open dist/EasyTitle.app
```

首次打开且默认模型未就绪时会显示模型下载引导页：可一次下载全部默认模型（约 4.22 GB），取消勾选翻译模型只下载识别模型，或选择「暂不下载」进入主界面稍后按需下载。引导页也可在「高级设置 → 下载默认模型」中重新打开；已缓存的模型会自动跳过。

拖入一个或多个视频或音频文件，选择语音语言和输出语言，选择原文、译文或双语，点击生成。默认自动检测输入语言，输出简体中文 SRT。导出默认保存在媒体文件旁，已有文件会保留。批量任务使用第一条音轨，先在后台预提取音频并完成识别，再复用翻译模型依次生成字幕；高级设置可调整识别并发。

本地构建的应用使用临时签名。未做 Apple 公证或独立发行打包。若本机已通过其他方式安装 FFmpeg / llama.cpp 不会冲突：应用优先使用包内自带版本（`Contents/MacOS`），且 `llama-server` 绑定随机回环端口；可用 `TR_BIN_DIR` 显式覆盖程序目录。

## 命令行

在项目目录中完成上面的本机构建后运行。

```sh
target/debug/tr-sub '演示.mp4' --source en --target zh --mode bilingual
target/debug/tr-sub '演示.mp4' --source en --mode original --format vtt
target/debug/tr-sub '演示.mp4' --source en --target ja --format txt
target/debug/tr-sub --help
```

进度写入标准错误，成功时标准输出为导出路径。按 Ctrl+C 取消。保持源文件和识别参数不变可以复用识别结果。

## 模型和本地数据

| 用途 | 默认 GGUF | 大小 |
| --- | --- | ---: |
| 识别 | [Cohere Transcribe 2 · Q8_0](https://huggingface.co/cstr/cohere-transcribe-2.0-GGUF) | 2.31 GB |
| 翻译 | [Hy-MT3-1.8B · Q8_0](https://huggingface.co/tencent/Hy-MT3-1.8B-GGUF) | 1.91 GB |

首次按需下载，下载完成后核验 SHA-256。已安装模型可离线运行。自选 GGUF 应使用同一模型系列的兼容量化版本。自动识别仅覆盖 Cohere Transcribe 2 支持的 14 种语言，已知语言时建议手动选择。

- 默认模型存放在 **Hugging Face 官方缓存目录**，与 `hf download`、`huggingface_hub` 等工具双向共享。目录按以下优先级解析：`$HF_HUB_CACHE` → `$HF_HOME/hub` → `~/.cache/huggingface/hub`，采用标准 `blobs/` + `snapshots/` 软链接 + `refs/main` 布局。
- 已缓存模型的查找顺序：回退目录 `~/Library/Application Support/EasyTitle/models/`（仅 HF 缓存不可写时使用）→ HF 缓存固定 commit 快照 → `refs/main` 对应快照 → 其他 revision 快照 → `blobs/` 下同 sha256 的文件。命中即直接复用，不重复下载。
- 应用数据目录默认是 `~/Library/Application Support/EasyTitle/`，其中识别缓存位于 `cache/`（含原文和时间戳），退出后可删除该缓存来清除转写记录。引导完成标记 `.onboarding-completed` 也在此目录。
- 设置 `TR_DATA_DIR` 可更改应用数据目录（不影响 HF 模型缓存目录），设置 `HF_HUB_CACHE` 或 `HF_HOME` 可迁移共享模型缓存位置，`TR_BIN_DIR` 可指定外部程序目录。仅使用可信的本地程序和模型。
- 识别和翻译在本机完成。翻译期间会在随机回环端口启动 llama-server，同一批次复用，队列结束或取消时回收。原文和翻译可能有漏词或专名错误，发布前请人工复核。

## 验证

```sh
cargo test --locked --workspace
bash scripts/smoke-macos.sh
```

端到端测试需要 macOS 的 Samantha、Tingting 和 Kyoko 语音，以及本机 `ffmpeg` / `ffprobe`（仅用于合成测试视频和检查字幕时间轴；被测程序自身使用内置或 `TR_BIN_DIR` 指定的 `ffmpeg` 与 `llama-server`）。脚本会运行真实模型，再用 ffprobe 检查 SRT 和 VTT 时间范围。测试输出留在命令打印的临时目录中。
