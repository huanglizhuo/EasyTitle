//! EasyTitle 本地字幕工具核心: 模型准备 → 语音识别 → 翻译 → 渲染 → 原子落盘.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Cue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub translation: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    Original,
    Translated,
    Bilingual,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    Srt,
    Vtt,
    Txt,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub input: PathBuf,
    pub source: String, // auto or ISO 639-1
    pub target: String, // ISO 639-1
    pub mode: Mode,
    pub format: Format,
    pub output_dir: Option<PathBuf>, // None = beside input
    pub asr_model: Option<PathBuf>,  // None = default Q8
    pub mt_model: Option<PathBuf>,   // None = default Q8
}
pub const SOURCES: &[(&str, &str)] = &[
    ("auto", "自动检测"),
    ("en", "英语"),
    ("zh", "中文"),
    ("ja", "日语"),
    ("ko", "韩语"),
    ("fr", "法语"),
    ("de", "德语"),
    ("es", "西班牙语"),
    ("it", "意大利语"),
    ("pt", "葡萄牙语"),
    ("ar", "阿拉伯语"),
    ("el", "希腊语"),
    ("nl", "荷兰语"),
    ("pl", "波兰语"),
    ("vi", "越南语"),
];
pub const TARGETS: &[(&str, &str)] = &[
    ("zh", "简体中文"),
    ("en", "英语"),
    ("ja", "日语"),
    ("ko", "韩语"),
    ("fr", "法语"),
    ("de", "德语"),
    ("es", "西班牙语"),
    ("it", "意大利语"),
    ("pt", "葡萄牙语"),
    ("ar", "阿拉伯语"),
    ("ru", "俄语"),
    ("vi", "越南语"),
    ("th", "泰语"),
    ("nl", "荷兰语"),
    ("pl", "波兰语"),
    ("el", "希腊语"),
];
pub type Report<'a> = dyn Fn(&str, f32) + Sync + 'a; // Chinese stage text, progress 0..=1

mod models;
mod seen;
pub use models::{
    AsrChoice, DEFAULT_ASR_BYTES, DEFAULT_MT_BYTES, DefaultModelState, ModelError, cached_asr,
    cached_mt, complete_onboarding, default_models_state, ensure_asr, ensure_default_models,
    ensure_models, ensure_mt, model_cache_dir, should_show_onboarding,
};
pub use seen::{extension_seen, mark_extension_seen};

pub fn run(job: &Job, cancel: &AtomicBool, report: &Report<'_>) -> Result<PathBuf> {
    run_with_session(job, &mut None, cancel, report)
}

pub fn run_with_session(
    job: &Job,
    session: &mut Option<translate::TranslatorSession>,
    cancel: &AtomicBool,
    report: &Report<'_>,
) -> Result<PathBuf> {
    let job = &prepare_job(job);
    validate_job(job)?;
    check_cancel(cancel)?;

    // 模型准备: 子阶段 0..1 映射到全局 0.00–0.10 (模型已就绪时同样走完 0..1).
    let (asr_model, mt_model) =
        ensure_models(job, cancel, &|t, p| report(t, lerp(0.0, 0.1, p))).context("模型准备失败")?;
    check_cancel(cancel)?;

    let skip_translate = job.mode == Mode::Original;
    // 语音识别: 全局 0.10–0.90 (跳过翻译时) 或 0.10–0.65.
    let rec_hi = if skip_translate { 0.9 } else { 0.65 };
    let mut cues = recognize::recognize(job, &asr_model, cancel, &|t, p| {
        report(t, lerp(0.1, rec_hi, p))
    })
    .context("语音识别失败")?;
    ensure!(!cues.is_empty(), "未识别到语音，请检查音轨和视频语言");
    report("语音识别", rec_hi);
    check_cancel(cancel)?;

    if skip_translate {
        *session = None;
        report("跳过翻译", 0.9);
    } else {
        let mt_model = mt_model.as_deref().context("翻译模型不可用")?;
        let current = ensure_session(session, mt_model, cancel, &|t, p| {
            report(t, lerp(0.65, 0.9, p))
        })?;
        let result = current.translate(&mut cues, &job.target, cancel, &|t, p| {
            report(t, lerp(0.65, 0.9, p))
        });
        if result.is_err() && cancel.load(Ordering::Relaxed) {
            *session = None;
        }
        result.context("翻译失败")?;
        report("翻译", 0.9);
    }
    check_cancel(cancel)?;
    render_and_write(job, &cues, report)
}

