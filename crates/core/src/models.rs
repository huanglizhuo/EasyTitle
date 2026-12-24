//! 模型管理：默认模型的缓存复用、下载（macOS 系统自带 curl）、校验与原子落盘。
//!
//! [`ensure_models`] 保证任务所需的 ASR / MT 模型就绪：
//! - 新下载的默认模型直接写入 Hugging Face 官方缓存布局（`HF_HUB_CACHE` 或 `HF_HOME/hub` 或
//!   `~/.cache/huggingface/hub` 下的 `blobs/`、`snapshots/`、`refs/`），与 `huggingface_hub` 等工具双向复用；
//! - 查找缓存时同时检查旧版 `data_dir()/models` 目录与 HF 缓存中的其他 revision 快照或同 sha256 blob，
//!   字节数与期望一致即视为命中；
//! - 缺失时通过 `/usr/bin/curl -fL --retry …` 下载到目标 blobs 目录内临时文件（仅允许 HTTPS），
//!   期间轮询临时文件大小汇报进度，收到取消信号立即杀死 curl；
//! - 下载完成后先校验大小与 sha256，再原子发布并建立快照软链接，避免半截文件被误用；
//! - 用户自定义的本地模型只校验文件存在与 GGUF 魔数；
//! - 输出模式为 [`Mode::Original`]、或源语言已明确且与目标语言相同时，跳过翻译模型；
//! - 所有需要处理的模型共同瓜分 0..=1 的总进度。

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

use anyhow::{Context, Error, Result, bail};
use sha2::{Digest, Sha256};
use tempfile::{Builder as TempBuilder, NamedTempFile};

use crate::{Job, Mode, Report};

/// macOS 系统自带 curl 的绝对路径，不依赖第三方安装。
const CURL: &str = "/usr/bin/curl";
/// GGUF 文件头 4 字节魔数。
const GGUF_MAGIC: &[u8; 4] = b"GGUF";
/// 下载期间轮询临时文件大小的间隔（毫秒）。
const POLL_MS: u64 = 400;
/// curl 出错时的自动重试次数 / 重试间隔（秒）/ 连接超时（秒）。
const RETRY: &str = "5";
const RETRY_DELAY: &str = "2";
const CONNECT_TIMEOUT: &str = "30";

/// 一个默认模型的下载与校验信息。
struct ModelSpec<'a> {
    /// 仓库内文件名（即 HF 快照目录下的文件名）。
    file: &'a str,
    /// Hugging Face 仓库 ID（`<org>/<repo>`）。
    repo: &'a str,
    /// 固定下载的 commit sha，对应 HF 快照目录名与 blob 目录布局。
    revision: &'a str,
    /// 汇报进度时使用的中文名称。
    label: &'a str,
    /// 下载地址（仅允许 HTTPS）。
    url: &'a str,
    /// 期望字节数，用于缓存快速路径与下载校验。
    bytes: u64,
    /// 期望 sha256（十六进制，大小写不敏感；同时是 HF blobs 目录下的文件名）。
    sha256: &'a str,
}

const ASR_MODEL: ModelSpec<'static> = ModelSpec {
    file: "cohere-transcribe-2-q8_0.gguf",
    repo: "cstr/cohere-transcribe-2.0-GGUF",
    revision: "22225efed010d41d55c7b6e188111088fab07be4",
    label: "语音识别模型",
    url: "https://huggingface.co/cstr/cohere-transcribe-2.0-GGUF/resolve/22225efed010d41d55c7b6e188111088fab07be4/cohere-transcribe-2-q8_0.gguf",
    bytes: 2_313_732_064,
    sha256: "4f9e7fa9b5af1f4f993d6984f2218ffa38502a8578dc821f99aecefbea561820",
};

const ASR_NANO_MODEL: ModelSpec<'static> = ModelSpec {
    file: "cohere-transcribe-2-nano-q8_0.gguf",
    repo: "cstr/cohere-transcribe-2.0-nano-GGUF",
    revision: "e6ea048e799a67d0d41085ccb48d72f34a6aaecb",
    label: "语音识别模型",
    url: "https://huggingface.co/cstr/cohere-transcribe-2.0-nano-GGUF/resolve/e6ea048e799a67d0d41085ccb48d72f34a6aaecb/cohere-transcribe-2-nano-q8_0.gguf",
    bytes: 504_498_240,
    sha256: "190d17c4cc5eb57cea55d4b8dae41ec1c033c6f7e8a7bd1efcd526d0cc4e9037",
};

/// 默认 ASR 模型的两种选择。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AsrChoice {
    #[default]
    Cohere2B,
    CohereNano,
}

impl AsrChoice {
    /// 该选择的模型下载字节数。
    pub const fn bytes(self) -> u64 {
        self.spec().bytes
    }

    const fn spec(self) -> &'static ModelSpec<'static> {
        match self {
            Self::Cohere2B => &ASR_MODEL,
            Self::CohereNano => &ASR_NANO_MODEL,
        }
    }
}

/// 调用方需要区分处理的模型准备错误（`anyhow::Error::downcast_ref`）；其他错误视为普通下载失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelError {
    Cancelled,
    DiskFull { need_bytes: u64, free_bytes: u64 },
    Offline(String),
    Checksum(String),
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("已取消"),
            Self::DiskFull {
                need_bytes,
                free_bytes,
            } => write!(
                f,
                "磁盘空间不足：需要 {need_bytes} 字节（{:.2} GB），可用 {free_bytes} 字节（{:.2} GB）",
                *need_bytes as f64 / 1e9,
                *free_bytes as f64 / 1e9
            ),
            Self::Offline(msg) | Self::Checksum(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ModelError {}

/// 只读查询所选 ASR 模型的已缓存路径；`None` 表示需要下载。
pub fn cached_asr(choice: AsrChoice) -> Option<PathBuf> {
    locate_cached(&ModelLocations::current(), choice.spec())
}

/// 只读查询翻译模型的已缓存路径；`None` 表示需要下载。
pub fn cached_mt() -> Option<PathBuf> {
    locate_cached(&ModelLocations::current(), &MT_MODEL)
}

/// 返回所选 ASR 模型路径，缺失时下载；`report` 进度为该模型的 0..=1。
pub fn ensure_asr(choice: AsrChoice, cancel: &AtomicBool, report: &Report<'_>) -> Result<PathBuf> {
    check_cancelled(cancel)?;
    ensure_one_cached(
        &ModelLocations::current(),
        choice.spec(),
        cancel,
        report,
        (0.0, 1.0),
    )
}

/// 返回翻译模型路径，缺失时下载；`report` 进度为该模型的 0..=1。
pub fn ensure_mt(cancel: &AtomicBool, report: &Report<'_>) -> Result<PathBuf> {
    check_cancelled(cancel)?;
    ensure_one_cached(
        &ModelLocations::current(),
        &MT_MODEL,
        cancel,
        report,
        (0.0, 1.0),
    )
}

const MT_MODEL: ModelSpec<'static> = ModelSpec {
    file: "Hy-MT3-1.8B-Q8_0.gguf",
    repo: "tencent/Hy-MT3-1.8B-GGUF",
    revision: "02969629feae5b30a9c084179517a5de188f8862",
    label: "翻译模型",
    url: "https://huggingface.co/tencent/Hy-MT3-1.8B-GGUF/resolve/02969629feae5b30a9c084179517a5de188f8862/Hy-MT3-1.8B-Q8_0.gguf",
    bytes: 1_908_528_448,
    sha256: "03e246991a57d31fe01ac203331e032eabd327ffd0098e570411b811f6119af8",
};

