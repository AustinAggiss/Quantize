//! The screens of this PC, and the choice of the screen that Quantize records.
//! Enumerates outputs via KDE `kscreen-doctor -j` (primary on Plasma 6 Wayland),
//! with `xrandr` and `/sys/class/drm` fallbacks.

#![allow(dead_code)]

use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Screen {
    /// Connector name, e.g. `DP-1`, `HDMI-A-1`.
    pub name: String,
    /// Persistent ID (KDE output UUID or connector name).
    pub id: String,
    /// Human-readable model/description if available.
    pub model: String,
    /// Left, top, width, height on the desktop in pixels.
    pub at: (i32, i32, i32, i32),
    pub w: u32,
    pub h: u32,
    pub hz: u32,
    pub primary: bool,
    pub hdr: bool,
}

impl Screen {
    pub fn number(&self) -> &str {
        self.name.trim_start_matches(|c: char| !c.is_ascii_digit())
    }
}

/// Enumerate all active screens.
pub fn list() -> Vec<Screen> {
    if let Some(v) = list_kscreen() {
        if !v.is_empty() {
            return v;
        }
    }
    if let Some(v) = list_xrandr() {
        if !v.is_empty() {
            return v;
        }
    }
    vec![]
}

/// Parse `kscreen-doctor -j` without pulling in serde_json to keep binary minimal.
fn list_kscreen() -> Option<Vec<Screen>> {
    let out = Command::new("kscreen-doctor").arg("-j").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let idx = text.find("\"outputs\"")?;
    let arr_start = text[idx..].find('[')? + idx + 1;
    let bytes = text.as_bytes();
    let mut screens = Vec::new();
    let mut i = arr_start;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i] != b'{' && bytes[i] != b']' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b']' {
            break;
        }
        let obj_start = i;
        let mut depth = 0i32;
        let mut in_str = false;
        let mut esc = false;
        while i < bytes.len() {
            let b = bytes[i];
            if in_str {
                if esc { esc = false; } else if b == b'\\' { esc = true; } else if b == b'"' { in_str = false; }
            } else if b == b'"' {
                in_str = true;
            } else if b == b'{' {
                depth += 1;
            } else if b == b'}' {
                depth -= 1;
                if depth == 0 {
                    i += 1;
                    break;
                }
            }
            i += 1;
        }
        let obj = &text[obj_start..i];
        if let Some(s) = parse_kscreen_output(obj) {
            screens.push(s);
        }
    }
    screens.sort_by_key(|s| (!s.primary, s.at.0, s.at.1));
    Some(screens)
}

fn json_bool(s: &str, key: &str) -> Option<bool> {
    let pat = format!("\"{key}\"");
    let pos = s.find(&pat)? + pat.len();
    let rest = s[pos..].trim_start().strip_prefix(':')?.trim_start();
    if rest.starts_with("true") { Some(true) } else if rest.starts_with("false") { Some(false) } else { None }
}

