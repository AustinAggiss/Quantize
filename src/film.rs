//! A recording from start to stop, for a full match or a tutorial.
//!
//! The replay keeps the last seconds. A recording takes the same encoded frames and the same sound, and writes them
//! to the disk at once. So it costs no second encoder, and the RAM use does not grow with its length.
//!
//! Two files grow while it runs: the data, which already has the form of an MP4 file, and a list of the samples. At the
//! end the list becomes the index of the MP4 file, behind the data. After a crash or a power cut both files are still
//! there. Then the next start of the program does the same last step, and only the last second is missing.

#![allow(dead_code)]

use crate::audio::{self, AudioShared, FRAME, RATE, SILENT_FRAME};
use crate::encoder::VideoCodec;
use crate::h264::{self, Filler, StreamInfo};
use crate::mp4::{self, bx, u16b, u32b, zeros, Frame};
use crate::recorder::{clip_path, Naming, Shared};
use crate::settings::LocalTime;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const FAILED: usize = 0;
pub const SAVED: usize = 1;
/// The disk takes no more data. All up to there is saved.
pub const FULL: usize = 2;
pub const STARTED: usize = 3;
/// The last step was not possible now. The data is safe, and `rescue_later` tries again.
pub const KEPT: usize = 4;

static DONE: Mutex<Vec<(usize, PathBuf)>> = Mutex::new(vec![]);

pub fn done(what: usize) -> Option<PathBuf> {
    let mut l = DONE.lock().unwrap();
    l.iter().position(|x| x.0 == what).map(|i| l.remove(i).1)
}

const DATA: &str = "quantize-film";
const LIST: &str = "quantize-list";
const MAGIC: &[u8; 8] = b"OCFILM1\0";
const MAGIC2: &[u8; 8] = b"OCFILM2\0";
const RESERVE: u64 = 300 << 20;
const LONGEST: u64 = 12 * 3600;
const WAITING: u64 = 512 << 20;
const SILENT: usize = 24;

enum Msg {
    Frame(Frame),
    Still(u64),
    End(u64),
}

pub struct Setup {
    pub folder: PathBuf,
    pub codec: VideoCodec,
    pub size: (u32, u32),
    pub fps: u32,
    pub vps: Vec<u8>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub info: Option<StreamInfo>,
    pub audio: Option<Arc<AudioShared>>,
}

pub struct Film {
    to: Sender<Msg>,
    thread: Option<std::thread::JoinHandle<()>>,
    waiting: Arc<AtomicU64>,
    last: u64,
    pub from: u64,
    shared: Arc<Shared>,
}

impl Film {
    pub fn start(s: Setup, mut frames: Vec<Frame>, n: u64, still: bool, shared: &Arc<Shared>) -> Film {
        let (to, rx) = channel();
        let waiting = Arc::new(AtomicU64::new(0));
        if s.info.is_some() && still && !frames.is_empty() {
            frames[0].index = h264::first_index(&frames, n, n);
        }
        let last = frames.last().map_or(n, |f| f.index);
        let (sh, w) = (shared.clone(), waiting.clone());
        let mut film = Film { to, thread: None, waiting, last, from: n, shared: shared.clone() };
        frames.iter().for_each(|f| film.frame(f));
        film.thread = Some(std::thread::spawn(move || run(s, rx, w, sh)));
        film
    }

    pub fn frame(&mut self, f: &Frame) {
        self.waiting.fetch_add(f.data.len() as u64, Ordering::Relaxed);
        self.last = f.index;
        let _ = self.to.send(Msg::Frame(f.clone()));
    }

    pub fn still(&mut self, n: u64) {
        self.last = self.last.max(n.saturating_sub(1));
        let _ = self.to.send(Msg::Still(n));
    }

    pub fn ended(&self) -> bool {
        self.thread.as_ref().map_or(true, |t| t.is_finished())
    }

    pub fn stop(mut self) -> std::thread::JoinHandle<()> {
        let _ = self.to.send(Msg::End(self.last + 1));
        self.thread.take().unwrap()
    }
}

