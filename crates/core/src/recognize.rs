//! Speech recognition stage: ffmpeg audio extraction + crispasr CLI + disk cache.
//!
//! Progress is reported on 0..=1 (extraction ~0.05, recognition 0.15..0.9,
//! done 1.0). Cancellation is checked between stages and by polling each
//! running child every 50 ms (the child is killed on cancel). Child stdout is
//! discarded and stderr is captured to a file, so no pipe can ever fill up and
//! chatty child output never spams the app log.

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, tempdir};

use crate::{Cue, Job, Report};

/// Cache format identity; bump to invalidate every cached recognition.
const CACHE_VERSION: &str = "asr-cache-v1/cohere_v2";
/// Child-process poll interval for exit and cancellation.
const POLL_MS: u64 = 50;
/// Bytes of captured stderr to include in error messages.
const STDERR_TAIL: u64 = 4096;

/// Cached-file identity: canonical path plus size and mtime.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileId {
    path: String,
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
}

/// Recognize speech in `job.input` with `model`, returning timed cues.
///
/// The language comes from `job.source` ("auto" or an ISO 639-1 code) and is
/// passed to crispasr via `-l`. The recognition JSON is cached under
/// `data_dir()/cache`, keyed by the canonical path/size/mtime of the input and
/// the model, the language, and `CACHE_VERSION`; writes are atomic renames.
pub fn recognize(
    job: &Job,
    model: &Path,
    cancel: &AtomicBool,
    report: &Report<'_>,
) -> Result<Vec<Cue>> {
    let prepared = prepare_audio(job, model, cancel, report)?;
    recognize_prepared(prepared, job, model, cancel, report)
}

pub enum PreparedAudio {
    CacheHit(Vec<Cue>),
    Wav {
        _tmp: tempfile::TempDir,
        wav: PathBuf,
        cache_dir: PathBuf,
        cache_key: String,
    },
}

pub fn prepare_audio(
    job: &Job,
    model: &Path,
    cancel: &AtomicBool,
    report: &Report<'_>,
) -> Result<PreparedAudio> {
    check_cancel(cancel)?;
    report("准备语音识别", 0.02);

    let input_id = file_id(&job.input, "输入")?;
    let model_id = file_id(model, "模型")?;
    let key = cache_key(&input_id, &model_id, &job.source);
    let cache_dir = crate::data_dir().join("cache");

    if let Some(json) = load_cache(&cache_dir, &key)
        && let Ok(cues) = crate::subtitle::parse_asr(&json)
    {
        report("命中识别缓存", 1.0);
        return Ok(PreparedAudio::CacheHit(cues));
    }
    // Corrupt or unparseable cache entry: fall through and recompute.

    let tmp = tempdir().context("无法创建临时目录")?;
    let wav = tmp.path().join("audio16k.wav");

    report("提取音频", 0.05);
    run_logged(
        &crate::resolve_bin("ffmpeg"),
        ffmpeg_args(&job.input, &wav),
        tmp.path(),
        "ffmpeg",
        "音频提取",
        cancel,
    )?;
    check_cancel(cancel)?;
    Ok(PreparedAudio::Wav {
        _tmp: tmp,
        wav,
        cache_dir,
        cache_key: key,
    })
}

