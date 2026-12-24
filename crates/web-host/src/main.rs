//! `easytitle-host`: Chrome native messaging host. stdout carries protocol
//! frames only; stderr logs never contain URLs, titles or subtitle text.

mod children;
mod protocol;

use std::{
    fs::{self, File, TryLockError},
    io::{self, ErrorKind, Write},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use protocol::{HOST_VERSION, Incoming, Outgoing, PROTOCOL, read_frame, write_frame};

const IDLE_EXIT: Duration = Duration::from_secs(5 * 60);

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
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        while let Some(frame) = read_frame(&mut stdin).transpose() {
            let failed = frame.is_err();
            if tx.send(frame).is_err() || failed {
                break;
            }
        }
    });
    serve(rx, &mut io::stdout().lock(), busy, IDLE_EXIT)?;
    Ok(())
}

/// Returns `Ok` on EOF (the sender is dropped), after `idle` without a session,
/// or once a second instance has been told it is busy.
fn serve(
    input: Receiver<io::Result<Vec<u8>>>,
    output: &mut impl Write,
    busy: bool,
    idle: Duration,
) -> io::Result<()> {
    // No sessions exist yet, so the idle clock runs from startup.
    let deadline = Instant::now() + idle;
    let mut version_mismatch = false;
    loop {
        let frame = match input.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(frame)) => frame,
            Ok(Err(err)) => {
                if err.kind() == ErrorKind::InvalidData {
                    let reply = Outgoing::error("BAD_MESSAGE", false, "message too large");
                    write_frame(output, &reply)?;
                }
                eprintln!("unreadable input: {:?}", err.kind());
                return Err(err);
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return Ok(()),
        };
        if busy {
            let reply = Outgoing::error("BUSY", true, "another easytitle-host is running");
            return write_frame(output, &reply);
        }
        let reply = match serde_json::from_slice(&frame) {
            Ok(Incoming::Hello {
                protocol,
                ext_version,
            }) => {
                eprintln!("hello: extension {ext_version:?}, protocol {protocol}");
                version_mismatch = protocol != PROTOCOL;
                if version_mismatch {
                    Outgoing::Error {
                        code: "VERSION",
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
            Err(_) if version_mismatch => continue,
            Err(_) => Outgoing::error("BAD_MESSAGE", false, "expected a known message"),
        };
        write_frame(output, &reply)?;
    }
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

    fn talk(messages: &[&str], busy: bool) -> Vec<Value> {
        let (tx, rx) = mpsc::channel();
        for m in messages {
            tx.send(Ok(m.as_bytes().to_vec())).unwrap();
        }
        drop(tx);
        let mut out = Vec::new();
        serve(rx, &mut out, busy, LONG).unwrap();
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
        tx.send(Err(ErrorKind::InvalidData.into())).unwrap();
        let mut out = Vec::new();
        assert!(serve(rx, &mut out, false, LONG).is_err());
        assert_eq!(codes(&replies(&out)), ["BAD_MESSAGE"]);
    }

    #[test]
    fn exits_when_idle() {
        let (_tx, rx) = mpsc::channel();
        let start = Instant::now();
        serve(rx, &mut Vec::new(), false, Duration::from_millis(50)).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(50));
    }
}
