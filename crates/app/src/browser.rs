//! Registers `easytitle-host` with Chrome (tech spec §5.1). `base` is
//! `~/Library/Application Support`; `exe` is the running app executable.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

const HOST_NAME: &str = "com.easytitle.host";
const EXTENSION_ID: &str = "nogkcefmdnddloilemonfkijpblddhaf";

pub fn base_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join("Library/Application Support"))
}

fn manifest_path(base: &Path) -> PathBuf {
    base.join("Google/Chrome/NativeMessagingHosts")
        .join(format!("{HOST_NAME}.json"))
}

pub fn is_enabled(base: &Path) -> bool {
    manifest_path(base).symlink_metadata().is_ok()
}

fn manifest(exe: &Path) -> Result<Value, String> {
    if exe.to_string_lossy().contains("/AppTranslocation/") {
        return Err("请先把 EasyTitle 移到「应用程序」文件夹，重新打开后再启用。".into());
    }
    let helper = exe.with_file_name("easytitle-host");
    if !helper.is_file() {
        return Err("未找到 easytitle-host，请重新安装 EasyTitle。".into());
    }
    let helper = helper.to_str().ok_or("安装路径包含无法识别的字符。")?;
    Ok(json!({
        "name": HOST_NAME,
        "description": "EasyTitle web subtitles",
        "path": helper,
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{EXTENSION_ID}/")],
    }))
}

// Rename replaces the destination itself, so a symlink there is never followed.
fn write_atomic(path: &Path, value: &Value) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{HOST_NAME}.{}.tmp", std::process::id()));
    let mut file = fs::File::create_new(&tmp)?;
    let result = file
        .write_all(format!("{value:#}\n").as_bytes())
        .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub fn enable(base: &Path, exe: &Path) -> Result<(), String> {
    write_atomic(&manifest_path(base), &manifest(exe)?).map_err(|e| format!("启用失败：{e}"))
}

pub fn disable(base: &Path) -> Result<(), String> {
    match fs::remove_file(manifest_path(base)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(format!("停用失败：{e}")),
        _ => Ok(()),
    }
}

/// At app start: rewrite an enabled manifest that no longer matches this app.
pub fn repair(base: &Path, exe: &Path) -> Result<(), String> {
    let path = manifest_path(base);
    let Ok(meta) = path.symlink_metadata() else {
        return Ok(());
    };
    // Translocated or helper missing: leave the existing registration alone.
    let Ok(wanted) = manifest(exe) else {
        return Ok(());
    };
    let current: Option<Value> = meta
        .is_file()
        .then(|| fs::read(&path).ok())
        .flatten()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    if current.as_ref() == Some(&wanted) {
        return Ok(());
    }
    write_atomic(&path, &wanted).map_err(|e| format!("修复浏览器支持失败：{e}"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("easytitle-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// A fake installed app, with the helper beside the executable.
        fn app(&self, dir: &str) -> PathBuf {
            let dir = self.0.join(dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("easytitle-host"), "").unwrap();
            dir.join("EasyTitle")
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn read(base: &Path) -> Value {
        serde_json::from_slice(&fs::read(manifest_path(base)).unwrap()).unwrap()
    }

    #[test]
    fn enable_disable_leave_neighbours_alone() {
        let t = Temp::new("enable");
        let (base, exe) = (t.0.join("support"), t.app("Apps"));
        enable(&base, &exe).unwrap();
        let dir = manifest_path(&base).parent().unwrap().to_path_buf();
        fs::write(dir.join("other.json"), "keep").unwrap();
        enable(&base, &exe).unwrap();
        assert!(is_enabled(&base));
        assert_eq!(
            read(&base),
            json!({
                "name": "com.easytitle.host",
                "description": "EasyTitle web subtitles",
                "path": exe.with_file_name("easytitle-host").to_str().unwrap(),
                "type": "stdio",
                "allowed_origins": ["chrome-extension://nogkcefmdnddloilemonfkijpblddhaf/"],
            })
        );
        disable(&base).unwrap();
        disable(&base).unwrap();
        assert!(!is_enabled(&base));
        let left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["other.json"]);
    }

    #[test]
    fn refuses_translocated_or_missing_helper() {
        let t = Temp::new("refuse");
        let base = t.0.join("support");
        let translocated = t.app("AppTranslocation/x");
        assert!(
            enable(&base, &translocated)
                .unwrap_err()
                .contains("应用程序")
        );
        assert!(enable(&base, &t.0.join("empty/EasyTitle")).is_err());
        assert!(!is_enabled(&base));

        let good = t.app("Apps");
        enable(&base, &good).unwrap();
        let before = read(&base);
        repair(&base, &translocated).unwrap();
        repair(&base, &t.0.join("empty/EasyTitle")).unwrap();
        assert_eq!(read(&base), before);
    }

    #[test]
    fn repair_updates_only_when_enabled() {
        let t = Temp::new("repair");
        let (base, old, new) = (t.0.join("support"), t.app("Old"), t.app("New"));
        repair(&base, &new).unwrap();
        assert!(!is_enabled(&base));

        enable(&base, &old).unwrap();
        repair(&base, &new).unwrap();
        assert!(read(&base)["path"].as_str().unwrap().contains("/New/"));

        let mut edited = read(&base);
        edited["allowed_origins"] = json!(["chrome-extension://other/"]);
        fs::write(manifest_path(&base), edited.to_string()).unwrap();
        repair(&base, &new).unwrap();
        assert!(read(&base).to_string().contains(EXTENSION_ID));

        fs::write(manifest_path(&base), "not json").unwrap();
        repair(&base, &new).unwrap();
        assert!(read(&base)["path"].is_string());
    }

    #[test]
    fn symlinked_manifest_is_replaced_not_followed() {
        let t = Temp::new("symlink");
        let (base, exe) = (t.0.join("support"), t.app("Apps"));
        let path = manifest_path(&base);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let target = t.0.join("target");
        for op in [enable, repair] {
            fs::write(&target, "precious").unwrap();
            let _ = fs::remove_file(&path);
            symlink(&target, &path).unwrap();
            op(&base, &exe).unwrap();
            assert!(path.symlink_metadata().unwrap().is_file());
            assert_eq!(fs::read_to_string(&target).unwrap(), "precious");
        }
        fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        disable(&base).unwrap();
        assert!(target.is_file() && !is_enabled(&base));
    }
}