impl Drop for Film {
    fn drop(&mut self) {
        if let Some(t) = self.thread.take() {
            let _ = self.to.send(Msg::End(self.last + 1));
            while !t.is_finished() {
                self.shared.beat.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn tell(shared: &Shared, what: usize) -> bool {
    if let Some(cb) = shared.on_film.lock().unwrap().as_ref() {
        cb(what);
        true
    } else {
        false
    }
}

fn tell_saved(shared: &Shared, what: usize, p: PathBuf) {
    DONE.lock().unwrap().push((what, p.clone()));
    if !tell(shared, what) {
        DONE.lock().unwrap().retain(|x| x.1 != p);
    }
}

fn run(s: Setup, rx: Receiver<Msg>, waiting: Arc<AtomicU64>, shared: Arc<Shared>) {
    let folder = s.folder.clone();
    remember(&folder, true);
    let mut w = match Writer::new(s) {
        Ok(w) => w,
        Err(e) => {
            println!("recording not possible: {e}");
            crate::log::fault(format!("Recording not possible: {e}"));
            shared.film.store(false, Ordering::Relaxed);
            tell(&shared, FAILED);
            return;
        }
    };
    tell(&shared, STARTED);
    let full = match take(&mut w, rx, &waiting, &shared) {
        Ok(full) => full,
        Err(e) => {
            println!("recording stopped: {e}");
            crate::log::fault(format!("The recording stopped: {e}"));
            let on = w.next.saturating_sub(w.first) > 30 * w.s.fps as u64 && crate::media::free_space(&folder).map_or(false, |f| f > RESERVE * 2);
            if !on {
                shared.film.store(false, Ordering::Relaxed);
            }
            !on
        }
    };
    let (file, data, list) = w.close();
    let name = shared.name.lock().unwrap().clone();
    let t = Instant::now();
    match finish(file, &data, &list, &folder, &name, false) {
        Ok(p) => {
            println!("recorded {} (index {} ms)", p.display(), t.elapsed().as_millis());
            let size = std::fs::metadata(&p).map_or(0, |m| m.len());
            crate::log::note(format!("Recording saved: {:.1} MB, index {} ms", size as f64 / 1e6, t.elapsed().as_millis()));
            remember(&folder, false);
            tell_saved(&shared, if full { FULL } else { SAVED }, p);
        }
        Err(e) => {
            println!("recording not saved: {e}");
            crate::log::fault(format!("The recording has no file yet: {e}"));
            if e.kind() == ErrorKind::InvalidData {
                tell(&shared, FAILED);
            } else {
                tell(&shared, KEPT);
                rescue_later(folder, name, shared.clone());
            }
        }
    }
}

fn take(w: &mut Writer, rx: Receiver<Msg>, waiting: &AtomicU64, shared: &Shared) -> io::Result<bool> {
    let (mut quiet, mut looked, mut long) = (0, Instant::now(), false);
    let (mut end, mut full) = (None, false);
    while end.is_none() {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Msg::Frame(f)) => {
                waiting.fetch_sub(f.data.len() as u64, Ordering::Relaxed);
                w.push(&f);
                quiet = 0;
            }
            Ok(Msg::Still(n)) => {
                w.still(n);
                quiet = 0;
            }
            Ok(Msg::End(n)) => end = Some(n),
            Err(RecvTimeoutError::Timeout) if shared.quit.load(Ordering::Relaxed) => {
                quiet += 1;
                if quiet > 3 {
                    end = Some(0);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => end = Some(0),
        }
        if w.batch.len() >= w.s.fps as usize / 2 {
            w.see_game(&shared.film_game.lock().unwrap());
            w.flush(u64::MAX)?;
        }
        if looked.elapsed().as_secs() >= 2 {
            looked = Instant::now();
            let now = crate::media::free_space(&w.s.folder).map_or(false, |f| f < RESERVE) || waiting.load(Ordering::Relaxed) > WAITING;
            if now && !full {
                full = true;
                crate::log::fault(format!("The recording ends: the disk is full or too slow, {} MB wait", waiting.load(Ordering::Relaxed) / 1_000_000));
                shared.film.store(false, Ordering::Relaxed);
            }
            if w.next.saturating_sub(w.first) > LONGEST * w.s.fps as u64 && !long {
                long = true;
                crate::log::note("The recording has its longest length and ends");
                shared.film.store(false, Ordering::Relaxed);
            }
        }
    }
    w.end(end.unwrap_or(0), shared).map(|_| full)
}

const VIDEO: u32 = 0;
const LEAD: u32 = 17;
const PARTS: u32 = 18;
const GAME: u32 = 19;
const SAFE: u32 = 20;
const TRACK_NAME: u32 = 21;
const KEY: u32 = 0x100;
const SYNC: Duration = Duration::from_secs(2);

const MAX_SOUND: usize = audio::MAX_PARTS + 1;

struct Writer {
    s: Setup,
    data: File,
    list: File,
    paths: (PathBuf, PathBuf),
    filler: Option<Filler>,
    batch: Vec<Frame>,
    first: u64,
    next: u64,
    sound: Option<[u64; MAX_SOUND]>,
    sound_first: u64,
    parts: bool,
    names_saved: bool,
    games: Vec<(Option<String>, u32)>,
    game: Option<String>,
    buf: Vec<u8>,
    notes: Vec<u8>,
    synced: Instant,
}

fn entry(v: &mut Vec<u8>, kind: u32, number: u32, size: u32) {
    for x in [kind, number, size] {
        v.extend_from_slice(&x.to_le_bytes());
    }
}

fn head(codec: VideoCodec) -> Vec<u8> {
    let mut v = Vec::new();
    bx(&mut v, b"ftyp", |m| {
        m.extend_from_slice(b"isom");
        u32b(m, 0x200);
        m.extend_from_slice(mp4::ftyp_brands(codec));
    });
    u32b(&mut v, 1);
    v.extend_from_slice(b"mdat");
    zeros(&mut v, 8);
    for _ in 0..SILENT {
        v.extend_from_slice(&SILENT_FRAME);
    }
    v
}

/// Exclusive non-blocking flock so `rescue()` never touches an active recording.
fn try_lock(f: &File) -> io::Result<()> {
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(libc::EWOULDBLOCK))
    }
}

fn pair(folder: &Path, name: &str) -> io::Result<((File, PathBuf), (File, PathBuf))> {
    let make = |p: &Path| -> io::Result<File> {
        let f = File::options().read(true).write(true).create_new(true).open(p)?;
        try_lock(&f)?;
        Ok(f)
    };
    let mut i = 1;
    loop {
        let name = if i > 1 { format!("{name} {i}") } else { name.to_string() };
        let (a, b) = (folder.join(format!("{name}.{DATA}")), folder.join(format!("{name}.{LIST}")));
        let r = make(&a).and_then(|f| {
            make(&b).map(|l| (f, l)).inspect_err(|_| {
                let _ = std::fs::remove_file(&a);
            })
        });
        match r {
            Err(e) if e.kind() == ErrorKind::AlreadyExists && i < 100 => i += 1,
            r => return r.map(|(f, l)| ((f, a), (l, b))),
        }
    }
}

impl Writer {
    fn new(s: Setup) -> io::Result<Writer> {
        let ready = match s.codec {
            VideoCodec::H264 => s.sps.len() >= 4 && !s.pps.is_empty(),
            VideoCodec::Hevc => s.sps.len() >= 15 && !s.pps.is_empty() && !s.vps.is_empty(),
            VideoCodec::Av1 => s.sps.len() >= 4,
        };
        if !ready {
            return Err(io::Error::new(ErrorKind::InvalidData, "no video data"));
        }
        std::fs::create_dir_all(&s.folder)?;
        if crate::media::free_space(&s.folder).map_or(false, |f| f < RESERVE) {
            return Err(ErrorKind::StorageFull.into());
        }
        let t = LocalTime::now();
        let name = format!("Recording {:04}-{:02}-{:02} {:02}-{:02}-{:02}", t.year, t.month, t.day, t.hour, t.minute, t.second);
        let ((mut data, a), (mut list, b)) = pair(&s.folder, &name)?;
        data.write_all(&head(s.codec))?;
        let mut v = if s.codec == VideoCodec::H264 { MAGIC.to_vec() } else { MAGIC2.to_vec() };
        for x in [s.fps, s.size.0, s.size.1] {
            v.extend_from_slice(&x.to_le_bytes());
        }
        for x in [t.year, t.month, 0u16, t.day, t.hour, t.minute, t.second, t.millisecond] {
            v.extend_from_slice(&x.to_le_bytes());
        }
        if s.codec != VideoCodec::H264 {
            v.extend_from_slice(&s.codec.as_id().to_le_bytes());
        }
        let third: &[u8] = match s.codec {
            VideoCodec::H264 => s.info.as_ref().map_or(&[][..], |i| &i.pps),
            VideoCodec::Hevc => &s.vps[..],
            VideoCodec::Av1 => &[][..],
        };
        for x in [&s.sps[..], &s.pps[..], third] {
            v.extend_from_slice(&(x.len() as u32).to_le_bytes());
            v.extend_from_slice(x);
        }
        list.write_all(&v)?;
        list.sync_all()?;
        let filler = s.info.clone().map(|i| Filler::new(i, s.fps as u64 * 10));
        Ok(Writer {
            s, data, list, paths: (a, b), filler, batch: vec![], first: u64::MAX, next: 0, sound: None, sound_first: 0,
            parts: false, names_saved: false, games: vec![], game: None, buf: vec![], notes: vec![], synced: Instant::now(),
        })
    }

    fn push(&mut self, f: &Frame) {
        if self.first == u64::MAX {
            self.first = f.index;
            self.next = f.index;
        }
        match &mut self.filler {
            Some(x) => x.push(f, &mut self.batch),
            None => self.batch.push(f.clone()),
        }
    }

    fn still(&mut self, n: u64) {
        if let (Some(x), true) = (&mut self.filler, self.first < u64::MAX) {
            x.to(n, &mut self.batch);
        }
    }

    fn see_game(&mut self, now: &Option<String>) {
        match self.games.iter_mut().find(|g| g.0 == *now) {
            Some(g) => g.1 += 1,
            None => self.games.push((now.clone(), 1)),
        }
        let all: u32 = self.games.iter().map(|g| g.1).sum();
        let most = self.games.iter().filter(|g| g.0.is_some()).max_by_key(|g| g.1).filter(|g| g.1 * 4 >= all).and_then(|g| g.0.clone());
        if most != self.game {
            let text = most.as_deref().unwrap_or("").as_bytes();
            entry(&mut self.notes, GAME, 0, text.len() as u32);
            self.notes.extend_from_slice(text);
            let pad = self.notes.len().next_multiple_of(4) - self.notes.len();
            zeros(&mut self.notes, pad);
            self.game = most;
        }
    }

    fn flush(&mut self, to: u64) -> io::Result<()> {
        for f in self.batch.drain(..) {
            self.buf.extend_from_slice(&f.data.read()?);
            let step = if f.index > self.next { (f.index - self.next) as u32 } else { 1 };
            entry(&mut self.notes, VIDEO | if f.key { KEY } else { 0 }, step, f.data.len() as u32);
            self.next = self.next.max(f.index);
        }
        if let (Some(sh), true) = (&self.s.audio, self.first < u64::MAX) {
            let d0 = self.first as i64 * RATE / self.s.fps as i64 + audio::AAC_DELAY;
            let rings = sh.rings.lock().unwrap();
            if self.sound.is_none() {
                let (got, f) = rings[0].range((d0 + FRAME - 1).div_euclid(FRAME).max(0) as u64, to);
                if !f.is_empty() {
                    entry(&mut self.notes, LEAD, (((got as i64 * FRAME - d0).max(0) * 1000 + RATE / 2) / RATE) as u32, 0);
                    self.sound = Some([got; MAX_SOUND]);
                    self.sound_first = got;
                }
            }
            if let Some(at) = &mut self.sound {
                if !self.parts && rings.len() >= 3 {
                    self.parts = true;
                    *at = [at[0]; MAX_SOUND];
                    entry(&mut self.notes, PARTS, (at[0] - self.sound_first) as u32, 0);
                }
                if !self.names_saved {
                    self.names_saved = true;
                    let names = sh.track_names.lock().unwrap().clone();
                    let custom_flag = if sh.custom_mode.load(Ordering::Relaxed) { 0x10000u32 } else { 0 };
                    for (idx, nm) in names.iter().take(MAX_SOUND).enumerate() {
                        let bytes = nm.as_bytes();
                        entry(&mut self.notes, TRACK_NAME, idx as u32 | custom_flag, bytes.len() as u32);
                        self.notes.extend_from_slice(bytes);
                        let pad = self.notes.len().next_multiple_of(4) - self.notes.len();
                        zeros(&mut self.notes, pad);
                    }
                }
                let lim = if self.parts { rings.len().min(MAX_SOUND) } else { 1 };
                for (i, r) in rings.iter().take(lim).enumerate() {
                    let (got, frames) = r.range(at[i], to);
                    let lost = if frames.is_empty() { 0 } else { got - at[i] };
                    for _ in 0..lost {
                        self.buf.extend_from_slice(&SILENT_FRAME);
                        entry(&mut self.notes, i as u32 + 1, 0, SILENT_FRAME.len() as u32);
                    }
                    for f in &frames {
                        self.buf.extend_from_slice(f);
                        entry(&mut self.notes, i as u32 + 1, 0, f.len() as u32);
                    }
                    at[i] += lost + frames.len() as u64;
                }
            }
        }
        self.data.write_all(&self.buf)?;
        let sync = self.synced.elapsed() >= SYNC;
        if sync {
            self.data.sync_data()?;
            entry(&mut self.notes, SAFE, 0, 0);
        }
        self.list.write_all(&self.notes)?;
        if sync {
            self.list.sync_data()?;
            self.synced = Instant::now();
        }
        self.buf.clear();
        self.notes.clear();
        Ok(())
    }

    fn end(&mut self, end: u64, shared: &Shared) -> io::Result<()> {
        self.still(end);
        self.see_game(&shared.film_game.lock().unwrap());
        if self.first == u64::MAX {
            return Ok(());
        }
        let last = self.batch.last().map_or(self.next, |f| f.index);
        let to = (((last as i64 + 1) * RATE / self.s.fps as i64 + audio::AAC_DELAY + FRAME - 1) / FRAME) as u64;
        if let Some(sh) = &self.s.audio {
            let t = Instant::now();
            while sh.rings.lock().unwrap()[0].end() < to && t.elapsed().as_millis() < 600 && !sh.quit.load(Ordering::Relaxed) {
                sh.wake();
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        self.flush(to)
    }

    fn close(self) -> (File, PathBuf, PathBuf) {
        (self.data, self.paths.0, self.paths.1)
    }
}

#[derive(Default, Clone)]
struct Track {
    sizes: Vec<u32>,
    runs: Vec<(u64, u32)>,
}

impl Track {
    fn add(&mut self, at: u64, size: u32, same: bool) {
        self.sizes.push(size);
        match self.runs.last_mut() {
            Some(r) if same => r.1 += 1,
            _ => self.runs.push((at, 1)),
        }
    }

    fn cut(&self, n: usize) -> Track {
        let mut t = Track { sizes: self.sizes[..n.min(self.sizes.len())].to_vec(), runs: vec![] };
        let mut left = t.sizes.len() as u32;
        for r in &self.runs {
            if left == 0 {
                break;
            }
            t.runs.push((r.0, r.1.min(left)));
            left -= r.1.min(left);
        }
        t
    }

    fn sound(&self) -> bool {
        self.sizes.iter().any(|s| *s != SILENT_FRAME.len() as u32)
    }

    fn tables(&self, m: &mut Vec<u8>) {
        bx(m, b"stsc", |m| {
            u32b(m, 0);
            let mut v: Vec<(u32, u32)> = vec![];
            for (i, r) in self.runs.iter().enumerate() {
                if v.last().map_or(true, |l| l.1 != r.1) {
                    v.push((i as u32 + 1, r.1));
                }
            }
            u32b(m, v.len() as u32);
            for (first, n) in v {
                u32b(m, first);
                u32b(m, n);
                u32b(m, 1);
            }
        });
        bx(m, b"stsz", |m| {
            u32b(m, 0);
            u32b(m, 0);
            u32b(m, self.sizes.len() as u32);
            self.sizes.iter().for_each(|s| u32b(m, *s));
        });
        let long = self.runs.iter().any(|r| r.0 > u32::MAX as u64);
        bx(m, if long { b"co64" } else { b"stco" }, |m| {
            u32b(m, 0);
            u32b(m, self.runs.len() as u32);
            for r in &self.runs {
                if long {
                    m.extend_from_slice(&r.0.to_be_bytes());
                } else {
                    u32b(m, r.0 as u32);
                }
            }
        });
    }
}

struct Listed {
    codec: VideoCodec,
    fps: u32,
    size: (u32, u32),
    time: LocalTime,
    sets: [Vec<u8>; 3],
    video: Track,
    lengths: Vec<(u32, u32)>,
    keys: Vec<u32>,
    sound: [Track; MAX_SOUND],
    track_names: [Option<String>; MAX_SOUND],
    custom_tracks: bool,
    lead: u32,
    parts: Option<u32>,
    game: Option<String>,
    end: u64,
    read: usize,
    unsure: Vec<(u64, u32, bool)>,
}

fn read_list(b: &[u8], limit: u64) -> Option<Listed> {
    let u32_at = |at: usize| Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?));
    let u16_at = |at: usize| Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?));
    let magic = b.get(..8)?;
    let v2 = if magic == MAGIC {
        false
    } else if magic == MAGIC2 {
        true
    } else {
        return None;
    };
    let t = |i: usize| u16_at(20 + i * 2);
    let time = LocalTime {
        year: t(0)?, month: t(1)?, day: t(3)?, hour: t(4)?, minute: t(5)?, second: t(6)?, millisecond: t(7)?,
    };
    let mut at = 36;
    let codec = if v2 {
        let c = VideoCodec::from_u32(u32_at(at)?);
        at += 4;
        c
    } else {
        VideoCodec::H264
    };
    let mut sets = [vec![], vec![], vec![]];
    for s in &mut sets {
        let n = u32_at(at)? as usize;
        *s = b.get(at + 4..at + 4 + n)?.to_vec();
        at += 4 + n;
    }
    let mut f = Listed {
        codec, fps: u32_at(8)?, size: (u32_at(12)?, u32_at(16)?), time, sets, video: Track::default(), lengths: vec![], keys: vec![],
        sound: Default::default(), track_names: Default::default(), custom_tracks: false, lead: 0, parts: None, game: None, end: head(codec).len() as u64, read: at, unsure: vec![],
    };
    let sets_ok = match codec {
        VideoCodec::H264 => f.sets[0].len() >= 4 && !f.sets[1].is_empty(),
        VideoCodec::Hevc => f.sets[0].len() >= 15 && !f.sets[1].is_empty() && !f.sets[2].is_empty(),
        VideoCodec::Av1 => f.sets[0].len() >= 4,
    };
    if !(1..=1000).contains(&f.fps) || !sets_ok {
        return None;
    }
    let mut before = u32::MAX;
    while let (Some(kind), Some(number), Some(size)) = (u32_at(at), u32_at(at + 4), u32_at(at + 8)) {
        at += 12;
        let track = kind & 0xff;
        match track {
            0..=7 => {
                if size == 0 || f.end + size as u64 > limit || number as u64 > LONGEST * f.fps as u64 {
                    break;
                }
                let same = before == track;
                f.unsure.push((f.end, size, track == VIDEO));
                if track == VIDEO {
                    if !f.video.sizes.is_empty() {
                        match f.lengths.last_mut() {
                            Some(l) if l.1 == number => l.0 += 1,
                            _ => f.lengths.push((1, number)),
                        }
                    }
                    f.video.add(f.end, size, same);
                    if kind & KEY != 0 {
                        f.keys.push(f.video.sizes.len() as u32);
                    }
                } else {
                    f.sound[track as usize - 1].add(f.end, size, same);
                }
                f.end += size as u64;
                before = track;
            }
            SAFE => f.unsure.clear(),
            LEAD => f.lead = number,
            PARTS => f.parts = Some(number.min(f.sound[0].sizes.len() as u32)),
            GAME => {
                let Some(text) = b.get(at..at + size as usize) else { break };
                f.game = Some(String::from_utf8_lossy(text).into_owned()).filter(|t| !t.is_empty());
                at += (size as usize).next_multiple_of(4);
            }
            TRACK_NAME => {
                let Some(text) = b.get(at..at + size as usize) else { break };
                let idx = (number & 0xffff) as usize;
                if number & 0x10000 != 0 {
                    f.custom_tracks = true;
                }
                if idx < MAX_SOUND {
                    let s = String::from_utf8_lossy(text).into_owned();
                    if !s.is_empty() {
                        f.track_names[idx] = Some(s);
                    }
                }
                at += (size as usize).next_multiple_of(4);
            }
            _ => break,
        }
        f.read = at;
    }
    match f.lengths.last_mut() {
        Some(l) if l.1 == 1 => l.0 += 1,
        _ => f.lengths.push((1, 1)),
    }
    (!f.video.sizes.is_empty()).then_some(f)
}

