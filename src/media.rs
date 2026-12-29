//! Media library scanning, thumbnails, waveforms, PipeWire/FFmpeg clip playback,
//! clipboard URI copy, native file dialogs, and FreeDesktop Trash + Undo.

#![allow(dead_code)]

use crate::gfx::Img;
use std::ffi::CString;
use std::io::Write;
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

#[repr(C)]
struct OcAudioOutOpaque {
    _private: [u8; 0],
}

type OcProgressCb = extern "C" fn(frac: f32, userdata: *mut c_void);

extern "C" {
    fn oc_media_probe(path: *const c_char, w: *mut u32, h: *mut u32, fps: *mut f64, dur: *mut f64, atracks: *mut u32) -> c_int;
    fn oc_media_thumb(path: *const c_char, target_w: u32, seek_sec: f64, out_rgba: *mut *mut u8, out_w: *mut u32, out_h: *mut u32, out_dur: *mut f64) -> c_int;
    fn oc_media_free(p: *mut c_void);
    fn oc_media_decode_audio(path: *const c_char, audio_idx: c_int, start_s: f64, end_s: f64, out_pcm: *mut *mut f32, out_frames: *mut usize) -> c_int;
    fn oc_media_waveform(path: *const c_char, audio_idx: c_int, out_bins: *mut f32, n_bins: u32) -> c_int;
    fn oc_media_transcode_video(
        src_path: *const c_char,
        out_path: *const c_char,
        a: f64,
        b: f64,
        dst_w: u32,
        dst_h: u32,
        dst_fps: u32,
        bitrate: u32,
        each_frame: c_int,
        cb: OcProgressCb,
        userdata: *mut c_void,
    ) -> c_int;

    fn oc_audio_out_open() -> *mut OcAudioOutOpaque;
    fn oc_audio_out_set_track(o: *mut OcAudioOutOpaque, idx: c_int, pcm: *mut f32, frames: usize, has_parts: c_int);
    fn oc_audio_out_set_part_gain(o: *mut OcAudioOutOpaque, idx: c_int, gain: f32);
    fn oc_audio_out_control(o: *mut OcAudioOutOpaque, playing: c_int, seek_s: f64, vol: f32, gain: f32, g0: f32, g1: f32, g2: f32, loop_a: f64, loop_b: f64);
    fn oc_audio_out_pos(o: *mut OcAudioOutOpaque) -> f64;
    fn oc_audio_out_close(o: *mut OcAudioOutOpaque);
}

#[derive(Clone)]
pub struct Clip {
    pub path: PathBuf,
    pub time: SystemTime,
    pub bytes: u64,
    pub len: Option<f64>,
    pub game: Option<String>,
}

impl Clip {
    pub fn name(&self) -> String {
        self.path.file_stem().map_or(String::new(), |s| s.to_string_lossy().into_owned())
    }
}

/// All clips in the folder and its direct subfolders. The newest is first.
pub fn scan(folder: &Path) -> Vec<Clip> {
    fn add(dir: &Path, deep: bool, out: &mut Vec<Clip>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            let path = e.path();
            if m.is_dir() {
                if deep {
                    add(&path, false, out);
                }
                continue;
            }
            let ext = path.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
            if matches!(ext.as_str(), "mp4" | "mkv" | "mov") {
                let time = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                out.push(Clip { path, time, bytes: m.len(), len: None, game: None });
            }
        }
    }
    let mut out = vec![];
    add(folder, true, &mut out);
    out.sort_by(|a, b| b.time.cmp(&a.time));
    out
}

pub fn free_space(folder: &Path) -> Option<u64> {
    let mut probe = folder;
    while !probe.exists() {
        probe = probe.parent()?;
    }
    let c = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0 {
        Some(st.f_bavail as u64 * st.f_frsize as u64)
    } else {
        None
    }
}

pub fn probe(path: &Path) -> Option<(u32, u32, f64, f64, u32)> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let (mut w, mut h, mut fps, mut dur, mut at) = (0u32, 0u32, 60.0f64, 0.0f64, 0u32);
    if unsafe { oc_media_probe(c.as_ptr(), &mut w, &mut h, &mut fps, &mut dur, &mut at) } == 0 {
        Some((w, h, fps, dur, at))
    } else {
        None
    }
}

