//! Local subtitle translation through a reusable `llama-server` running
//! Hy-MT3 (default: 1.8B Q8_0 GGUF).
//!
//! The server binds to a random unused loopback port and is polled on `/health`
//! until the model is loaded. Each cue has exactly one `/v1/chat/completions`
//! request, dispatched across the server's slots without changing cue order.
//! The child is killed and reaped when the session drops or cancellation
//! interrupts an in-flight batch.

use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::json;
use ureq::Agent;

use crate::{Cue, Report};

/// Time budget for loading the model (the 1.8B Q8_0 loads in seconds, but be
/// generous with cold caches and slow disks).
const LOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// Timeout for a single `/health` probe.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout for a single completion request, response body included.
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(120);
/// Token cap for one subtitle cue; degenerate output surfaces as an error.
const MAX_TOKENS: u32 = 512;
pub const DEFAULT_MT_SLOTS: usize = 4;

pub fn configured_mt_slots() -> usize {
    std::env::var("TR_MT_SLOTS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_MT_SLOTS)
        .clamp(1, 8)
}

/// ISO 639-1 target code → full English language name. Hy-MT3's official
/// instructions say English prompts take English full language names (not ISO
/// codes); this table covers exactly the codes in [`crate::TARGETS`], in the
/// same order.
const LANG_NAMES: &[(&str, &str)] = &[
    ("zh", "Simplified Chinese"),
    ("en", "English"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("fr", "French"),
    ("de", "German"),
    ("es", "Spanish"),
    ("it", "Italian"),
    ("pt", "Portuguese"),
    ("ar", "Arabic"),
    ("ru", "Russian"),
    ("vi", "Vietnamese"),
    ("th", "Thai"),
    ("nl", "Dutch"),
    ("pl", "Polish"),
    ("el", "Greek"),
];

/// Full English language name for a target code, or `None` if unsupported.
pub fn lang_name(code: &str) -> Option<&'static str> {
    LANG_NAMES.iter().find(|(c, _)| *c == code).map(|(_, n)| *n)
}

/// Hy-MT3 official default-translation prompt (English variant).
fn build_prompt(text: &str, lang: &str) -> String {
    format!(
        "Translate the following text into {lang}. Note that you should only output the \
         translated result without any additional explanation:\n{text}"
    )
}

/// Hy-MT3 official "background information" template for one sentence.
fn context_prompt(text: &str, background: &[&str], lang: &str) -> String {
    format!(
        "[Background Information]\n{}\n\nPlease translate the following text into {lang}, \
         taking the provided background information into consideration.\n\n[Source Text]\n{text}",
        background.join("\n")
    )
}

/// Whether a context translation shows the failure modes seen in phase 0: the
/// background translated too, the previous line repeated, or a leaked label.
fn needs_retry(output: &str, text: &str, previous: Option<&str>) -> bool {
    let labelled = |s: &str| s.starts_with('[') || s.starts_with('【');
    output.contains('\n')
        || previous.is_some_and(|previous| output == previous.trim())
        || (labelled(output) && !labelled(text.trim_start()))
}

/// Context prompt first; one single-sentence attempt if it fails or looks wrong.
/// Without background there is only the single prompt, retried once on error.
fn context_translate(
    text: &str,
    background: &[&str],
    previous: Option<&str>,
    lang: &str,
    cancel: &AtomicBool,
    mut request: impl FnMut(&str) -> Result<String>,
) -> Result<String> {
    let single = build_prompt(text, lang);
    let first = if background.is_empty() {
        request(&single)
    } else {
        request(&context_prompt(text, background, lang))
    };
    match first {
        Ok(out) if background.is_empty() || !needs_retry(&out, text, previous) => Ok(out),
        _ if cancel.load(Ordering::Relaxed) => bail!("任务已取消"),
        _ => request(&single),
    }
}

/// Strip a BOM and surrounding whitespace from model output. Internal line
/// breaks are kept: subtitle cues can be multi-line.
fn clean(s: &str) -> String {
    s.trim_matches('\u{feff}').trim().to_string()
}

/// `/v1/chat/completions` response, trimmed down to what we use.
#[derive(Deserialize)]
struct ChatCompletion {
    #[serde(default)]
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    finish_reason: Option<String>,
    message: Message,
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    content: Option<String>,
}

/// Validate a completion and return the translation text. EOS stopping is
/// handled by the server (chat template); we check that it actually stopped
/// there instead of hitting the token cap or returning nothing.
fn extract_translation(resp: ChatCompletion) -> Result<String> {
    let Some(choice) = resp.choices.into_iter().next() else {
        bail!("翻译响应中没有 choices");
    };
    if choice.finish_reason.as_deref() == Some("length") {
        // EOS was never reached: almost certainly runaway output.
        bail!("翻译未正常结束（达到 max_tokens 上限）");
    }
    let text = clean(&choice.message.content.unwrap_or_default());
    if text.is_empty() {
        bail!("模型返回了空翻译");
    }
    Ok(text)
}

/// Owns the llama-server child so it is always killed and reaped, even when
/// translation bails out on an error or cancellation.
struct ServerGuard {
    child: Mutex<Child>,
}

impl ServerGuard {
    fn child(&self) -> MutexGuard<'_, Child> {
        self.child.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn kill_and_reap(&self) {
        let mut child = self.child();
        if !matches!(child.try_wait(), Ok(Some(_))) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// Pick a random unused loopback port for llama-server to bind.
fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("无法绑定本地回环地址")?;
    Ok(listener.local_addr().context("无法获取本地端口")?.port())
}

/// Start llama-server with the model on the given loopback port.
fn spawn_server(model: &Path, port: u16, slots: usize) -> Result<ServerGuard> {
    let slots = slots.clamp(1, 8);
    let bin = crate::resolve_bin("llama-server");
    let child = Command::new(&bin)
        .arg("--model")
        .arg(model)
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("-c")
        .arg((slots * 1024).max(4096).to_string())
        .arg("-np")
        .arg(slots.to_string())
        .arg("--no-webui")
        .arg("--offline") // nothing beyond loopback
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("无法启动 llama-server（{}）", bin.display()))?;
    Ok(ServerGuard {
        child: Mutex::new(child),
    })
}

/// A ureq agent with a per-request timeout. No proxy is configured (ureq uses
/// none by default) and every URL we build is `127.0.0.1`.
fn agent(timeout: Duration) -> Agent {
    Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .build()
        .new_agent()
}

/// Poll `/health` (503 while loading, 200 once ready) until the server is up,
/// dies, times out, or the job is cancelled.
fn wait_ready(guard: &mut ServerGuard, port: u16, model: &Path, cancel: &AtomicBool) -> Result<()> {
    let url = format!("http://127.0.0.1:{port}/health");
    let http = agent(HEALTH_TIMEOUT);
    let deadline = Instant::now() + LOAD_TIMEOUT;
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("任务已取消");
        }
        let status = guard
            .child()
            .try_wait()
            .context("无法检查 llama-server 状态")?;
        if let Some(status) = status {
            bail!(
                "llama-server 异常退出（{status}），请确认模型文件有效：{}",
                model.display()
            );
        }
        if http.get(&url).call().is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("翻译模型加载超时（{} 秒）", LOAD_TIMEOUT.as_secs());
        }
        thread::sleep(Duration::from_millis(150));
    }
}

