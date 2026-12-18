//! tr-sub: 命令行字幕工具 (本地识别 + 翻译).

use std::{
    path::PathBuf,
    process,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use clap::Parser;
use tr_core::{Format, Job, Mode, run};

static LAST_WIDTH: AtomicUsize = AtomicUsize::new(0);

#[derive(Parser)]
#[command(name = "tr-sub", version, about = "本地视频字幕生成与翻译")]
struct Args {
    /// 音视频输入文件
    input: PathBuf,
    /// 源语言: auto 或 ISO 639-1 (如 en/zh/ja)
    #[arg(long, default_value = "auto")]
    source: String,
    /// 目标语言 (如 zh/en/ja)
    #[arg(long, default_value = "zh")]
    target: String,
    /// 输出模式
    #[arg(long, value_enum, default_value = "translated")]
    mode: Mode,
    /// 输出格式
    #[arg(long, value_enum, default_value = "srt")]
    format: Format,
    /// 输出目录 (默认与输入文件同目录)
    #[arg(long)]
    output_dir: Option<PathBuf>,
    /// ASR 模型文件路径 (默认自动准备 Q8 模型)
    #[arg(long)]
    asr_model: Option<PathBuf>,
    /// 翻译模型文件路径 (默认自动准备 Q8 模型)
    #[arg(long)]
    mt_model: Option<PathBuf>,
}

// 进度写入 stderr, 行内刷新; 完成后由 main 换行并输出文件路径到 stdout.
fn progress(text: &str, p: f32) {
    let pct = (p.clamp(0.0, 1.0) * 100.0).round() as i32;
    let line = format!("{text} {pct}%");
    let width = line.chars().count();
    let prev = LAST_WIDTH.swap(width, Ordering::Relaxed);
    let line = if width < prev {
        format!("{line}{}", " ".repeat(prev - width))
    } else {
        line
    };
    eprint!("\r{line}");
}

fn main() {
    let args = Args::parse();
    let cancel = Arc::new(AtomicBool::new(false));
    if let Err(err) = ctrlc::set_handler({
        let cancel = cancel.clone();
        move || {
            // 首次 Ctrl-C 请求优雅取消, 再次按下立即退出.
            if cancel.fetch_or(true, Ordering::SeqCst) {
                process::exit(130);
            }
            eprintln!("\n正在取消, 请稍候...");
        }
    }) {
        eprintln!("警告: 无法注册 Ctrl-C 处理: {err}");
    }

    let job = Job {
        input: args.input,
        source: args.source.trim().to_lowercase(),
        target: args.target.trim().to_lowercase(),
        mode: args.mode,
        format: args.format,
        output_dir: args.output_dir,
        asr_model: args.asr_model,
        mt_model: args.mt_model,
    };
    eprintln!(
        "字幕任务: {} ({} → {})",
        job.input.display(),
        if job.source == "auto" {
            "自动检测"
        } else {
            job.source.as_str()
        },
        job.target
    );

    let result = run(&job, &cancel, &progress);
    eprintln!();
    match result {
        Ok(path) => println!("{}", path.display()),
        Err(err) => {
            if cancel.load(Ordering::SeqCst) {
                eprintln!("已取消");
                process::exit(130);
            }
            eprintln!("错误: {err:#}");
            process::exit(1);
        }
    }
}