pub fn seconds(path: &Path) -> Option<f64> {
    if let Ok(mut f) = std::fs::File::open(path) {
        if let Ok((_, tracks)) = crate::cut::index(&mut f) {
            if let Some(v) = tracks.iter().find(|t| t.video) {
                if let Some(last) = v.samples.last() {
                    return Some((last.dts as f64 + last.len as f64) / v.scale as f64);
                }
            }
        }
    }
    probe(path).map(|p| p.3).filter(|&d| d > 0.0)
}

pub fn thumb_at(path: &Path, target_w: u32, seek_sec: f64) -> (Option<Img>, Option<f64>) {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return (None, None) };
    let (mut ptr, mut w, mut h, mut dur) = (std::ptr::null_mut(), 0u32, 0u32, 0.0f64);
    let rc = unsafe { oc_media_thumb(c.as_ptr(), target_w, seek_sec, &mut ptr, &mut w, &mut h, &mut dur) };
    let d_opt = (dur > 0.0).then_some(dur);
    if rc == 0 && !ptr.is_null() && w > 0 && h > 0 {
        let len = (w * h * 4) as usize;
        let px = unsafe { std::slice::from_raw_parts(ptr, len).to_vec() };
        unsafe { oc_media_free(ptr as *mut c_void) };
        (Some(Img::new(w, h, px)), d_opt)
    } else {
        (None, d_opt)
    }
}

pub fn thumb(path: &Path, target_w: u32) -> (Option<Img>, Option<f64>) {
    thumb_at(path, target_w, 0.5)
}

pub fn waveform(path: &Path, bins: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; bins];
    if let Ok(c) = CString::new(path.as_os_str().as_bytes()) {
        unsafe { oc_media_waveform(c.as_ptr(), -1, out.as_mut_ptr(), bins as u32) };
    }
    out
}

/// Decode 48kHz stereo float PCM for audio stream `audio_idx` (`-1` = default/last mix) over `[start_s, end_s]`.
pub fn decode_audio_range(path: &Path, audio_idx: i32, start_s: f64, end_s: f64) -> Option<Vec<f32>> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let (mut ptr, mut frames) = (std::ptr::null_mut(), 0usize);
    let rc = unsafe { oc_media_decode_audio(c.as_ptr(), audio_idx as c_int, start_s, end_s, &mut ptr, &mut frames) };
    if rc == 0 && !ptr.is_null() {
        let v = unsafe { std::slice::from_raw_parts(ptr, frames * 2).to_vec() };
        unsafe { oc_media_free(ptr as *mut c_void) };
        Some(v)
    } else {
        None
    }
}

extern "C" fn prog_trampoline(frac: f32, userdata: *mut c_void) {
    if userdata.is_null() { return; }
    unsafe {
        let cb = &*(userdata as *const &dyn Fn(f32));
        cb(frac.clamp(0.0, 1.0));
    }
}

pub fn transcode_video(
    src: &Path,
    out: &Path,
    a: f64,
    b: f64,
    dst_w: u32,
    dst_h: u32,
    dst_fps: u32,
    bitrate: u32,
    each_frame: bool,
    step: &dyn Fn(f32),
) -> Result<(), String> {
    let cs = CString::new(src.as_os_str().as_bytes()).map_err(|_| "bad src path")?;
    let co = CString::new(out.as_os_str().as_bytes()).map_err(|_| "bad out path")?;
    let ud = &step as *const &dyn Fn(f32) as *mut c_void;
    let rc = unsafe {
        oc_media_transcode_video(
            cs.as_ptr(), co.as_ptr(), a, b, dst_w, dst_h, dst_fps, bitrate,
            each_frame as c_int, prog_trampoline, ud,
        )
    };
    if rc == 0 { Ok(()) } else { Err(format!("transcode failed ({rc})")) }
}