pub fn recognize_prepared(
    prepared: PreparedAudio,
    job: &Job,
    model: &Path,
    cancel: &AtomicBool,
    report: &Report<'_>,
) -> Result<Vec<Cue>> {
    let (tmp, wav, cache_dir, cache_key) = match prepared {
        PreparedAudio::CacheHit(cues) => return Ok(cues),
        PreparedAudio::Wav {
            _tmp: tmp,
            wav,
            cache_dir,
            cache_key,
        } => (tmp, wav, cache_dir, cache_key),
    };

    check_cancel(cancel)?;
    let prefix = tmp.path().join("asr");
    report("语音识别中", 0.15);
    run_logged(
        &crate::resolve_bin("crispasr"),
        asr_args(model, &job.source, &wav, &prefix),
        tmp.path(),
        "crispasr",
        "语音识别",
        cancel,
    )?;

    // Read the produced JSON and cache it before anything else can fail, so a
    // job cancelled at the last moment keeps its expensive result for the next
    // run (cache writes are best-effort and never fail the job).
    let json_path = find_output(tmp.path(), &prefix).ok_or_else(|| {
        anyhow!(
            "crispasr 未生成识别结果文件（前缀 {}），目录内容: [{}]",
            prefix.display(),
            list_dir(tmp.path())
        )
    })?;
    let json = fs::read_to_string(&json_path)
        .with_context(|| format!("无法读取识别结果 {}", json_path.display()))?;
    let _ = save_cache(&cache_dir, &cache_key, &json);

    check_cancel(cancel)?;
    report("解析识别结果", 0.9);
    let cues = crate::subtitle::parse_asr(&json).context("解析识别结果失败")?;
    report("语音识别完成", 1.0);
    Ok(cues)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("已取消");
    }
    Ok(())
}

fn os(s: impl AsRef<OsStr>) -> OsString {
    s.as_ref().to_os_string()
}

fn ffmpeg_args(input: &Path, wav: &Path) -> Vec<OsString> {
    vec![
        os("-hide_banner"),
        os("-loglevel"),
        os("error"),
        os("-nostdin"),
        os("-y"),
        os("-protocol_whitelist"),
        os("file"),
        os("-i"),
        os(input),
        os("-map"),
        os("0:a:0"),
        os("-vn"),
        // Preserve gaps and initial audio delay on the video's presentation timeline.
        os("-af"),
        os("aresample=16000:async=1:first_pts=0"),
        os("-ac"),
        os("1"),
        os("-ar"),
        os("16000"),
        os("-c:a"),
        os("pcm_s16le"),
        os("-f"),
        os("wav"),
        os(wav),
    ]
}

fn asr_args(model: &Path, lang: &str, wav: &Path, prefix: &Path) -> Vec<OsString> {
    vec![
        os("--backend"),
        os("cohere_v2"),
        os("-m"),
        os(model),
        os("-l"),
        os(lang),
        os("-f"),
        os(wav),
        os("-ojf"),
        os("-of"),
        os(prefix),
    ]
}

/// Run `program`, capturing stderr to `<dir>/<tag>.stderr`.
///
/// The child's stdin/stdout are null and its stderr is a plain file, so no
/// pipes exist and the child can never block on a full one. The child is
/// polled every `POLL_MS`; on cancel it is killed and reaped.
fn run_logged(
    program: &Path,
    args: Vec<OsString>,
    dir: &Path,
    tag: &str,
    stage: &str,
    cancel: &AtomicBool,
) -> Result<()> {
    let err_path = dir.join(format!("{tag}.stderr"));
    let err_file = fs::File::create(&err_path)
        .with_context(|| format!("无法创建日志文件 {}", err_path.display()))?;
    let mut child = Command::new(program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(err_file))
        .spawn()
        .map_err(|e| anyhow!("无法启动{stage}（{}）: {e}", program.display()))?;
    let status = wait_polling(&mut child, cancel, stage)?;
    if !status.success() {
        let code = match status.code() {
            Some(c) => format!("退出码 {c}"),
            None => "被信号终止".to_string(),
        };
        bail!("{stage}失败（{code}）{}", stderr_tail(&err_path));
    }
    Ok(())
}

/// Wait for the child while checking `cancel`; kills and reaps on cancel.
fn wait_polling(child: &mut Child, cancel: &AtomicBool, stage: &str) -> Result<ExitStatus> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("已取消（{stage}）");
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => thread::sleep(Duration::from_millis(POLL_MS)),
            Err(e) => bail!("等待{stage}进程时出错: {e}"),
        }
    }
}