const ONBOARDING_MARKER: &str = ".onboarding-completed";
const HF_CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by huggingface_hub.\n# For information about cache directory tags, see:\n#\thttps://bford.info/cachedir/\n";

#[derive(Debug, Clone)]
struct ModelLocations {
    data_dir: PathBuf,
    hf_cache: PathBuf,
}

impl ModelLocations {
    fn current() -> Self {
        Self {
            data_dir: crate::data_dir(),
            hf_cache: hf_cache_dir(),
        }
    }

    fn legacy_dir(&self) -> PathBuf {
        self.data_dir.join("models")
    }
}

pub const DEFAULT_ASR_BYTES: u64 = ASR_MODEL.bytes;
pub const DEFAULT_MT_BYTES: u64 = MT_MODEL.bytes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultModelState {
    pub asr_ready: bool,
    pub mt_ready: bool,
}

/// 默认模型主缓存目录（Hugging Face hub 缓存目录）。
pub fn model_cache_dir() -> PathBuf {
    hf_cache_dir()
}

pub fn default_models_state() -> DefaultModelState {
    default_models_state_in(&ModelLocations::current())
}

/// 首次启动且默认模型未全部就绪、用户也未完成/跳过引导时显示引导页。
pub fn should_show_onboarding() -> bool {
    should_show_onboarding_in(&ModelLocations::current())
}

pub fn complete_onboarding() -> Result<()> {
    complete_onboarding_in(&crate::data_dir())
}

/// 直接准备默认 ASR（以及可选 MT）模型，不依赖具体翻译任务。
/// 总进度按模型字节数加权，已缓存的模型立即复用。
pub fn ensure_default_models(
    need_mt: bool,
    cancel: &AtomicBool,
    report: &Report<'_>,
) -> Result<()> {
    ensure_default_models_in(&ModelLocations::current(), need_mt, cancel, report)
}

fn resolve_hf_cache_dir(
    hub_env: Option<std::ffi::OsString>,
    home_env: Option<std::ffi::OsString>,
    user_home: Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(dir) = hub_env.filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(home) = home_env.filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join("hub");
    }
    let home = user_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    home.join(".cache/huggingface/hub")
}

fn hf_cache_dir() -> PathBuf {
    resolve_hf_cache_dir(
        std::env::var_os("HF_HUB_CACHE"),
        std::env::var_os("HF_HOME"),
        std::env::var_os("HOME"),
    )
}

fn default_models_state_in(loc: &ModelLocations) -> DefaultModelState {
    DefaultModelState {
        asr_ready: locate_cached(loc, &ASR_MODEL).is_some(),
        mt_ready: locate_cached(loc, &MT_MODEL).is_some(),
    }
}

fn should_show_onboarding_in(loc: &ModelLocations) -> bool {
    let state = default_models_state_in(loc);
    !loc.data_dir.join(ONBOARDING_MARKER).is_file() && !(state.asr_ready && state.mt_ready)
}

fn complete_onboarding_in(base: &Path) -> Result<()> {
    fs::create_dir_all(base)
        .with_context(|| format!("无法创建数据目录：{}", base.display()))?;
    fs::write(base.join(ONBOARDING_MARKER), b"1\n")
        .with_context(|| format!("无法写入引导标记：{}", base.display()))
}

fn ensure_default_models_in(
    loc: &ModelLocations,
    need_mt: bool,
    cancel: &AtomicBool,
    report: &Report<'_>,
) -> Result<()> {
    report("准备模型", 0.0);
    check_cancelled(cancel)?;
    if need_mt {
        let asr_end = ASR_MODEL.bytes as f32 / (ASR_MODEL.bytes + MT_MODEL.bytes) as f32;
        ensure_one_cached(loc, &ASR_MODEL, cancel, report, (0.0, asr_end))?;
        ensure_one_cached(loc, &MT_MODEL, cancel, report, (asr_end, 1.0))?;
    } else {
        ensure_one_cached(loc, &ASR_MODEL, cancel, report, (0.0, 1.0))?;
    }
    report("模型已就绪", 1.0);
    Ok(())
}

/// 确保本次任务需要的模型就绪，返回 `(ASR 模型路径, 翻译模型路径)`。
///
/// 默认模型优先复用旧目录与 HF 缓存中已有的模型，缺失时下载到 HF 共享缓存目录；
/// 翻译模型在输出模式为 `Original` 或源语言已明确且与目标语言相同时返回 `None`。
/// 总进度覆盖所有需要处理的模型，范围 0..=1。取消信号在任何阶段都会被立即响应。
pub fn ensure_models(
    job: &Job,
    cancel: &AtomicBool,
    report: &Report<'_>,
) -> Result<(PathBuf, Option<PathBuf>)> {
    ensure_models_in(
        &ModelLocations::current(),
        &ASR_MODEL,
        &MT_MODEL,
        job,
        cancel,
        report,
    )
}

/// [`ensure_models`] 的可测试内核：`loc` 指定缓存位置，两个 spec 便于测试注入。
fn ensure_models_in(
    loc: &ModelLocations,
    asr_spec: &ModelSpec<'_>,
    mt_spec: &ModelSpec<'_>,
    job: &Job,
    cancel: &AtomicBool,
    report: &Report<'_>,
) -> Result<(PathBuf, Option<PathBuf>)> {
    report("准备模型", 0.0);
    check_cancelled(cancel)?;
    let need_mt = mt_needed(job);
    let span = 1.0 / (1 + usize::from(need_mt)) as f32;

    let asr = match &job.asr_model {
        Some(custom) => validate_local(custom, asr_spec.label, cancel, report, (0.0, span))?,
        None => ensure_one_cached(loc, asr_spec, cancel, report, (0.0, span))?,
    };

    let mt = if need_mt {
        match &job.mt_model {
            Some(custom) => Some(validate_local(
                custom,
                mt_spec.label,
                cancel,
                report,
                (span, 1.0),
            )?),
            None => Some(ensure_one_cached(
                loc,
                mt_spec,
                cancel,
                report,
                (span, 1.0),
            )?),
        }
    } else {
        None
    };

    report("模型就绪", 1.0);
    Ok((asr, mt))
}