/// Reuses `session` if it serves `model` and its server is alive, else replaces it
/// (the old server is stopped before the new one starts).
pub fn ensure_session<'a>(
    session: &'a mut Option<translate::TranslatorSession>,
    model: &Path,
    cancel: &AtomicBool,
    report: &Report<'_>,
) -> Result<&'a translate::TranslatorSession> {
    ensure_session_observed(session, model, cancel, report, &|_| {})
}

/// `ensure_session`, telling `on_spawn` the PID of a newly started server before
/// its model loads.
pub fn ensure_session_observed<'a>(
    session: &'a mut Option<translate::TranslatorSession>,
    model: &Path,
    cancel: &AtomicBool,
    report: &Report<'_>,
    on_spawn: &dyn Fn(u32),
) -> Result<&'a translate::TranslatorSession> {
    let reusable = session
        .as_mut()
        .is_some_and(|current| current.matches_model(model) && current.is_alive());
    if !reusable {
        *session = None;
    }
    Ok(match session {
        Some(current) => current,
        None => session.insert(translate::TranslatorSession::start_observed(
            model,
            translate::configured_mt_slots(),
            cancel,
            report,
            on_spawn,
        )?),
    })
}

pub fn prepare_job(job: &Job) -> Job {
    let mut job = job.clone();
    if job.source == job.target {
        job.mode = Mode::Original;
    }
    if job.mode == Mode::Original {
        job.mt_model = None;
    }
    job
}

pub fn render_and_write(job: &Job, cues: &[Cue], report: &Report<'_>) -> Result<PathBuf> {
    report("生成字幕", 0.95);
    let content = subtitle::render(cues, job.mode, job.format).context("字幕生成失败")?;
    let dir = output_dir(job)?;
    let base = output_base(job, cues);
    let path = atomic_write(&dir, &base, ext_of(job.format), &content)
        .with_context(|| format!("无法写入 {}", dir.display()))?;
    report("完成", 1.0);
    Ok(path)
}

pub fn resolve_bin(name: &str) -> PathBuf {
    // 依序搜索: TR_BIN_DIR, 可执行文件所在目录, 项目 .local/bin, PATH, Homebrew, 数据目录.
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(value) = std::env::var_os("TR_BIN_DIR") {
        dirs.extend(std::env::split_paths(&value));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        dirs.push(dir.to_path_buf());
    }
    dirs.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.local/bin"));
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    let fallback = data_dir().join("bin");
    dirs.push(fallback.clone());

    for dir in &dirs {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    fallback.join(name)
}

pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TR_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    home.join("Library/Application Support/EasyTitle")
}

pub mod recognize; // pub fn recognize(job: &Job, model: &std::path::Path, cancel: &AtomicBool, report: &Report<'_>) -> Result<Vec<Cue>> // progress 0..1
pub mod subtitle; // pub fn parse_asr(json: &str) -> Result<Vec<Cue>>; pub fn render(cues: &[Cue], mode: Mode, format: Format) -> Result<String>
pub mod sys_mem;
pub mod translate; // pub fn translate(cues: &mut [Cue], model: &std::path::Path, target: &str, cancel: &AtomicBool, report: &Report<'_>) -> Result<()> // progress 0..1