/// The last `STDERR_TAIL` bytes of a captured stderr file, ready to append to
/// an error message (empty when absent or empty). Lossy for non-UTF-8 bytes.
fn stderr_tail(path: &Path) -> String {
    let Ok(mut f) = fs::File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if f.seek(SeekFrom::Start(len.saturating_sub(STDERR_TAIL)))
        .is_err()
    {
        return String::new();
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf).trim().to_string();
    if text.is_empty() {
        String::new()
    } else {
        format!(":\n{text}")
    }
}

fn file_id(path: &Path, what: &str) -> Result<FileId> {
    let canonical = fs::canonicalize(path)
        .map_err(|e| anyhow!("无法定位{what}文件 {}: {e}", path.display()))?;
    let md = fs::metadata(&canonical)
        .with_context(|| format!("无法读取{what}文件元数据 {}", canonical.display()))?;
    let since_epoch = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .unwrap_or_default();
    Ok(FileId {
        path: canonical.to_string_lossy().into_owned(),
        size: md.len(),
        mtime_secs: since_epoch.as_secs(),
        mtime_nanos: since_epoch.subsec_nanos(),
    })
}

/// SHA-256 cache key over the cache version, both file identities and the
/// language. Always stable for identical inputs, distinct otherwise.
fn cache_key(input: &FileId, model: &FileId, lang: &str) -> String {
    let mut h = Sha256::new();
    feed(&mut h, CACHE_VERSION);
    feed(&mut h, "input");
    feed(&mut h, &input.path);
    h.update(input.size.to_le_bytes());
    h.update(input.mtime_secs.to_le_bytes());
    h.update(input.mtime_nanos.to_le_bytes());
    feed(&mut h, "model");
    feed(&mut h, &model.path);
    h.update(model.size.to_le_bytes());
    h.update(model.mtime_secs.to_le_bytes());
    h.update(model.mtime_nanos.to_le_bytes());
    feed(&mut h, "lang");
    feed(&mut h, lang);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Length-prefixed feed, so the hashed stream cannot be re-split any other way.
fn feed(h: &mut Sha256, s: &str) {
    h.update((s.len() as u64).to_le_bytes());
    h.update(s.as_bytes());
}

fn cache_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.json"))
}

fn load_cache(dir: &Path, key: &str) -> Option<String> {
    fs::read_to_string(cache_path(dir, key)).ok()
}

/// Atomically write a cache entry: temp file in the same directory, then a
/// rename (readers see either the old or the new complete file).
fn save_cache(dir: &Path, key: &str, json: &str) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("无法创建缓存目录 {}", dir.display()))?;
    let tmp = NamedTempFile::new_in(dir)
        .with_context(|| format!("无法在缓存目录 {} 中创建临时文件", dir.display()))?;
    tmp.as_file().write_all(json.as_bytes())?;
    tmp.persist(cache_path(dir, key))
        .map_err(|e| anyhow!("缓存写入失败: {}", e.error))?;
    Ok(())
}

/// Locate the JSON produced by crispasr for `-of prefix`: `prefix.json`
/// first, then the bare `prefix`, then any `prefix*.json` sibling.
fn find_output(dir: &Path, prefix: &Path) -> Option<PathBuf> {
    let mut exact = OsString::from(prefix.as_os_str());
    exact.push(".json");
    let exact = PathBuf::from(exact);
    if exact.is_file() {
        return Some(exact);
    }
    if prefix.is_file() {
        return Some(prefix.to_path_buf());
    }
    let stem = prefix.file_name()?;
    let mut hits: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p != &exact
                && p.file_name().is_some_and(|n| {
                    let b = n.as_bytes();
                    b.starts_with(stem.as_bytes()) && b.ends_with(b".json")
                })
        })
        .collect();
    hits.sort();
    hits.into_iter().next()
}

