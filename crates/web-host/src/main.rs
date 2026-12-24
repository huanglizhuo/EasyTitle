//! `easytitle-host`: Chrome native messaging host. stdout carries protocol
//! frames only; stderr logs never contain URLs, titles or subtitle text.

mod audio;
mod children;
mod chunk;
mod pipeline;
mod protocol;

use std::{
    fs::{self, File, TryLockError},
    io::{self, ErrorKind, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::AtomicBool,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use pipeline::{Recognize, Session};
use protocol::{HOST_VERSION, Incoming, Outgoing, PROTOCOL, read_frame, write_frame};

const IDLE_EXIT: Duration = Duration::from_secs(5 * 60);
const TICK: Duration = Duration::from_millis(100);
const MAX_PIECE: usize = 1024 * 1024;

pub enum Event {
    /// `None` is EOF.
    Input(Option<io::Result<Vec<u8>>>),
    Audio(u64, audio::Output),
    Asr(u64, anyhow::Result<Vec<tr_core::Cue>>),
}

struct Config {
    ffmpeg: PathBuf,
    data_dir: PathBuf,
    /// `None` when the model is not installed. Never downloads.
    recognizer: fn() -> Option<Recognize>,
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
    };
    serve(rx, tx, &mut io::stdout().lock(), busy, IDLE_EXIT, &config)?;
    Ok(())
}

fn recognizer() -> Option<Recognize> {
    if !tr_core::default_models_state().asr_ready {
        return None;
    }
    // Cached, so this only looks the path up.
    let job = tr_core::Job {
        input: PathBuf::new(),
        source: "auto".into(),
        target: "zh".into(),
        mode: tr_core::Mode::Original,
        format: tr_core::Format::Srt,
        output_dir: None,
        asr_model: None,
        mt_model: None,
    };
    let (model, _) = tr_core::ensure_models(&job, &AtomicBool::new(false), &|_, _| {}).ok()?;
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
    let mut greeted = false;
    let mut version_mismatch = false;
    let mut out = Vec::new();
    // Taken off the queue while gathering audio; handled next.
    let mut pending = None;
    loop {
        let wait = if session.is_some() {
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
                        out.push(hello_reply(version_mismatch));
                    }
                    Ok(message) if greeted => {
                        let had = session.is_some();
                        handle(message, &mut session, &events, config, &mut out);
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
            Err(RecvTimeoutError::Timeout) => {
                if session.is_none() && idle_since.elapsed() >= idle {
                    return Ok(());
                }
            }
        }
        if let Some(s) = &mut session {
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
        }
    }
}

/// Session messages. Everything in them comes from a web page or is relayed by
/// the extension, so it is checked here; unknown sessions are ignored.
fn handle(
    message: Incoming,
    session: &mut Option<Session>,
    events: &Sender<Event>,
    config: &Config,
    out: &mut Vec<Outgoing>,
) {
    let mut bad = |what| out.push(Outgoing::error("BAD_MESSAGE", false, what));
    let time = |ms: f64| ms.is_finite() && ms.abs() <= 1e10;
    match message {
        Incoming::Hello { .. } => {}
        Incoming::Start {
            session: id,
            source,
            duration_ms,
        } => {
            if id.is_empty()
                || id.len() > 128
                || !tr_core::SOURCES.iter().any(|(code, _)| *code == source)
            {
                return bad("invalid start");
            }
            // Ends the previous one before anything new is spawned.
            *session = None;
            let Some(recognize) = (config.recognizer)() else {
                out.push(Outgoing::session_error(
                    &id,
                    "MODEL_MISSING",
                    "the speech model is not installed",
                ));
                return;
            };
            let duration = duration_ms.filter(|&d| time(d) && d > 0.0);
            match Session::new(
                id.clone(),
                source,
                duration,
                config.ffmpeg.clone(),
                config.data_dir.clone(),
                recognize,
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
            recognizer: || None,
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
            [json!({"type":"hello","protocol":1,"hostVersion":"0.1.0"})]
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
            recognizer: || Some(Arc::new(|_, _, _| Ok(Vec::new()))),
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
