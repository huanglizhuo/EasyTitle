//! The extension's side of the protocol, shared by `replay` and the
//! engine-backed test.

use std::{
    io::{Read, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

pub struct Host {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Frames from the host, stamped on arrival.
    pub replies: Receiver<(Instant, Value)>,
}

impl Host {
    pub fn start(binary: &Path, data_dir: &Path) -> Self {
        let mut child = Command::new(binary)
            .env("TR_DATA_DIR", data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("cannot start easytitle-host (cargo build -p web-host)");
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().unwrap();
        let (tx, replies) = mpsc::channel();
        thread::spawn(move || {
            let mut len = [0; 4];
            while stdout.read_exact(&mut len).is_ok() {
                let mut body = vec![0; u32::from_ne_bytes(len) as usize];
                if stdout.read_exact(&mut body).is_err() {
                    break;
                }
                let value = serde_json::from_slice(&body).expect("host sent invalid JSON");
                if tx.send((Instant::now(), value)).is_err() {
                    break;
                }
            }
        });
        let mut host = Self {
            child,
            stdin,
            replies,
        };
        host.send(json!({"type": "hello", "protocol": 1, "extVersion": "replay"}));
        host
    }

    pub fn send(&mut self, message: Value) {
        let body = message.to_string().into_bytes();
        let stdin = self.stdin.as_mut().unwrap();
        stdin
            .write_all(&(body.len() as u32).to_ne_bytes())
            .and_then(|()| stdin.write_all(&body))
            .expect("host closed its input");
    }

    /// EOF, then wait; returns whether the host exited cleanly.
    pub fn finish(&mut self) -> bool {
        self.stdin = None;
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.success();
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // EOF first, so that the host kills its own engines.
        if !self.finish() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// One `media` message per piece of at most 1 MiB.
pub struct Sender {
    pub session: String,
    stream: u64,
    seq: u64,
    offset_ms: f64,
    init: Vec<u8>,
}

impl Sender {
    pub fn new(session: &str) -> Self {
        Self {
            session: session.into(),
            stream: 0,
            seq: 0,
            offset_ms: 0.0,
            init: Vec::new(),
        }
    }

    /// `SourceBuffer.abort()`: the next media opens a new stream.
    #[allow(dead_code)] // only the test seeks
    pub fn abort(&mut self) {
        self.offset_ms = f64::NAN;
    }

    /// One `appendBuffer` call, split the way the extension does it: a new
    /// stream when the init segment or the offset changes.
    pub fn append(&mut self, host: &mut Host, data: &[u8], offset_ms: f64) {
        let (init, media) = data.split_at(init_len(data));
        let changed = !init.is_empty() && init != self.init;
        if changed {
            self.init = init.to_vec();
        }
        if media.is_empty() {
            if changed {
                self.seq = 0;
                self.offset_ms = f64::NAN;
            }
            return;
        }
        if self.stream == 0 || changed || offset_ms != self.offset_ms {
            self.stream += 1;
            self.seq = 0;
            self.offset_ms = offset_ms;
            let init = self.init.clone();
            self.pieces(host, &init, true);
        }
        self.pieces(host, media, false);
    }

    fn pieces(&mut self, host: &mut Host, data: &[u8], init: bool) {
        for piece in data.chunks(1024 * 1024) {
            host.send(json!({
                "type": "media", "session": self.session, "stream": self.stream,
                "seq": self.seq, "offsetMs": self.offset_ms, "init": init,
                "data": base64(piece),
            }));
            self.seq += 1;
        }
    }
}

/// Length of the initialization segment at the start of `data`, 0 if none.
pub fn init_len(data: &[u8]) -> usize {
    if data.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        let cluster = [0x1f, 0x43, 0xb6, 0x75];
        return data
            .windows(4)
            .position(|w| w == cluster)
            .unwrap_or(data.len());
    }
    if data.get(4..8) != Some(b"ftyp") {
        return 0;
    }
    let mut at = 0;
    while let Some(header) = data.get(at..at + 8) {
        if matches!(&header[4..], b"moof" | b"styp" | b"sidx") {
            return at;
        }
        let size = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        if size < 8 {
            break;
        }
        at += size;
    }
    data.len()
}

pub fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for group in data.chunks(3) {
        let mut bytes = [0; 4];
        bytes[1..1 + group.len()].copy_from_slice(group);
        let n = u32::from_be_bytes(bytes);
        for i in 0..4 {
            if i <= group.len() {
                out.push(TABLE[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}
