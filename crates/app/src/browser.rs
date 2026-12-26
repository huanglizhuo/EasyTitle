//! Registers `easytitle-host` with Chrome (tech spec §5.1). `base` is
//! `~/Library/Application Support`; `exe` is the running app executable.

use std::{
    collections::BTreeMap,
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

/// The copy of the extension that Chrome loads, as found at app start.
#[derive(Default)]
pub struct Extension {
    /// `None` when there is no copy to load.
    pub dir: Option<PathBuf>,
    /// The version this app ships.
    pub version: Option<String>,
    pub error: Option<String>,
}

/// The extension inside the .app, else (development builds) the repository's.
pub fn extension_source(exe: &Path) -> Option<PathBuf> {
    let bundled = exe
        .parent()
        .and_then(Path::parent)
        .map(|contents| contents.join("Resources/extension"));
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extension");
    bundled
        .into_iter()
        .chain([repo])
        .find(|dir| dir.join("manifest.json").is_file())
}

/// Brings `<data>/extension` up to date with `source`. Chrome cannot pick a
/// folder inside an .app, and that path goes away while the app is updated.
pub fn install_extension(source: Option<&Path>, data: &Path) -> Extension {
    let target = data.join("extension");
    let (version, error) = match source {
        Some(source) => (
            fs::read(source.join("manifest.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|manifest| manifest["version"].as_str().map(str::to_owned)),
            sync_extension(source, &target)
                .err()
                .map(|e| format!("无法更新扩展：{e}")),
        ),
        None => (None, Some("此版本不含扩展。".to_owned())),
    };
    let usable = target.symlink_metadata().is_ok_and(|m| m.is_dir())
        && target.join("manifest.json").is_file();
    Extension {
        dir: usable.then_some(target),
        version,
        error,
    }
}

/// Files below `dir` by relative path; `None` for what is not a regular file.
/// Hidden files (Finder adds them) and the top-level `test/` are left out.
fn files(
    dir: &Path,
    below: &Path,
    found: &mut BTreeMap<PathBuf, Option<Vec<u8>>>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir.join(below))? {
        let entry = entry?;
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b".")
            || (below.as_os_str().is_empty() && name == "test")
        {
            continue;
        }
        let (path, kind) = (below.join(name), entry.file_type()?);
        if kind.is_dir() {
            files(dir, &path, found)?;
        } else {
            let bytes = kind.is_file().then(|| fs::read(entry.path())).transpose()?;
            found.insert(path, bytes);
        }
    }
    Ok(())
}

/// Writes a complete copy beside `target`, then swaps it in, so `target` is
/// never half written. Symlinks at or below `target` are not followed.
fn sync_extension(source: &Path, target: &Path) -> io::Result<()> {
    let mut wanted = BTreeMap::new();
    files(source, Path::new(""), &mut wanted)?;
    let kind = target.symlink_metadata().ok().map(|m| m.file_type());
    let is_dir = kind.is_some_and(|k| k.is_dir());
    if is_dir {
        let mut current = BTreeMap::new();
        if files(target, Path::new(""), &mut current).is_ok() && current == wanted {
            return Ok(());
        }
    }

    let data = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
    // ponytail: a crash can leave one of these behind per process id. They are
    // small and never read; sweep them if they are ever seen to pile up.
    let new = data.join(format!(".extension.new-{}", std::process::id()));
    let old = data.join(format!(".extension.old-{}", std::process::id()));
    let _ = fs::remove_dir_all(&new);
    let _ = fs::remove_dir_all(&old);
    let result = (|| {
        fs::create_dir_all(data)?;
        fs::create_dir(&new)?;
        for (path, bytes) in &wanted {
            let Some(bytes) = bytes else { continue };
            let path = new.join(path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, bytes)?;
        }
        if is_dir {
            fs::rename(target, &old)?;
        } else if kind.is_some() {
            fs::remove_file(target)?;
        }
        fs::rename(&new, target).inspect_err(|_| {
            if is_dir {
                let _ = fs::rename(&old, target);
            }
        })
    })();
    let _ = fs::remove_dir_all(&new);
    if result.is_ok() {
        let _ = fs::remove_dir_all(&old);
    }
    result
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

    fn extension_source_in(t: &Temp, version: &str) -> PathBuf {
        let source = t.0.join("source");
        fs::create_dir_all(source.join("icons")).unwrap();
        fs::create_dir_all(source.join("test")).unwrap();
        fs::write(
            source.join("manifest.json"),
            format!(r#"{{"version":"{version}"}}"#),
        )
        .unwrap();
        fs::write(source.join("content.js"), "content").unwrap();
        fs::write(source.join("icons/icon.png"), "png").unwrap();
        fs::write(source.join("test/a.test.mjs"), "test").unwrap();
        source
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut found = BTreeMap::new();
        files(dir, Path::new(""), &mut found).unwrap();
        found.keys().map(|p| p.display().to_string()).collect()
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn extension_is_installed_and_updated() {
        use std::os::unix::fs::MetadataExt;

        let t = Temp::new("extension");
        let (source, data) = (extension_source_in(&t, "0.1.0"), t.0.join("data"));
        let target = data.join("extension");
        let install = || install_extension(Some(&source), &data);

        let new = install();
        assert_eq!(new.dir.as_deref(), Some(target.as_path()));
        assert_eq!(new.version.as_deref(), Some("0.1.0"));
        assert!(new.error.is_none());
        assert_eq!(
            listing(&target),
            ["content.js", "icons/icon.png", "manifest.json"]
        );
        assert!(!target.join("test").exists());

        // Unchanged, with a file of Finder's: left as it is.
        fs::write(target.join(".DS_Store"), "x").unwrap();
        let inode = target.metadata().unwrap().ino();
        install();
        assert_eq!(target.metadata().unwrap().ino(), inode);

        // Another version, a stray file, and a leftover of a crashed copy.
        extension_source_in(&t, "0.2.0");
        fs::write(target.join("stray.js"), "").unwrap();
        let leftover = data.join(format!(".extension.new-{}", std::process::id()));
        fs::create_dir(&leftover).unwrap();
        fs::write(leftover.join("half"), "").unwrap();
        assert_eq!(install().version.as_deref(), Some("0.2.0"));
        assert_eq!(
            listing(&target),
            ["content.js", "icons/icon.png", "manifest.json"]
        );
        assert!(
            fs::read_to_string(target.join("manifest.json"))
                .unwrap()
                .contains("0.2.0")
        );
        assert_eq!(entries(&data), ["extension"]);

        // Partly deleted, same version.
        fs::remove_file(target.join("content.js")).unwrap();
        fs::remove_dir_all(target.join("icons")).unwrap();
        install();
        assert_eq!(
            listing(&target),
            ["content.js", "icons/icon.png", "manifest.json"]
        );
    }

    #[test]
    fn extension_symlinks_are_replaced_not_followed() {
        let t = Temp::new("extension-link");
        let (source, data) = (extension_source_in(&t, "0.1.0"), t.0.join("data"));
        let (target, elsewhere) = (data.join("extension"), t.0.join("elsewhere"));
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("content.js"), "precious").unwrap();

        symlink(&elsewhere, &target).unwrap();
        assert!(install_extension(Some(&source), &data).dir.is_some());
        assert!(target.symlink_metadata().unwrap().is_dir());

        fs::remove_file(target.join("content.js")).unwrap();
        symlink(elsewhere.join("content.js"), target.join("content.js")).unwrap();
        install_extension(Some(&source), &data);
        assert!(
            target
                .join("content.js")
                .symlink_metadata()
                .unwrap()
                .is_file()
        );
        assert_eq!(entries(&elsewhere), ["content.js"]);
        assert_eq!(
            fs::read_to_string(elsewhere.join("content.js")).unwrap(),
            "precious"
        );
    }

    #[test]
    fn extension_failures_keep_the_old_copy_or_say_so() {
        use std::os::unix::fs::PermissionsExt;

        let t = Temp::new("extension-fail");
        let data = t.0.join("data");
        let none = install_extension(None, &data);
        assert!(none.dir.is_none() && none.error.unwrap().contains("不含扩展"));
        let missing = install_extension(Some(&t.0.join("nowhere")), &data);
        assert!(missing.dir.is_none() && missing.error.is_some());
        assert!(!data.join("extension").exists());

        let source = extension_source_in(&t, "0.1.0");
        install_extension(Some(&source), &data);
        extension_source_in(&t, "0.2.0");
        let mode = |bits| fs::set_permissions(&data, fs::Permissions::from_mode(bits)).unwrap();
        mode(0o500);
        let failed = install_extension(Some(&source), &data);
        mode(0o700);
        assert!(failed.error.unwrap().contains("无法更新扩展"));
        assert!(failed.dir.is_some());
        assert_eq!(
            listing(&data.join("extension")),
            ["content.js", "icons/icon.png", "manifest.json"]
        );
        assert!(
            fs::read_to_string(data.join("extension/manifest.json"))
                .unwrap()
                .contains("0.1.0")
        );
        assert_eq!(entries(&data), ["extension"]);
    }

    #[test]
    fn extension_source_prefers_the_bundle() {
        let t = Temp::new("extension-source");
        let exe = t.0.join("App.app/Contents/MacOS/EasyTitle");
        // Without Resources: the repository's copy.
        assert!(extension_source(&exe).unwrap().ends_with("../../extension"));
        let bundled = t.0.join("App.app/Contents/Resources/extension");
        fs::create_dir_all(&bundled).unwrap();
        fs::write(bundled.join("manifest.json"), "{}").unwrap();
        assert_eq!(extension_source(&exe), Some(bundled));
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