fn list_dir(dir: &Path) -> String {
    fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;

    fn fid(path: &str, size: u64, mtime_secs: u64) -> FileId {
        FileId {
            path: path.into(),
            size,
            mtime_secs,
            mtime_nanos: 0,
        }
    }

    #[test]
    fn prepared_cache_hit_bypasses_external_tools() {
        let cues = vec![Cue {
            start_ms: 0,
            end_ms: 1000,
            text: "cached".into(),
            translation: None,
        }];
        let job = Job {
            input: PathBuf::from("not-needed.mp4"),
            source: "en".into(),
            target: "zh".into(),
            mode: crate::Mode::Translated,
            format: crate::Format::Srt,
            output_dir: None,
            asr_model: None,
            mt_model: None,
        };
        let result = recognize_prepared(
            PreparedAudio::CacheHit(cues.clone()),
            &job,
            Path::new("not-needed.gguf"),
            &AtomicBool::new(false),
            &|_, _| {},
        )
        .unwrap();
        assert_eq!(result, cues);
    }

    #[test]
    fn cache_key_is_stable_and_sensitive() {
        let a = fid("/a/b.mp4", 10, 1);
        let m = fid("/models/q8.bin", 20, 2);
        assert_eq!(cache_key(&a, &m, "en"), cache_key(&a, &m, "en"));
        assert_eq!(cache_key(&a, &m, "en").len(), 64); // sha-256 hex
        assert_ne!(cache_key(&a, &m, "en"), cache_key(&a, &m, "zh"));
        assert_ne!(cache_key(&a, &m, "en"), cache_key(&a, &m, "auto"));
        assert_ne!(cache_key(&a, &m, "en"), cache_key(&a, &m, "en "));
        assert_ne!(
            cache_key(&a, &m, "en"),
            cache_key(&fid("/a/b.mp4", 11, 1), &m, "en") // size
        );
        assert_ne!(
            cache_key(&a, &m, "en"),
            cache_key(&fid("/a/b.mp4", 10, 2), &m, "en") // mtime
        );
        assert_ne!(
            cache_key(&a, &m, "en"),
            cache_key(&fid("/a/c.mp4", 10, 1), &m, "en") // path
        );
        assert_ne!(
            cache_key(&a, &m, "en"),
            cache_key(&a, &fid("/models/q8.bin", 20, 3), "en") // model mtime
        );
        assert_ne!(
            cache_key(&a, &m, "en"),
            cache_key(&a, &fid("/models/q9.bin", 20, 2), "en") // model path
        );
    }

    #[test]
    fn cache_roundtrip_and_miss() {
        let dir = tempdir().unwrap();
        let json = "{\"cues\": []}";
        save_cache(dir.path(), "key1", json).unwrap();
        assert_eq!(load_cache(dir.path(), "key1").as_deref(), Some(json));
        assert_eq!(load_cache(dir.path(), "nope"), None);
        // Atomic rename leaves no temp residue, only the final entry.
        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["key1.json".to_string()]);
    }

    #[test]
    fn save_cache_overwrites_previous_entry() {
        let dir = tempdir().unwrap();
        save_cache(dir.path(), "k", "one").unwrap();
        save_cache(dir.path(), "k", "two").unwrap();
        assert_eq!(load_cache(dir.path(), "k").as_deref(), Some("two"));
    }

    #[test]
    fn file_id_missing_file_is_a_clear_error() {
        let err = file_id(Path::new("/definitely/not/here.mp4"), "输入").unwrap_err();
        assert!(err.to_string().contains("输入"), "{err}");
    }

    #[test]
    fn file_id_reads_real_file_with_unicode_name() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("音 频 文件.mp4");
        fs::write(&p, b"hello").unwrap();
        let id = file_id(&p, "输入").unwrap();
        assert_eq!(id.size, 5);
        assert!(id.mtime_secs > 0);
        assert!(id.path.contains("音 频 文件.mp4"));
    }

    #[test]
    fn ffmpeg_and_asr_args_shape() {
        let a = ffmpeg_args(Path::new("/in/电影.mp4"), Path::new("/tmp/a.wav"));
        assert_eq!(
            a,
            [
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-y",
                "-protocol_whitelist",
                "file",
                "-i",
                "/in/电影.mp4",
                "-map",
                "0:a:0",
                "-vn",
                "-af",
                "aresample=16000:async=1:first_pts=0",
                "-ac",
                "1",
                "-ar",
                "16000",
                "-c:a",
                "pcm_s16le",
                "-f",
                "wav",
                "/tmp/a.wav"
            ]
            .iter()
            .map(|s| os(*s))
            .collect::<Vec<_>>()
        );

        let b = asr_args(
            Path::new("/m/模型.bin"),
            "en",
            Path::new("/tmp/a.wav"),
            Path::new("/tmp/p"),
        );
        assert_eq!(
            b,
            [
                "--backend",
                "cohere_v2",
                "-m",
                "/m/模型.bin",
                "-l",
                "en",
                "-f",
                "/tmp/a.wav",
                "-ojf",
                "-of",
                "/tmp/p"
            ]
            .iter()
            .map(|s| os(*s))
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn run_logged_reports_missing_binary() {
        let dir = tempdir().unwrap();
        let cancel = AtomicBool::new(false);
        let err = run_logged(
            Path::new("/nonexistent/binary-xyz"),
            vec![os("-x")],
            dir.path(),
            "t",
            "测试",
            &cancel,
        )
        .unwrap_err();
        assert!(err.to_string().contains("无法启动"), "{err}");
    }

    #[test]
    fn run_logged_success_and_failure() {
        let dir = tempdir().unwrap();
        let cancel = AtomicBool::new(false);
        run_logged(
            Path::new("/usr/bin/true"),
            vec![],
            dir.path(),
            "t1",
            "测试",
            &cancel,
        )
        .unwrap();
        let err = run_logged(
            Path::new("/usr/bin/false"),
            vec![],
            dir.path(),
            "t2",
            "测试",
            &cancel,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("退出码 1"), "{msg}");
    }

    #[test]
    fn run_logged_cancels_promptly() {
        let dir = tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            flag.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        let err = run_logged(
            Path::new("/bin/sleep"),
            vec![os("30")],
            dir.path(),
            "t",
            "长任务",
            &cancel,
        )
        .unwrap_err();
        assert!(err.to_string().contains("已取消"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn stderr_tail_takes_tail_and_handles_missing() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("err.log");
        assert_eq!(stderr_tail(&p), "");
        let big = "x".repeat(STDERR_TAIL as usize + 100);
        fs::write(&p, format!("HEAD\n{big}\nTAIL")).unwrap();
        let t = stderr_tail(&p);
        assert!(t.starts_with(":\n"));
        assert!(t.ends_with("TAIL"));
        assert!(!t.contains("HEAD"));
    }

    #[test]
    fn find_output_discovers_crispasr_json() {
        let dir = tempdir().unwrap();
        let prefix = dir.path().join("asr");
        assert!(find_output(dir.path(), &prefix).is_none());

        let j = dir.path().join("asr.json");
        fs::write(&j, b"{}").unwrap();
        assert_eq!(find_output(dir.path(), &prefix), Some(j.clone()));

        fs::remove_file(&j).unwrap();
        fs::write(&prefix, b"{}").unwrap();
        assert_eq!(find_output(dir.path(), &prefix), Some(prefix.clone()));

        fs::remove_file(&prefix).unwrap();
        let alt = dir.path().join("asr.result.json");
        fs::write(&alt, b"{}").unwrap();
        assert_eq!(find_output(dir.path(), &prefix), Some(alt.clone()));

        // Non-JSON siblings of the prefix must not match.
        fs::remove_file(&alt).unwrap();
        fs::write(dir.path().join("asr.stderr"), b"noise").unwrap();
        fs::write(dir.path().join("audio16k.wav"), b"RIFF").unwrap();
        assert!(find_output(dir.path(), &prefix).is_none());
    }
}
