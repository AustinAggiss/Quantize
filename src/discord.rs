//! Discord Rich Presence on Linux via Unix domain socket (`$XDG_RUNTIME_DIR/discord-ipc-{0..9}`,
//! plus Flatpak & Snap socket locations) and Discord detectable game cover fetching.

#![allow(dead_code)]

use crate::settings::Settings;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

const APP: &str = "1533544527766229113";
const LOGO: &str = "openclip";

#[derive(Clone, PartialEq, Debug)]
pub struct Playing {
    pub game: String,
    pub since: u64,
    pub cover: String,
}

pub struct Status(Sender<Option<Playing>>);

impl Status {
    pub fn new() -> Status {
        let (tx, rx) = channel();
        std::thread::spawn(move || run(rx));
        Status(tx)
    }

    pub fn show(&self, p: Option<Playing>) {
        let _ = self.0.send(p);
    }
}

fn run(rx: Receiver<Option<Playing>>) {
    let mut want: Option<Playing> = None;
    let mut pipe: Option<UnixStream> = None;
    loop {
        match rx.recv_timeout(Duration::from_secs(if want.is_some() { 20 } else { 3600 })) {
            Ok(w) => want = rx.try_iter().last().unwrap_or(w),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let Some(p) = &want else {
            pipe = None;
            continue;
        };
        for _ in 0..2 {
            if pipe.is_none() {
                pipe = connect();
            }
            let Some(f) = &mut pipe else { break };
            if tell(f, p).is_ok() {
                break;
            }
            pipe = None;
        }
    }
}

fn tell(f: &mut (impl Read + Write), p: &Playing) -> std::io::Result<()> {
    send(f, 1, &activity(p, true))?;
    if !has_title(&answer(f)?, &p.game) {
        send(f, 1, &activity(p, false))?;
        answer(f)?;
    }
    Ok(())
}

fn has_title(answer: &str, game: &str) -> bool {
    let all = texts(answer.as_bytes());
    let want = short(game);
    !all.iter().any(|t| t.1 == "evt" && t.2 == "ERROR") && all.iter().any(|t| t.1 == "name" && t.2 == want)
}

fn short(t: &str) -> String {
    t.chars().filter(|c| !c.is_control()).take(120).collect()
}

fn socket_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for var in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"] {
        if let Ok(v) = std::env::var(var) {
            if !v.is_empty() {
                let p = PathBuf::from(&v);
                dirs.push(p.clone());
                dirs.push(p.join("app/com.discordapp.Discord"));
                dirs.push(p.join("snap.discord"));
            }
        }
    }
    dirs.push(PathBuf::from("/tmp"));
    dirs
}

fn connect() -> Option<UnixStream> {
    for dir in socket_dirs() {
        for i in 0..10 {
            let p = dir.join(format!("discord-ipc-{i}"));
            let Ok(mut s) = UnixStream::connect(&p) else { continue };
            let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
            let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
            if send(&mut s, 0, &format!("{{\"v\":1,\"client_id\":\"{APP}\"}}")).is_ok() && answer(&mut s).is_ok() {
                return Some(s);
            }
        }
    }
    None
}

fn send(f: &mut impl Write, kind: u32, t: &str) -> std::io::Result<()> {
    let mut b = [kind.to_le_bytes(), (t.len() as u32).to_le_bytes()].concat();
    b.extend_from_slice(t.as_bytes());
    f.write_all(&b)
}

fn answer(f: &mut (impl Read + Write)) -> std::io::Result<String> {
    loop {
        let mut h = [0u8; 8];
        f.read_exact(&mut h)?;
        let n = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
        if n(4) > 1 << 20 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let mut b = vec![0; n(4) as usize];
        f.read_exact(&mut b)?;
        let t = String::from_utf8_lossy(&b).into_owned();
        match n(0) {
            1 => return Ok(t),
            3 => send(f, 4, &t)?,
            _ => return Err(std::io::ErrorKind::ConnectionAborted.into()),
        }
    }
}

fn quote(t: &str) -> String {
    let mut o = String::from("\"");
    for c in short(t).chars() {
        match c {
            '"' | '\\' => o.extend(['\\', c]),
            c => o.push(c),
        }
    }
    o + "\""
}

fn activity(p: &Playing, title: bool) -> String {
    let (game, logo) = (quote(&p.game), "OpenClip");
    let pictures = if p.cover.is_empty() {
        format!("\"large_image\":\"{LOGO}\",\"large_text\":\"{logo}\"")
    } else {
        format!("\"large_image\":{},\"large_text\":{game},\"small_image\":\"{LOGO}\",\"small_text\":\"{logo}\"", quote(&p.cover))
    };
    let words = if title {
        format!("\"name\":{game},\"details\":\"Clipping with OpenClip\",\"status_display_type\":0")
    } else {
        format!("\"details\":{game},\"state\":\"Clipping with OpenClip\"")
    };
    format!(
        "{{\"cmd\":\"SET_ACTIVITY\",\"nonce\":\"1\",\"args\":{{\"pid\":{},\"activity\":{{{words},\"timestamps\":{{\"start\":{}}},\"assets\":{{{pictures}}}}}}}}}",
        std::process::id(),
        p.since
    )
}

