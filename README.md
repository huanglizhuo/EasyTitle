# 轻幕 · LightSub

在 Apple Silicon Mac 上本地生成字幕。Rust 和 GPUI 负责桌面界面，命令行工具 `tr-sub` 使用同一套处理流程。FFmpeg 提取 16 kHz 单声道音频，[CrispASR](https://github.com/CrispStrobe/CrispASR) 转写，[llama.cpp](https://github.com/ggml-org/llama.cpp) 在回环地址上运行翻译模型。原文模式跳过翻译。

## 本机使用

构建需要 Apple Silicon Mac、Xcode、Rust stable、FFmpeg 和 llama.cpp。首次编译还需要联网获取 Cargo 依赖及 CrispASR。缺少运行工具时可用 Homebrew 安装。

```sh
brew install ffmpeg llama.cpp
bash scripts/package-macos.sh --debug
open dist/轻幕.app
```

拖入一个或多个视频或音频文件，选择语音语言和输出语言，选择原文、译文或双语，点击生成。默认自动检测输入语言，输出简体中文 SRT。导出默认保存在媒体文件旁，已有文件会保留。批量任务使用第一条音轨，先在后台预提取音频并完成识别，再复用翻译模型依次生成字幕；高级设置可调整识别并发。

本地构建的应用使用临时签名，依赖本机的 FFmpeg 和 llama-server。未做 Apple 公证或独立发行打包。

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

- 默认数据目录为 `~/Library/Application Support/LightSub/`。模型在 `models/`，识别缓存位于 `cache/`，包含原文和时间戳。退出后可删除缓存来清除转写记录。
- 设置 `TR_DATA_DIR` 可更改数据目录，`TR_BIN_DIR` 可指定外部程序目录。仅使用可信的本地程序和模型。
- 识别和翻译在本机完成。翻译期间会在随机回环端口启动 llama-server，同一批次复用，队列结束或取消时回收。原文和翻译可能有漏词或专名错误，发布前请人工复核。

## 验证

```sh
cargo test --locked --workspace
bash scripts/smoke-macos.sh
```

端到端测试需要 macOS 的 Samantha、Tingting 和 Kyoko 语音。脚本会合成短视频和音频，运行真实模型，再用 ffprobe 检查 SRT 和 VTT 时间范围。测试输出留在命令打印的临时目录中。