impl Listed {
    fn tracks(&self) -> Vec<(Track, String)> {
        let mut v = vec![];
        if self.sound[0].sizes.is_empty() {
            return v;
        }
        let mix_name = self.track_names[0].clone().unwrap_or_else(|| "Full Mix".into());
        v.push((self.sound[0].clone(), mix_name));
        if let Some(from) = self.parts {
            for (i, own) in self.sound[1..].iter().enumerate() {
                if own.sizes.is_empty() {
                    continue;
                }
                let mut t = if i == 0 && !self.custom_tracks { self.sound[0].cut(from as usize) } else { Track::default() };
                while (i > 0 || self.custom_tracks) && (t.sizes.len() as u32) < from {
                    let n = (from - t.sizes.len() as u32).min(SILENT as u32);
                    t.runs.push(((head(self.codec).len() - SILENT * SILENT_FRAME.len()) as u64, n));
                    t.sizes.resize(t.sizes.len() + n as usize, SILENT_FRAME.len() as u32);
                }
                t.sizes.extend(&own.sizes);
                t.runs.extend(&own.runs);
                if self.custom_tracks || t.sound() {
                    let lbl = self.track_names.get(i + 1).and_then(|o| o.clone()).unwrap_or_else(|| {
                        audio::PARTS.get(i).map(|s| (*s).to_string()).unwrap_or_else(|| format!("Track {}", i + 1))
                    });
                    v.push((t, lbl));
                }
            }
            if v.len() < 3 {
                v.truncate(1);
            }
        }
        v
    }