/// 是否需要翻译模型：`Original` 模式不需要；源语言已明确（非 auto）且与目标语言相同
///（忽略大小写与首尾空白）时也不需要。
fn mt_needed(job: &Job) -> bool {
    if job.mode == Mode::Original {
        return false;
    }
    let src = job.source.trim().to_ascii_lowercase();
    let explicit = !src.is_empty() && src != "auto";
    let dst = job.target.trim().to_ascii_lowercase();
    !(explicit && src == dst)
}

fn check_cancelled(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ModelError::Cancelled.into());
    }
    Ok(())
}

/// 校验用户自定义的本地模型：必须存在且为 GGUF 文件（魔数校验）。
fn validate_local(
    path: &Path,
    label: &str,
    cancel: &AtomicBool,
    report: &Report<'_>,
    seg: (f32, f32),
) -> Result<PathBuf> {
    check_cancelled(cancel)?;
    report(&format!("校验本地{label}"), (seg.0 + seg.1) / 2.0);
    if !path.is_file() {
        bail!("本地{label}不存在：{}", path.display());
    }
    match read_magic(path) {
        Ok(magic) if magic == *GGUF_MAGIC => {}
        Ok(_) => bail!("本地{label}不是有效的 GGUF 文件：{}", path.display()),
        Err(err) => bail!("无法读取本地{label}：{}（{err}）", path.display()),
    }
    report(&format!("{label}校验通过"), seg.1);
    Ok(path.to_path_buf())
}

/// 读取文件头 4 字节。
fn read_magic(path: &Path) -> std::io::Result<[u8; 4]> {
    let mut file = fs::File::open(path)?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)?;
    Ok(magic)
}

fn repo_cache_dir(hf_cache: &Path, repo: &str) -> PathBuf {
    hf_cache.join(format!("models--{}", repo.replace('/', "--")))
}

fn blob_name(spec: &ModelSpec<'_>) -> String {
    spec.sha256.to_ascii_lowercase()
}

/// 只读查找默认模型缓存：旧版 `data_dir()/models` → 固定 revision 快照 → `refs/main` →
/// 其他快照目录 → 同 sha256 的 HF blob。均只校验字节数，不修改磁盘内容。
fn locate_cached(loc: &ModelLocations, spec: &ModelSpec<'_>) -> Option<PathBuf> {
    let legacy = loc.legacy_dir().join(spec.file);
    if cache_valid(&legacy, spec) {
        return Some(legacy);
    }
    locate_hf_cached(&repo_cache_dir(&loc.hf_cache, spec.repo), spec)
}

fn locate_hf_cached(repo_dir: &Path, spec: &ModelSpec<'_>) -> Option<PathBuf> {
    let snapshots_root = repo_dir.join("snapshots");
    let mut revs: Vec<String> = vec![spec.revision.to_owned()];
    if let Ok(main_rev) = fs::read_to_string(repo_dir.join("refs/main")) {
        let main_rev = main_rev.trim();
        if !main_rev.is_empty() && main_rev != spec.revision {
            revs.push(main_rev.to_owned());
        }
    }
    if let Ok(entries) = fs::read_dir(&snapshots_root) {
        let mut extra: Vec<String> = entries
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        extra.sort();
        for r in extra {
            if !revs.contains(&r) {
                revs.push(r);
            }
        }
    }
    for rev in revs {
        let path = snapshots_root.join(rev).join(spec.file);
        if cache_valid(&path, spec) {
            return Some(path);
        }
    }
    let blob = repo_dir.join("blobs").join(blob_name(spec));
    if cache_valid(&blob, spec) {
        return Some(blob);
    }
    None
}

/// 确保默认模型就绪：命中本地或 HF 缓存则直接复用；否则下载并发布到 HF `blobs/` + `snapshots/`。
/// HF 缓存目录不可创建时回退到旧版 `data_dir()/models` 目录。
fn ensure_one_cached(
    loc: &ModelLocations,
    spec: &ModelSpec<'_>,
    cancel: &AtomicBool,
    report: &Report<'_>,
    seg: (f32, f32),
) -> Result<PathBuf> {
    if let Some(path) = locate_cached(loc, spec) {
        report(&format!("{}已缓存，无需下载", spec.label), seg.1);
        return Ok(path);
    }
    let repo_dir = repo_cache_dir(&loc.hf_cache, spec.repo);
    let blobs = repo_dir.join("blobs");
    let hf_ok = fs::create_dir_all(&blobs).is_ok()
        && fs::create_dir_all(repo_dir.join("snapshots")).is_ok();
    if !hf_ok {
        return ensure_one(&loc.legacy_dir(), spec, cancel, report, seg);
    }
    let tag = loc.hf_cache.join("CACHEDIR.TAG");
    if !tag.exists() {
        let _ = fs::write(tag, HF_CACHEDIR_TAG);
    }

    let tmp = download(spec, &blobs, cancel, report, seg)?;
    report(&format!("校验{}", spec.label), seg.1);
    let blob_path = blobs.join(blob_name(spec));
    finalize(tmp, &blob_path, spec, cancel)?;
    let final_path = match link_hf_snapshot(&repo_dir, spec) {
        Ok(link) => link,
        Err(_) => blob_path, // 软链接不可用时 blob 本身就是完整可读的模型文件
    };
    let refs_main = repo_dir.join("refs/main");
    if !refs_main.exists()
        && let Some(refs) = refs_main.parent()
    {
        let _ = fs::create_dir_all(refs);
        let _ = fs::write(refs_main, spec.revision);
    }
    report(&format!("{}已就绪", spec.label), seg.1);
    Ok(final_path)
}

/// 建立 HF 快照软链接 `snapshots/<revision>/<file> -> ../../blobs/<sha256>`。
fn link_hf_snapshot(repo_dir: &Path, spec: &ModelSpec<'_>) -> Result<PathBuf> {
    let snap_dir = repo_dir.join("snapshots").join(spec.revision);
    fs::create_dir_all(&snap_dir)
        .with_context(|| format!("无法创建快照目录：{}", snap_dir.display()))?;
    let link = snap_dir.join(spec.file);
    if fs::symlink_metadata(&link).is_ok() {
        fs::remove_file(&link)
            .with_context(|| format!("无法替换旧快照链接：{}", link.display()))?;
    }
    std::os::unix::fs::symlink(format!("../../blobs/{}", blob_name(spec)), &link)
        .with_context(|| format!("无法创建模型快照链接：{}", link.display()))?;
    Ok(link)
}

