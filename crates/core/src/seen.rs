//! The mark `easytitle-host` leaves for the app once the extension has said
//! `hello`. It holds the extension version and nothing else; its mtime is when
//! that last happened.

use std::{
    fs,
    io::{self, Write},
    path::Path,
};

const FILE: &str = "extension-seen";
const MAX_VERSION: usize = 32;

/// Digits and dots only: the version arrives from outside.
fn valid(version: &str) -> bool {
    version.len() <= MAX_VERSION
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

pub fn mark_extension_seen(data_dir: &Path, version: &str) -> io::Result<()> {
    if !valid(version) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let tmp = data_dir.join(format!(".{FILE}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let result = fs::File::create_new(&tmp)
        .and_then(|mut file| file.write_all(version.as_bytes()))
        // Replaces a symlink at the destination rather than following it.
        .and_then(|()| fs::rename(&tmp, data_dir.join(FILE)));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// The version last seen; `None` if never, or if the file is not what we write.
pub fn extension_seen(data_dir: &Path) -> Option<String> {
    let path = data_dir.join(FILE);
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_VERSION as u64 {
        return None;
    }
    fs::read_to_string(path).ok().filter(|v| valid(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_damaged_marks() {
        let dir = tempfile::tempdir().unwrap();
        let (data, path) = (dir.path(), dir.path().join(FILE));
        assert_eq!(extension_seen(data), None);
        mark_extension_seen(data, "0.1.0").unwrap();
        mark_extension_seen(data, "1.2.3.4").unwrap();
        assert_eq!(extension_seen(data).as_deref(), Some("1.2.3.4"));
        assert_eq!(fs::read_dir(data).unwrap().count(), 1);

        for bad in ["", "1..0", "1.0\n", "v1", "1.0 https://x", &"1".repeat(33)] {
            assert!(mark_extension_seen(data, bad).is_err(), "{bad:?}");
            fs::write(&path, bad).unwrap();
            assert_eq!(extension_seen(data), None, "{bad:?}");
        }
        fs::write(&path, [0xff, 0xfe]).unwrap();
        assert_eq!(extension_seen(data), None);

        // A symlink is neither read through nor written through.
        let target = data.join("target");
        fs::write(&target, "9.9").unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(extension_seen(data), None);
        mark_extension_seen(data, "0.2").unwrap();
        assert_eq!(fs::read_to_string(target).unwrap(), "9.9");
        assert_eq!(extension_seen(data).as_deref(), Some("0.2"));
    }
}