/// One completion request for one cue.
fn complete(http: &Agent, port: u16, prompt: &str) -> Result<String> {
    let url = format!("http://127.0.0.1:{port}/v1/chat/completions");
    let body = json!({
        "messages": [{"role": "user", "content": prompt}],
        "temperature": 0.0, // deterministic: same cue, same translation
        "max_tokens": MAX_TOKENS,
        "cache_prompt": true,
        "stream": false,
    });
    let mut resp = http
        .post(&url)
        .send_json(&body)
        .context("发送翻译请求失败")?;
    let parsed: ChatCompletion = resp.body_mut().read_json().context("解析翻译响应失败")?;
    extract_translation(parsed)
}

pub struct TranslatorSession {
    model: PathBuf,
    port: u16,
    slots: usize,
    guard: ServerGuard,
}

impl TranslatorSession {
    pub fn start(
        model: &Path,
        slots: usize,
        cancel: &AtomicBool,
        report: &Report<'_>,
    ) -> Result<Self> {
        Self::start_observed(model, slots, cancel, report, &|_| {})
    }

    /// `start`, telling `on_spawn` the server's PID before the model loads, for
    /// callers that clean up after a crash.
    pub fn start_observed(
        model: &Path,
        slots: usize,
        cancel: &AtomicBool,
        report: &Report<'_>,
        on_spawn: &dyn Fn(u32),
    ) -> Result<Self> {
        if !model.is_file() {
            bail!("翻译模型文件不存在：{}", model.display());
        }
        let slots = slots.clamp(1, 8);
        report("正在启动本地翻译模型…", 0.0);
        let port = free_port()?;
        let mut guard = spawn_server(model, port, slots)?;
        on_spawn(guard.child().id());
        wait_ready(&mut guard, port, model, cancel)?;
        Ok(Self {
            model: model.to_path_buf(),
            port,
            slots,
            guard,
        })
    }

