//! `easytitle-host`: Chrome native messaging host. stdout carries protocol
//! frames only; stderr logs never contain URLs, titles or subtitle text.

mod audio;
mod children;
mod chunk;
mod models;
mod pipeline;
mod protocol;
mod translate;

use std::{
    fs::{self, File, TryLockError},
    io::{self, ErrorKind, Write},
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use models::{Downloads, Model, Models};
use pipeline::{Options, Recognize, Session};
use protocol::{Given, HOST_VERSION, Incoming, Line, Outgoing, PROTOCOL, read_frame, write_frame};
use tr_core::AsrChoice;
use translate::Translator;

const IDLE_EXIT: Duration = Duration::from_secs(5 * 60);
const TICK: Duration = Duration::from_millis(100);
const MAX_PIECE: usize = 1024 * 1024;

pub enum Event {
    /// `None` is EOF.
    Input(Option<io::Result<Vec<u8>>>),
    Audio(u64, audio::Output),
    Asr(u64, anyhow::Result<Vec<tr_core::Cue>>),
    Translated(u64, Result<String, translate::Failure>),
    Download(u64, models::Progress),
}

struct Config {
    ffmpeg: PathBuf,
    data_dir: PathBuf,
    /// `None` when the model is not installed. Never downloads.
    recognizer: fn(AsrChoice) -> Option<Recognize>,
    models: Models,
}

fn main() -> Result<()> {
    let dir = tr_core::data_dir();
    fs::create_dir_all(&dir).context("cannot create data directory")?;
    // Held until the process exits.
    let lock = File::options()
        .append(true)
        .create(true)
        .open(dir.join("web-host.lock"))
        .context("cannot open lock file")?;
    let busy = match lock.try_lock() {
        Ok(()) => false,
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(err)) => return Err(err).context("cannot lock"),
    };
    if !busy {
        children::cleanup(&dir, children::ENGINES);
    }

    // Own thread, so EOF arrives even while the main thread is working.
    let (tx, rx) = mpsc::channel();
    let input = tx.clone();
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        loop {
            let frame = read_frame(&mut stdin).transpose();
            let last = !matches!(frame, Some(Ok(_)));
            if input.send(Event::Input(frame)).is_err() || last {
                break;
            }
        }
    });
    let config = Config {
        ffmpeg: tr_core::resolve_bin("ffmpeg"),
        data_dir: dir,
        recognizer,
        models: Models::installed(),
    };
    serve(rx, tx, &mut io::stdout().lock(), busy, IDLE_EXIT, &config)?;
    Ok(())
}

fn recognizer(asr: AsrChoice) -> Option<Recognize> {
    // Cached paths only: a session never starts a download.
    let model = tr_core::cached_asr(asr)?;
    Some(Arc::new(move |wav, lang, cancel| {
        tr_core::recognize::recognize_wav(wav, &model, lang, cancel, &|_, _| {})
    }))
}