    fn moov(&self) -> Vec<u8> {
        let span: u64 = self.lengths.iter().map(|l| l.0 as u64 * l.1 as u64).sum();
        let ms = (span * 1000 / self.fps as u64) as u32;
        let unit = if span * 1000 > u32::MAX as u64 { 1 } else { 1000 };
        let sound = self.tracks();
        let mut m = Vec::new();
        bx(&mut m, b"moov", |m| {
            bx(m, b"mvhd", |m| {
                zeros(m, 12);
                u32b(m, 1000);
                u32b(m, ms);
                u32b(m, 0x10000);
                u16b(m, 0x0100);
                zeros(m, 10);
                mp4::MATRIX.iter().for_each(|x| u32b(m, *x));
                zeros(m, 24);
                u32b(m, sound.len() as u32 + 2);
            });
            bx(m, b"trak", |m| {
                mp4::tkhd(m, 1, 0, ms, 0, self.size.0, self.size.1);
                bx(m, b"mdia", |m| {
                    mp4::mdhd_hdlr(m, self.fps * unit, (span as u32).wrapping_mul(unit), b"vide", "Quantize");
                    bx(m, b"minf", |m| {
                        bx(m, b"vmhd", |m| {
                            u32b(m, 1);
                            zeros(m, 8);
                        });
                        mp4::dinf(m);
                        bx(m, b"stbl", |m| {
                            bx(m, b"stsd", |m| {
                                u32b(m, 0);
                                u32b(m, 1);
                                let [sps, pps, third] = &self.sets;
                                let pps2 = (!third.is_empty()).then_some(&third[..]);
                                mp4::video_sample_entry(
                                    m,
                                    &mp4::VideoInfo { codec: self.codec, width: self.size.0, height: self.size.1, fps: self.fps, sps, pps, pps2 },
                                );
                            });
                            bx(m, b"stts", |m| {
                                u32b(m, 0);
                                u32b(m, self.lengths.len() as u32);
                                for (n, len) in &self.lengths {
                                    u32b(m, *n);
                                    u32b(m, len.wrapping_mul(unit));
                                }
                            });
                            bx(m, b"stss", |m| {
                                u32b(m, 0);
                                u32b(m, self.keys.len() as u32);
                                self.keys.iter().for_each(|k| u32b(m, *k));
                            });
                            self.video.tables(m);
                        });
                    });
                });
            });
            for (i, (t, name)) in sound.iter().enumerate().skip(1).chain(sound.iter().enumerate().take(1)) {
                let samples = t.sizes.len() as u64 * FRAME as u64;
                let play = (samples * 1000 / RATE as u64) as u32;
                let play = play.min(ms.saturating_sub(self.lead));
                bx(m, b"trak", |m| {
                    mp4::tkhd(m, i as u32 + 2, 1, self.lead + play, 0x0100, 0, 0);
                    bx(m, b"edts", |m| {
                        bx(m, b"elst", |m| {
                            u32b(m, 0);
                            u32b(m, if self.lead > 0 { 2 } else { 1 });
                            if self.lead > 0 {
                                u32b(m, self.lead);
                                u32b(m, u32::MAX);
                                u32b(m, 0x10000);
                            }
                            u32b(m, play);
                            u32b(m, 0);
                            u32b(m, 0x10000);
                        });
                    });
                    bx(m, b"mdia", |m| {
                        mp4::mdhd_hdlr(m, RATE as u32, samples as u32, b"soun", name);
                        bx(m, b"minf", |m| {
                            bx(m, b"smhd", |m| zeros(m, 8));
                            mp4::dinf(m);
                            bx(m, b"stbl", |m| {
                                bx(m, b"stsd", |m| {
                                    u32b(m, 0);
                                    u32b(m, 1);
                                    mp4::mp4a(m, audio::AAC_BITRATE);
                                });
                                bx(m, b"stts", |m| {
                                    u32b(m, 0);
                                    u32b(m, 1);
                                    u32b(m, t.sizes.len() as u32);
                                    u32b(m, FRAME as u32);
                                });
                                t.tables(m);
                            });
                        });
                    });
                    mp4::udta_name(m, name);
                });
            }
        });
        m
    }
}

