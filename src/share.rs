//! "Copy for Discord": GPU hardware transcode targeting 10 / 20 / 50 / 500 MB,
//! preserving BT.709 color space and remixed multi-track audio, faststart MP4,
//! and copying the file URI to Wayland/X11 clipboard.

#![allow(dead_code)]

use crate::cut::{self, Sound};
use crate::media::{self, seconds};
use std::path::{Path, PathBuf};

/// Discord file-size limits in MB: free, legacy free, Nitro Basic, Nitro.
pub const LIMITS: [(u32, &str); 4] = [(10, "10 MB"), (20, "20 MB"), (50, "50 MB"), (500, "500 MB")];

#[derive(Clone, Copy, PartialEq, Debug)]
struct Plan {
    w: u32,
    h: u32,
    fps: u32,
    video: u32,
    audio: u32,
}

fn bits(len: f64, bytes: f64) -> f64 {
    bytes * 8.0 * 0.92 / len.max(0.5)
}

pub fn fits(len: f64, mb: u32) -> bool {
    bits(len, mb as f64 * 1e6) > 196_000.0
}

fn plan(w: u32, h: u32, fps: f64, len: f64, bytes: f64, most: f64) -> Plan {
    let all = bits(len, bytes);
    let audio = if all < 1_000_000.0 { 96_000 } else { 0 };
    let video = all - if audio > 0 { audio } else { crate::audio::AAC_BITRATE } as f64;
    let video = video.clamp(100_000.0, 60_000_000.0);
    let fps = fps.round().max(1.0) as u32;
    let long = w.max(h).max(4096);
    let (w, h) = (w * 4096 / long, h * 4096 / long);
    let fits_px = |h2: u32, f: u32| video / (w as f64 * h2 as f64 / h as f64 * h2 as f64 * f as f64) >= 0.055;
    let steps = [(h, 60), (1080, 60), (720, 60), (720, 30), (540, 30), (480, 30), (360, 30), (270, 30)];
    let (h2, f) = steps.into_iter().map(|(x, f)| (x.min(h), f.min(fps))).find(|(x, f)| fits_px(*x, *f)).unwrap_or((270.min(h), 30.min(fps)));
    let even = |x: f64| ((x / 2.0).round() as u32 * 2).max(2);
    Plan { w: even(w as f64 * h2 as f64 / h as f64), h: even(h2 as f64), fps: f, video: video.min(most) as u32, audio }
}

/// Re-encode ONLY the partial leading GOP `[a .. b]` at high quality for Lossless Smart-Cut (`cut.rs`).
pub fn again(src: &Path, out: &Path, a: f64, b: f64) -> Result<(), String> {
    let (w, h, fps, dur, _) = media::probe(src).ok_or("cannot probe source clip")?;
    let bytes = std::fs::metadata(src).map_err(|e| e.to_string())?.len() as f64;
    let target_bps = (bytes * 16.0 / dur.max(1.0)).max(w as f64 * h as f64 * fps * 0.2).clamp(4e6, 120e6) as u32;
    media::transcode_video(src, out, a, b, w, h, fps.round().max(1.0) as u32, target_bps, true, &|_| {})
}

/// Transcode/cut a clip to fit under `mb` MB for Discord, returning `(output_path, audio_lost)`.
pub fn small(src: &Path, a: f64, b: f64, how: &Sound, mb: u32, step: &dyn Fn(f32)) -> Result<(PathBuf, bool), String> {
    let limit = mb as u64 * 1_000_000;
    let all = std::env::temp_dir().join("OpenClip");
    let _ = std::fs::create_dir_all(&all);
    static NR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = all.join(format!("copy-openclip-{}-{}.dir", std::process::id(), NR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let mut name = src.file_stem().unwrap_or_default().to_os_string();
    name.push(".mp4");
    let out = dir.join(name);
    let len = seconds(src).ok_or("cannot read duration")?;
    let (a, b) = (a.max(0.0), b.min(len));
    let how = Sound { only_mix: true, ..*how };

    // Fast path: if already H.264 and fits under limit, smart-cut without re-encoding video!
    let est_bytes = std::fs::metadata(src).map_err(|e| e.to_string())?.len() as f64 * (b - a) / len.max(0.01);
    if est_bytes < limit as f64 * 1.1 {
        if cut::cut(src, &out, a, b, &how).is_ok() {
            if std::fs::metadata(&out).map_or(u64::MAX, |m| m.len()) <= limit && cut::is_h264(&out) {
                step(1.0);
                return Ok((out, false));
            }
        }
    }

    let (w, h, fps, _, _) = media::probe(src).ok_or("probe failed")?;
    let most = (std::fs::metadata(src).map_err(|e| e.to_string())?.len() as f64 * 8.0 / len.max(0.01) * 2.5).max(2_000_000.0);
    let mut p = plan(w, h, fps, b - a, limit as f64, most);
    let pic = dir.join("picture.mp4");
    let snd = dir.join("sound.mp4");

    let has_audio = cut::cut(src, &snd, a, b, &Sound { no_video: true, bitrate: p.audio, ..how }).is_ok();
    for _ in 0..4 {
        media::transcode_video(src, &pic, a, b, p.w, p.h, p.fps, p.video, false, step)?;
        cut::join(&pic, has_audio.then_some(snd.as_path()), &out).map_err(|e| e.to_string())?;
        let sz = std::fs::metadata(&out).map_err(|e| e.to_string())?.len();
        if sz <= limit {
            let _ = std::fs::remove_file(&pic);
            let _ = std::fs::remove_file(&snd);
            return Ok((out, false));
        }
        p.video = (p.video as f64 * limit as f64 / sz as f64 * 0.92).max(100_000.0) as u32;
    }
    let _ = std::fs::remove_file(&pic);
    let _ = std::fs::remove_file(&snd);
    Err("could not fit within Discord upload limit".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans() {
        let p = |len, mb: f64| plan(1920, 1080, 60.0, len, mb * 1e6, 1e9);
        assert_eq!((p(15.0, 20.0).h, p(15.0, 20.0).fps), (1080, 60));
        assert_eq!((p(30.0, 20.0).h, p(30.0, 20.0).fps), (720, 60));
        assert_eq!((p(60.0, 20.0).h, p(60.0, 20.0).fps), (720, 30));
        let q = plan(7680, 2160, 60.0, 5.0, 5e8, 1e9);
        assert_eq!((q.w, q.h), (4096, 1152));
        let q = plan(853, 480, 30.0, 5.0, 2e7, 1e9);
        assert_eq!((q.w, q.h, q.fps), (854, 480, 30));
        assert!(fits(600.0, 20) && fits(300.0, 10) && !fits(900.0, 10));
    }
}