/// Returns `Ok` on EOF, after `idle` without a session, or once a second
/// instance has been told it is busy.
fn serve(
    input: Receiver<Event>,
    events: Sender<Event>,
    output: &mut impl Write,
    busy: bool,
    idle: Duration,
    config: &Config,
) -> io::Result<()> {
    let mut idle_since = Instant::now();
    let mut session: Option<Session> = None;
    // Both end their threads and children when this function returns.
    let translator = Translator::spawn(config.data_dir.clone(), events.clone());
    let mut downloads = Downloads::new(config.models.clone(), events.clone());
    let mut server_stopped = false;
    let mut greeted = false;
    let mut version_mismatch = false;
    let mut out = Vec::new();
    // Taken off the queue while gathering audio; handled next.
    let mut pending = None;
    loop {
        let wait = if session.is_some() || downloads.active() {
            TICK
        } else {
            (idle_since + idle).saturating_duration_since(Instant::now())
        };
        match pending.take().map_or_else(|| input.recv_timeout(wait), Ok) {
            Ok(Event::Input(Some(Ok(frame)))) => {
                if busy {
                    let reply = Outgoing::error("BUSY", true, "another easytitle-host is running");
                    return write_frame(output, &reply);
                }
                match serde_json::from_slice(&frame) {
                    Ok(Incoming::Hello {
                        protocol,
                        ext_version,
                    }) => {
                        eprintln!("hello: extension {ext_version:?}, protocol {protocol}");
                        version_mismatch = protocol != PROTOCOL;
                        greeted = !version_mismatch;
                        // Only for the app's setup screen: never holds up subtitles.
                        if greeted
                            && let Err(err) =
                                tr_core::mark_extension_seen(&config.data_dir, &ext_version)
                        {
                            eprintln!("cannot mark the extension as seen: {:?}", err.kind());
                        }
                        out.push(hello_reply(version_mismatch));
                    }
                    Ok(Incoming::Models { action, asr, mode }) if greeted => {
                        match downloads.request(&action, asr.as_deref(), mode.as_deref()) {
                            Some(reply) => out.push(reply),
                            None => {
                                out.push(Outgoing::error("BAD_MESSAGE", false, "invalid models"))
                            }
                        }
                    }
                    Ok(message) if greeted => {
                        let had = session.is_some();
                        handle(
                            message,
                            &mut session,
                            &translator,
                            &events,
                            config,
                            &mut out,
                        );
                        if had && session.is_none() {
                            idle_since = Instant::now();
                        }
                    }
                    Err(_) if version_mismatch => continue,
                    Ok(_) if version_mismatch => continue,
                    _ => out.push(Outgoing::error(
                        "BAD_MESSAGE",
                        false,
                        "expected a known message",
                    )),
                }
            }
            Ok(Event::Input(Some(Err(err)))) => {
                if err.kind() == ErrorKind::InvalidData {
                    let reply = Outgoing::error("BAD_MESSAGE", false, "message too large");
                    write_frame(output, &reply)?;
                }
                eprintln!("unreadable input: {:?}", err.kind());
                return Err(err);
            }
            Ok(Event::Input(None)) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Ok(Event::Audio(id, audio)) => {
                if let Some(s) = &mut session {
                    s.audio(id, audio, &mut out);
                    // Take all that is ready before choosing a chunk.
                    while let Ok(event) = input.try_recv() {
                        match event {
                            Event::Audio(id, audio) => s.audio(id, audio, &mut out),
                            other => {
                                pending = Some(other);
                                break;
                            }
                        }
                    }
                }
            }
            Ok(Event::Asr(id, result)) => {
                if let Some(s) = &mut session {
                    s.recognised(id, result, &mut out);
                }
            }
            Ok(Event::Translated(id, result)) => {
                if let Some(s) = &mut session {
                    s.translated(id, result, &mut out);
                }
            }
            Ok(Event::Download(id, progress)) => {
                let was = downloads.active();
                out.extend(downloads.progress(id, progress));
                if was && !downloads.active() && session.is_none() {
                    idle_since = Instant::now();
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if session.is_none() && idle_since.elapsed() >= idle {
                    if !downloads.active() {
                        return Ok(());
                    }
                    // Kept alive by a download: the server still goes.
                    if !server_stopped {
                        translator.stop_server();
                        server_stopped = true;
                    }
                }
            }
        }
        if let Some(s) = &mut session {
            server_stopped = false;
            s.tick(&mut out);
            if s.failed {
                session = None;
                idle_since = Instant::now();
            }
        }
        for message in out.drain(..) {
            write_frame(output, &message)?;
        }
    }
}

fn hello_reply(version_mismatch: bool) -> Outgoing {
    if version_mismatch {
        Outgoing::Error {
            code: "VERSION",
            session: None,
            retryable: false,
            detail: "protocol version mismatch",
            protocol: Some(PROTOCOL),
            host_version: Some(HOST_VERSION),
        }
    } else {
        Outgoing::Hello {
            protocol: PROTOCOL,
            host_version: HOST_VERSION,
            features: &["cues"],
        }
    }
}

const MAX_GIVEN_CUES: usize = 20_000;
const MAX_GIVEN_CHARS: usize = 2000;
/// As far as audio is accepted; it also bounds the number of messages sent back.
const MAX_GIVEN_MS: f64 = 100.0 * 3_600_000.0;

/// The lines of a `cues` message, or `None` if any part of it is invalid.
/// Blank lines are left out.
fn given_lines(from: f64, to: f64, cues: Vec<Given>) -> Option<Vec<Line>> {
    let range = 0.0 <= from && from < to && to <= MAX_GIVEN_MS;
    if !range || cues.len() > MAX_GIVEN_CUES {
        return None;
    }
    // Control characters would grow sixfold as JSON.
    let clean = |text: &str| -> Option<String> {
        (text.chars().count() <= MAX_GIVEN_CHARS).then(|| {
            text.replace(|c: char| c.is_control() && c != '\n', " ")
                .trim()
                .to_owned()
        })
    };
    let mut lines = Vec::new();
    for cue in cues {
        let (start, end) = (cue.start_ms, cue.end_ms);
        if !(end <= MAX_GIVEN_MS && from <= start && start < to && start < end) {
            return None;
        }
        let text = clean(&cue.text)?;
        let translation = match cue.translation {
            Some(t) => Some(clean(&t)?).filter(|t| !t.is_empty()),
            None => None,
        };
        if !text.is_empty() {
            lines.push(Line {
                start_ms: start as i64,
                end_ms: (end as i64).max(start as i64 + 1),
                text,
                translation,
            });
        }
    }
    Some(lines)
}

/// Session messages. Everything in them comes from a web page or is relayed by
/// the extension, so it is checked here; unknown sessions are ignored.
fn handle(
    message: Incoming,
    session: &mut Option<Session>,
    translator: &Translator,
    events: &Sender<Event>,
    config: &Config,
    out: &mut Vec<Outgoing>,
) {
    let mut bad = |what| out.push(Outgoing::error("BAD_MESSAGE", false, what));
    let time = |ms: f64| ms.is_finite() && ms.abs() <= 1e10;
    let asr_model = |asr: AsrChoice| (config.recognizer)(asr);
    let mt_missing = |source: &str, target: &str, translate: bool| {
        translate && source != target && !(config.models.ready)(Model::Mt)
    };
    match message {
        Incoming::Hello { .. } | Incoming::Models { .. } => {}
        Incoming::Start {
            session: id,
            source,
            duration_ms,
            live,
            asr,
            target,
            mode,
        } => {
            let (Some(source), Some(asr), Some(target), Some(translate)) = (
                code_of(tr_core::SOURCES, &source),
                models::asr_choice(asr.as_deref()),
                code_of(tr_core::TARGETS, target.as_deref().unwrap_or("zh")),
                models::translates(mode.as_deref()),
            ) else {
                return bad("invalid start");
            };
            if id.is_empty() || id.len() > 128 {
                return bad("invalid start");
            }
            // Ends the previous one before anything new is spawned.
            *session = None;
            let recognize = asr_model(asr).filter(|_| !mt_missing(source, target, translate));
            let Some(recognize) = recognize else {
                out.push(model_missing(&id));
                return;
            };
            let options = Options {
                id: id.clone(),
                source,
                target,
                translate,
                asr,
                duration_ms: duration_ms.filter(|&d| time(d) && d > 0.0),
                live: live == Some(true),
            };
            match Session::new(
                options,
                config.ffmpeg.clone(),
                config.data_dir.clone(),
                recognize,
                translator.sender(),
                events.clone(),
            ) {
                Ok(new) => *session = Some(new),
                Err(err) => {
                    eprintln!("cannot start a session: {:?}", err.kind());
                    out.push(Outgoing::session_error(
                        &id,
                        "ENGINE_FAILED",
                        "cannot create temporary files",
                    ));
                }
            }
        }
        Incoming::Configure {
            session: id,
            asr,
            source,
            target,
            mode,
        } => {
            let Some(current) = session.as_mut().filter(|s| s.id == id) else {
                return;
            };
            let asr = match asr {
                Some(a) => models::asr_choice(Some(&a)),
                None => Some(current.asr),
            };
            let source = match source {
                Some(s) => code_of(tr_core::SOURCES, &s),
                None => Some(current.source),
            };
            let target = match target {
                Some(t) => code_of(tr_core::TARGETS, &t),
                None => Some(current.target),
            };
            let translate = match mode {
                Some(m) => models::translates(Some(&m)),
                None => Some(current.translate),
            };
            let (Some(asr), Some(source), Some(target), Some(translate)) =
                (asr, source, target, translate)
            else {
                return bad("invalid configure");
            };
            // All or nothing: a missing model leaves the session as it was.
            let recognize = (asr != current.asr).then(|| asr_model(asr));
            if matches!(recognize, Some(None)) || mt_missing(source, target, translate) {
                out.push(model_missing(&id));
                return;
            }
            if let Some(Some(recognize)) = recognize {
                current.set_asr(asr, recognize);
            }
            current.set_source(source);
            current.set_translation(target, translate, out);
        }
        Incoming::Media {
            session: id,
            stream,
            seq,
            offset_ms,
            data,
        } => {
            let Some(current) = session.as_mut().filter(|s| s.id == id) else {
                return;
            };
            match decode_base64(&data) {
                Some(bytes) if time(offset_ms) && bytes.len() <= MAX_PIECE => {
                    current.media(stream, seq, offset_ms, bytes, out)
                }
                _ => bad("invalid media"),
            }
        }
        Incoming::Cues {
            session: id,
            from,
            to,
            language,
            cues,
        } => {
            let Some(current) = session.as_mut().filter(|s| s.id == id) else {
                return;
            };
            let Some(lines) = given_lines(from, to, cues) else {
                return bad("invalid cues");
            };
            // The primary subtag; anything unknown counts as not given.
            let language = language
                .as_deref()
                .and_then(|l| code_of(tr_core::SOURCES, l.split('-').next()?))
                .filter(|&l| l != "auto");
            current.provided(from as i64, to.ceil() as i64, lines, language, out);
        }
        Incoming::Playback {
            session: id,
            media_ms,
            rate,
            paused,
        } => {
            let Some(current) = session.as_mut().filter(|s| s.id == id) else {
                return;
            };
            if time(media_ms) && media_ms >= 0.0 && (0.0..=16.0).contains(&rate) {
                current.playback(media_ms, rate, paused);
            } else {
                bad("invalid playback");
            }
        }
        Incoming::Stop { session: id } => {
            if session.as_ref().is_some_and(|s| s.id == id) {
                *session = None;
            }
        }
    }
}

fn code_of(list: &[(&'static str, &str)], code: &str) -> Option<&'static str> {
    list.iter().map(|(c, _)| *c).find(|c| *c == code)
}

fn model_missing(session: &str) -> Outgoing {
    Outgoing::session_error(session, "MODEL_MISSING", "a model is not installed")
}

/// Standard base64 with padding.
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) || bytes.len() > MAX_PIECE.div_ceil(3) * 4 {
        return None;
    }
    let padding = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if padding > 2 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let (mut buffer, mut bits) = (0u32, 0);
    for &b in &bytes[..bytes.len() - padding] {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const LONG: Duration = Duration::from_secs(60);
    const HELLO: &str = r#"{"type":"hello","protocol":1,"extVersion":"0.1.0"}"#;

    fn replies(mut bytes: &[u8]) -> Vec<Value> {
        std::iter::from_fn(|| read_frame(&mut bytes).unwrap())
            .map(|f| serde_json::from_slice(&f).unwrap())
            .collect()
    }

    fn no_model() -> Config {
        Config {
            ffmpeg: "/nonexistent/ffmpeg".into(),
            data_dir: "/nonexistent".into(),
            recognizer: |_| None,
            models: Models {
                ready: Arc::new(|_| true),
                ensure: Arc::new(|_, _, _| Ok(())),
            },
        }
    }

    fn talk(messages: &[&str], busy: bool) -> Vec<Value> {
        let (tx, rx) = mpsc::channel();
        for m in messages {
            tx.send(Event::Input(Some(Ok(m.as_bytes().to_vec()))))
                .unwrap();
        }
        tx.send(Event::Input(None)).unwrap();
        let mut out = Vec::new();
        serve(rx, tx, &mut out, busy, LONG, &no_model()).unwrap();
        replies(&out)
    }

    #[test]
    fn a_valid_hello_marks_the_extension_as_seen() {
        let dir = tempfile::tempdir().unwrap();
        let hello = |message: &str| {
            let (tx, rx) = mpsc::channel();
            tx.send(Event::Input(Some(Ok(message.as_bytes().to_vec()))))
                .unwrap();
            tx.send(Event::Input(None)).unwrap();
            let mut config = no_model();
            config.data_dir = dir.path().into();
            let mut out = Vec::new();
            serve(rx, tx, &mut out, false, LONG, &config).unwrap();
            replies(&out)[0]["type"].clone()
        };
        let seen = || tr_core::extension_seen(dir.path());

        // Another protocol, or a version that is not one: nothing is written.
        hello(r#"{"type":"hello","protocol":2,"extVersion":"0.1.0"}"#);
        assert_eq!(
            hello(r#"{"type":"hello","protocol":1,"extVersion":"https://x/?v=1"}"#),
            "hello"
        );
        assert_eq!(seen(), None);
        assert_eq!(hello(HELLO), "hello");
        assert_eq!(seen().as_deref(), Some("0.1.0"));
    }

    fn codes(replies: &[Value]) -> Vec<&str> {
        replies
            .iter()
            .map(|r| r["code"].as_str().or(r["type"].as_str()).unwrap())
            .collect()
    }

    #[test]
    fn hello() {
        assert_eq!(
            talk(&[HELLO], false),
            [json!({"type":"hello","protocol":1,"hostVersion":"0.1.0","features":["cues"]})]
        );
    }

    #[test]
    fn invalid_json_and_unknown_type_do_not_end_the_stream() {
        let got = talk(&["{oops", r#"{"type":"start"}"#, HELLO, "[]"], false);
        assert_eq!(
            codes(&got),
            ["BAD_MESSAGE", "BAD_MESSAGE", "hello", "BAD_MESSAGE"]
        );
    }

    #[test]
    fn first_message_not_hello() {
        let got = talk(&[r#"{"type":"stop","session":1}"#], false);
        assert_eq!(codes(&got), ["BAD_MESSAGE"]);
        assert_eq!(got[0]["type"], "error");
    }

    #[test]
    fn version_mismatch_ignores_everything_but_hello() {
        let newer = r#"{"type":"hello","protocol":2,"extVersion":"9"}"#;
        let got = talk(&[newer, r#"{"type":"start"}"#, "{oops", HELLO], false);
        assert_eq!(codes(&got), ["VERSION", "hello"]);
        assert_eq!(got[0]["protocol"], 1);
        assert_eq!(got[0]["hostVersion"], "0.1.0");
        assert_eq!(got[0]["retryable"], false);
    }

    #[test]
    fn busy_answers_once_and_exits() {
        let got = talk(&[HELLO, HELLO], true);
        assert_eq!(codes(&got), ["BUSY"]);
        assert_eq!(got[0]["retryable"], true);
    }

    #[test]
    fn oversized_frame_answers_then_fails() {
        let (tx, rx) = mpsc::channel();
        tx.send(Event::Input(Some(Err(ErrorKind::InvalidData.into()))))
            .unwrap();
        let mut out = Vec::new();
        assert!(serve(rx, tx, &mut out, false, LONG, &no_model()).is_err());
        assert_eq!(codes(&replies(&out)), ["BAD_MESSAGE"]);
    }

    #[test]
    fn exits_when_idle() {
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        let idle = Duration::from_millis(50);
        serve(rx, tx, &mut Vec::new(), false, idle, &no_model()).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn start_without_a_model_and_bad_values() {
        let start = r#"{"type":"start","session":"a","source":"auto","durationMs":null}"#;
        let got = talk(
            &[
                HELLO,
                start,
                r#"{"type":"start","session":"a","source":"xx"}"#,
                r#"{"type":"start","session":"","source":"en"}"#,
                r#"{"type":"playback","session":"a","mediaMs":1e999,"rate":1,"paused":false}"#,
                r#"{"type":"media","session":"old","stream":-1,"seq":0}"#,
                r#"{"type":"stop","session":"old"}"#,
                r#"{"type":"future"}"#,
            ],
            false,
        );
        assert_eq!(
            codes(&got),
            [
                "hello",
                "MODEL_MISSING",
                "BAD_MESSAGE",
                "BAD_MESSAGE",
                "BAD_MESSAGE",
                "BAD_MESSAGE",
                "BAD_MESSAGE"
            ]
        );
        assert_eq!(got[1]["session"], "a");
    }

    #[test]
    fn invalid_numbers_and_base64_in_a_session() {
        let config = Config {
            recognizer: |_| Some(Arc::new(|_, _, _| Ok(Vec::new()))),
            ..no_model()
        };
        let (tx, rx) = mpsc::channel();
        for m in [
            HELLO,
            r#"{"type":"start","session":"a","source":"en","extra":1}"#,
            r#"{"type":"media","session":"a","stream":1,"seq":0,"offsetMs":1e300,"init":true,"data":""}"#,
            r#"{"type":"media","session":"a","stream":1,"seq":0,"offsetMs":0,"init":true,"data":"a*=="}"#,
            r#"{"type":"playback","session":"a","mediaMs":-5,"rate":1,"paused":false}"#,
            r#"{"type":"playback","session":"a","mediaMs":0,"rate":99,"paused":false}"#,
            r#"{"type":"media","session":"b","stream":1,"seq":0,"offsetMs":0,"init":true,"data":"!"}"#,
            r#"{"type":"stop","session":"a"}"#,
        ] {
            tx.send(Event::Input(Some(Ok(m.as_bytes().to_vec()))))
                .unwrap();
        }
        tx.send(Event::Input(None)).unwrap();
        let mut out = Vec::new();
        serve(rx, tx, &mut out, false, LONG, &config).unwrap();
        let got = replies(&out);
        let errors = got.iter().filter(|r| r["code"] == "BAD_MESSAGE").count();
        assert_eq!(errors, 4, "{got:?}");
    }

    fn converse(config: &Config, messages: &[&str]) -> Vec<Value> {
        let (tx, rx) = mpsc::channel();
        for m in [HELLO].iter().chain(messages) {
            tx.send(Event::Input(Some(Ok(m.as_bytes().to_vec()))))
                .unwrap();
        }
        tx.send(Event::Input(None)).unwrap();
        let mut out = Vec::new();
        serve(rx, tx, &mut out, false, LONG, config).unwrap();
        replies(&out)
    }

    #[test]
    fn invalid_cues_are_rejected_whole() {
        let config = Config {
            recognizer: |_| Some(Arc::new(|_, _, _| Ok(Vec::new()))),
            ffmpeg: "/usr/bin/true".into(),
            data_dir: std::env::temp_dir(),
            ..no_model()
        };
        let start = r#"{"type":"start","session":"s","source":"en","mode":"original"}"#;
        let good = json!({"startMs":0,"endMs":10,"text":"ok"});
        let message = |from: Value, to: Value, cues: Value| {
            json!({"type":"cues","session":"s","from":from,"to":to,"cues":cues}).to_string()
        };
        let with = |bad: Value| message(json!(0), json!(1000), json!([good, bad]));
        let long = "x".repeat(2001);
        let cue = |start: i64, end: i64| json!({"startMs":start,"endMs":end,"text":"t"});
        let bad = [
            message(json!(-1), json!(1000), json!([])),
            message(json!(5), json!(5), json!([])),
            message(json!(0), json!(1e11), json!([])),
            message(json!(0), json!(1000), json!(vec![good.clone(); 20_001])),
            with(cue(10, 10)),
            with(cue(1000, 1001)),
            with(cue(5, 2_000_000_000)),
            with(json!({"startMs":0,"endMs":10,"text":long})),
            with(json!({"startMs":0,"endMs":10,"text":"t","translation":long})),
            with(json!({"startMs":"0","endMs":10,"text":"t"})),
        ];
        for bad in &bad {
            let got = converse(&config, &[start, bad]);
            assert!(codes(&got).contains(&"BAD_MESSAGE"), "{bad:.200}");
            assert!(!codes(&got).contains(&"cues"), "{bad:.200}");
        }
        // Blank lines go, control characters become spaces.
        let fine = message(
            json!(0),
            json!(1000),
            json!([{"startMs":0,"endMs":10,"text":"  "},{"startMs":1,"endMs":10,"text":"a\u{1}b","translation":""}]),
        );
        let got = converse(&config, &[start, &fine]);
        let sent = got.iter().find(|r| r["type"] == "cues").unwrap();
        assert_eq!(sent["cues"], json!([{"startMs":1,"endMs":10,"text":"a b"}]));
        assert!(!codes(&got).contains(&"BAD_MESSAGE"));
    }

    #[test]
    fn start_and_configure_need_their_models() {
        // Only the 2B speech model is installed.
        let config = Config {
            recognizer: |asr| {
                (asr == AsrChoice::Cohere2B)
                    .then(|| -> Recognize { Arc::new(|_, _, _| Ok(Vec::new())) })
            },
            models: Models {
                ready: Arc::new(|m| m != Model::Mt),
                ensure: Arc::new(|_, _, _| Ok(())),
            },
            ..no_model()
        };
        let got = converse(
            &config,
            &[
                r#"{"type":"start","session":"a","source":"en"}"#,
                r#"{"type":"start","session":"b","source":"en","mode":"original","asr":"nano"}"#,
                r#"{"type":"start","session":"c","source":"zh","target":"zh"}"#,
                r#"{"type":"start","session":"d","source":"en","mode":"original"}"#,
                r#"{"type":"configure","session":"d","mode":"bilingual"}"#,
                r#"{"type":"configure","session":"d","asr":"nano"}"#,
                r#"{"type":"configure","session":"d","target":"xx"}"#,
                r#"{"type":"configure","session":"d","source":"zh","mode":"translation"}"#,
                r#"{"type":"configure","session":"old","asr":"7b"}"#,
                r#"{"type":"models","action":"status","asr":"7b"}"#,
                r#"{"type":"models","action":"status","asr":"2b","mode":"original"}"#,
            ],
        );
        let got: Vec<&Value> = got.iter().filter(|r| r["type"] != "status").collect();
        let summary: Vec<String> = got
            .iter()
            .map(|r| {
                let what = r["code"].as_str().or(r["type"].as_str()).unwrap();
                format!("{what} {}", r["session"].as_str().unwrap_or(""))
            })
            .collect();
        assert_eq!(
            summary,
            [
                "hello ",
                "MODEL_MISSING a",
                "MODEL_MISSING b",
                "MODEL_MISSING d",
                "MODEL_MISSING d",
                "BAD_MESSAGE ",
                "BAD_MESSAGE ",
                "models ",
            ]
        );
        assert_eq!(got[7]["state"], "ready");
        assert_eq!(got[7]["items"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn disconnecting_cancels_a_download() {
        let config = Config {
            models: Models {
                ready: Arc::new(|_| false),
                ensure: Arc::new(|_, cancel, _| {
                    while !cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Ok(())
                }),
            },
            ..no_model()
        };
        // Returns only if EOF sets the flag and the thread is joined.
        let got = converse(&config, &[r#"{"type":"models","action":"download"}"#]);
        assert_eq!(got[1]["state"], "downloading");
    }

    #[test]
    fn base64() {
        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(decode_base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(decode_base64("aGVsbA==").unwrap(), b"hell");
        assert_eq!(decode_base64("+/8A").unwrap(), [0xfb, 0xff, 0]);
        for bad in ["a", "a===", "ab=c", "ab c", "ab\u{e9}"] {
            assert_eq!(decode_base64(bad), None, "{bad}");
        }
    }
}