fn file() -> PathBuf {
    Settings::config_dir().join("openclip-covers.txt")
}

pub fn cover(game: &str) -> Option<String> {
    let key = crate::games::key(game);
    std::fs::read_to_string(file()).ok()?.lines().rev().find_map(|l| l.split_once('=').filter(|x| x.0 == key).map(|x| x.1.to_string()))
}

pub fn helper(game: &str, exe: &str) {
    let Some(url) = find(game, exe) else { return };
    let line = format!("{}={url}\n", crate::games::key(game));
    if let Some(p) = file().parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let _ = std::fs::File::options().append(true).create(true).open(file()).and_then(|mut f| f.write_all(line.as_bytes()));
    let _ = crate::app::ipc_send("COVER");
}

pub fn save_known() {
    let path = crate::games::known_path();
    let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    if age.map_or(false, |a| a.as_secs() < 7 * 24 * 3600) {
        return;
    }
    let Ok(list) = crate::update::load(LIST) else { return };
    let text = known_games(&list);
    if text.lines().count() < 1000 {
        return;
    }
    let _ = crate::settings::write_whole(&path, &text);
}

/// Extract both Linux native and Win32 (Proton/Wine) game executables from Discord's detectable list.
fn known_games(list: &[u8]) -> String {
    let mut out = String::new();
    let (mut name, mut theme, mut files) = (String::new(), false, vec![]);
    let (mut file, mut launcher) = (String::new(), false);
    for (depth, key, v) in texts(list) {
        match (depth, key.as_str()) {
            (0, _) => {
                if theme && !name.contains(['|', '\n', '\r']) {
                    files.iter().for_each(|f| out += &format!("{f}|{name}\n"));
                }
                (name, theme, files, launcher) = (String::new(), false, vec![], false);
            }
            (2, "name") => name = v,
            (2, "themes") => theme |= v != "Educational",
            (3, "is_launcher") => launcher = v == "true",
            (3, "name") => file = v.to_lowercase(),
            (3, "os") => {
                let common = ["game.exe", "launcher.exe", "client.exe", "start.exe", "main.exe", "app.exe", "nw.exe", "player.exe", "game", "launcher", "start.sh"].contains(&file.as_str());
                if matches!(v.as_str(), "win32" | "linux") && !launcher && !common && !file.contains(['>', '|']) && !file.is_empty() {
                    files.push(std::mem::take(&mut file));
                }
                launcher = false;
            }
            _ => {}
        }
    }
    out
}

const LIST: &str = "https://discord.com/api/v10/applications/detectable";

fn find(game: &str, exe: &str) -> Option<String> {
    let list = crate::update::load(LIST).ok()?;
    let g = find_in(&list, game, exe)?;
    let icon = g.icon.or_else(|| {
        let page = crate::update::load(&format!("https://discord.com/api/v10/applications/{}/rpc", g.id)).ok()?;
        texts(&page).into_iter().find(|t| t.0 == 1 && t.1 == "icon").map(|t| t.2)
    });
    let hash = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    icon.filter(|i| hash(i) && hash(&g.id)).map(|i| format!("https://cdn.discordapp.com/app-icons/{}/{i}.png?size=512", g.id))
}

#[derive(Default, Clone, Debug, PartialEq)]
struct Entry {
    id: String,
    icon: Option<String>,
    rank: u32,
}

fn find_in(list: &[u8], game: &str, exe: &str) -> Option<Entry> {
    let want = crate::games::key(game);
    let exe = exe.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase();
    let common = ["game.exe", "launcher.exe", "java.exe", "javaw.exe", "client.exe", "start.exe", ""].contains(&exe.as_str());
    let (mut best, mut now) = (Entry::default(), Entry::default());
    for (depth, key, v) in texts(list) {
        match (depth, key.as_str()) {
            (0, _) => {
                if (now.rank, now.icon.is_some()) > (best.rank, best.icon.is_some()) {
                    best = now;
                }
                now = Entry::default();
            }
            (2, "id") => now.id = v,
            (2, "icon_hash") => now.icon = Some(v),
            (2, "name") if crate::games::key(&v) == want => now.rank = 3,
            (2, "aliases") if crate::games::key(&v) == want => now.rank = now.rank.max(2),
            (3, "name") if !common && v.rsplit('/').next().map_or(false, |f| f.eq_ignore_ascii_case(&exe)) => now.rank = now.rank.max(1),
            _ => {}
        }
    }
    (best.rank > 0 && !best.id.is_empty()).then_some(best)
}

