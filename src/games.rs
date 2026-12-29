//! Games: Linux-native game detection (Steam `appmanifest_*.acf` / `SteamAppId`, Proton/Wine `.exe`,
//! Gamescope, Lutris, Heroic, Flatpak, Discord detectable games list, user custom games)
//! and clip game tagging via `user.openclip.game` xattr (with subfolder/filename fallback).

#![allow(dead_code)]

use crate::settings::Settings;
use std::collections::VecDeque;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const DESKTOP: &str = "Desktop";
const XATTR_GAME: &str = "user.openclip.game";

pub fn key(n: &str) -> String {
    n.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

pub fn plain_word(n: &str) -> bool {
    const W: [&str; 22] = [
        "", "openclip", "clip2", "clip", "clips", "replay", "replays", "video", "videos", "capture", "captures", "recording", "recordings", "highlights", "exports", "edited", "medal", "medaltv", "obs",
        "screenrecording", "favorites", "bandicam",
    ];
    W.contains(&key(n).as_str())
}

/// The name without the date and time at its end. None when it has no date.
pub fn bare(stem: &str) -> Option<String> {
    let end = stem.trim_end_matches(".DVR");
    let head = end.trim_end_matches(|c: char| c.is_ascii_digit() || "-_.: TZ".contains(c));
    let digits = end[head.len()..].bytes().filter(|b| b.is_ascii_digit()).count();
    if digits < 8 {
        return None;
    }
    let mut head = head.trim_end_matches(['-', '_', ' ']).to_string();
    let tail = end[head.len()..].trim_start_matches(['-', '_', ' ']);
    if let Some((first, rest)) = tail.split_once([' ', '_']) {
        if first.len() <= 2 && first.bytes().all(|b| b.is_ascii_digit()) && rest.bytes().filter(|b| b.is_ascii_digit()).count() >= 8 && !head.is_empty() {
            head = format!("{head} {first}");
        }
    }
    Some(if plain_word(&head) { String::new() } else { head })
}

pub fn known_path() -> PathBuf {
    Settings::config_dir().join("openclip-games.txt")
}

/// Write game tag to `user.openclip.game` extended attribute (stays with clip across renames/moves).
pub fn set(path: &Path, game: &str) -> std::io::Result<()> {
    let p = CString::new(path.as_os_str().as_bytes()).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    let attr = CString::new(XATTR_GAME).unwrap();
    let val = game.as_bytes();
    let rc = unsafe { libc::setxattr(p.as_ptr(), attr.as_ptr(), val.as_ptr() as *const _, val.len(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Read game tag from `user.openclip.game` xattr.
pub fn label(path: &Path) -> Option<String> {
    let p = CString::new(path.as_os_str().as_bytes()).ok()?;
    let attr = CString::new(XATTR_GAME).unwrap();
    let mut buf = [0u8; 256];
    let n = unsafe { libc::getxattr(p.as_ptr(), attr.as_ptr(), buf.as_mut_ptr() as *mut _, buf.len()) };
    if n > 0 {
        let s = String::from_utf8_lossy(&buf[..n as usize]).trim().to_string();
        (!s.is_empty()).then_some(s)
    } else {
        None
    }
}

/// Determine the game of a clip: xattr first, then subfolder name, then filename prefix before date.
pub fn of_clip(path: &Path, root: &Path) -> String {
    if let Some(g) = label(path) {
        return g;
    }
    if let Some(parent) = path.parent() {
        if parent != root {
            if let Some(dir) = parent.file_name().and_then(|n| n.to_str()) {
                if !plain_word(dir) {
                    return dir.to_string();
                }
            }
        }
    }
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        if let Some(b) = bare(stem) {
            if !b.is_empty() {
                return b;
            }
        }
    }
    DESKTOP.into()
}

/// Programs that are never games.
const NEVER: &[&str] = &[
    "chrome", "chromium", "firefox", "brave", "opera", "vivaldi", "zen", "librewolf", "waterfox",
    "vlc", "mpv", "kodi", "spotify", "obs", "discord", "discordptb", "discordcanary", "vesktop",
    "equibop", "teamspeak", "ts3client_linux_amd64", "mumble", "slack", "telegram", "steam",
    "steamwebhelper", "wineserver", "wine64-preloader", "wine-preloader", "pressure-vessel-wrap",
    "reaper", "bwrap", "pv-bwrap", "gamescope", "heroic", "lutris", "bottles", "prismlauncher",
    "code", "konsole", "dolphin", "plasmashell", "kwin_wayland", "kwin_x11", "openclip",
    "blender", "krita", "gimp", "godot", "unity", "bash", "zsh", "fish", "sh", "python", "python3",
];

/// Look up a Steam AppID in local `appmanifest_<appid>.acf` files across Steam library folders.
fn steam_app_name(appid: &str) -> Option<String> {
    if appid.is_empty() || !appid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let home = std::env::var("HOME").ok()?;
    let mut roots = vec![
        PathBuf::from(&home).join(".local/share/Steam/steamapps"),
        PathBuf::from(&home).join(".steam/steam/steamapps"),
    ];
    // Parse libraryfolders.vdf for additional Steam drives
    for r in roots.clone() {
        if let Ok(vdf) = std::fs::read_to_string(r.join("libraryfolders.vdf")) {
            for line in vdf.lines() {
                if let Some(pos) = line.find("\"path\"") {
                    let rest = line[pos + 6..].trim();
                    if let Some(p) = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                        roots.push(PathBuf::from(p).join("steamapps"));
                    }
                }
            }
        }
    }
    let manifest = format!("appmanifest_{appid}.acf");
    for r in roots {
        if let Ok(text) = std::fs::read_to_string(r.join(&manifest)) {
            for line in text.lines() {
                let l = line.trim();
                if let Some(rest) = l.strip_prefix("\"name\"") {
                    if let Some(name) = rest.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                        if !name.is_empty() && !name.starts_with("Proton ") && !name.starts_with("Steam Linux Runtime") {
                            return Some(name.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

/// Inspect `/proc` for a running game (Steam/Proton, Wine `.exe`, custom user games, Discord detectable list).
pub fn detect_running_game(own: &[(String, String)]) -> Option<(String, String, u32)> {
    let known = std::fs::read_to_string(known_path()).unwrap_or_default();
    let known_entries: Vec<(&str, &str)> = known.lines().filter_map(|l| l.split_once('|')).collect();

    let Ok(rd) = std::fs::read_dir("/proc") else { return None };
    let mut best: Option<(u8, String, String, u32)> = None; // (priority, game_name, exe, pid)

    for entry in rd.flatten() {
        let fname = entry.file_name();
        let Some(pid_s) = fname.to_str() else { continue };
        let Ok(pid) = pid_s.parse::<u32>() else { continue };
        if pid < 100 {
            continue;
        }
        let pdir = entry.path();
        let cmd_raw = match std::fs::read(pdir.join("cmdline")) {
            Ok(b) if !b.is_empty() => b,
            _ => continue,
        };
        let args: Vec<String> = cmd_raw
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let Some(first_arg) = args.first() else { continue };
        let exe_path = std::fs::read_link(pdir.join("exe"))
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| first_arg.clone());

        // Extract Windows `.exe` name if running under Proton/Wine
        let wine_exe = args
            .iter()
            .find(|a| a.to_ascii_lowercase().ends_with(".exe"))
            .map(|a| a.rsplit(['\\', '/']).next().unwrap_or(a).to_lowercase());
        let base_bin = Path::new(&exe_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_lowercase();

        let effective = wine_exe.as_deref().unwrap_or(&base_bin);
        let stem = effective.trim_end_matches(".exe");
        if effective.is_empty() || NEVER.contains(&stem) || effective.contains("openclip") {
            continue;
        }

        // 1. User's custom added games (highest priority)
        if let Some((_, gname)) = own.iter().find(|(p, _)| {
            let pf = p.rsplit(['\\', '/']).next().unwrap_or(p).to_lowercase();
            pf == effective || pf == base_bin || p == &exe_path
        }) {
            return Some((gname.clone(), effective.to_string(), pid));
        }

        // 2. SteamAppId in `/proc/<pid>/environ`
        if let Ok(env_raw) = std::fs::read(pdir.join("environ")) {
            for item in env_raw.split(|&b| b == 0) {
                if let Some(id_bytes) = item.strip_prefix(b"SteamAppId=").or_else(|| item.strip_prefix(b"SteamGameId=")) {
                    let id = String::from_utf8_lossy(id_bytes);
                    if id != "0" {
                        if let Some(gname) = steam_app_name(&id) {
                            if best.as_ref().map_or(true, |b| b.0 < 3) {
                                best = Some((3, gname, effective.to_string(), pid));
                            }
                            break;
                        }
                    }
                }
            }
        }

        // 3. Discord detectable games list (`openclip-games.txt`)
        if best.as_ref().map_or(true, |b| b.0 < 2) {
            for &(kexe, gname) in &known_entries {
                let kbase = kexe.rsplit(['\\', '/']).next().unwrap_or(kexe);
                if kbase == effective {
                    best = Some((2, gname.to_string(), effective.to_string(), pid));
                    break;
                }
            }
        }
    }

    best.map(|(_, g, e, pid)| (g, e, pid))
}

/// List running user applications for "Add a missing game" picker in Settings.
pub fn running_apps() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/proc") else { return out };
    let my_uid = unsafe { libc::getuid() };
    for entry in rd.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
        if pid < 200 { continue; }
        let pdir = entry.path();
        if let Ok(st) = std::fs::read_to_string(pdir.join("status")) {
            let uid_ok = st.lines().find(|l| l.starts_with("Uid:")).and_then(|l| l.split_whitespace().nth(1)).and_then(|u| u.parse::<u32>().ok()) == Some(my_uid);
            if !uid_ok { continue; }
        }
        let Ok(exe) = std::fs::read_link(pdir.join("exe")) else { continue };
        let Some(name) = exe.file_name().and_then(|n| n.to_str()) else { continue };
        let low = name.to_lowercase();
        if NEVER.contains(&low.as_str()) || low.starts_with("k") && low.ends_with("d") {
            continue;
        }
        let path_s = exe.to_string_lossy().into_owned();
        if !out.iter().any(|(p, _)| p == &path_s) {
            out.push((path_s, name.to_string()));
        }
    }
    out.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
    out.truncate(30);
    out
}

#[derive(Clone)]
pub struct Game {
    pub name: String,
    pub exe: String,
    pub pid: u32,
    pub since: u64,
}

#[derive(Default)]
pub struct Watch {
    seen: VecDeque<Option<String>>,
    own: Vec<(String, String)>,
    pub playing: Option<Game>,
    last_scan: Option<Instant>,
}

impl Watch {
    pub fn set_own(&mut self, own: &[(String, String)]) {
        if self.own != own {
            self.own = own.to_vec();
            self.playing = None;
            self.last_scan = None;
        }
    }

    pub fn look(&mut self, keep: usize) {
        if self.last_scan.map_or(true, |t| t.elapsed() >= Duration::from_secs(2)) {
            self.last_scan = Some(Instant::now());
            match detect_running_game(&self.own) {
                Some((name, exe, pid)) => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |t| t.as_secs());
                    let since = self.playing.as_ref().filter(|p| p.name == name).map_or(now, |p| p.since);
                    self.playing = Some(Game { name, exe, pid, since });
                }
                None => self.playing = None,
            }
        }
        let g = self.playing.as_ref().map(|p| p.name.clone());
        self.seen.push_back(g);
        while self.seen.len() > keep.max(1) {
            self.seen.pop_front();
        }
    }

    pub fn game(&self, looks: usize) -> Option<String> {
        let seen: Vec<_> = self.seen.iter().rev().take(looks.max(1)).collect();
        let count = |g: &str| seen.iter().filter(|x| x.as_deref() == Some(g)).count();
        let best = seen.iter().filter_map(|x| x.as_ref()).max_by_key(|g| count(g))?;
        (count(best) * 4 >= seen.len()).then(|| best.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for (stem, want) in [
            ("OpenClip 2026-12-21 21-48-10", Some("")),
            ("Clip_26-09-19_23.45_2", Some("")),
            ("Clip_13.04.26_22.13", Some("")),
            ("2026-04-28 17-52-47", Some("")),
            ("Roblox-2026-02-20T23_54_32.322Z", Some("Roblox")),
            ("Counter-Strike 2 2026-12-21 21-48-10", Some("Counter-Strike 2")),
            ("Rocket League 2024.01.02 - 03.04.05.06.DVR", Some("Rocket League")),
            ("Ace on Mirage", None),
            ("Round 12", None),
        ] {
            assert_eq!(bare(stem).as_deref(), want, "{stem}");
        }
    }

    #[test]
    fn xattr_roundtrip() {
        let p = std::env::temp_dir().join(format!("openclip-xattr-{}.mp4", std::process::id()));
        std::fs::write(&p, b"test").unwrap();
        if set(&p, "Counter-Strike 2").is_ok() {
            assert_eq!(label(&p).as_deref(), Some("Counter-Strike 2"));
        }
        let _ = std::fs::remove_file(&p);
    }
}