/// 确保某个默认模型就绪：缓存有效则直接复用，否则下载到临时文件、校验后原子发布。
/// `seg` 为该模型占用的总进度区间。
fn ensure_one(
    models_dir: &Path,
    spec: &ModelSpec<'_>,
    cancel: &AtomicBool,
    report: &Report<'_>,
    seg: (f32, f32),
) -> Result<PathBuf> {
    let label = spec.label;
    let final_path = models_dir.join(spec.file);
    if cache_valid(&final_path, spec) {
        report(&format!("{label}已缓存，无需下载"), seg.1);
        return Ok(final_path);
    }
    fs::create_dir_all(models_dir)
        .with_context(|| format!("无法创建模型目录：{}", models_dir.display()))?;
    let tmp = download(spec, models_dir, cancel, report, seg)?;
    report(&format!("校验{label}"), seg.1);
    finalize(tmp, &final_path, spec, cancel)?;
    report(&format!("{label}已就绪"), seg.1);
    Ok(final_path)
}

/// 缓存快速路径：文件存在、是普通文件且字节数与期望完全一致，即视为完整。
fn cache_valid(path: &Path, spec: &ModelSpec<'_>) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.len() == spec.bytes)
        .unwrap_or(false)
}

/// 用系统 curl 将模型下载到 `models_dir` 下的临时文件：
/// 仅允许 HTTPS；按临时文件已写字节数轮询进度；收到取消信号时杀死 curl 并返回错误。
fn download(
    spec: &ModelSpec<'_>,
    models_dir: &Path,
    cancel: &AtomicBool,
    report: &Report<'_>,
    seg: (f32, f32),
) -> Result<NamedTempFile> {
    check_cancelled(cancel)?;
    if !is_https(spec.url) && !is_test_server(spec.url) {
        bail!("仅支持 HTTPS 模型下载地址：{}", spec.url);
    }
    check_space(spec.bytes, free_bytes(models_dir))?;
    report(
        &format!("下载{}（约 {:.1} GB）", spec.label, spec.bytes as f64 / 1e9),
        seg.0,
    );
    let tmp = TempBuilder::new()
        .prefix(&format!(".{}", spec.file))
        .suffix(".part")
        .tempfile_in(models_dir)
        .with_context(|| format!("无法在 {} 中创建临时文件", models_dir.display()))?;
    let protocols = if is_test_server(spec.url) {
        "=http"
    } else {
        "=https"
    };
    let mut command = Command::new(CURL);
    if is_test_server(spec.url) {
        command.args(["--noproxy", "127.0.0.1"]);
    }
    let mut child = command
        .arg("--fail")
        .arg("--location")
        .arg("--retry")
        .arg(RETRY)
        .arg("--retry-delay")
        .arg(RETRY_DELAY)
        .arg("--connect-timeout")
        .arg(CONNECT_TIMEOUT)
        // 双保险：连同重定向也只允许 HTTPS
        .arg("--proto")
        .arg(protocols)
        .arg("--proto-redir")
        .arg(protocols)
        .arg("--silent")
        .arg("--show-error")
        .arg("--output")
        .arg(tmp.path())
        .arg(spec.url)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("无法启动 {}，请确认系统自带的 curl 可用", CURL))?;

    let width = seg.1 - seg.0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ModelError::Cancelled.into());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    // 23 = 写入失败；下载途中磁盘被占满时报告为空间不足。
                    if status.code() == Some(23) {
                        check_space(spec.bytes, free_bytes(models_dir))?;
                    }
                    return Err(curl_error(spec, status.code(), &mut child));
                }
                break;
            }
            Ok(None) => {}
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("无法获取 {} 进程状态：{err}", CURL);
            }
        }
        // 仍在传输：按临时文件已写入的字节数估算进度
        let done = fs::metadata(tmp.path()).map(|meta| meta.len()).unwrap_or(0);
        let frac = (done as f32 / spec.bytes as f32).clamp(0.0, 1.0);
        report(
            &format!("下载{} {:.0}%", spec.label, frac * 100.0),
            seg.0 + width * frac,
        );
        thread::sleep(Duration::from_millis(POLL_MS));
    }
    Ok(tmp)
}

/// 将 curl 的退出码与 stderr 转成友好的中文错误。
fn curl_error(spec: &ModelSpec<'_>, code: Option<i32>, child: &mut Child) -> Error {
    let mut detail = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut detail);
    }
    let detail = detail.trim();
    let hint = curl_hint(code);
    let code_text = code
        .map(|c| c.to_string())
        .unwrap_or_else(|| "被信号终止".into());
    let mut msg = format!(
        "下载{}失败（curl 退出码 {}）：{}",
        spec.label, code_text, hint
    );
    if !detail.is_empty() {
        msg.push(' ');
        msg.push_str(detail);
    }
    // 解析/连接失败、超时、传输中断
    if matches!(code, Some(6 | 7 | 18 | 28 | 35 | 52 | 55 | 56)) {
        return ModelError::Offline(msg).into();
    }
    Error::msg(msg)
}

/// 仅测试构建允许本机明文 HTTP 服务器；发布构建恒为 false。
fn is_test_server(url: &str) -> bool {
    cfg!(test) && url.starts_with("http://127.0.0.1:")
}

/// `dir` 所在卷的可用字节数；无法查询时返回 `None`（不阻止下载）。
fn free_bytes(dir: &Path) -> Option<u64> {
    let out = Command::new("/bin/df").arg("-Pk").arg(dir).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_df(&String::from_utf8_lossy(&out.stdout))
}

/// `df -Pk` 第二行中容量百分比前一列即可用 KiB（文件系统名本身可能含空格）。
fn parse_df(output: &str) -> Option<u64> {
    let fields: Vec<&str> = output.lines().nth(1)?.split_whitespace().collect();
    let capacity = fields.iter().position(|field| field.ends_with('%'))?;
    let kib: u64 = fields.get(capacity.checked_sub(1)?)?.parse().ok()?;
    kib.checked_mul(1024)
}

fn check_space(need_bytes: u64, free: Option<u64>) -> Result<()> {
    match free {
        Some(free_bytes) if free_bytes < need_bytes => Err(ModelError::DiskFull {
            need_bytes,
            free_bytes,
        }
        .into()),
        _ => Ok(()),
    }
}