pub fn validate_job(job: &Job) -> Result<()> {
    ensure!(
        job.input.is_file(),
        "输入文件不存在: {}",
        job.input.display()
    );
    ensure!(
        job.source == "auto" || SOURCES.iter().any(|(c, _)| *c == job.source),
        "不支持的源语言: {} (可选: {})",
        job.source,
        codes(SOURCES)
    );
    ensure!(
        TARGETS.iter().any(|(c, _)| *c == job.target),
        "不支持的目标语言: {} (可选: {})",
        job.target,
        codes(TARGETS)
    );
    if let Some(model) = &job.asr_model {
        ensure!(model.is_file(), "ASR 模型文件不存在: {}", model.display());
    }
    if let Some(model) = &job.mt_model {
        ensure!(model.is_file(), "翻译模型文件不存在: {}", model.display());
    }
    Ok(())
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("已取消");
    }
    Ok(())
}

fn lerp(lo: f32, hi: f32, p: f32) -> f32 {
    lo + (hi - lo) * p.clamp(0.0, 1.0)
}

fn codes(list: &[(&str, &str)]) -> String {
    list.iter().map(|(c, _)| *c).collect::<Vec<_>>().join(", ")
}

fn output_dir(job: &Job) -> Result<PathBuf> {
    match &job.output_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("无法创建输出目录: {}", dir.display()))?;
            Ok(dir.clone())
        }
        None => Ok(job
            .input
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))),
    }
}

// 输出文件名: film.zh.srt / film.en-zh.srt / film.ja.srt
fn output_base(job: &Job, cues: &[Cue]) -> String {
    let stem = job
        .input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "subtitle".to_string());
    let source = if job.source == "auto" {
        detect_lang(cues)
    } else {
        job.source.as_str()
    };
    match job.mode {
        Mode::Original => format!("{stem}.{source}"),
        Mode::Translated => format!("{stem}.{}", job.target),
        Mode::Bilingual => format!("{stem}.{source}-{}", job.target),
    }
}

// 未显式指定源语言时, 依据文本粗略推断语言标记 (仅用于命名).
pub fn detect_lang(cues: &[Cue]) -> &'static str {
    let (mut kana, mut hangul, mut han) = (0u32, 0u32, 0u32);
    for cue in cues {
        for ch in cue.text.chars() {
            match ch {
                '\u{3041}'..='\u{30FF}' => kana += 1,
                '\u{AC00}'..='\u{D7A3}' => hangul += 1,
                '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' => {
                    han += 1
                }
                _ => {}
            }
        }
    }
    if kana > 0 {
        "ja"
    } else if hangul > 0 {
        "ko"
    } else if han > 0 {
        "zh"
    } else {
        // CrispASR reports "auto" in this mode. Latin script alone cannot identify a language.
        "auto"
    }
}

fn ext_of(format: Format) -> &'static str {
    match format {
        Format::Srt => "srt",
        Format::Vtt => "vtt",
        Format::Txt => "txt",
    }
}