/// Copy file URI(s) to Wayland (`wl-copy`) or X11 (`xclip`) clipboard as `text/uri-list`
/// so pasting into Discord, Dolphin, or browsers attaches the video directly!
pub fn copy_files_to_clipboard(paths: &[PathBuf]) -> bool {
    let mut uri_list = String::new();
    for p in paths {
        let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        uri_list.push_str("file://");
        uri_list.push_str(&pct_encode(&abs.to_string_lossy()));
        uri_list.push_str("\r\n");
    }
    let try_tool = |cmd: &str, args: &[&str]| -> bool {
        let Ok(mut child) = Command::new(cmd).args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(uri_list.as_bytes());
        }
        // Note: wl-copy forks into background to serve clipboard; wait() returns quickly.
        child.wait().map_or(false, |s| s.success())
    };
    if std::env::var("WAYLAND_DISPLAY").map_or(false, |v| !v.is_empty()) {
        if try_tool("wl-copy", &["--type", "text/uri-list"]) {
            return true;
        }
    }
    try_tool("xclip", &["-selection", "clipboard", "-t", "text/uri-list"])
}

/// Native KDE/Linux folder picker (`kdialog` -> `zenity`).
pub fn pick_folder(initial: &Path) -> Option<PathBuf> {
    let init = initial.to_string_lossy().into_owned();
    let out = Command::new("kdialog")
        .args(["--getexistingdirectory", &init, "--title", "Quantize — Choose save folder"])
        .output()
        .or_else(|_| {
            Command::new("zenity")
                .args(["--file-selection", "--directory", "--title=Quantize — Choose save folder"])
                .output()
        })
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then(|| PathBuf::from(s))
}

/// Reveal clip in Dolphin (KDE) or default file manager.
pub fn reveal_in_file_manager(path: &Path) {
    if Command::new("dolphin").args(["--select"]).arg(path).spawn().is_ok() {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = Command::new("xdg-open").arg(parent).spawn();
    }
}

/// Move files to FreeDesktop Trash (`$XDG_DATA_HOME/Trash/{files,info}`).
pub fn recycle(paths: &[PathBuf], _quiet: bool) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let trash_files = data_home.join("Trash/files");
    let trash_info = data_home.join("Trash/info");
    let _ = std::fs::create_dir_all(&trash_files);
    let _ = std::fs::create_dir_all(&trash_info);

    let now = crate::settings::LocalTime::now();
    let del_date = format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", now.year, now.month, now.day, now.hour, now.minute, now.second);

    let mut moved = Vec::new();
    let mut entries = Vec::new();
    for p in paths {
        let Some(fname) = p.file_name().and_then(|n| n.to_str()) else { continue };
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
        let ext = p.extension().and_then(|e| e.to_str());
        let mut name = fname.to_string();
        let mut i = 2u32;
        while trash_files.join(&name).exists() || trash_info.join(format!("{name}.trashinfo")).exists() {
            name = match ext {
                Some(e) => format!("{stem}_{i}.{e}"),
                None => format!("{stem}_{i}"),
            };
            i += 1;
        }
        let dst = trash_files.join(&name);
        let info = trash_info.join(format!("{name}.trashinfo"));
        let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        let encoded = pct_encode(&abs.to_string_lossy());
        let meta = format!("[Trash Info]\nPath={encoded}\nDeletionDate={del_date}\n");
        if std::fs::write(&info, meta).is_ok() {
            let mv = std::fs::rename(p, &dst).or_else(|_| std::fs::copy(p, &dst).and_then(|_| std::fs::remove_file(p)));
            if mv.is_ok() {
                moved.push(p.clone());
                entries.push(dst);
            } else {
                let _ = std::fs::remove_file(&info);
            }
        }
    }
    (moved, entries)
}

