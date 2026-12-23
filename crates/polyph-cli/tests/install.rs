//! The install scripts, run as a person runs them, against a local server.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sha2::{Digest, Sha256};

const EXE: &str = std::env::consts::EXE_SUFFIX;

/// Serves the files in `dir` until the test ends.
fn serve(dir: PathBuf) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(s);
            let mut first = String::new();
            let _ = r.read_line(&mut first);
            let mut line = String::new();
            while r.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let name = first.split(' ').nth(1).unwrap_or("/").trim_start_matches('/').to_string();
            let mut s = r.into_inner();
            let (status, body) = match std::fs::read(dir.join(&name)) {
                Ok(b) => ("200 OK", b),
                Err(_) => ("404 Not Found", vec![]),
            };
            let _ = write!(s, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
                .and_then(|()| s.write_all(&body));
        }
    });
    base
}

/// A release whose relay and web files say `mark`. Its `polyph` is a small
/// program that answers `--version`, which the scripts run at the end.
fn release(dir: &Path, mark: &str) {
    let os = if cfg!(windows) {
        "pc-windows-msvc"
    } else if cfg!(target_os = "macos") {
        "apple-darwin"
    } else {
        "unknown-linux-gnu"
    };
    let stem = format!("polyph-9.9.9-{}-{os}", std::env::consts::ARCH);
    let top = dir.join(&stem);
    std::fs::create_dir_all(top.join("bin")).unwrap();
    std::fs::create_dir_all(top.join("share/polyph/web")).unwrap();
    let polyph = top.join(format!("bin/polyph{EXE}"));
    // Windows' own tar also writes zip files; one from Git does not.
    let system_tar = std::env::var("SystemRoot").map(|r| format!("{r}\\System32\\tar.exe"));
    if cfg!(windows) {
        std::fs::copy(system_tar.as_ref().unwrap(), &polyph).unwrap();
    } else {
        std::fs::write(&polyph, "#!/bin/sh\necho polyph 9.9.9\n").unwrap();
    }
    std::fs::write(top.join(format!("bin/polyph-relay{EXE}")), mark).unwrap();
    std::fs::write(top.join("share/polyph/web/index.html"), mark).unwrap();
    let (file, tar, flags) = if cfg!(windows) {
        (format!("{stem}.zip"), system_tar.unwrap(), "-acf")
    } else {
        (format!("{stem}.tar.gz"), "tar".to_string(), "-czf")
    };
    let made = Command::new(tar).current_dir(dir).args([flags, &file, &stem]).status().unwrap();
    assert!(made.success());
    let sum = format!("{:x}", Sha256::digest(std::fs::read(dir.join(&file)).unwrap()));
    std::fs::write(dir.join("SHA256SUMS"), format!("{sum}  {file}\n")).unwrap();
}

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts").join(name)
}

fn install(base: &str, prefix: &Path, path: Option<&OsStr>) -> Output {
    let mut c = if cfg!(windows) {
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]).arg(script("install.ps1"));
        // Started from PowerShell 7 (as on CI), Windows PowerShell inherits its
        // module path and cannot load its own modules, `Get-FileHash` included.
        c.env_remove("PSModulePath");
        c
    } else {
        let mut c = Command::new("sh");
        c.arg(script("install.sh"));
        c
    };
    if let Some(p) = path {
        c.env("PATH", p);
    }
    c.env("POLYPH_INSTALL_BASE", base).env("POLYPH_PREFIX", prefix).env("NO_PROXY", "127.0.0.1").output().unwrap()
}

/// What the script printed, without any whitespace.
fn said(o: &Output) -> String {
    // PowerShell wraps what it says to the console's width, inside words too.
    let all = [&o.stdout[..], &o.stderr[..]].concat();
    String::from_utf8_lossy(&all).split_whitespace().collect()
}

/// What the relay and the web files say, which name the release they are from.
fn installed(prefix: &Path) -> [String; 2] {
    [format!("bin/polyph-relay{EXE}"), "share/polyph/web/index.html".into()]
        .map(|f| std::fs::read_to_string(prefix.join(f)).unwrap())
}