// 原子写入且绝不覆盖既有文件 (含输入文件): 依次尝试 film.zh.srt, film.zh.2.srt, ...
fn atomic_write(dir: &Path, base: &str, ext: &str, contents: &str) -> Result<PathBuf> {
    for n in 1..1000u32 {
        let file_name = if n == 1 {
            format!("{base}.{ext}")
        } else {
            format!("{base}.{n}.{ext}")
        };
        let target = dir.join(&file_name);
        if target.exists() {
            continue;
        }
        let mut tmp = tempfile::Builder::new()
            .prefix(".tr-")
            .suffix(".tmp")
            .tempfile_in(dir)
            .with_context(|| format!("无法在 {} 创建临时文件", dir.display()))?;
        tmp.write_all(contents.as_bytes())
            .and_then(|_| tmp.flush())
            .with_context(|| format!("写入 {} 失败", file_name))?;
        match tmp.persist_noclobber(&target) {
            Ok(_file) => return Ok(target),
            Err(err) => {
                if err.error.kind() == std::io::ErrorKind::AlreadyExists {
                    continue; // 命名冲突, 换下一个文件名 (临时文件随 drop 删除)
                }
                return Err(anyhow::Error::from(err.error)
                    .context(format!("无法保存 {}", target.display())));
            }
        }
    }
    bail!(
        "候选输出文件名均被占用: {}",
        dir.join(format!("{base}.{ext}")).display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(mode: Mode, source: &str, target: &str, input: &str) -> Job {
        Job {
            input: PathBuf::from(input),
            source: source.to_string(),
            target: target.to_string(),
            mode,
            format: Format::Srt,
            output_dir: None,
            asr_model: None,
            mt_model: None,
        }
    }

    fn cue(text: &str) -> Vec<Cue> {
        vec![Cue {
            start_ms: 0,
            end_ms: 1000,
            text: text.to_string(),
            translation: None,
        }]
    }

    #[test]
    fn atomic_write_creates_free_name() {
        let dir = tempfile::tempdir().unwrap();
        let out = atomic_write(dir.path(), "film.zh", "srt", "A").unwrap();
        assert_eq!(out.file_name().unwrap().to_str().unwrap(), "film.zh.srt");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "A");
    }

    #[test]
    fn atomic_write_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("film.zh.srt");
        std::fs::write(&existing, "SENTINEL").unwrap();
        let out = atomic_write(dir.path(), "film.zh", "srt", "NEW").unwrap();
        assert_eq!(out.file_name().unwrap().to_str().unwrap(), "film.zh.2.srt");
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "SENTINEL");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "NEW");
        // 临时文件应被清理, 目录中只留两个输出.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn atomic_write_finds_first_free_slot() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("film.en-zh.srt"), "1").unwrap();
        std::fs::write(dir.path().join("film.en-zh.2.srt"), "2").unwrap();
        let out = atomic_write(dir.path(), "film.en-zh", "srt", "3").unwrap();
        assert_eq!(
            out.file_name().unwrap().to_str().unwrap(),
            "film.en-zh.3.srt"
        );
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "3");
    }

    #[test]
    fn atomic_write_never_touches_input() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("film.srt");
        std::fs::write(&input, "INPUT").unwrap();
        let out = atomic_write(dir.path(), "film", "srt", "OUTPUT").unwrap();
        assert_ne!(out, input);
        assert_eq!(std::fs::read_to_string(&input).unwrap(), "INPUT");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "OUTPUT");
    }

    #[test]
    fn output_names_follow_mode() {
        let en = cue("hello world");
        assert_eq!(
            output_base(&job(Mode::Translated, "auto", "zh", "/m/film.mp4"), &en),
            "film.zh"
        );
        assert_eq!(
            output_base(&job(Mode::Translated, "en", "zh", "/m/film.mp4"), &en),
            "film.zh"
        );
        assert_eq!(
            output_base(&job(Mode::Bilingual, "en", "zh", "/m/film.mp4"), &en),
            "film.en-zh"
        );
        assert_eq!(
            output_base(&job(Mode::Original, "ja", "zh", "/m/film.mp4"), &en),
            "film.ja"
        );
        // 源语言为 auto 时按文本推断语言标记.
        assert_eq!(
            output_base(
                &job(Mode::Original, "auto", "zh", "/m/film.mp4"),
                &cue("你好世界")
            ),
            "film.zh"
        );
        assert_eq!(
            output_base(
                &job(Mode::Bilingual, "auto", "zh", "/m/film.mp4"),
                &cue("こんにちは")
            ),
            "film.ja-zh"
        );
    }

    #[test]
    fn output_dir_defaults_beside_input() {
        assert_eq!(
            output_dir(&job(Mode::Translated, "auto", "zh", "/m/film.mp4")).unwrap(),
            PathBuf::from("/m")
        );
        assert_eq!(
            output_dir(&job(Mode::Translated, "auto", "zh", "film.mp4")).unwrap(),
            PathBuf::from(".")
        );
    }
}
