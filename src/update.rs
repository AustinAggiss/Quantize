//! Self-update check and helper (`quantize --update`, `quantize --is <ver>`).
//! Uses system `curl` so the resident binary carries zero TLS/HTTP crate overhead.

#![allow(dead_code)]

use crate::settings::Settings;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const PLACE: &str = match option_env!("QUANTIZE_UPDATE_URL") {
    Some(u) => u,
    None => "https://github.com/G-Man64/Quantize/releases",
};
const MOST: usize = 128 << 20;

pub static FILES: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Clone, PartialEq, Debug)]
pub enum State {
    Unknown,
    Asking,
    Newest,
    Failed,
    New(String),
    Loading(String, f32),
}

impl State {
    pub fn version(&self) -> Option<&str> {
        match self {
            State::New(v) | State::Loading(v, _) => Some(v),
            _ => None,
        }
    }
}

fn numbers(v: &str) -> Option<[u32; 3]> {
    let mut n = v.split('.').map(|p| p.parse().ok());
    let v = [n.next()??, n.next()??, n.next()??];
    n.next().is_none().then_some(v)
}

pub fn newer(url: &str, now: &str) -> Option<String> {
    let v = url.rsplit_once("/tag/v")?.1.trim();
    (numbers(v)? > numbers(now)?).then(|| v.to_string())
}

pub fn load(url: &str) -> Result<Vec<u8>, String> {
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "120", "--compressed", url])
        .output()
        .map_err(|e| format!("curl failed: {e}"))?;
    if !out.status.success() {
        return Err(format!("HTTP error ({})", out.status));
    }
    if out.stdout.len() > MOST {
        return Err("response too large".into());
    }
    Ok(out.stdout)
}

fn head_redirect_url(url: &str) -> Result<String, String> {
    let out = Command::new("curl")
        .args(["-fsSLI", "--max-time", "10", "-o", "/dev/null", "-w", "%{url_effective}", url])
        .output()
        .map_err(|e| format!("curl failed: {e}"))?;
    if !out.status.success() {
        return Err(format!("HTTP error ({})", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn look() -> State {
    match head_redirect_url(&format!("{PLACE}/latest")) {
        Ok(url) => newer(&url, VERSION).map_or(State::Newest, State::New),
        Err(e) => {
            crate::log::note(format!("No answer from GitHub about updates: {e}"));
            State::Failed
        }
    }
}

fn is_appimage() -> bool {
    std::env::var_os("APPIMAGE").is_some_and(|s| !s.is_empty())
}

fn clean_appimage_env(cmd: &mut Command) {
    if is_appimage() {
        cmd.env_remove("APPIMAGE").env_remove("APPDIR").env_remove("LD_LIBRARY_PATH");
    }
}

fn files() -> Option<[PathBuf; 3]> {
    let exe = crate::app::launch_exe().ok()?;
    let name = exe.file_name()?.to_string_lossy().into_owned();
    Some([exe.clone(), exe.with_file_name(format!("{name}-update")), exe.with_file_name(format!("{name}-before-update"))])
}

fn runs(file: &Path, version: &str) -> bool {
    let mut cmd = Command::new(file);
    cmd.args(["--is", version]);
    clean_appimage_env(&mut cmd);
    let Ok(mut p) = cmd.spawn() else { return false };
    let t = Instant::now();
    while t.elapsed().as_secs() < 15 {
        match p.try_wait() {
            Ok(Some(s)) => return s.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(_) => break,
        }
    }
    let _ = p.kill();
    let _ = p.wait();
    false
}

fn swap(exe: &Path, new: &Path, old: &Path) -> std::io::Result<()> {
    let _files = FILES.lock();
    let _ = std::fs::remove_file(old);
    std::fs::rename(exe, old)?;
    std::fs::rename(new, exe).map_err(|e| {
        let _ = std::fs::rename(old, exe);
        e
    })
}

pub fn install(version: &str, step: &dyn Fn(f32)) -> bool {
    let Some([exe, new, old]) = files() else { return false };
    let all = || -> Result<(), String> {
        step(0.1);
        let asset = if is_appimage() {
            format!("Quantize-{version}-x86_64.AppImage")
        } else {
            "quantize-linux-x86_64".to_string()
        };
        let data = load(&format!("{PLACE}/download/v{version}/{asset}"))?;
        step(0.8);
        if !data.starts_with(b"\x7fELF") {
            return Err("the download is not a Linux ELF binary".into());
        }
        std::fs::write(&new, data).map_err(|e| format!("write: {e}"))?;
        let _ = std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755));
        if !runs(&new, version) {
            return Err("the new program does not start here".into());
        }
        swap(&exe, &new, &old).map_err(|e| format!("swap: {e}"))?;
        step(1.0);
        Ok(())
    };
    let done = all();
    match &done {
        Ok(_) => crate::log::note(format!("Updated from {VERSION} to {version}")),
        Err(e) => {
            let _ = std::fs::remove_file(&new);
            crate::log::fault(format!("Update to {version} not possible, {e}"));
        }
    }
    done.is_ok()
}

pub fn clean(all: bool) {
    if let Some([_, new, old]) = files() {
        let _ = std::fs::remove_file(old);
        if all {
            let _ = std::fs::remove_file(new);
        }
    }
}

pub fn restart(state: isize) {
    let Ok(exe) = crate::app::launch_exe() else { return };
    let _ = crate::app::ipc_send("QUIT");
    std::thread::sleep(Duration::from_millis(300));
    if state != 0 {
        let mut c = Command::new(&exe);
        if state == crate::app::PAUSED {
            c.arg("--paused");
        }
        clean_appimage_env(&mut c);
        let _ = c.spawn();
    }
    let mut ui = Command::new(&exe);
    ui.args(["--ui", "--updated"]);
    clean_appimage_env(&mut ui);
    let _ = ui.spawn();
}

pub fn helper() {
    clean(false);
    let State::New(v) = look() else { return };
    let mut s = Settings::load();
    let first = s.told != v;
    if first {
        s.told = v.clone();
        let _ = s.save();
    }
    if first {
        crate::toast::run("update", Some(v.into()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        let at = |v: &str| format!("https://github.com/G-Man64/Quantize/releases/tag/v{v}");
        assert_eq!(newer(&at("0.2.0"), "0.1.0").as_deref(), Some("0.2.0"));
        assert_eq!(newer(&at("0.10.0"), "0.9.1").as_deref(), Some("0.10.0"));
        for v in ["0.1.0", "0.0.9", "1.0", "1.0.0-beta", "1.2.3.4", "1.0.0/../x"] {
            assert_eq!(newer(&at(v), "0.1.0"), None, "{v}");
        }
        assert_eq!(newer("https://github.com/G-Man64/Quantize/releases", "0.1.0"), None);
    }

    #[test]
    fn swap_and_back() {
        let d = std::env::temp_dir().join(format!("quantize-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let [exe, new, old] = ["quantize", "quantize-update", "quantize-before-update"].map(|n| d.join(n));
        std::fs::write(&exe, "1").unwrap();
        assert!(swap(&exe, &new, &old).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"1");
        std::fs::write(&new, "2").unwrap();
        swap(&exe, &new, &old).unwrap();
        assert_eq!((std::fs::read(&exe).unwrap(), std::fs::read(&old).unwrap()), (b"2".to_vec(), b"1".to_vec()));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