    pub fn matches_model(&self, model: &Path) -> bool {
        self.model == model
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.guard.child().try_wait(), Ok(None))
    }

    pub fn translate(
        &self,
        cues: &mut [Cue],
        target: &str,
        cancel: &AtomicBool,
        report: &Report<'_>,
    ) -> Result<()> {
        let Some(lang) = lang_name(target) else {
            bail!("不支持的目标语言：{target}");
        };
        if cues.is_empty() {
            report("翻译完成", 1.0);
            return Ok(());
        }

        self.interruptible(cancel, || {
            translate_cues(cues, lang, self.port, self.slots, cancel, report)
        })
    }

    /// Translates ONE sentence, using up to a few preceding source sentences as
    /// `background`; `previous` is the last translation, to catch repeats.
    /// Retries once itself. As with `translate`, cancelling kills the server.
    pub fn translate_with_context(
        &self,
        text: &str,
        background: &[&str],
        previous: Option<&str>,
        target: &str,
        cancel: &AtomicBool,
    ) -> Result<String> {
        let Some(lang) = lang_name(target) else {
            bail!("不支持的目标语言：{target}");
        };
        if cancel.load(Ordering::Relaxed) {
            bail!("任务已取消");
        }
        if text.trim().is_empty() {
            return Ok(text.to_string());
        }
        let http = agent(COMPLETION_TIMEOUT);
        self.interruptible(cancel, || {
            context_translate(text, background, previous, lang, cancel, |prompt| {
                complete(&http, self.port, prompt)
            })
        })
    }

    /// Closing this session's child interrupts its in-flight loopback requests.
    fn interruptible<T>(&self, cancel: &AtomicBool, work: impl FnOnce() -> T) -> T {
        thread::scope(|scope| {
            let (done, stopped) = mpsc::channel::<()>();
            scope.spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(Duration::from_millis(50))
                {
                    if cancel.load(Ordering::Relaxed) {
                        self.guard.kill_and_reap();
                        break;
                    }
                }
            });
            let result = work();
            drop(done);
            result
        })
    }
}

/// Translate every cue into `target` (ISO 639-1) with a local Hy-MT3 model,
/// one request per cue, writing each result back to the same cue so the
/// response-to-cue mapping can never drift. `report` receives Chinese stage
/// text and progress in 0..=1.
pub fn translate(
    cues: &mut [Cue],
    model: &Path,
    target: &str,
    cancel: &AtomicBool,
    report: &Report<'_>,
) -> Result<()> {
    let session = TranslatorSession::start(model, configured_mt_slots(), cancel, report)?;
    session.translate(cues, target, cancel, report)
}