fn finish(mut f: File, data: &Path, list: &Path, folder: &Path, name: &Naming, check: bool) -> io::Result<PathBuf> {
    let mut b = vec![];
    File::open(list)?.read_to_end(&mut b)?;
    let mut limit = f.metadata()?.len();
    let (mut tries, mut check, mut shorter) = (0, check, false);
    let film = loop {
        let Some(film) = read_list(&b, limit) else {
            if tries > 0 {
                return Err(ErrorKind::StorageFull.into());
            }
            if f.metadata()?.len() <= head(VideoCodec::H264).len() as u64 {
                drop(f);
                let _ = std::fs::remove_file(data);
                let _ = std::fs::remove_file(list);
            }
            return Err(io::Error::new(ErrorKind::InvalidData, "no picture"));
        };
        if check {
            if let Some(bad) = first_bad(&mut f, &film.unsure)? {
                limit = bad;
                shorter = true;
                check = false;
                continue;
            }
        }
        if shorter {
            let l = File::options().write(true).open(list)?;
            l.set_len(film.read as u64)?;
            l.sync_all()?;
        }
        let moov = film.moov();
        let mut write = || {
            f.set_len(film.end)?;
            f.seek(SeekFrom::End(0))?;
            f.write_all(&moov)?;
            f.seek(SeekFrom::Start(40))?;
            f.write_all(&(film.end - 32).to_be_bytes())?;
            f.sync_all()
        };
        match write() {
            Ok(()) => break film,
            Err(e) if tries < 3 && matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EFBIG)) => {
                println!("no place for the index: {e}");
                tries += 1;
                shorter = true;
                limit = film.end.saturating_sub(moov.len() as u64 + (4 << 20) * tries);
            }
            Err(e) => {
                let _ = f.set_len(film.end);
                return Err(e);
            }
        }
    };
    drop(f);
    let path = clip_path(folder, name, film.game.as_deref(), film.time);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let path = mp4::settle_well(data, &path)?;
    let _ = std::fs::remove_file(list);
    let _ = crate::games::set(&path, film.game.as_deref().unwrap_or(crate::games::DESKTOP));
    Ok(path)
}

