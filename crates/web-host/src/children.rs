//! Engine children recorded in `web-host.pid` so that a killed host's leftovers
//! are cleaned up by the next one. Call `cleanup` only while holding the
//! single-instance lock.

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
};

pub const ENGINES: &[&str] = &["ffmpeg", "crispasr", "llama-server"];

static PID_FILE: Mutex<()> = Mutex::new(());

fn pid_file(dir: &Path) -> PathBuf {
    dir.join("web-host.pid")
}

fn entries(dir: &Path) -> Vec<(u32, PathBuf)> {
    fs::read_to_string(pid_file(dir))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (pid, exe) = line.split_once('\t')?;
            Some((pid.parse().ok()?, PathBuf::from(exe)))
        })
        .collect()
}

fn save(dir: &Path, entries: &[(u32, PathBuf)]) -> io::Result<()> {
    let text: String = entries
        .iter()
        .map(|(pid, exe)| format!("{pid}\t{}\n", exe.display()))
        .collect();
    let tmp = dir.join("web-host.pid.tmp");
    fs::write(&tmp, text)?;
    fs::rename(tmp, pid_file(dir))
}

/// `exe` must be the exact path the child was spawned with.
#[cfg_attr(not(test), allow(dead_code))] // first caller arrives with the engines in phase 2
pub fn record(dir: &Path, pid: u32, exe: &Path) -> io::Result<()> {
    let _guard = PID_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = entries(dir);
    all.push((pid, exe.to_path_buf()));
    save(dir, &all)
}

/// Call after the child has been reaped.
#[cfg_attr(not(test), allow(dead_code))] // phase 2
pub fn forget(dir: &Path, pid: u32) -> io::Result<()> {
    let _guard = PID_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = entries(dir);
    all.retain(|(p, _)| *p != pid);
    save(dir, &all)
}

/// Kill recorded processes that are still the engine we started (the PID may
/// have been reused since).
pub fn cleanup(dir: &Path, engines: &[&str]) {
    for (pid, exe) in entries(dir) {
        let ours = exe
            .file_name()
            .is_some_and(|name| engines.iter().any(|e| name == *e));
        if ours && running_exe(pid).as_deref() == Some(exe.as_path()) {
            let _ = Command::new("/bin/kill")
                .args(["-9", &pid.to_string()])
                .status();
            eprintln!("cleaned up leftover engine, pid {pid}");
        }
    }
    let _ = fs::remove_file(pid_file(dir));
}

fn running_exe(pid: u32) -> Option<PathBuf> {
    let out = Command::new("/bin/ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "comm="])
        .output()
        .ok()?;
    let path = String::from_utf8(out.stdout).ok()?;
    let path = path.trim_end_matches('\n');
    (!path.is_empty()).then(|| PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use std::{os::unix::process::ExitStatusExt, process::Child};

    use super::*;

    fn sleeper() -> Child {
        Command::new("/bin/sleep").arg("30").spawn().unwrap()
    }

    #[test]
    fn record_and_forget() {
        let dir = tempfile::tempdir().unwrap();
        record(dir.path(), 1, Path::new("/a b/ffmpeg")).unwrap();
        record(dir.path(), 2, Path::new("/x/crispasr")).unwrap();
        forget(dir.path(), 2).unwrap();
        assert_eq!(entries(dir.path()), [(1, PathBuf::from("/a b/ffmpeg"))]);
    }

    #[test]
    fn cleanup_kills_only_matching_engines() {
        let dir = tempfile::tempdir().unwrap();
        let (mut matching, mut reused) = (sleeper(), sleeper());
        record(dir.path(), matching.id(), Path::new("/bin/sleep")).unwrap();
        record(dir.path(), reused.id(), Path::new("/elsewhere/sleep")).unwrap();
        cleanup(dir.path(), &["sleep"]);
        assert_eq!(matching.wait().unwrap().signal(), Some(9));
        assert!(reused.try_wait().unwrap().is_none());
        assert!(!pid_file(dir.path()).exists());

        // Same path, but not one of our engines.
        record(dir.path(), reused.id(), Path::new("/bin/sleep")).unwrap();
        cleanup(dir.path(), ENGINES);
        assert!(reused.try_wait().unwrap().is_none());
        reused.kill().unwrap();
        reused.wait().unwrap();
    }
}