fn curl_hint(code: Option<i32>) -> &'static str {
    match code {
        Some(6) => "无法解析下载域名，请检查网络后重试",
        Some(7) => "无法连接下载服务器，请检查网络后重试",
        Some(22) => "服务器返回错误状态（如 404），模型地址可能已失效",
        Some(28) => "网络超时，请稍后重试",
        Some(35) | Some(56) | Some(60) => "安全连接中断，请重试",
        _ => "网络异常，请重试",
    }
}

/// 校验临时文件（大小、sha256）后原子改名为最终模型文件。
/// 任一校验失败都会清理临时文件并返回友好错误。
fn finalize(
    tmp: NamedTempFile,
    final_path: &Path,
    spec: &ModelSpec<'_>,
    cancel: &AtomicBool,
) -> Result<()> {
    check_cancelled(cancel)?;
    let size = fs::metadata(tmp.path())
        .with_context(|| format!("无法读取已下载文件：{}", tmp.path().display()))?
        .len();
    if size != spec.bytes {
        return Err(ModelError::Checksum(format!(
            "下载的{}大小不符（期望 {} 字节，实际 {} 字节），模型源可能已变化，请重试",
            spec.label, spec.bytes, size
        ))
        .into());
    }
    if !sha256_hex(tmp.path())?.eq_ignore_ascii_case(spec.sha256) {
        return Err(ModelError::Checksum(format!(
            "下载的{}校验失败（sha256 不匹配），临时文件已清理，请重试",
            spec.label
        ))
        .into());
    }
    tmp.as_file()
        .sync_data()
        .with_context(|| format!("写入磁盘失败：{}", final_path.display()))?;
    tmp.persist(final_path).map_err(|err| {
        Error::msg(format!(
            "保存{}到 {} 失败：{}",
            spec.label,
            final_path.display(),
            err.error
        ))
    })?;
    Ok(())
}

/// 计算文件 sha256，返回小写十六进制。分块读取，大文件不占内存。
fn sha256_hex(path: &Path) -> Result<String> {
    let mut file =
        fs::File::open(path).with_context(|| format!("无法读取文件：{}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("读取文件出错：{}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_hex(hasher.finalize().as_slice()))
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[usize::from(*b >> 4)] as char);
        out.push(HEX[usize::from(*b & 0x0f)] as char);
    }
    out
}

