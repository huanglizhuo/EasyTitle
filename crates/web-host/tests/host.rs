//! Drives the real binary with a throwaway TR_DATA_DIR.

use std::{
    io::{Read, Write},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Host(Child);

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Host {
    fn spawn(data: &Path) -> Self {
        Self(
            Command::new(env!("CARGO_BIN_EXE_easytitle-host"))
                .env("TR_DATA_DIR", data)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    fn hello(&mut self) -> String {
        let body = br#"{"type":"hello","protocol":1,"extVersion":"0.1.0"}"#;
        let stdin = self.0.stdin.as_mut().unwrap();
        stdin.write_all(&(body.len() as u32).to_ne_bytes()).unwrap();
        stdin.write_all(body).unwrap();
        let stdout = self.0.stdout.as_mut().unwrap();
        let mut len = [0; 4];
        stdout.read_exact(&mut len).unwrap();
        let mut reply = vec![0; u32::from_ne_bytes(len) as usize];
        stdout.read_exact(&mut reply).unwrap();
        String::from_utf8(reply).unwrap()
    }

    fn wait(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "host hung");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn second_instance_is_busy_and_eof_exits_cleanly() {
    let data = tempfile::tempdir().unwrap();
    let mut first = Host::spawn(data.path());
    assert!(first.hello().contains(r#""type":"hello""#));

    let mut second = Host::spawn(data.path());
    assert!(second.hello().contains(r#""code":"BUSY""#));
    assert!(second.wait().success());

    drop(first.0.stdin.take());
    assert!(first.wait().success());
    // stdout held nothing but the one frame.
    let mut rest = Vec::new();
    first
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut rest)
        .unwrap();
    assert!(rest.is_empty());

    // The lock is released with the process.
    assert!(
        Host::spawn(data.path())
            .hello()
            .contains(r#""type":"hello""#)
    );
}