fn json_str(s: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let pos = s.find(&pat)? + pat.len();
    let rest = s[pos..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn json_num(s: &str, key: &str) -> Option<f64> {
    let pat = format!("\"{key}\"");
    let pos = s.find(&pat)? + pat.len();
    let rest = s[pos..].trim_start().strip_prefix(':')?.trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit() && c != '.' && c != '-').unwrap_or(rest.len());
    rest[..end].parse::<f64>().ok()
}

fn parse_kscreen_output(obj: &str) -> Option<Screen> {
    if json_bool(obj, "enabled") != Some(true) || json_bool(obj, "connected") != Some(true) {
        return None;
    }
    let current_mode = json_str(obj, "currentModeId").unwrap_or_default();
    // Skip past the `"modes": [...]` array so top-level `"name"`, `"pos"`, `"size"` don't collide with mode entries!
    let top_tail = if let Some(mpos) = obj.find("\"modes\"") {
        let mut d = 0i32;
        let mut k = mpos;
        let b = obj.as_bytes();
        while k < b.len() {
            if b[k] == b'[' { d += 1; } else if b[k] == b']' { d -= 1; if d == 0 { k += 1; break; } }
            k += 1;
        }
        &obj[k..]
    } else {
        obj
    };

    let name = json_str(top_tail, "name").or_else(|| json_str(obj, "name"))?;
    let uuid = json_str(top_tail, "uuid").or_else(|| json_str(obj, "uuid")).unwrap_or_else(|| name.clone());
    let primary = json_num(top_tail, "priority").map(|p| p as i32 == 1).unwrap_or(false);
    let hdr = json_bool(obj, "hdr").unwrap_or(false);

    let (mut x, mut y) = (0i32, 0i32);
    if let Some(pidx) = top_tail.find("\"pos\"") {
        let sub = &top_tail[pidx..];
        x = json_num(sub, "x").unwrap_or(0.0) as i32;
        y = json_num(sub, "y").unwrap_or(0.0) as i32;
    }
    let (mut w, mut h) = (0u32, 0u32);
    if let Some(sidx) = top_tail.find("\"size\"") {
        let sub = &top_tail[sidx..];
        w = json_num(sub, "width").unwrap_or(0.0) as u32;
        h = json_num(sub, "height").unwrap_or(0.0) as u32;
    }

    // Find refreshRate for currentModeId inside modes[]
    let mut hz = 60u32;
    if !current_mode.is_empty() {
        let needle = format!("\"id\": \"{current_mode}\"");
        if let Some(pos) = obj.find(&needle) {
            let chunk = &obj[pos..(pos + 320).min(obj.len())];
            if let Some(rr) = json_num(chunk, "refreshRate") {
                hz = rr.round() as u32;
            }
            if w == 0 || h == 0 {
                w = json_num(chunk, "width").unwrap_or(0.0) as u32;
                h = json_num(chunk, "height").unwrap_or(0.0) as u32;
            }
        }
    }
    if w == 0 || h == 0 {
        return None;
    }
    Some(Screen {
        id: uuid,
        model: name.clone(),
        name,
        at: (x, y, w as i32, h as i32),
        w,
        h,
        hz: hz.max(1),
        primary,
        hdr,
    })
}

fn list_xrandr() -> Option<Vec<Screen>> {
    let out = Command::new("xrandr").arg("--query").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let mut screens = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if !line.contains(" connected") {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { continue };
        let primary = line.contains(" primary ");
        let geom = parts.find(|p| p.contains('x') && p.contains('+'));
        let Some(geom) = geom else { continue };
        let (wh, xy) = geom.split_once('+')?;
        let (w, h) = wh.split_once('x')?;
        let (x, y) = xy.split_once('+')?;
        let (w, h, x, y) = (w.parse::<u32>().ok()?, h.parse::<u32>().ok()?, x.parse::<i32>().ok()?, y.parse::<i32>().ok()?);
        screens.push(Screen {
            id: name.to_string(),
            model: name.to_string(),
            name: name.to_string(),
            at: (x, y, w as i32, h as i32),
            w,
            h,
            hz: 60,
            primary,
            hdr: false,
        });
    }
    Some(screens)
}

/// The automatic choice: the screen with the active window. A game wins at once, and it keeps its screen
/// for `AWAY` (20 s) after the user went to another window, for example to a chat.
#[derive(Default)]
pub struct Follow {
    now: String,
    next: String,
    left: Option<Instant>,
}

const AWAY: Duration = Duration::from_secs(20);

impl Follow {
    pub fn choose(&mut self, front: Option<String>, game: Option<String>, playing: bool, sure: bool, t: Instant) -> String {
        if let Some(g) = game {
            let left = if playing { None } else { Some(*self.left.get_or_insert(t)) };
            self.left = left;
            if left.map_or(true, |l| t.duration_since(l) < AWAY) {
                self.now = g;
                self.next.clear();
                return self.now.clone();
            }
        } else {
            self.left = None;
        }
        if let Some(s) = front {
            if s == self.now {
                self.next.clear();
            } else if sure || self.now.is_empty() || self.next == s {
                self.now = s;
                self.next.clear();
            } else {
                self.next = s;
            }
        }
        self.now.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_the_user() {
        let (mut f, start) = (Follow::default(), Instant::now());
        let mut go = |t: u64, front: &str, game: &str, playing: bool, sure: bool| {
            let o = |s: &str| (!s.is_empty()).then(|| s.to_string());
            f.choose(o(front), o(game), playing, sure, start + Duration::from_secs(t))
        };
        assert_eq!(go(0, "", "", false, false), "");
        assert_eq!(go(0, "1", "", false, false), "1");
        assert_eq!(go(1, "2", "", false, true), "2");
        assert_eq!([go(2, "3", "", false, false), go(4, "", "", false, false), go(6, "3", "", false, false)], ["2", "2", "3"]);
        assert_eq!([go(8, "1", "1", true, false), go(10, "3", "1", false, true), go(28, "3", "1", false, false)], ["1"; 3]);
        assert_eq!([go(29, "1", "1", true, false), go(40, "3", "1", false, true), go(58, "3", "1", false, false)], ["1"; 3]);
        assert_eq!([go(61, "3", "1", false, false), go(63, "3", "1", false, false), go(65, "2", "1", false, true)], ["1", "3", "2"]);
        assert_eq!(go(66, "1", "1", true, false), "1");
        assert_eq!(go(70, "3", "", false, true), "3");
    }

    #[test]
    fn real_screens() {
        let v = list();
        if !v.is_empty() {
            for s in &v {
                assert!(!s.id.is_empty() && s.w > 0 && s.h > 0 && s.hz > 0);
            }
        }
    }
}