/// 下载地址是否使用 HTTPS（scheme 大小写不敏感）。
fn is_https(url: &str) -> bool {
    match url.split_once("://") {
        Some((scheme, _)) => scheme.eq_ignore_ascii_case("https"),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Format;
    use std::io::Write as _;
    use std::sync::Mutex;
    use tempfile::tempdir;

    fn sink(_: &str, _: f32) {}

    fn job(mode: Mode, source: &str, target: &str) -> Job {
        Job {
            input: PathBuf::from("input.mp4"),
            source: source.into(),
            target: target.into(),
            mode,
            format: Format::Srt,
            output_dir: None,
            asr_model: None,
            mt_model: None,
        }
    }

    /// 生成以 GGUF 魔数开头、共 `total` 字节的内容。
    fn gguf_bytes(total: usize) -> Vec<u8> {
        let mut content = b"GGUF".to_vec();
        content.resize(total, 0);
        content
    }

    fn tiny_spec<'a>(file: &'a str, url: &'a str, sha256: &'a str, bytes: u64) -> ModelSpec<'a> {
        ModelSpec {
            file,
            repo: "test/repo",
            revision: "0123456789abcdef0123456789abcdef01234567",
            url,
            sha256,
            bytes,
            label: "测试模型",
        }
    }

    fn loc_in(base: &Path) -> ModelLocations {
        ModelLocations {
            data_dir: base.to_path_buf(),
            hf_cache: base.join("hf-hub"),
        }
    }

    #[test]
    fn mt_needed_rules() {
        assert!(!mt_needed(&job(Mode::Original, "auto", "zh")));
        assert!(!mt_needed(&job(Mode::Original, "en", "zh")));
        assert!(!mt_needed(&job(Mode::Translated, "en", "en")));
        assert!(!mt_needed(&job(Mode::Bilingual, "EN", "en")));
        assert!(!mt_needed(&job(Mode::Bilingual, " zh ", "ZH")));
        assert!(mt_needed(&job(Mode::Translated, "auto", "zh")));
        assert!(mt_needed(&job(Mode::Translated, "", "zh")));
        assert!(mt_needed(&job(Mode::Bilingual, "en", "zh")));
    }

    #[test]
    fn is_https_only_accepts_https() {
        assert!(is_https("https://huggingface.co/x"));
        assert!(is_https("HTTPS://example.com/x"));
        assert!(!is_https("http://example.com/x"));
        assert!(!is_https("ftp://example.com/x"));
        assert!(!is_https("huggingface.co/x"));
        assert!(!is_https("httpsx"));
    }

    #[test]
    fn sha256_hex_known_vectors() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("f");
        fs::write(&p, b"").unwrap();
        assert_eq!(
            sha256_hex(&p).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        fs::write(&p, b"abc").unwrap();
        assert_eq!(
            sha256_hex(&p).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn cache_valid_requires_exact_size() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("m.gguf");
        let sha = "0".repeat(64);
        let spec = tiny_spec("m.gguf", "https://invalid.test/m.gguf", &sha, 16);
        assert!(!cache_valid(&p, &spec)); // 不存在
        fs::write(&p, gguf_bytes(16)).unwrap();
        assert!(cache_valid(&p, &spec)); // 大小一致
        fs::write(&p, gguf_bytes(15)).unwrap();
        assert!(!cache_valid(&p, &spec)); // 大小不符
    }

    #[test]
    fn validate_local_requires_existing_gguf() {
        let dir = tempdir().unwrap();
        let good = dir.path().join("good.gguf");
        fs::write(&good, gguf_bytes(64)).unwrap();
        let bad = dir.path().join("bad.gguf");
        fs::write(&bad, b"plain text, not a model").unwrap();
        let cancel = AtomicBool::new(false);
        assert_eq!(
            validate_local(&good, "语音识别模型", &cancel, &sink, (0.0, 1.0)).unwrap(),
            good
        );
        let err = validate_local(&bad, "语音识别模型", &cancel, &sink, (0.0, 1.0)).unwrap_err();
        assert!(format!("{err}").contains("GGUF"), "{err}");
        let missing = dir.path().join("none.gguf");
        let err = validate_local(&missing, "语音识别模型", &cancel, &sink, (0.0, 1.0)).unwrap_err();
        assert!(format!("{err}").contains("不存在"), "{err}");
    }

    #[test]
    fn ensure_one_reuses_cache() {
        let dir = tempdir().unwrap();
        let models = dir.path().join("models");
        fs::create_dir_all(&models).unwrap();
        fs::write(models.join("m.gguf"), gguf_bytes(16)).unwrap();
        let sha = sha256_hex(&models.join("m.gguf")).unwrap();
        let spec = tiny_spec("m.gguf", "https://invalid.test/m.gguf", &sha, 16);
        let cancel = AtomicBool::new(false);
        let path = ensure_one(&models, &spec, &cancel, &sink, (0.0, 1.0)).unwrap();
        assert_eq!(path, models.join("m.gguf"));
    }

    #[test]
    fn ensure_one_cancels_before_download() {
        let dir = tempdir().unwrap();
        let models = dir.path().join("models");
        let sha = "0".repeat(64);
        let spec = tiny_spec("m.gguf", "https://invalid.test/m.gguf", &sha, 16);
        let cancel = AtomicBool::new(true);
        let err = ensure_one(&models, &spec, &cancel, &sink, (0.0, 1.0)).unwrap_err();
        assert!(format!("{err}").contains("取消"), "{err}");
    }

    #[test]
    fn ensure_one_rejects_non_https_url() {
        let dir = tempdir().unwrap();
        let models = dir.path().join("models");
        let sha = "0".repeat(64);
        let spec = tiny_spec("m.gguf", "http://invalid.test/m.gguf", &sha, 16);
        let cancel = AtomicBool::new(false);
        let err = ensure_one(&models, &spec, &cancel, &sink, (0.0, 1.0)).unwrap_err();
        assert!(format!("{err}").contains("HTTPS"), "{err}");
    }

    #[test]
    fn finalize_publishes_verified_file() {
        let dir = tempdir().unwrap();
        let content = gguf_bytes(64);
        let tmp = NamedTempFile::new_in(dir.path()).unwrap();
        tmp.as_file().write_all(&content).unwrap();
        let sha = sha256_hex(tmp.path()).unwrap();
        let spec = tiny_spec(
            "f.gguf",
            "https://invalid.test/f.gguf",
            &sha,
            content.len() as u64,
        );
        let final_path = dir.path().join("f.gguf");
        let cancel = AtomicBool::new(false);
        finalize(tmp, &final_path, &spec, &cancel).unwrap();
        assert_eq!(fs::read(&final_path).unwrap(), content);
    }

    #[test]
    fn finalize_rejects_wrong_sha_and_removes_temp() {
        let dir = tempdir().unwrap();
        let tmp = NamedTempFile::new_in(dir.path()).unwrap();
        tmp.as_file().write_all(&gguf_bytes(64)).unwrap();
        let tmp_path = tmp.path().to_path_buf();
        let wrong = "0".repeat(64);
        let spec = tiny_spec("f.gguf", "https://invalid.test/f.gguf", &wrong, 64);
        let final_path = dir.path().join("f.gguf");
        let cancel = AtomicBool::new(false);
        let err = finalize(tmp, &final_path, &spec, &cancel).unwrap_err();
        assert!(format!("{err}").contains("sha256"), "{err}");
        assert!(!tmp_path.exists());
    }

    #[test]
    fn finalize_rejects_wrong_size() {
        let dir = tempdir().unwrap();
        let tmp = NamedTempFile::new_in(dir.path()).unwrap();
        tmp.as_file().write_all(&gguf_bytes(64)).unwrap();
        let sha = sha256_hex(tmp.path()).unwrap();
        let spec = tiny_spec("f.gguf", "https://invalid.test/f.gguf", &sha, 999);
        let final_path = dir.path().join("f.gguf");
        let cancel = AtomicBool::new(false);
        let err = finalize(tmp, &final_path, &spec, &cancel).unwrap_err();
        assert!(format!("{err}").contains("大小"), "{err}");
    }

    #[test]
    fn onboarding_marker_and_show_rules() {
        let dir = tempdir().unwrap();
        let loc = loc_in(dir.path());
        assert!(should_show_onboarding_in(&loc));
        let models = dir.path().join("models");
        fs::create_dir_all(&models).unwrap();
        let asr = fs::File::create(models.join(ASR_MODEL.file)).unwrap();
        asr.set_len(ASR_MODEL.bytes).unwrap();
        assert!(should_show_onboarding_in(&loc)); // only ASR cached

        let mt = fs::File::create(models.join(MT_MODEL.file)).unwrap();
        mt.set_len(MT_MODEL.bytes).unwrap();
        assert!(!should_show_onboarding_in(&loc)); // both cached

        fs::remove_file(models.join(MT_MODEL.file)).unwrap();
        assert!(should_show_onboarding_in(&loc));
        complete_onboarding_in(dir.path()).unwrap();
        assert!(!should_show_onboarding_in(&loc)); // dismissed persists
    }

    #[test]
    fn ensure_default_models_in_reuses_sparse_cache() {
        let dir = tempdir().unwrap();
        let models = dir.path().join("models");
        fs::create_dir_all(&models).unwrap();
        for (file, bytes) in [(ASR_MODEL.file, ASR_MODEL.bytes), (MT_MODEL.file, MT_MODEL.bytes)] {
            fs::File::create(models.join(file)).unwrap().set_len(bytes).unwrap();
        }
        let loc = loc_in(dir.path());
        let cancel = AtomicBool::new(false);
        let last = Mutex::new(-1.0f32);
        let report = |_: &str, p: f32| {
            let mut l = last.lock().unwrap();
            if p > *l {
                *l = p;
            }
        };
        ensure_default_models_in(&loc, true, &cancel, &report).unwrap();
        assert!((*last.lock().unwrap() - 1.0).abs() < f32::EPSILON);

        let cancel_yes = AtomicBool::new(true);
        assert!(ensure_default_models_in(&loc, true, &cancel_yes, &sink).is_err());
    }

    #[test]
    fn hf_cache_dir_env_resolution() {
        use std::ffi::OsString;
        let p = |s: &str| Some(OsString::from(s));
        assert_eq!(
            resolve_hf_cache_dir(p("/custom/hub"), p("/hfhome"), p("/home/u")),
            PathBuf::from("/custom/hub")
        );
        assert_eq!(
            resolve_hf_cache_dir(p(""), p("/hfhome"), p("/home/u")),
            PathBuf::from("/hfhome/hub")
        );
        assert_eq!(
            resolve_hf_cache_dir(None, p(""), p("/home/u")),
            PathBuf::from("/home/u/.cache/huggingface/hub")
        );
        assert_eq!(
            resolve_hf_cache_dir(None, None, None),
            PathBuf::from("/.cache/huggingface/hub")
        );
    }

    #[test]
    fn hf_cache_lookup_across_revisions_blobs_and_legacy() {
        let dir = tempdir().unwrap();
        let loc = loc_in(dir.path());
        let content = gguf_bytes(64);
        let tmp = NamedTempFile::new_in(dir.path()).unwrap();
        tmp.as_file().write_all(&content).unwrap();
        let sha = sha256_hex(tmp.path()).unwrap();
        let spec = tiny_spec("m.gguf", "https://invalid.test/m.gguf", &sha, 64);

        let repo_dir = repo_cache_dir(&loc.hf_cache, spec.repo);
        assert_eq!(
            repo_dir.file_name().unwrap().to_str().unwrap(),
            "models--test--repo"
        );
        let blobs = repo_dir.join("blobs");
        fs::create_dir_all(&blobs).unwrap();

        // 1) blob 存在但无快照软链接：直接命中 blob，不触发网络下载
        let blob_path = blobs.join(&sha);
        fs::write(&blob_path, &content).unwrap();
        let cancel = AtomicBool::new(false);
        let found = ensure_one_cached(&loc, &spec, &cancel, &sink, (0.0, 1.0)).unwrap();
        assert_eq!(found, blob_path);

        // 2) 快照在另一个 commit 下 + refs/main 指向它：优先返回快照路径
        let other_rev = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let other_snap = repo_dir.join("snapshots").join(other_rev);
        fs::create_dir_all(&other_snap).unwrap();
        std::os::unix::fs::symlink(format!("../../blobs/{sha}"), other_snap.join("m.gguf")).unwrap();
        fs::create_dir_all(repo_dir.join("refs")).unwrap();
        fs::write(repo_dir.join("refs/main"), other_rev).unwrap();
        assert_eq!(locate_cached(&loc, &spec).unwrap(), other_snap.join("m.gguf"));

        // 3) refs/main 指向的目录里没有该文件时，也能扫描到其他 revision 快照
        fs::write(repo_dir.join("refs/main"), "cccccccccccccccccccccccccccccccccccccccc").unwrap();
        assert_eq!(locate_cached(&loc, &spec).unwrap(), other_snap.join("m.gguf"));

        // 4) 旧版目录中的模型优先级最高
        let legacy = loc.legacy_dir();
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("m.gguf"), &content).unwrap();
        assert_eq!(locate_cached(&loc, &spec).unwrap(), legacy.join("m.gguf"));
    }

    #[test]
    fn hf_publish_layout_links_snapshot_and_onboarding_recognizes_it() {
        let dir = tempdir().unwrap();
        let loc = loc_in(dir.path());
        let content = gguf_bytes(64);
        let repo_dir = repo_cache_dir(&loc.hf_cache, ASR_MODEL.repo);
        let blobs = repo_dir.join("blobs");
        fs::create_dir_all(&blobs).unwrap();

        // 直接校验真实 spec 的 blob 命名/软链接规则（使用 tiny_spec 的 64 字节小文件测 IO）
        let tmp = NamedTempFile::new_in(&blobs).unwrap();
        tmp.as_file().write_all(&content).unwrap();
        let sha = sha256_hex(tmp.path()).unwrap();
        let spec = tiny_spec("m.gguf", "https://invalid.test/m.gguf", &sha, 64);
        let blob_final = blobs.join(blob_name(&spec));
        let cancel = AtomicBool::new(false);
        finalize(tmp, &blob_final, &spec, &cancel).unwrap();
        let link = link_hf_snapshot(&repo_dir, &spec).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(
            fs::read_link(&link).unwrap(),
            PathBuf::from(format!("../../blobs/{sha}"))
        );
        assert_eq!(fs::read(&link).unwrap(), content);

        // 默认模型快照若在 HF 缓存中就绪，onboarding 不显示（用稀疏文件匹配真实字节数）
        for s in [&ASR_MODEL, &MT_MODEL] {
            let rdir = repo_cache_dir(&loc.hf_cache, s.repo);
            let bdir = rdir.join("blobs");
            fs::create_dir_all(&bdir).unwrap();
            let bpath = bdir.join(blob_name(s));
            fs::File::create(&bpath).unwrap().set_len(s.bytes).unwrap();
            let sdir = rdir.join("snapshots").join(s.revision);
            fs::create_dir_all(&sdir).unwrap();
            std::os::unix::fs::symlink(
                format!("../../blobs/{}", blob_name(s)),
                sdir.join(s.file),
            )
            .unwrap();
        }
        assert_eq!(
            default_models_state_in(&loc),
            DefaultModelState { asr_ready: true, mt_ready: true }
        );
        assert!(!should_show_onboarding_in(&loc));
    }

    #[test]
    fn curl_hint_maps_common_codes() {
        assert!(curl_hint(Some(6)).contains("域名"));
        assert!(curl_hint(Some(22)).contains("404"));
        assert!(!curl_hint(None).is_empty());
        assert!(!curl_hint(Some(123)).is_empty());
    }

    #[test]
    fn ensure_models_in_end_to_end_from_cache() {
        let dir = tempdir().unwrap();
        let models = dir.path().join("models");
        fs::create_dir_all(&models).unwrap();
        fs::write(models.join("asr.gguf"), gguf_bytes(32)).unwrap();
        fs::write(models.join("mt.gguf"), gguf_bytes(48)).unwrap();
        let asr_sha = sha256_hex(&models.join("asr.gguf")).unwrap();
        let mt_sha = sha256_hex(&models.join("mt.gguf")).unwrap();
        let asr_spec = tiny_spec("asr.gguf", "https://invalid.test/asr.gguf", &asr_sha, 32);
        let mt_spec = tiny_spec("mt.gguf", "https://invalid.test/mt.gguf", &mt_sha, 48);
        let cancel = AtomicBool::new(false);
        let last = Mutex::new(-1.0f32);
        let report = |_: &str, p: f32| {
            let mut g = last.lock().unwrap();
            if p > *g {
                *g = p;
            }
        };
        let (asr, mt) = ensure_models_in(
            &loc_in(dir.path()),
            &asr_spec,
            &mt_spec,
            &job(Mode::Bilingual, "auto", "zh"),
            &cancel,
            &report,
        )
        .unwrap();
        assert_eq!(asr, models.join("asr.gguf"));
        assert_eq!(mt, Some(models.join("mt.gguf")));
        assert!((*last.lock().unwrap() - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn ensure_models_in_skips_mt_when_not_needed() {
        let dir = tempdir().unwrap();
        let models = dir.path().join("models");
        fs::create_dir_all(&models).unwrap();
        fs::write(models.join("asr.gguf"), gguf_bytes(32)).unwrap();
        let sha = sha256_hex(&models.join("asr.gguf")).unwrap();
        let asr_spec = tiny_spec("asr.gguf", "https://invalid.test/asr.gguf", &sha, 32);
        let mt_spec = tiny_spec("mt.gguf", "https://invalid.test/mt.gguf", &sha, 32);
        let cancel = AtomicBool::new(false);
        for (mode, source, target) in [
            (Mode::Original, "auto", "zh"),
            (Mode::Original, "en", "zh"),
            (Mode::Translated, "en", "en"),
            (Mode::Bilingual, "ZH", "zh"),
        ] {
            let (asr, mt) = ensure_models_in(
                &loc_in(dir.path()),
                &asr_spec,
                &mt_spec,
                &job(mode, source, target),
                &cancel,
                &sink,
            )
            .unwrap();
            assert_eq!(asr, models.join("asr.gguf"));
            assert!(mt.is_none(), "{mode:?} {source}");
        }
    }

    /// 本机单次 HTTP 服务：声明 `declared` 字节、实际发送 `body` 后关闭；`hang` 时保持连接。
    fn serve_once(body: Vec<u8>, declared: usize, hang: bool) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://127.0.0.1:{}/m.gguf",
            listener.local_addr().unwrap().port()
        );
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(&body);
            let _ = stream.flush();
            if hang {
                thread::sleep(Duration::from_secs(10));
            }
        });
        url
    }

    /// 下载必须失败，且缓存里不能留下任何可被认作模型的文件（含临时文件）。
    fn failed_download(url: &str, sha: &str, bytes: u64, cancel: &AtomicBool) -> Error {
        let dir = tempdir().unwrap();
        let loc = loc_in(dir.path());
        let spec = tiny_spec("m.gguf", url, sha, bytes);
        let err = ensure_one_cached(&loc, &spec, cancel, &sink, (0.0, 1.0)).unwrap_err();
        assert!(locate_cached(&loc, &spec).is_none());
        let blobs = repo_cache_dir(&loc.hf_cache, spec.repo).join("blobs");
        assert_eq!(fs::read_dir(blobs).unwrap().count(), 0);
        err
    }

    #[test]
    fn download_publishes_from_local_server() {
        let dir = tempdir().unwrap();
        let content = gguf_bytes(64);
        let reference = dir.path().join("ref");
        fs::write(&reference, &content).unwrap();
        let sha = sha256_hex(&reference).unwrap();
        let url = serve_once(content.clone(), 64, false);
        let spec = tiny_spec("m.gguf", &url, &sha, 64);
        let loc = loc_in(dir.path());
        let cancel = AtomicBool::new(false);
        let path = ensure_one_cached(&loc, &spec, &cancel, &sink, (0.0, 1.0)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), content);
        assert_eq!(locate_cached(&loc, &spec), Some(path));
    }

    #[test]
    fn failed_downloads_leave_nothing_and_are_typed() {
        let sha = "0".repeat(64);
        let go = AtomicBool::new(false);

        // 传输中断
        let url = serve_once(gguf_bytes(32), 64, false);
        let err = failed_download(&url, &sha, 64, &go);
        assert!(
            matches!(err.downcast_ref(), Some(ModelError::Offline(_))),
            "{err}"
        );

        // 服务器完整发送了过短的文件
        let url = serve_once(gguf_bytes(32), 32, false);
        let err = failed_download(&url, &sha, 64, &go);
        assert!(
            matches!(err.downcast_ref(), Some(ModelError::Checksum(_))),
            "{err}"
        );

        // sha256 不匹配
        let url = serve_once(gguf_bytes(64), 64, false);
        let err = failed_download(&url, &sha, 64, &go);
        assert!(
            matches!(err.downcast_ref(), Some(ModelError::Checksum(_))),
            "{err}"
        );

        // 下载途中取消
        let url = serve_once(gguf_bytes(32), 64, true);
        let cancel = AtomicBool::new(false);
        let err = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(600));
                cancel.store(true, Ordering::Relaxed);
            });
            failed_download(&url, &sha, 64, &cancel)
        });
        assert_eq!(err.downcast_ref(), Some(&ModelError::Cancelled), "{err}");
        assert_eq!(err.to_string(), "已取消");

        // 磁盘不足：声明一个任何磁盘都放不下的大小，不会发起请求
        let huge = 1u64 << 60;
        let err = failed_download("https://invalid.test/m.gguf", &sha, huge, &go);
        let Some(&ModelError::DiskFull {
            need_bytes,
            free_bytes,
        }) = err.downcast_ref()
        else {
            panic!("{err}");
        };
        assert_eq!(need_bytes, huge);
        assert!(
            err.to_string().contains(&format!("需要 {huge} 字节")),
            "{err}"
        );
        assert!(
            err.to_string().contains(&format!("可用 {free_bytes} 字节")),
            "{err}"
        );
    }

    #[test]
    fn free_space_parsing_and_check() {
        let out = "Filesystem 1024-blocks Used Available Capacity Mounted on\nmap auto_home 10 4 6 40% /a b\n";
        assert_eq!(parse_df(out), Some(6 * 1024));
        assert_eq!(parse_df("garbage"), None);
        assert!(free_bytes(Path::new("/")).is_some_and(|free| free > 0));
        assert!(check_space(10, Some(10)).is_ok());
        assert!(check_space(10, None).is_ok());
        assert!(check_space(10, Some(9)).is_err());
    }

    #[test]
    fn nano_only_never_requests_2b() {
        assert_eq!(AsrChoice::default(), AsrChoice::Cohere2B);
        assert_eq!(AsrChoice::CohereNano.bytes(), 504_498_240);
        let dir = tempdir().unwrap();
        let loc = loc_in(dir.path());
        fs::create_dir_all(loc.legacy_dir()).unwrap();
        let nano = loc.legacy_dir().join(ASR_NANO_MODEL.file);
        fs::File::create(&nano)
            .unwrap()
            .set_len(ASR_NANO_MODEL.bytes)
            .unwrap();
        let cancel = AtomicBool::new(false);
        let spec = AsrChoice::CohereNano.spec();
        assert_eq!(
            ensure_one_cached(&loc, spec, &cancel, &sink, (0.0, 1.0)).unwrap(),
            nano
        );
        assert!(locate_cached(&loc, AsrChoice::Cohere2B.spec()).is_none());
        assert!(!repo_cache_dir(&loc.hf_cache, ASR_MODEL.repo).exists());
        assert!(ASR_NANO_MODEL.url.ends_with(&format!(
            "{}/resolve/{}/{}",
            ASR_NANO_MODEL.repo, ASR_NANO_MODEL.revision, ASR_NANO_MODEL.file
        )));
    }
}
