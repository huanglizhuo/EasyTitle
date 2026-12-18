//! 模型管理：默认模型的缓存复用、下载（macOS 系统自带 curl）、校验与原子落盘。
//!
//! [`ensure_models`] 保证任务所需的 ASR / MT 模型就绪：
//! - 默认模型存放在 [`crate::data_dir`] 的 `models` 子目录；已存在且字节数与期望一致时
//!   直接走缓存快速路径；
//! - 缺失时通过 `/usr/bin/curl -fL --retry …` 下载到同目录临时文件（仅允许 HTTPS），
//!   期间轮询临时文件大小汇报进度，收到取消信号立即杀死 curl；
//! - 下载完成后先校验 sha256，再原子改名发布，避免半截文件被误用；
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
    /// 保存在 models 目录下的文件名。
    file: &'a str,
    /// 汇报进度时使用的中文名称。
    label: &'a str,
    /// 下载地址（仅允许 HTTPS）。
    url: &'a str,
    /// 期望字节数，用于缓存快速路径与下载校验。
    bytes: u64,
    /// 期望 sha256（十六进制，大小写不敏感）。
    sha256: &'a str,
}

const ASR_MODEL: ModelSpec<'static> = ModelSpec {
    file: "cohere-transcribe-2-q8_0.gguf",
    label: "语音识别模型",
    url: "https://huggingface.co/cstr/cohere-transcribe-2.0-GGUF/resolve/22225efed010d41d55c7b6e188111088fab07be4/cohere-transcribe-2-q8_0.gguf",
    bytes: 2_313_732_064,
    sha256: "4f9e7fa9b5af1f4f993d6984f2218ffa38502a8578dc821f99aecefbea561820",
};

const MT_MODEL: ModelSpec<'static> = ModelSpec {
    file: "Hy-MT3-1.8B-Q8_0.gguf",
    label: "翻译模型",
    url: "https://huggingface.co/tencent/Hy-MT3-1.8B-GGUF/resolve/02969629feae5b30a9c084179517a5de188f8862/Hy-MT3-1.8B-Q8_0.gguf",
    bytes: 1_908_528_448,
    sha256: "03e246991a57d31fe01ac203331e032eabd327ffd0098e570411b811f6119af8",
};

/// 确保本次任务需要的模型就绪，返回 `(ASR 模型路径, 翻译模型路径)`。
///
/// 默认模型缺失时下载到 `crate::data_dir()/models`；翻译模型在输出模式为 `Original`、
/// 或源语言已明确且与目标语言相同时返回 `None`。总进度覆盖所有需要处理的模型，
/// 范围 0..=1。取消信号在任何阶段都会被立即响应。
pub fn ensure_models(
    job: &Job,
    cancel: &AtomicBool,
    report: &Report<'_>,
) -> Result<(PathBuf, Option<PathBuf>)> {
    ensure_models_in(
        &crate::data_dir(),
        &ASR_MODEL,
        &MT_MODEL,
        job,
        cancel,
        report,
    )
}

/// [`ensure_models`] 的可测试内核：`base` 为数据目录，两个 spec 便于测试注入。
fn ensure_models_in(
    base: &Path,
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
    let models_dir = base.join("models");

    let asr = match &job.asr_model {
        Some(custom) => validate_local(custom, asr_spec.label, cancel, report, (0.0, span))?,
        None => ensure_one(&models_dir, asr_spec, cancel, report, (0.0, span))?,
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
            None => Some(ensure_one(
                &models_dir,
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
        bail!("已取消");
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
    if !is_https(spec.url) {
        bail!("仅支持 HTTPS 模型下载地址：{}", spec.url);
    }
    report(
        &format!("下载{}（约 {:.1} GB）", spec.label, spec.bytes as f64 / 1e9),
        seg.0,
    );
    let tmp = TempBuilder::new()
        .prefix(&format!(".{}", spec.file))
        .suffix(".part")
        .tempfile_in(models_dir)
        .with_context(|| format!("无法在 {} 中创建临时文件", models_dir.display()))?;
    let mut child = Command::new(CURL)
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
        .arg("=https")
        .arg("--proto-redir")
        .arg("=https")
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
            bail!("已取消");
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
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
    Error::msg(msg)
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
        bail!(
            "下载的{}大小不符（期望 {} 字节，实际 {} 字节），模型源可能已变化，请重试",
            spec.label,
            spec.bytes,
            size
        );
    }
    if !sha256_hex(tmp.path())?.eq_ignore_ascii_case(spec.sha256) {
        bail!(
            "下载的{}校验失败（sha256 不匹配），临时文件已清理，请重试",
            spec.label
        );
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
            url,
            sha256,
            bytes,
            label: "测试模型",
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
            dir.path(),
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
                dir.path(),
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
}