fn first_bad(f: &mut File, l: &[(u64, u32, bool)]) -> io::Result<Option<u64>> {
    let mut b = vec![];
    for (at, size, picture) in l {
        b.resize(*size as usize, 0);
        f.seek(SeekFrom::Start(*at))?;
        f.read_exact(&mut b)?;
        let good = if *picture {
            let mut i = 0;
            while i + 4 < b.len() {
                let n = u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) as usize;
                if n == 0 || b[i + 4] == 0 {
                    break;
                }
                i = i.saturating_add(4 + n);
            }
            i == b.len() && b[b.len() - b.len().min(16)..].iter().any(|x| *x != 0) && !b.chunks(4096).any(|c| c.len() == 4096 && c.iter().all(|x| *x == 0))
        } else {
            b.iter().any(|x| *x != 0)
        };
        if !good {
            return Ok(Some(*at));
        }
    }
    Ok(None)
}

fn place() -> PathBuf {
    crate::settings::Settings::config_dir().join("quantize-recording.txt")
}

fn folders() -> Vec<PathBuf> {
    crate::settings::read_text(&place()).unwrap_or_default().lines().map(PathBuf::from).filter(|p| p.is_absolute()).collect()
}

fn remember(folder: &Path, on: bool) {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap();
    let mut l = folders();
    let was = l.len();
    if on && !l.iter().any(|p| p == folder) {
        l.push(folder.to_path_buf());
    } else if !on && std::fs::read_dir(folder).map_or(false, |d| !d.flatten().any(|e| e.path().extension().map_or(false, |x| x == DATA))) {
        l.retain(|p| p != folder);
    }
    if l.is_empty() {
        let _ = std::fs::remove_file(place());
    } else if l.len() != was {
        let _ = crate::settings::write_whole(&place(), &l.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n"));
    }
}

pub fn rescue_later(folder: PathBuf, name: Naming, shared: Arc<Shared>) {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(move || {
        loop {
            let known = folders();
            let mut again = false;
            let mut all = known.clone();
            if !known.contains(&folder) {
                all.push(folder.clone());
            }
            for f in &all {
                let (saved, more) = rescue(f, &name);
                again |= more && (known.contains(f) || f.is_dir());
                if !saved.is_empty() {
                    crate::log::note(format!("Recordings completed that a crash or a full disk left: {}", saved.len()));
                }
                if let Some(p) = saved.last() {
                    tell_saved(&shared, SAVED, p.clone());
                }
                if !more {
                    remember(f, false);
                }
            }
            if !again {
                break;
            }
            std::thread::sleep(Duration::from_secs(30));
        }
        BUSY.store(false, Ordering::Relaxed);
    });
}

fn rescue(folder: &Path, name: &Naming) -> (Vec<PathBuf>, bool) {
    let Ok(dir) = std::fs::read_dir(folder) else { return (vec![], true) };
    let (left, lists): (Vec<PathBuf>, Vec<PathBuf>) =
        dir.flatten().map(|e| e.path()).filter(|p| p.extension().map_or(false, |e| e == DATA || e == LIST)).partition(|p| p.extension().unwrap() == DATA);
    for l in lists.iter().filter(|l| !l.with_extension(DATA).exists()) {
        let _ = std::fs::remove_file(l);
    }
    for d in left.iter().filter(|d| !d.with_extension(LIST).exists() && d.metadata().map_or(false, |m| m.len() <= head(VideoCodec::H264).len() as u64)) {
        let _ = std::fs::remove_file(d);
    }
    let (mut saved, mut again) = (vec![], false);
    for p in left.iter().filter(|p| p.with_extension(LIST).exists()) {
        let f = File::options().read(true).write(true).open(p).and_then(|f| {
            try_lock(&f)?;
            Ok(f)
        });
        match f.and_then(|f| finish(f, p, &p.with_extension(LIST), folder, name, true)) {
            Ok(p) => saved.push(p),
            Err(e) => {
                let in_use = e.raw_os_error() == Some(libc::EWOULDBLOCK) || e.kind() == ErrorKind::WouldBlock;
                static TOLD: Mutex<Vec<(PathBuf, String)>> = Mutex::new(vec![]);
                let (mut told, this) = (TOLD.lock().unwrap(), (p.clone(), e.to_string()));
                if !in_use && !told.contains(&this) {
                    crate::log::fault(format!("A recording from before cannot be completed: {e}"));
                    told.push(this);
                }
                again |= e.kind() != ErrorKind::InvalidData;
            }
        }
    }
    (saved, again)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_files_one_name() {
        let d = std::env::temp_dir().join(format!("quantize-pair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(format!("Recording.{LIST}")), "old").unwrap();
        let ((f, a), (l, b)) = pair(&d, "Recording").unwrap();
        assert_eq!((&a, &b), (&d.join(format!("Recording 2.{DATA}")), &d.join(format!("Recording 2.{LIST}"))));
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 3);
        drop((f, l));
        std::fs::remove_dir_all(&d).unwrap();

        DONE.lock().unwrap().extend([(91, "a".into()), (92, "b".into()), (91, "c".into())]);
        assert_eq!([91, 92, 91, 91].map(done), [Some("a".into()), Some("b".into()), Some("c".into()), None]);
    }

    fn picture(n: usize) -> Vec<u8> {
        let mut v = (n as u32).to_be_bytes().to_vec();
        v.resize(4 + n, 7);
        v
    }

    #[test]
    fn power_cuts() {
        let dir = std::env::temp_dir().join(format!("quantize-power-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let shared = Shared::new();
        let name = shared.name.lock().unwrap().clone();
        let s = Setup { folder: dir.clone(), codec: VideoCodec::H264, size: (64, 64), fps: 60, vps: vec![], sps: vec![0x67, 0x64, 0, 42, 1], pps: vec![0x68, 1], info: None, audio: None };
        let mut w = Writer::new(s).unwrap();
        for part in 0..4 {
            for i in 0..30 {
                let i = part * 30 + i;
                w.push(&Frame { data: picture(3000 + i as usize).into(), key: i % 30 == 0, index: i });
            }
            if part == 1 {
                w.synced = Instant::now() - SYNC;
            }
            w.flush(u64::MAX).unwrap();
        }
        let (file, d, l) = w.close();
        drop(file);
        let (data, list) = (std::fs::read(&d).unwrap(), std::fs::read(&l).unwrap());
        let safe = read_list(&list, u64::MAX).unwrap().unsure[0].0 as usize;
        std::fs::remove_file(&d).unwrap();
        std::fs::remove_file(&l).unwrap();
        for (n, real) in [data.len(), data.len() - 20, data.len() - 5000, safe + 50_000, safe + 4097, safe + 1, safe].into_iter().enumerate() {
            for zeros in [false, true] {
                let mut x = data[..real].to_vec();
                if zeros {
                    x.resize(data.len(), 0);
                }
                std::fs::write(&d, &x).unwrap();
                std::fs::write(&l, &list).unwrap();
                let (saved, again) = rescue(&dir, &name);
                assert!(saved.len() == 1 && !again, "{n} {zeros}");
                let v = crate::cut::samples(&saved[0]).0;
                assert!(v.len() >= 60 && (n > 0 || v.len() == 120), "{n} {zeros}: {}", v.len());
                assert!(v.iter().enumerate().all(|(i, f)| f.0 == picture(3000 + i)), "{n} {zeros}: a damaged picture");
                std::fs::remove_file(&saved[0]).unwrap();
            }
        }
        std::fs::write(&d, &data).unwrap();
        std::fs::write(&l, &list).unwrap();
        assert!(finish(File::open(&d).unwrap(), &d, &l, &dir, &name, false).is_err_and(|e| e.kind() != ErrorKind::InvalidData));
        assert!(std::fs::read(&d).unwrap() == data && std::fs::read(&l).unwrap() == list);
        let (saved, _) = rescue(&dir, &name);
        assert_eq!(crate::cut::samples(&saved[0]).0.len(), 120);
        std::fs::remove_file(&saved[0]).unwrap();
        std::fs::write(&d, &data).unwrap();
        std::fs::write(&l, vec![0; list.len()]).unwrap();
        assert_eq!(rescue(&dir, &name), (vec![], false));
        assert!(d.exists() && l.exists());
        let mut x = data.clone();
        x.extend(vec![9; 5000]);
        for i in 0..2 {
            std::fs::write(&d, &x).unwrap();
            std::fs::write(&l, &list).unwrap();
            assert_eq!(crate::cut::samples(&rescue(&dir, &name).0[0]).0.len(), 120);
            assert_eq!(crate::media::scan(&dir).len(), i + 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_states() {
        let dir = std::env::temp_dir().join(format!("quantize-film-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shared = Shared::new();
        let sh = AudioShared::new(60, Arc::new(std::sync::atomic::AtomicU32::new(100)));
        let setup = |folder: &Path, sound: bool| Setup {
            folder: folder.into(), codec: VideoCodec::H264, size: (64, 64), fps: 60, vps: vec![], sps: vec![0x67, 0x64, 0, 42, 1], pps: vec![0x68, 1], info: None, audio: sound.then(|| sh.clone()),
        };
        let frame = |i: u64| Frame { data: picture(100 + i as usize % 9).into(), key: i % 60 == 0, index: i };
        let files = |d: &Path, e: &str| std::fs::read_dir(d).map_or(0, |r| r.flatten().filter(|f| f.path().extension().map_or(false, |x| x == e)).count());
        let clean = |d: &Path| assert_eq!((files(d, DATA), files(d, LIST)), (0, 0));
        let pictures = |p: &Path| crate::cut::samples(p).0.len();
        let name = shared.name.lock().unwrap().clone();

        let a = dir.join("new").join("deep");
        for n in 1..=2 {
            Film::start(setup(&a, true), vec![frame(0)], 1, true, &shared).stop().join().unwrap();
            clean(&a);
            assert_eq!(crate::media::scan(&a).len(), n);
        }
        assert!(crate::media::scan(&a).iter().all(|c| pictures(&c.path) == 1));

        let b = dir.join("none");
        Film::start(setup(&b, false), vec![], 0, true, &shared).stop().join().unwrap();
        shared.film.store(true, Ordering::Relaxed);
        let f = Film::start(Setup { sps: vec![], ..setup(&b, false) }, vec![frame(0)], 1, true, &shared);
        f.stop().join().unwrap();
        assert!(!shared.film.load(Ordering::Relaxed));
        clean(&b);
        assert_eq!(crate::media::scan(&b).len(), 0);

        let d = dir.join("error");
        let mut f = Film::start(setup(&d, false), vec![frame(0)], 1, true, &shared);
        (1..130).for_each(|i| f.frame(&frame(i)));
        let t = Instant::now();
        while files(&d, LIST) == 0 && t.elapsed().as_secs() < 5 {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(rescue(&d, &name) == (vec![], true) && files(&d, DATA) == 1 && files(&d, LIST) == 1);
        let beat = shared.beat.load(Ordering::Relaxed);
        drop(f);
        clean(&d);
        assert_eq!(pictures(&crate::media::scan(&d)[0].path), 130);
        assert!(shared.beat.load(Ordering::Relaxed) >= beat);

        let g = dir.join("crash");
        std::fs::create_dir_all(&g).unwrap();
        std::fs::write(g.join(format!("a.{LIST}")), b"x").unwrap();
        std::fs::write(g.join(format!("b.{DATA}")), head(VideoCodec::H264)).unwrap();
        std::fs::write(g.join(format!("c.{DATA}")), head(VideoCodec::H264)).unwrap();
        std::fs::write(g.join(format!("c.{LIST}")), [0; 4000]).unwrap();
        std::fs::write(g.join(format!("d.{DATA}")), vec![1; 100_000]).unwrap();
        assert!(rescue(&g, &name) == (vec![], false));
        assert_eq!((files(&g, DATA), files(&g, LIST)), (1, 0));
        assert!(rescue(&dir.join("not there"), &name) == (vec![], true));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