/// Everything directly in the prefix, `bin` and `share`.
fn listing(prefix: &Path) -> Vec<String> {
    let mut v: Vec<String> = ["", "bin", "share"]
        .iter()
        .flat_map(|d| std::fs::read_dir(prefix.join(d)).unwrap())
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn installs_updates_and_puts_the_old_version_back_when_it_cannot_finish() {
    // The Windows script adds itself to the person's PATH, so there this runs
    // only on CI.
    if cfg!(windows) && std::env::var_os("CI").is_none() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (files, prefix) = (d.path().join("release"), d.path().join("prefix"));
    std::fs::create_dir_all(&files).unwrap();
    let base = serve(files.clone());

    release(&files, "one");
    let o = install(&base, &prefix, None);
    assert!(o.status.success(), "{}", said(&o));
    assert!(said(&o).contains("notencrypted"), "{}", said(&o));
    assert_eq!(installed(&prefix), ["one", "one"]);
    let clean = listing(&prefix);
    assert_eq!(clean.len(), 5, "{clean:?}");

    release(&files, "two");
    let o = install(&base, &prefix, None);
    assert!(o.status.success(), "{}", said(&o));
    assert_eq!(installed(&prefix), ["two", "two"]);
    assert_eq!(listing(&prefix), clean);

    // The programs are swapped first; then the web files cannot be.
    release(&files, "three");
    let o = with_stuck_web_files(d.path(), &prefix, |path| install(&base, &prefix, path));
    assert!(!o.status.success(), "{}", said(&o));
    assert!(said(&o).contains("nothingwaschanged"), "{}", said(&o));
    assert_eq!(installed(&prefix), ["two", "two"]);
    assert_eq!(listing(&prefix), clean);
}

/// Runs `f` while the web files cannot be replaced: an `mv` that refuses to
/// put the new ones in place.
#[cfg(unix)]
fn with_stuck_web_files(dir: &Path, _prefix: &Path, f: impl FnOnce(Option<&OsStr>) -> Output) -> Output {
    use std::os::unix::fs::PermissionsExt;
    let shim = dir.join("shim");
    std::fs::create_dir_all(&shim).unwrap();
    let mv = shim.join("mv");
    let text = "#!/bin/sh\ncase \"$1\" in */polyph-9.9.9-*/share/polyph) exit 1 ;; esac\nexec /bin/mv \"$@\"\n";
    std::fs::write(&mv, text).unwrap();
    std::fs::set_permissions(&mv, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = shim.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap());
    f(Some(&path))
}

/// Runs `f` while the web files cannot be replaced: one is open elsewhere.
#[cfg(windows)]
fn with_stuck_web_files(_dir: &Path, prefix: &Path, f: impl FnOnce(Option<&OsStr>) -> Output) -> Output {
    use std::os::windows::fs::OpenOptionsExt;
    // Others may read it, not rename or delete it (FILE_SHARE_READ).
    let page = prefix.join("share/polyph/web/index.html");
    let _held = std::fs::OpenOptions::new().read(true).share_mode(1).open(page).unwrap();
    f(None)
}

/// `curl | sh` runs whatever arrived before the connection dropped.
#[cfg(unix)]
#[test]
fn a_script_cut_off_part_way_does_nothing() {
    let text = std::fs::read_to_string(script("install.sh")).unwrap();
    let d = tempfile::tempdir().unwrap();
    let (cut, prefix) = (d.path().join("cut.sh"), d.path().join("prefix"));
    // Every whole number of lines but the last, which calls `main`.
    let ends: Vec<usize> = text.trim_end().match_indices('\n').map(|(i, _)| i).collect();
    assert!(ends.len() > 50);
    for end in ends {
        std::fs::write(&cut, &text[..=end]).unwrap();
        let o = Command::new("sh")
            .arg(&cut)
            .env("POLYPH_PREFIX", &prefix)
            .env("POLYPH_INSTALL_BASE", "http://127.0.0.1:9")
            .output()
            .unwrap();
        assert!(!said(&o).contains("polyphinstall:"), "it ran something: {}", said(&o));
        assert!(!prefix.exists());
    }
}