pub fn restore(pairs: &[(PathBuf, PathBuf)]) -> Vec<PathBuf> {
    let mut ok = Vec::new();
    for (orig, trashed) in pairs {
        if let Some(parent) = orig.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::rename(trashed, orig).or_else(|_| std::fs::copy(trashed, orig).and_then(|_| std::fs::remove_file(trashed))).is_ok() {
            if let Some(name) = trashed.file_name().and_then(|n| n.to_str()) {
                if let Some(info_dir) = trashed.parent().and_then(|p| p.parent()).map(|p| p.join("info")) {
                    let _ = std::fs::remove_file(info_dir.join(format!("{name}.trashinfo")));
                }
            }
            ok.push(orig.clone());
        }
    }
    ok
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------- Live Clip Player (Viewer & Editor)

pub struct Player {
    pub path: PathBuf,
    pub duration: f64,
    pub w: u32,
    pub h: u32,
    pub fps: f64,
    pub playing: bool,
    pub pos: f64,
    pub volume: f32,
    pub muted: bool,
    pub gain: f32,
    pub parts_present: [bool; crate::audio::MAX_PARTS],
    pub part_gains: [f32; crate::audio::MAX_PARTS],
    pub part_names: [String; crate::audio::MAX_PARTS],
    pub loop_a: f64,
    pub loop_b: f64,
    pub frame: Option<Img>,
    last_tick: Instant,
    last_decoded_t: f64,
    audio: *mut OcAudioOutOpaque,
    frame_slot: Arc<Mutex<Option<(f64, Img)>>>,
    decoding: Arc<Mutex<bool>>,
}

impl Player {
    pub fn open(path: &Path, volume: f32) -> Option<Self> {
        let (w, h, fps, dur, _at) = probe(path)?;
        let dur = dur.max(0.1);
        let audio = unsafe { oc_audio_out_open() };
        let mut parts_present = [false; crate::audio::MAX_PARTS];
        let mut part_names: [String; crate::audio::MAX_PARTS] = [
            "Game".into(),
            "Voice".into(),
            "Microphone".into(),
            "Track 4".into(),
            "Track 5".into(),
            "Track 6".into(),
        ];

        // Inspect MP4 tracks to detect Quantize's separate audio tracks (Auto or Custom 1..=6)
        let mut track_indices: [Option<i32>; crate::audio::MAX_PARTS + 1] = [None; crate::audio::MAX_PARTS + 1];
        if let Ok(mut f) = std::fs::File::open(path) {
            if let Ok((_, tracks)) = crate::cut::index(&mut f) {
                let mut aidx = 0i32;
                for t in &tracks {
                    if !t.video {
                        match t.part {
                            Some(p) if p < crate::audio::MAX_PARTS => {
                                track_indices[p + 1] = Some(aidx);
                                parts_present[p] = true;
                                if !t.name.is_empty() {
                                    part_names[p] = t.name.clone();
                                }
                            }
                            None => track_indices[0] = Some(aidx),
                            _ => {}
                        }
                        aidx += 1;
                    }
                }
            }
        }
        let has_parts = parts_present.iter().filter(|&&b| b).count() >= 2;

        // Load audio tracks asynchronously into PipeWire playback buffer so opening a clip is instant!
        if !audio.is_null() {
            let p_clone = path.to_path_buf();
            let audio_addr = audio as usize;
            std::thread::spawn(move || {
                let o = audio_addr as *mut OcAudioOutOpaque;
                if let Ok(c) = CString::new(p_clone.as_os_str().as_bytes()) {
                    if has_parts {
                        for k in 0..crate::audio::MAX_PARTS {
                            if let Some(aidx) = track_indices[k + 1] {
                                let (mut ptr, mut frames) = (std::ptr::null_mut(), 0usize);
                                if unsafe { oc_media_decode_audio(c.as_ptr(), aidx, 0.0, 0.0, &mut ptr, &mut frames) } == 0 {
                                    unsafe { oc_audio_out_set_track(o, (k + 1) as c_int, ptr, frames, 1) };
                                }
                            }
                        }
                    } else {
                        let (mut ptr, mut frames) = (std::ptr::null_mut(), 0usize);
                        let aidx = track_indices[0].unwrap_or(-1);
                        if unsafe { oc_media_decode_audio(c.as_ptr(), aidx, 0.0, 0.0, &mut ptr, &mut frames) } == 0 {
                            unsafe { oc_audio_out_set_track(o, 0, ptr, frames, 0) };
                        }
                    }
                }
            });
        }

        let (img, _) = thumb_at(path, 960, 0.0);
        let pl = Player {
            path: path.to_path_buf(),
            duration: dur,
            w,
            h,
            fps,
            playing: true,
            pos: 0.0,
            volume,
            muted: false,
            gain: 1.0,
            parts_present,
            part_gains: [1.0; crate::audio::MAX_PARTS],
            part_names,
            loop_a: 0.0,
            loop_b: dur,
            frame: img,
            last_tick: Instant::now(),
            last_decoded_t: 0.0,
            audio,
            frame_slot: Arc::new(Mutex::new(None)),
            decoding: Arc::new(Mutex::new(false)),
        };
        pl.sync_audio(Some(0.0));
        Some(pl)
    }

    pub fn sync_audio(&self, seek: Option<f64>) {
        if self.audio.is_null() { return; }
        let vol = if self.muted { 0.0 } else { self.volume };
        unsafe {
            for k in 0..crate::audio::MAX_PARTS {
                oc_audio_out_set_part_gain(self.audio, k as c_int, self.part_gains[k]);
            }
            oc_audio_out_control(
                self.audio,
                self.playing as c_int,
                seek.unwrap_or(-1.0),
                vol,
                self.gain,
                self.part_gains[0],
                self.part_gains[1],
                self.part_gains[2],
                self.loop_a,
                self.loop_b,
            );
        }
    }

    pub fn set_playing(&mut self, p: bool) {
        self.playing = p;
        self.last_tick = Instant::now();
        self.sync_audio(Some(self.pos));
    }

    pub fn seek(&mut self, t: f64) {
        self.pos = t.clamp(0.0, self.duration);
        self.last_tick = Instant::now();
        self.sync_audio(Some(self.pos));
        self.request_frame(self.pos);
    }

    pub fn tick(&mut self) -> bool {
        let mut changed = false;
        if let Some((t, img)) = self.frame_slot.lock().unwrap().take() {
            self.frame = Some(img);
            self.last_decoded_t = t;
            changed = true;
        }
        let dt = self.last_tick.elapsed().as_secs_f64();
        self.last_tick = Instant::now();
        if self.playing {
            self.pos += dt;
            if self.pos >= self.loop_b {
                self.pos = self.loop_a;
                self.sync_audio(Some(self.pos));
            }
            if (self.pos - self.last_decoded_t).abs() >= (1.0 / 24.0) {
                self.request_frame(self.pos);
            }
            changed = true;
        }
        changed
    }

    fn request_frame(&self, t: f64) {
        let mut busy = self.decoding.lock().unwrap();
        if *busy { return; }
        *busy = true;
        drop(busy);
        let path = self.path.clone();
        let slot = self.frame_slot.clone();
        let dec = self.decoding.clone();
        std::thread::spawn(move || {
            let (img, _) = thumb_at(&path, 960, t);
            if let Some(img) = img {
                *slot.lock().unwrap() = Some((t, img));
            }
            *dec.lock().unwrap() = false;
        });
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        if !self.audio.is_null() {
            unsafe { oc_audio_out_close(self.audio) };
            self.audio = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freedesktop_trash_and_undo_roundtrip() {
        let dir = std::env::temp_dir().join(format!("quantize-trash-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip test #1.mp4");
        std::fs::write(&clip, b"hello quantize trash").unwrap();

        let (moved, trashed) = recycle(&[clip.clone()], false);
        assert_eq!(moved.len(), 1);
        assert_eq!(trashed.len(), 1);
        assert!(!clip.exists());
        assert!(trashed[0].exists());

        let restored = restore(&[(moved[0].clone(), trashed[0].clone())]);
        assert_eq!(restored, vec![clip.clone()]);
        assert!(clip.exists());
        assert_eq!(std::fs::read(&clip).unwrap(), b"hello quantize trash");
        assert!(!trashed[0].exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