fn translate_cues(
    cues: &mut [Cue],
    lang: &str,
    port: u16,
    slots: usize,
    cancel: &AtomicBool,
    report: &Report<'_>,
) -> Result<()> {
    let total = cues.len();
    if total == 0 {
        report("翻译完成", 1.0);
        return Ok(());
    }
    let next_idx = AtomicUsize::new(0);
    let abort = AtomicBool::new(false);
    let done_count = AtomicUsize::new(0);
    let results = Mutex::new(vec![None; total]);
    let first_err = Mutex::new(None);
    let progress_lock = Mutex::new(());
    let workers = slots.min(total).max(1);
    report(&format!("翻译 0/{total}"), 0.0);

    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let http = agent(COMPLETION_TIMEOUT);
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        abort.store(true, Ordering::Relaxed);
                        break;
                    }
                    if abort.load(Ordering::Relaxed) {
                        break;
                    }
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= total {
                        break;
                    }
                    if cues[i].text.trim().is_empty() {
                        results.lock().unwrap()[i] = Some(cues[i].text.clone());
                    } else {
                        let prompt = build_prompt(&cues[i].text, lang);
                        match complete(&http, port, &prompt) {
                            Ok(text) => results.lock().unwrap()[i] = Some(text),
                            Err(err) => {
                                let mut first = first_err.lock().unwrap();
                                if first.is_none() {
                                    *first = Some(err.context(format!(
                                        "第 {}/{} 条字幕翻译失败",
                                        i + 1,
                                        total
                                    )));
                                }
                                abort.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                    let _guard = progress_lock.lock().unwrap();
                    let done = done_count.fetch_add(1, Ordering::Relaxed) + 1;
                    report(&format!("翻译 {done}/{total}"), done as f32 / total as f32);
                }
            });
        }
    });

    for (cue, translation) in cues.iter_mut().zip(results.into_inner().unwrap()) {
        if translation.is_some() {
            cue.translation = translation;
        }
    }
    if cancel.load(Ordering::Relaxed) {
        bail!("任务已取消");
    }
    if let Some(err) = first_err.into_inner().unwrap() {
        return Err(err);
    }
    if abort.load(Ordering::Relaxed) {
        bail!("翻译已中止");
    }
    report("翻译完成", 1.0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpStream,
        sync::{Arc, Mutex},
    };

    struct MockServer {
        port: u16,
        stop: Arc<AtomicBool>,
        requests: Arc<AtomicUsize>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(delay: fn(&str) -> u64, fail: Option<&str>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let stop = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(AtomicUsize::new(0));
            let server_stop = stop.clone();
            let server_requests = requests.clone();
            let fail = fail.map(str::to_owned);
            let handle = thread::spawn(move || {
                for stream in listener.incoming() {
                    if server_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = stream else { break };
                    let fail = fail.clone();
                    let requests = server_requests.clone();
                    thread::spawn(move || serve(stream, delay, fail.as_deref(), requests));
                }
            });
            Self {
                port,
                stop,
                requests,
                handle: Some(handle),
            }
        }

        fn request_count(&self) -> usize {
            self.requests.load(Ordering::Relaxed)
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            if let Some(handle) = self.handle.take() {
                handle.join().unwrap();
            }
        }
    }

    fn serve(
        mut stream: TcpStream,
        delay: fn(&str) -> u64,
        fail: Option<&str>,
        requests: Arc<AtomicUsize>,
    ) {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        let (header_end, content_len) = loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                return;
            }
            data.extend_from_slice(&buf[..n]);
            if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&data[..end]);
                let len = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                break (end + 4, len);
            }
        };
        while data.len() < header_end + content_len {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                return;
            }
            data.extend_from_slice(&buf[..n]);
        }
        let body: serde_json::Value =
            serde_json::from_slice(&data[header_end..header_end + content_len]).unwrap();
        assert_eq!(body["cache_prompt"], true);
        assert_eq!(body["temperature"], 0.0);
        let prompt = body["messages"][0]["content"].as_str().unwrap();
        let source = prompt.rsplit_once('\n').unwrap().1;
        requests.fetch_add(1, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(delay(source)));
        let (status, response) = if fail == Some(source) {
            (
                "500 Internal Server Error",
                json!({"error": "mock failure"}),
            )
        } else {
            (
                "200 OK",
                json!({"choices": [{"finish_reason": "stop", "message": {"content": format!("译:{source}")}}]}),
            )
        };
        let response = serde_json::to_vec(&response).unwrap();
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response.len()
        )
        .unwrap();
        stream.write_all(&response).unwrap();
    }

    fn cues(total: usize) -> Vec<Cue> {
        (0..total)
            .map(|i| Cue {
                start_ms: i as u64 * 1000,
                end_ms: (i as u64 + 1) * 1000,
                text: format!("cue-{i}"),
                translation: None,
            })
            .collect()
    }

    fn reverse_delay(source: &str) -> u64 {
        let i: u64 = source.strip_prefix("cue-").unwrap().parse().unwrap();
        (12 - i) * 15
    }

    fn slow_delay(_: &str) -> u64 {
        400
    }

    fn error_delay(source: &str) -> u64 {
        if source == "bad" { 0 } else { 400 }
    }

    #[test]
    fn every_target_maps_to_a_full_language_name() {
        for (code, _) in crate::TARGETS {
            assert!(lang_name(code).is_some(), "缺少语言名：{code}");
        }
    }

    #[test]
    fn language_names_match_official_english_names() {
        assert_eq!(lang_name("zh"), Some("Simplified Chinese"));
        assert_eq!(lang_name("en"), Some("English"));
        assert_eq!(lang_name("ja"), Some("Japanese"));
        assert_eq!(lang_name("ko"), Some("Korean"));
        assert_eq!(lang_name("el"), Some("Greek"));
        assert_eq!(lang_name("th"), Some("Thai"));
        assert_eq!(lang_name("pt"), Some("Portuguese"));
        assert_eq!(lang_name("xx"), None);
    }

    #[test]
    fn language_names_are_unique() {
        let mut names: Vec<_> = LANG_NAMES.iter().map(|(_, n)| *n).collect();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(before, names.len());
    }

    #[test]
    fn prompt_matches_official_template() {
        assert_eq!(
            build_prompt("Hello", "Chinese"),
            "Translate the following text into Chinese. Note that you should only output the \
             translated result without any additional explanation:\nHello"
        );
    }

    #[test]
    fn prompt_uses_full_name_for_every_target() {
        for (code, _) in crate::TARGETS {
            let name = lang_name(code).unwrap();
            assert!(build_prompt("Hi", name).contains(&format!("into {name}.")));
        }
    }

    #[test]
    fn parses_llama_server_completion() {
        let raw = r#"{"id":"x","model":"m","choices":[{"finish_reason":"stop","index":0,"message":{"role":"assistant","content":"你好，世界"}}]}"#;
        let parsed: ChatCompletion = serde_json::from_str(raw).unwrap();
        assert_eq!(extract_translation(parsed).unwrap(), "你好，世界");
    }

    #[test]
    fn accepts_missing_finish_reason() {
        let raw = r#"{"choices":[{"message":{"content":"Hi"}}]}"#;
        let parsed: ChatCompletion = serde_json::from_str(raw).unwrap();
        assert_eq!(extract_translation(parsed).unwrap(), "Hi");
    }

    #[test]
    fn rejects_bad_completions() {
        for raw in [
            r#"{"choices":[]}"#,
            r#"{"choices":[{"finish_reason":"length","message":{"content":"部分"}}]}"#,
            r#"{"choices":[{"finish_reason":"stop","message":{"content":"   "}}]}"#,
        ] {
            let parsed: ChatCompletion = serde_json::from_str(raw).unwrap();
            assert!(extract_translation(parsed).is_err(), "应当报错：{raw}");
        }
    }

    #[test]
    fn cleans_model_padding() {
        assert_eq!(clean("\u{feff}  你好 \n"), "你好");
    }

    #[test]
    fn keeps_internal_line_breaks() {
        assert_eq!(clean("第一行\n第二行"), "第一行\n第二行");
    }

    #[test]
    fn concurrent_translation_preserves_cue_order_and_progress() {
        let server = MockServer::start(reverse_delay, None);
        let mut cues = cues(12);
        cues.push(Cue {
            start_ms: 12_000,
            end_ms: 13_000,
            text: "  ".into(),
            translation: None,
        });
        let progress = Mutex::new(Vec::new());
        let report = |_: &str, value: f32| progress.lock().unwrap().push(value);
        translate_cues(
            &mut cues,
            "Simplified Chinese",
            server.port,
            4,
            &AtomicBool::new(false),
            &report,
        )
        .unwrap();
        for (i, cue) in cues.iter().take(12).enumerate() {
            assert_eq!(
                cue.translation.as_deref(),
                Some(format!("译:cue-{i}").as_str())
            );
        }
        assert_eq!(cues[12].translation.as_deref(), Some("  "));
        let progress = progress.into_inner().unwrap();
        assert_eq!(progress.last(), Some(&1.0));
        assert!(progress.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    #[test]
    fn translation_error_stops_dispatched_work() {
        let server = MockServer::start(error_delay, Some("bad"));
        let mut cues = cues(20);
        cues[0].text = "bad".into();
        let started = Instant::now();
        let err = translate_cues(
            &mut cues,
            "Simplified Chinese",
            server.port,
            2,
            &AtomicBool::new(false),
            &|_, _| {},
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("第 1/20 条"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(server.request_count() < 20);
    }

    #[test]
    fn translation_cancellation_exits_promptly() {
        let server = MockServer::start(slow_delay, None);
        let mut cues = cues(20);
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            flag.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let err = translate_cues(
            &mut cues,
            "Simplified Chinese",
            server.port,
            4,
            &cancel,
            &|_, _| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("取消"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(server.request_count() < 20);
    }

    #[test]
    fn session_tracks_model_and_own_child_liveness() {
        let child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let mut session = TranslatorSession {
            model: PathBuf::from("/models/mt.gguf"),
            port: 12345,
            slots: 4,
            guard: ServerGuard {
                child: Mutex::new(child),
            },
        };
        assert!(session.matches_model(Path::new("/models/mt.gguf")));
        assert!(!session.matches_model(Path::new("/models/other.gguf")));
        assert!(session.is_alive());
        session.guard.kill_and_reap();
        assert!(!session.is_alive());
    }

    #[test]
    fn context_prompt_matches_template() {
        assert_eq!(
            context_prompt("C", &["A", "B"], "Simplified Chinese"),
            "[Background Information]\nA\nB\n\nPlease translate the following text into \
             Simplified Chinese, taking the provided background information into \
             consideration.\n\n[Source Text]\nC"
        );
    }

    #[test]
    fn retry_decision() {
        assert!(!needs_retry("好", "ok", None));
        assert!(!needs_retry("好", "ok", Some("不好")));
        assert!(!needs_retry("[音乐]", "[Music]", None));
        assert!(needs_retry("上文\n好", "ok", None));
        assert!(needs_retry("好", "ok", Some("好")));
        assert!(needs_retry("[Source Text] 好", "ok", None));
        assert!(needs_retry("【说话人】好", "ok", None));
    }

    #[test]
    fn context_falls_back_to_single_prompt_once() {
        let run = |background: &[&str], replies: &[Option<&str>]| {
            let mut prompts = Vec::new();
            let result = context_translate(
                "C",
                background,
                Some("旧"),
                "English",
                &AtomicBool::new(false),
                |prompt| {
                    prompts.push(prompt.to_string());
                    match replies[prompts.len() - 1] {
                        Some(reply) => Ok(reply.to_string()),
                        None => bail!("boom"),
                    }
                },
            );
            (result.ok(), prompts)
        };
        let single = build_prompt("C", "English");

        let (out, prompts) = run(&["A"], &[Some("新")]);
        assert_eq!((out.as_deref(), prompts.len()), (Some("新"), 1));
        for bad in [Some("旧"), Some("a\nb"), None] {
            let (out, prompts) = run(&["A"], &[bad, Some("新")]);
            assert_eq!(out.as_deref(), Some("新"));
            assert_eq!(prompts[1], single);
        }
        assert_eq!(run(&["A"], &[None, None]).0, None);
        // 无背景：只用单句提示；仅出错时重试。
        let (out, prompts) = run(&[], &[Some("旧")]);
        assert_eq!(
            (out.as_deref(), prompts),
            (Some("旧"), vec![single.clone()])
        );
        let (_, prompts) = run(&[], &[None, Some("新")]);
        assert_eq!(prompts, vec![single.clone(), single]);
    }

    #[test]
    fn ensure_session_reuses_only_matching_live_server() {
        let child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let mut session = Some(TranslatorSession {
            model: PathBuf::from("/models/mt.gguf"),
            port: 12345,
            slots: 4,
            guard: ServerGuard {
                child: Mutex::new(child),
            },
        });
        let cancel = AtomicBool::new(false);
        let report = |_: &str, _: f32| {};
        let reused =
            crate::ensure_session(&mut session, Path::new("/models/mt.gguf"), &cancel, &report)
                .unwrap();
        assert_eq!(reused.port, 12345);
        // 换模型时旧会话先被丢弃，即使新模型启动失败。
        let missing = Path::new("/nonexistent/other.gguf");
        assert!(crate::ensure_session(&mut session, missing, &cancel, &report).is_err());
        assert!(session.is_none());
    }
}