fn texts(d: &[u8]) -> Vec<(usize, String, String)> {
    let mut out = vec![];
    let mut open: Vec<(bool, String)> = vec![];
    let mut i = 0;
    while i < d.len() {
        match d[i] {
            b'{' => open.push((false, String::new())),
            b'[' => {
                let key = open.last().map_or(String::new(), |o| o.1.clone());
                open.push((true, key));
            }
            b'}' | b']' => {
                open.pop();
                if d[i] == b'}' && open.len() <= 1 {
                    out.push((0, String::new(), String::new()));
                }
            }
            b'"' => {
                let (mut t, from) = (vec![], i + 1);
                i = from;
                while i < d.len() && d[i] != b'"' {
                    if d[i] == b'\\' && i + 1 < d.len() {
                        i += 1;
                        if d[i] == b'u' && i + 4 < d.len() {
                            let n = std::str::from_utf8(&d[i + 1..i + 5]).ok().and_then(|h| u32::from_str_radix(h, 16).ok());
                            t.extend(n.and_then(char::from_u32).unwrap_or(' ').to_string().bytes());
                            i += 5;
                            continue;
                        }
                    }
                    t.push(d[i]);
                    i += 1;
                }
                let t = String::from_utf8_lossy(&t).into_owned();
                let is_key = d[(i + 1).min(d.len())..].iter().find(|c| !c.is_ascii_whitespace()) == Some(&b':');
                let depth = open.iter().filter(|o| !o.0).count() + open.first().map_or(false, |o| o.0) as usize;
                if let Some(o) = open.last_mut() {
                    if is_key && !o.0 {
                        o.1 = t;
                    } else {
                        out.push((depth, o.1.clone(), t));
                    }
                }
            }
            b't' | b'f' => {
                let t = if d[i] == b't' { "true" } else { "false" };
                let depth = open.iter().filter(|o| !o.0).count() + open.first().map_or(false, |o| o.0) as usize;
                out.push((depth, open.last().map_or(String::new(), |o| o.1.clone()), t.into()));
                i += t.len();
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"[{"aliases": ["CS2", "Counter Strike II"], "executables": [{"is_launcher": false, "name": "win64/cs2.exe", "os": "win32"}], "icon_hash": "aa11", "id": "1", "name": "Counter-Strike 2", "themes": ["Action"]},
        {"aliases": [], "executables": [{"name": "game.exe"}], "icon_hash": null, "id": "2", "name": "Say \"Hi\" \u00e9", "third_party_skus": [{"id": "9"}]},
        {"aliases": [], "executables": [{"name": "peak/peak.exe"}], "icon_hash": "cc", "id": "3", "name": "PEAK"}, {"icon_hash": null, "id": "4", "name": "PEAK"}]"#;

    #[test]
    fn finds_the_game() {
        let f = |g: &str, e: &str| find_in(SAMPLE.as_bytes(), g, e).map(|x| (x.id, x.icon));
        let is = |id: &str, icon: Option<&str>| Some((id.to_string(), icon.map(String::from)));
        assert_eq!(f("Counter-Strike 2", ""), is("1", Some("aa11")));
        assert_eq!(f("cs2", ""), is("1", Some("aa11")));
        assert_eq!(f("Something", "/games/CS2.exe"), is("1", Some("aa11")));
        assert_eq!(f("Say \"hi\" é", ""), is("2", None));
        assert_eq!(f("Something", "/games/game.exe"), None);
        assert_eq!(f("Peak", ""), is("3", Some("cc")));
        assert_eq!(f("Nothing", "nothing.exe"), None);
    }

    #[test]
    fn known_games_only() {
        let l = r#"[{"executables": [{"is_launcher": true, "name": "riotclient.exe", "os": "win32"}, {"is_launcher": false, "name": "Win64/VALORANT.exe", "os": "win32"}, {"is_launcher": false, "name": "bin/cs2", "os": "linux"}], "id": "1", "name": "VALORANT", "overlay": true, "themes": ["Action", "Fantasy"]},
            {"executables": [{"is_launcher": false, "name": "bin/krita.exe", "os": "win32"}], "id": "2", "name": "Krita", "themes": []}]"#;
        assert_eq!(known_games(l.as_bytes()), "win64/valorant.exe|VALORANT\nbin/cs2|VALORANT\n");
    }

    #[test]
    fn message_is_right() {
        let p = Playing { game: "Say \"Hi\"\n".into(), since: 5, cover: "https://x/y.png".into() };
        let t = activity(&p, true);
        let all = texts(t.as_bytes());
        let get = |k: &str| all.iter().find(|x| x.1 == k).map(|x| x.2.clone()).unwrap_or_default();
        assert_eq!((get("name").as_str(), get("large_image").as_str(), get("small_image").as_str()), ("Say \"Hi\"", "https://x/y.png", LOGO));
        assert_eq!(t.matches('{').count(), t.matches('}').count());
        assert_eq!(get("details"), "Clipping with OpenClip");
        assert!(has_title(r#"{"cmd":"SET_ACTIVITY","data":{"name":"Say \"Hi\"","type":0},"evt":null}"#, &p.game));
        assert!(!has_title(r#"{"cmd":"SET_ACTIVITY","data":{"name":"Open Clip","type":0},"evt":null}"#, &p.game));
        assert!(!has_title(r#"{"cmd":"SET_ACTIVITY","data":{"code":4000,"message":"name"},"evt":"ERROR"}"#, &p.game));
    }
}
