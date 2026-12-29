//! The Quantize window (`quantize --ui`): Library, Viewer, Editor, Settings, and Values.
//! Runs as its own process so closing the UI frees 100% of UI RAM.
//! Uses `winit` + `softbuffer` + `gfx::Canvas` (`tiny-skia` + embedded Funnel Display 400/600 & Tabler icons).
//! Also implements `quantize --shots <out> <clips>` headless PNG verification of all views.

#![allow(dead_code)]

use crate::app::{self, autostart_is_on, set_autostart, PAUSED};
use crate::cut::{self, Sound};
use crate::dust::{Dust, Piece};
use crate::gfx::*;
use crate::media::{self, Clip, Player};
use crate::motion::Motion;
use crate::settings::{self, Settings, CORNERS, DATES, KEYS, PRESETS};
use crate::{games, icons, screens, share, tidy, toast, update};

use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key as WKey, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Fullscreen, Icon, Window, WindowId};

static LOGO_PNG: &[u8] = include_bytes!("../assets/logo-64.png");

pub const LENGTHS: [(u32, &str); 6] = [(15, "15 s"), (30, "30 s"), (60, "1 min"), (120, "2 min"), (300, "5 min"), (600, "10 min")];
const RATES: [(u32, &str); 3] = [(30, "30"), (60, "60"), (120, "120")];
const SORTS: [(u32, &str); 5] = [(0, "Newest"), (1, "Oldest"), (2, "Longest"), (3, "Largest"), (4, "Name")];
const HEIGHTS: [(u32, &str); 4] = [(0, "Screen"), (1440, "1440p"), (1080, "1080p"), (720, "720p")];
const UI_SCALES: [(u32, &str); 6] = [(0, "Auto"), (100, "100%"), (125, "125%"), (150, "150%"), (175, "175%"), (200, "200%")];
const STRIP: usize = 12;

fn decode_logo() -> Option<Img> {
    let dec = png::Decoder::new(std::io::Cursor::new(LOGO_PNG));
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    Some(Img::new(info.width, info.height, buf))
}

fn auto_scale_for(os_scale: f32, mon_w: u32, mon_h: u32) -> f32 {
    if os_scale > 1.05 {
        1.0
    } else if mon_w >= 3800 || mon_h >= 2100 {
        1.5
    } else if mon_w >= 3200 || mon_h >= 1400 {
        1.25
    } else {
        1.0
    }
}

const WIN: (f32, f32) = (1280.0, 773.0);
const MIN: (f32, f32) = (1120.0, 683.0);
const BAR: f32 = 44.0;
const GAP: f32 = 10.0;
const TOP: f32 = BAR + GAP;
const HOVER: u32 = 0x1f1f1f;

pub fn clock(s: f64) -> String {
    let t = s.max(0.0).round() as u64;
    if t >= 3600 {
        format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
    } else {
        format!("{}:{:02}", t / 60, t % 60)
    }
}

pub fn length_name(seconds: u32) -> String {
    match seconds {
        60 => "minute".into(),
        s if s >= 60 && s % 60 == 0 => format!("{} minutes", s / 60),
        s if s > 60 => format!("{}:{:02} minutes", s / 60, s % 60),
        s => format!("{s} seconds"),
    }
}

pub fn length_short(seconds: u32) -> String {
    match (seconds / 60, seconds % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m}:{s:02}"),
    }
}

fn size_name(b: u64) -> String {
    let mb = b as f64 / 1e6;
    if mb >= 1000.0 {
        format!("{:.2} GB", mb / 1000.0)
    } else if mb >= 10.0 {
        format!("{:.0} MB", mb)
    } else {
        format!("{:.1} MB", mb)
    }
}

/// Respect KDE Plasma reduced-motion / animations-off setting (`AnimationDurationFactor=0` in kdeglobals).
pub fn animations_enabled() -> bool {
    let cfg = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    if let Ok(text) = std::fs::read_to_string(cfg.join("kdeglobals")) {
        for line in text.lines() {
            if let Some(v) = line.trim().strip_prefix("AnimationDurationFactor=") {
                if v.trim().parse::<f32>().map_or(false, |f| f <= 0.01) {
                    return false;
                }
            }
        }
    }
    true
}

#[derive(Clone, Copy, PartialEq, Debug, Hash)]
enum Page {
    Library,
    Viewer,
    Editor,
    Settings,
    Values,
}

#[derive(Clone, PartialEq, Debug)]
enum AudioDropdown {
    SoundDev,
    MicDev,
    Track(usize),
}

#[derive(Clone, PartialEq, Debug)]
enum Action {
    Page(Page),
    SaveClip,
    ToggleRecord,
    TogglePause,
    ToggleFavFilter,
    CycleSort,
    GameFilter(Option<String>),
    ViewClip(PathBuf),
    EditClip(PathBuf),
    ToggleFav(PathBuf),
    CopyClip(PathBuf),
    ShareDiscord(PathBuf),
    RevealClip(PathBuf),
    DeleteClips(Vec<PathBuf>),
    ConfirmDelete,
    CancelDelete,
    UndoDelete,
    SelectAll,
    SelectNone,
    // Viewer / Editor playback
    PlayPause,
    SeekBar,
    StepSec(f64),
    PrevClip,
    NextClip,
    ToggleMute,
    ToggleFullscreen,
    ToggleSidebar,
    ToggleMixer,
    DragTrimA,
    DragTrimB,
    DragGain,
    ResetGain,
    PartGain(usize, f32),
    PartGainSlider(usize),
    PartMute(usize),
    ResetPartGains,
    CutSaveNew,
    CutOverwrite,
    // Settings
    SetUiScale(u32),
    StartDaemon,
    Preset(u32),
    SetFps(u32),
    FpsSlider,
    SetHeight(u32),
    QualitySlider,
    KeyListen(usize),
    KeyRemove(usize),
    KeyAdd,
    KeyLength(usize, u32),
    KeyLengthSlider(usize),
    KeyLengthEdit(usize),
    RecordKeyListen,
    RecordKeyClear,
    CycleScreen,
    SetScreen(String),
    ResetWaylandScreen,
    ScrollBarLib,
    ScrollBarSet,
    ToggleDesktopAudio,
    CycleSoundDev,
    ToggleMic,
    CycleMicDev,
    SetAudioTracks(u32),
    ToggleAudioDropdown(AudioDropdown, R),
    SelectAudioDropdown(AudioDropdown, String),
    CloseAudioDropdown,
    MicVolSlider,
    ToggleDisk,
    ToggleNameToken(usize),
    CycleDate,
    ToggleFolders,
    SetLimitGb(u32),
    SetDiscordMb(u32),
    ToggleDiscord,
    TogglePopup,
    SetCorner(u32),
    ToggleSound,
    ToggleAutostart,
    ToggleUpdates,
    ToggleLog,
    OpenLogFolder,
    BrowseFolder,
    AddRunningGame(String, String),
    RemoveGame(usize),
    ToggleAddGameMenu,
    CheckUpdate,
    InstallUpdate,
    SearchBox,
    RenameClip(PathBuf),
}

struct Hit {
    rect: R,
    action: Action,
    cursor: CursorIcon,
    tip: Option<&'static str>,
}

enum WorkerMsg {
    Thumb(PathBuf, Option<Img>, Option<f64>),
    Strip(PathBuf, Vec<Option<Img>>, Vec<f32>),
    ExportDone(Result<String, String>, Option<PathBuf>),
    UpdateState(update::State),
    DaemonStatus(isize, u32, u32, u32, Option<String>),
    Devices(Vec<screens::Screen>, Vec<(String, String)>, Vec<(String, String)>),
}

struct UndoEntry {
    pairs: Vec<(PathBuf, PathBuf)>,
    favs: Vec<PathBuf>,
    page: Page,
    clip: Option<PathBuf>,
}

struct Snip {
    px: Vec<u8>,
    w: usize,
    h: usize,
    a: f32,
    b: f32,
    t: f32,
}

struct UiState {
    w: f32,
    h: f32,
    phys_w: u32,
    phys_h: u32,
    os_scale: f32,
    mon_size: (u32, u32),
    scale: f32,
    scale_dirty: bool,
    logo: Option<Img>,
    page: Page,
    settings: Settings,
    autostart: bool,
    clips: Vec<Clip>,
    games_seen: Vec<String>,
    thumbs: HashMap<PathBuf, Img>,
    thumb_req: HashSet<PathBuf>,
    thumb_queue: Arc<(Mutex<VecDeque<PathBuf>>, Condvar)>,
    favorites: HashSet<PathBuf>,
    selected: HashSet<PathBuf>,
    fav_only: bool,
    game_filter: Option<String>,
    search: String,
    search_focus: bool,
    renaming: Option<(PathBuf, String)>,
    editing_len: Option<(usize, String)>,

    // Scroll offsets (smooth inertial target + current)
    lib_scroll: f32,
    lib_scroll_target: f32,
    lib_max_scroll: f32,
    set_scroll: f32,
    set_scroll_target: f32,
    set_max_scroll: f32,
    scroll_tick: Instant,

    // Daemon status
    daemon_state: isize,
    filled_ms: u32,
    size_kb: u32,
    film_ms: u32,
    stats_text: String,
    last_ipc: Instant,
    ipc_busy: bool,

    // Player & Editor
    player: Option<Player>,
    trim_a: f64,
    trim_b: f64,
    strip: Vec<Option<Img>>,
    waveform: Vec<f32>,
    strip_for: Option<PathBuf>,
    mixer_open: bool,
    fullscreen: bool,
    dragging: Option<Action>,
    drag_bar: R,

    // Settings dynamic lists & capture
    screens: Vec<screens::Screen>,
    out_devs: Vec<(String, String)>,
    mic_devs: Vec<(String, String)>,
    audio_dropdown: Option<(AudioDropdown, R)>,
    listening_key: Option<Option<usize>>, // Some(Some(i)) = clip key i, Some(None) = record key
    add_game_open: bool,
    running_apps: Vec<(String, String)>,

    // Delete confirmation, Dust animation, Undo, Snip, Banner, Export
    confirm_delete: Option<Vec<PathBuf>>,
    dust: Option<(Dust, bool)>, // (dust, reversing)
    undo: Option<UndoEntry>,
    snip: Option<Snip>,
    banner: Option<(String, Instant, bool)>,
    exporting: Option<String>,
    update_state: update::State,

    // Input & motion
    mouse: (f32, f32),
    mods: ModifiersState,
    hits: Vec<Hit>,
    last_hover_idx: Option<usize>,
    pressed: Option<(R, Action)>,
    cursor: CursorIcon,
    mo: Motion,
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    need_fullscreen: Option<bool>,
}

impl UiState {
    fn new(updated: bool, still: bool) -> Self {
        let s = Settings::load();
        let (tx, rx) = channel();
        let favs: HashSet<PathBuf> = settings::read_text(&Settings::favorites_path())
            .unwrap_or_default()
            .lines()
            .map(PathBuf::from)
            .collect();
        let thumb_queue: Arc<(Mutex<VecDeque<PathBuf>>, Condvar)> = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        // Bounded 2-worker LIFO thumbnail pool so fast library scrolling never spawns a thread storm
        for _ in 0..2 {
            let q = thumb_queue.clone();
            let tx_w = tx.clone();
            std::thread::spawn(move || loop {
                let path = {
                    let (lock, cv) = &*q;
                    let mut guard = lock.lock().unwrap();
                    while guard.is_empty() {
                        guard = cv.wait(guard).unwrap();
                    }
                    // LIFO: decode the most recently requested (currently visible) clip first
                    guard.pop_back().unwrap()
                };
                let (img, dur) = media::thumb(&path, 360);
                if tx_w.send(WorkerMsg::Thumb(path, img, dur)).is_err() {
                    break;
                }
            });
        }
        let mut st = UiState {
            w: WIN.0,
            h: WIN.1,
            phys_w: WIN.0 as u32,
            phys_h: WIN.1 as u32,
            os_scale: 1.0,
            mon_size: (1920, 1080),
            scale: 1.0,
            scale_dirty: false,
            logo: decode_logo(),
            page: Page::Library,
            settings: s,
            autostart: autostart_is_on(),
            clips: vec![],
            games_seen: vec![],
            thumbs: HashMap::new(),
            thumb_req: HashSet::new(),
            thumb_queue,
            favorites: favs,
            selected: HashSet::new(),
            fav_only: false,
            game_filter: None,
            search: String::new(),
            search_focus: false,
            renaming: None,
            editing_len: None,
            lib_scroll: 0.0,
            lib_scroll_target: 0.0,
            lib_max_scroll: 0.0,
            set_scroll: 0.0,
            set_scroll_target: 0.0,
            set_max_scroll: 0.0,
            scroll_tick: Instant::now(),
            daemon_state: 0,
            filled_ms: 0,
            size_kb: 0,
            film_ms: 0,
            stats_text: String::new(),
            last_ipc: Instant::now() - Duration::from_secs(10),
            ipc_busy: false,
            player: None,
            trim_a: 0.0,
            trim_b: 1.0,
            strip: vec![],
            waveform: vec![],
            strip_for: None,
            mixer_open: false,
            fullscreen: false,
            dragging: None,
            drag_bar: R::default(),
            screens: vec![],
            out_devs: vec![],
            mic_devs: vec![],
            audio_dropdown: None,
            listening_key: None,
            add_game_open: false,
            running_apps: vec![],
            confirm_delete: None,
            dust: None,
            undo: None,
            snip: None,
            banner: updated.then(|| (format!("Updated to Quantize {}", update::VERSION), Instant::now(), false)),
            exporting: None,
            update_state: update::State::Unknown,
            mouse: (-1.0, -1.0),
            mods: ModifiersState::empty(),
            hits: vec![],
            last_hover_idx: None,
            pressed: None,
            cursor: CursorIcon::Default,
            mo: Motion::new(still),
            tx,
            rx,
            need_fullscreen: None,
        };
        st.rescan();
        st.poll_daemon();
        st.refresh_devices_async();
        st
    }

    fn effective_scale(&self) -> f32 {
        let user_mult = if self.settings.ui_scale == 0 {
            auto_scale_for(self.os_scale, self.mon_size.0, self.mon_size.1)
        } else {
            self.settings.ui_scale as f32 / 100.0
        };
        (self.os_scale * user_mult).clamp(0.75, 3.0)
    }

    fn refresh_devices_async(&self) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let sc = screens::list();
            let od = crate::audio::devices(false);
            let md = crate::audio::devices(true);
            let _ = tx.send(WorkerMsg::Devices(sc, od, md));
        });
    }

    fn rescan(&mut self) {
        let root = self.settings.folder.clone();
        let mut clips = media::scan(&root);
        for c in &mut clips {
            c.game = Some(games::of_clip(&c.path, &root));
            if c.len.is_none() {
                c.len = media::seconds(&c.path);
            }
        }
        self.clips = clips;
        self.sort_clips();
        self.games_seen.clear();
        for cl in &self.clips {
            if let Some(ref g) = cl.game {
                if !self.games_seen.contains(g) {
                    self.games_seen.push(g.clone());
                }
            }
        }
    }

    fn sort_clips(&mut self) {
        match self.settings.sort {
            1 => self.clips.sort_by(|a, b| a.time.cmp(&b.time)),
            2 => self.clips.sort_by(|a, b| b.len.unwrap_or(0.0).total_cmp(&a.len.unwrap_or(0.0))),
            3 => self.clips.sort_by(|a, b| b.bytes.cmp(&a.bytes)),
            4 => self.clips.sort_by(|a, b| a.name().to_lowercase().cmp(&b.name().to_lowercase())),
            _ => self.clips.sort_by(|a, b| b.time.cmp(&a.time)),
        }
    }

    fn visible_indices(&self) -> Vec<usize> {
        let q = self.search.trim().to_lowercase();
        let mut out = Vec::with_capacity(self.clips.len());
        for (i, c) in self.clips.iter().enumerate() {
            if self.fav_only && !self.favorites.contains(&c.path) {
                continue;
            }
            if let Some(ref gf) = self.game_filter {
                if c.game.as_deref() != Some(gf.as_str()) {
                    continue;
                }
            }
            if !q.is_empty() {
                let hit = c.name().to_lowercase().contains(&q)
                    || c.game.as_deref().unwrap_or("").to_lowercase().contains(&q);
                if !hit {
                    continue;
                }
            }
            out.push(i);
        }
        out
    }

    fn visible_clips(&self) -> Vec<Clip> {
        self.visible_indices().into_iter().map(|i| self.clips[i].clone()).collect()
    }

    fn save_settings(&mut self) {
        let _ = self.settings.save();
        std::thread::spawn(|| {
            let _ = app::ipc_send("RELOAD");
        });
    }

    fn save_favorites(&self) {
        let text: String = self.favorites.iter().map(|p| format!("{}\n", p.display())).collect();
        let _ = settings::write_whole(&Settings::favorites_path(), &text);
    }

    fn notify(&mut self, msg: impl Into<String>, bad: bool) {
        self.banner = Some((msg.into(), Instant::now(), bad));
    }

    fn poll_daemon(&mut self) {
        if self.ipc_busy {
            return;
        }
        self.ipc_busy = true;
        self.last_ipc = Instant::now();
        let want_stats = self.page == Page::Values;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let (st, filled, sz, film, _, _) = app::ipc_status();
            let stats = want_stats.then(app::ipc_stats);
            let _ = tx.send(WorkerMsg::DaemonStatus(st, filled, sz, film, stats));
        });
    }

    fn send_daemon_cmd(&mut self, cmd: &'static str) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = app::ipc_send(cmd);
            let (st, filled, sz, film, _, _) = app::ipc_status();
            let _ = tx.send(WorkerMsg::DaemonStatus(st, filled, sz, film, None));
        });
    }

    fn start_daemon_bg(&mut self) {
        if let Ok(exe) = app::exe() {
            let _ = std::process::Command::new(exe).spawn();
            self.notify("Starting Quantize background recorder...", false);
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(600));
                let (st, filled, sz, film, _, _) = app::ipc_status();
                let _ = tx.send(WorkerMsg::DaemonStatus(st, filled, sz, film, None));
            });
        }
    }

    fn request_thumb(&mut self, path: &Path) {
        if self.thumbs.contains_key(path) || self.thumb_req.contains(path) {
            return;
        }
        self.thumb_req.insert(path.to_path_buf());
        let (lock, cv) = &*self.thumb_queue;
        let mut q = lock.lock().unwrap();
        if q.len() >= 64 {
            if let Some(dropped) = q.pop_front() {
                self.thumb_req.remove(&dropped);
            }
        }
        q.push_back(path.to_path_buf());
        cv.notify_one();
    }

    fn open_clip(&mut self, path: PathBuf, edit: bool) {
        if let Some(pl) = Player::open(&path, self.settings.volume as f32 / 100.0) {
            self.trim_a = 0.0;
            self.trim_b = pl.duration;
            self.player = Some(pl);
            self.page = if edit { Page::Editor } else { Page::Viewer };
            self.mixer_open = false;
            if edit {
                self.load_strip(&path);
            }
        } else {
            self.notify("Could not open clip", true);
        }
    }

    fn load_strip(&mut self, path: &Path) {
        if self.strip_for.as_deref() == Some(path) {
            return;
        }
        self.strip_for = Some(path.to_path_buf());
        self.strip = vec![None; STRIP];
        self.waveform = vec![0.0; 120];
        let p = path.to_path_buf();
        let dur = self.player.as_ref().map_or(10.0, |pl| pl.duration);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let wf = media::waveform(&p, 120);
            let mut imgs = Vec::with_capacity(STRIP);
            for i in 0..STRIP {
                let t = (i as f64 + 0.5) * dur / STRIP as f64;
                imgs.push(media::thumb_at(&p, 180, t).0);
            }
            let _ = tx.send(WorkerMsg::Strip(p, imgs, wf));
        });
    }

    fn poll_worker(&mut self) -> bool {
        let mut dirty = false;
        while let Ok(msg) = self.rx.try_recv() {
            dirty = true;
            match msg {
                WorkerMsg::Thumb(p, img, dur) => {
                    if let Some(i) = img {
                        self.thumbs.insert(p.clone(), i);
                    }
                    if let Some(d) = dur {
                        if let Some(c) = self.clips.iter_mut().find(|c| c.path == p) {
                            c.len = Some(d);
                        }
                    }
                }
                WorkerMsg::Strip(p, imgs, wf) => {
                    if self.strip_for.as_deref() == Some(p.as_path()) {
                        self.strip = imgs;
                        self.waveform = wf;
                    }
                }
                WorkerMsg::ExportDone(res, new_path) => {
                    self.exporting = None;
                    match res {
                        Ok(msg) => {
                            self.notify(msg, false);
                            self.rescan();
                            if let Some(p) = new_path {
                                self.open_clip(p, self.page == Page::Editor);
                            }
                        }
                        Err(e) => self.notify(e, true),
                    }
                }
                WorkerMsg::UpdateState(st) => {
                    self.update_state = st;
                }
                WorkerMsg::DaemonStatus(st, filled, sz, film, stats) => {
                    self.ipc_busy = false;
                    self.daemon_state = st;
                    self.filled_ms = filled;
                    self.size_kb = sz;
                    self.film_ms = film;
                    if let Some(s) = stats {
                        self.stats_text = s;
                    }
                }
                WorkerMsg::Devices(sc, od, md) => {
                    self.screens = sc;
                    self.out_devs = od;
                    self.mic_devs = md;
                }
            }
        }
        dirty
    }

    fn start_export_cut(&mut self, overwrite: bool, canvas: &Canvas) {
        let Some(ref pl) = self.player else { return };
        if self.exporting.is_some() { return; }
        let src = pl.path.clone();
        let (a, b) = (self.trim_a, self.trim_b);
        let how = Sound {
            gain: pl.gain,
            parts: pl.part_gains,
            only_mix: false,
            no_video: false,
            bitrate: 0,
        };
        let dur = pl.duration.max(0.01);
        // Capture Snip animation snapshot of timeline
        let tl = r(if self.settings.column { 260.0 } else { 20.0 }, self.h - 150.0, self.w - if self.settings.column { 290.0 } else { 50.0 }, 84.0);
        let (px, sw, sh) = canvas.grab_piece(tl);
        if sw > 0 && sh > 0 {
            self.snip = Some(Snip { px, w: sw, h: sh, a: (a / dur) as f32, b: (b / dur) as f32, t: 0.0 });
        }

        self.exporting = Some("Saving cut...".into());
        let tx = self.tx.clone();
        let game = games::label(&src);
        std::thread::spawn(move || {
            let out = if overwrite {
                src.with_extension("oc-ow.mp4")
            } else {
                let stem = src.file_stem().unwrap_or_default().to_string_lossy();
                let mut cand = src.with_file_name(format!("{stem} (cut).mp4"));
                let mut i = 2;
                while cand.exists() {
                    cand = src.with_file_name(format!("{stem} (cut {i}).mp4"));
                    i += 1;
                }
                cand
            };
            let res = cut::cut(&src, &out, a, b, &how);
            match res {
                Ok(()) => {
                    let final_path = if overwrite {
                        if std::fs::rename(&out, &src).is_ok() { src } else { out }
                    } else {
                        out
                    };
                    if let Some(g) = game {
                        let _ = games::set(&final_path, &g);
                    }
                    let _ = tx.send(WorkerMsg::ExportDone(
                        Ok(if overwrite { "Clip overwritten".into() } else { "Cut saved as new clip".into() }),
                        Some(final_path),
                    ));
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&out);
                    let _ = tx.send(WorkerMsg::ExportDone(Err(format!("Cut failed: {e}")), None));
                }
            }
        });
    }

    fn start_share_discord(&mut self, path: PathBuf) {
        if self.exporting.is_some() { return; }
        let (a, b, how) = if let Some(ref pl) = self.player.as_ref().filter(|p| p.path == path) {
            (
                if self.page == Page::Editor { self.trim_a } else { 0.0 },
                if self.page == Page::Editor { self.trim_b } else { pl.duration },
                Sound { gain: pl.gain, parts: pl.part_gains, only_mix: true, no_video: false, bitrate: 0 },
            )
        } else {
            (0.0, 1e9, Sound::SAME)
        };
        let mb = self.settings.discord_mb;
        self.exporting = Some(format!("Preparing for Discord ({mb} MB)..."));
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            match share::small(&path, a, b, &how, mb, &|_| {}) {
                Ok((out, _lost)) => {
                    let copied = media::copy_files_to_clipboard(&[out.clone()]);
                    let msg = if copied {
                        format!("Copied for Discord ({:.1} MB)", std::fs::metadata(&out).map_or(0.0, |m| m.len() as f64 / 1e6))
                    } else {
                        format!("Saved Discord copy to {}", out.display())
                    };
                    let _ = tx.send(WorkerMsg::ExportDone(Ok(msg), None));
                }
                Err(e) => {
                    let _ = tx.send(WorkerMsg::ExportDone(Err(format!("Discord copy failed: {e}")), None));
                }
            }
        });
    }

    fn execute(&mut self, act: Action, canvas: &Canvas) {
        match act {
            Action::Page(p) => {
                if p == Page::Library {
                    self.player = None;
                }
                self.page = p;
                if p == Page::Values {
                    self.poll_daemon();
                } else if p == Page::Settings {
                    self.refresh_devices_async();
                }
            }
            Action::StartDaemon => self.start_daemon_bg(),
            Action::SetUiScale(pct) => {
                self.settings.ui_scale = pct;
                self.scale_dirty = true;
                self.save_settings();
            }
            Action::SaveClip => {
                if self.daemon_state == 0 {
                    self.start_daemon_bg();
                } else {
                    self.send_daemon_cmd("SAVE");
                    self.notify("Saving replay clip...", false);
                }
            }
            Action::ToggleRecord => {
                if self.daemon_state == 0 {
                    self.start_daemon_bg();
                } else {
                    self.send_daemon_cmd("RECORD");
                }
            }
            Action::TogglePause => {
                if self.daemon_state == 0 {
                    self.start_daemon_bg();
                } else {
                    self.send_daemon_cmd("PAUSE");
                }
            }
            Action::ToggleFavFilter => self.fav_only = !self.fav_only,
            Action::CycleSort => {
                self.settings.sort = (self.settings.sort + 1) % SORTS.len() as u32;
                self.sort_clips();
                self.save_settings();
            }
            Action::GameFilter(g) => {
                self.game_filter = g;
                self.lib_scroll = 0.0;
                self.lib_scroll_target = 0.0;
            }
            Action::ViewClip(p) => {
                if self.mods.control_key() && self.page == Page::Library {
                    if !self.selected.remove(&p) {
                        self.selected.insert(p);
                    }
                } else {
                    self.selected.clear();
                    self.open_clip(p, false);
                }
            }
            Action::EditClip(p) => self.open_clip(p, true),
            Action::ToggleFav(p) => {
                if !self.favorites.remove(&p) {
                    self.favorites.insert(p);
                }
                self.save_favorites();
            }
            Action::CopyClip(p) => {
                if media::copy_files_to_clipboard(&[p]) {
                    self.notify("Clip copied to clipboard", false);
                } else {
                    self.notify("Install wl-clipboard or xclip to copy files", true);
                }
            }
            Action::ShareDiscord(p) => self.start_share_discord(p),
            Action::RevealClip(p) => media::reveal_in_file_manager(&p),
            Action::DeleteClips(paths) => {
                if !paths.is_empty() {
                    self.confirm_delete = Some(paths);
                }
            }
            Action::CancelDelete => self.confirm_delete = None,
            Action::ConfirmDelete => {
                if let Some(paths) = self.confirm_delete.take() {
                    // Build Dust animation from panel area
                    let area = r(GAP, TOP, self.w - 2.0 * GAP, self.h - TOP - GAP);
                    let (px, pw, ph) = canvas.grab_piece(area);
                    if pw > 0 && ph > 0 {
                        let piece = Piece { px, w: pw, h: ph, x: area.x * self.scale, y: area.y * self.scale };
                        if let Some(d) = Dust::new(vec![piece], (self.w * self.scale, self.h * self.scale), r(0.0, 0.0, self.w * self.scale, self.h * self.scale), self.scale) {
                            self.dust = Some((d, false));
                        }
                    }
                    let was_page = self.page;
                    let was_clip = self.player.as_ref().map(|p| p.path.clone());
                    let favs_had: Vec<PathBuf> = paths.iter().filter(|p| self.favorites.contains(*p)).cloned().collect();
                    let (moved, trashed) = media::recycle(&paths, false);
                    let pairs: Vec<(PathBuf, PathBuf)> = moved.into_iter().zip(trashed).collect();
                    if !pairs.is_empty() {
                        for (orig, _) in &pairs {
                            self.favorites.remove(orig);
                            self.selected.remove(orig);
                        }
                        self.save_favorites();
                        if was_clip.as_ref().map_or(false, |c| pairs.iter().any(|(o, _)| o == c)) {
                            self.player = None;
                            self.page = Page::Library;
                        }
                        self.undo = Some(UndoEntry { pairs, favs: favs_had, page: was_page, clip: was_clip });
                        self.rescan();
                        self.notify("Moved to Trash — Ctrl+Z to undo", false);
                    }
                }
            }
            Action::UndoDelete => {
                if let Some(u) = self.undo.take() {
                    let restored = media::restore(&u.pairs);
                    if !restored.is_empty() {
                        for f in u.favs { self.favorites.insert(f); }
                        self.save_favorites();
                        if let Some((ref mut d, ref mut back)) = self.dust {
                            *back = true;
                            d.rest();
                        }
                        self.rescan();
                        if let Some(c) = u.clip {
                            if u.page != Page::Library && c.exists() {
                                self.open_clip(c, u.page == Page::Editor);
                            }
                        }
                        self.notify("Restored from Trash", false);
                    }
                }
            }
            Action::SelectAll => {
                for c in self.visible_clips() {
                    self.selected.insert(c.path);
                }
            }
            Action::SelectNone => self.selected.clear(),
            Action::PlayPause => {
                if let Some(ref mut pl) = self.player {
                    let p = !pl.playing;
                    pl.set_playing(p);
                }
            }
            Action::StepSec(dt) => {
                if let Some(ref mut pl) = self.player {
                    let t = pl.pos + dt;
                    pl.seek(t);
                }
            }
            Action::PrevClip | Action::NextClip => {
                let vis = self.visible_clips();
                if let Some(cur) = self.player.as_ref().map(|p| p.path.clone()) {
                    if let Some(idx) = vis.iter().position(|c| c.path == cur) {
                        let next_i = if matches!(act, Action::PrevClip) {
                            idx.saturating_sub(1)
                        } else {
                            (idx + 1).min(vis.len().saturating_sub(1))
                        };
                        if next_i != idx {
                            self.open_clip(vis[next_i].path.clone(), self.page == Page::Editor);
                        }
                    }
                }
            }
            Action::ToggleMute => {
                if let Some(ref mut pl) = self.player {
                    pl.muted = !pl.muted;
                    pl.sync_audio(None);
                }
            }
            Action::ToggleFullscreen => {
                self.fullscreen = !self.fullscreen;
                self.need_fullscreen = Some(self.fullscreen);
            }
            Action::ToggleSidebar => {
                self.settings.column = !self.settings.column;
                self.save_settings();
            }
            Action::ToggleMixer => self.mixer_open = !self.mixer_open,
            Action::ResetGain => {
                if let Some(ref mut pl) = self.player {
                    pl.gain = 1.0;
                    pl.sync_audio(None);
                }
            }
            Action::PartGain(i, g) => {
                if let Some(ref mut pl) = self.player {
                    pl.part_gains[i] = g.clamp(0.0, 2.0);
                    pl.sync_audio(None);
                }
            }
            Action::PartMute(i) => {
                if let Some(ref mut pl) = self.player {
                    pl.part_gains[i] = if pl.part_gains[i] > 0.01 { 0.0 } else { 1.0 };
                    pl.sync_audio(None);
                }
            }
            Action::ResetPartGains => {
                if let Some(ref mut pl) = self.player {
                    pl.part_gains = [1.0; crate::audio::MAX_PARTS];
                    pl.sync_audio(None);
                }
            }
            Action::CutSaveNew => self.start_export_cut(false, canvas),
            Action::CutOverwrite => self.start_export_cut(true, canvas),
            // Settings actions
            Action::Preset(id) => {
                if let Some(&(_, _, h, fps, q)) = PRESETS.iter().find(|p| p.0 == id) {
                    self.settings.height = h;
                    self.settings.fps = fps;
                    self.settings.quality = q;
                    self.save_settings();
                }
            }
            Action::SetFps(f) => { self.settings.fps = f.clamp(10, 240); self.save_settings(); }
            Action::SetHeight(h) => { self.settings.height = h; self.save_settings(); }
            Action::KeyListen(i) => self.listening_key = Some(Some(i)),
            Action::RecordKeyListen => self.listening_key = Some(None),
            Action::RecordKeyClear => { self.settings.record_vk = 0; self.settings.record_mods = 0; self.save_settings(); }
            Action::KeyRemove(i) => {
                let mut k = self.settings.keys();
                if k.len() > 1 && i < k.len() {
                    k.remove(i);
                    self.settings.set_keys(k);
                    self.save_settings();
                }
            }
            Action::KeyAdd => {
                if let Some(nk) = self.settings.next_key() {
                    self.settings.more.push(nk);
                    self.save_settings();
                }
            }
            Action::KeyLength(i, sec) => {
                let mut k = self.settings.keys();
                if let Some(x) = k.get_mut(i) {
                    x.seconds = sec.clamp(5, 600);
                    self.settings.set_keys(k);
                    self.save_settings();
                }
            }
            Action::CycleScreen => {
                let mut opts = vec![String::new()];
                opts.extend(self.screens.iter().map(|s| s.id.clone()));
                let pos = opts.iter().position(|x| x == &self.settings.screen).unwrap_or(0);
                self.settings.screen = opts[(pos + 1) % opts.len()].clone();
                self.save_settings();
            }
            Action::ToggleDesktopAudio => { self.settings.desktop_audio = !self.settings.desktop_audio; self.save_settings(); }
            Action::CycleSoundDev => {
                let mut opts = vec![String::new()];
                opts.extend(self.out_devs.iter().map(|d| d.0.clone()));
                let pos = opts.iter().position(|x| x == &self.settings.sound_device).unwrap_or(0);
                self.settings.sound_device = opts[(pos + 1) % opts.len()].clone();
                self.save_settings();
            }
            Action::ToggleMic => { self.settings.mic = !self.settings.mic; self.save_settings(); }
            Action::CycleMicDev => {
                let mut opts = vec![String::new()];
                opts.extend(self.mic_devs.iter().map(|d| d.0.clone()));
                let pos = opts.iter().position(|x| x == &self.settings.mic_device).unwrap_or(0);
                self.settings.mic_device = opts[(pos + 1) % opts.len()].clone();
                self.save_settings();
            }
            Action::SetAudioTracks(n) => {
                self.settings.audio_tracks = n.min(crate::audio::MAX_PARTS as u32);
                self.audio_dropdown = None;
                self.save_settings();
            }
            Action::ToggleAudioDropdown(which, anchor) => {
                if self.audio_dropdown.as_ref().is_some_and(|(w, _)| w == &which) {
                    self.audio_dropdown = None;
                } else {
                    self.refresh_devices_async();
                    self.audio_dropdown = Some((which, anchor));
                }
            }
            Action::SelectAudioDropdown(which, val) => {
                match which {
                    AudioDropdown::SoundDev => {
                        self.settings.sound_device = val;
                        self.settings.desktop_audio = true;
                    }
                    AudioDropdown::MicDev => {
                        self.settings.mic_device = val;
                        self.settings.mic = true;
                    }
                    AudioDropdown::Track(i) => {
                        if i < self.settings.track_devices.len() {
                            self.settings.track_devices[i] = val;
                        }
                    }
                }
                self.audio_dropdown = None;
                self.save_settings();
            }
            Action::CloseAudioDropdown => {
                self.audio_dropdown = None;
            }
            Action::ToggleDisk => { self.settings.disk = !self.settings.disk; self.save_settings(); }
            Action::ToggleNameToken(i) => {
                let (text, mut on) = settings::name_parts(&self.settings.name);
                on[i] = !on[i];
                let p = settings::name_pattern(&text, on);
                if !p.is_empty() {
                    self.settings.name = p;
                    self.save_settings();
                }
            }
            Action::CycleDate => { self.settings.date = (self.settings.date + 1) % DATES.len() as u32; self.save_settings(); }
            Action::ToggleFolders => { self.settings.folders = !self.settings.folders; self.save_settings(); }
            Action::SetLimitGb(gb) => { self.settings.limit_gb = gb; self.save_settings(); }
            Action::SetDiscordMb(mb) => { self.settings.discord_mb = mb; self.save_settings(); }
            Action::ToggleDiscord => { self.settings.discord = !self.settings.discord; self.save_settings(); }
            Action::TogglePopup => { self.settings.popup = !self.settings.popup; self.save_settings(); }
            Action::SetCorner(c) => { self.settings.corner = c.min(3); self.save_settings(); }
            Action::ToggleSound => { self.settings.sound = !self.settings.sound; self.save_settings(); }
            Action::ToggleAutostart => {
                set_autostart(!self.autostart);
                self.autostart = autostart_is_on();
            }
            Action::ToggleUpdates => { self.settings.updates = !self.settings.updates; self.save_settings(); }
            Action::ToggleLog => {
                self.settings.log = !self.settings.log;
                crate::log::set(self.settings.log);
                self.save_settings();
            }
            Action::OpenLogFolder => {
                if let Some(p) = crate::log::path().parent() {
                    let _ = std::process::Command::new("xdg-open").arg(p).spawn();
                }
            }
            Action::BrowseFolder => {
                if let Some(f) = media::pick_folder(&self.settings.folder) {
                    self.settings.folder = f;
                    self.save_settings();
                    self.rescan();
                }
            }
            Action::ToggleAddGameMenu => {
                self.add_game_open = !self.add_game_open;
                if self.add_game_open {
                    self.running_apps = games::running_apps();
                }
            }
            Action::AddRunningGame(exe, name) => {
                self.settings.games.push((exe, name));
                self.add_game_open = false;
                self.save_settings();
            }
            Action::RemoveGame(i) => {
                if i < self.settings.games.len() {
                    self.settings.games.remove(i);
                    self.save_settings();
                }
            }
            Action::CheckUpdate => {
                self.update_state = update::State::Asking;
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(WorkerMsg::UpdateState(update::look()));
                });
            }
            Action::InstallUpdate => {
                if let Some(v) = self.update_state.version().map(|s| s.to_string()) {
                    let st = self.daemon_state;
                    self.update_state = update::State::Loading(v.clone(), 0.2);
                    std::thread::spawn(move || {
                        if update::install(&v, &|_| {}) {
                            update::restart(st);
                        }
                    });
                }
            }
            Action::SearchBox => self.search_focus = true,
            Action::RenameClip(p) => {
                let stem = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                self.renaming = Some((p, stem));
            }
            Action::KeyLengthEdit(i) => {
                if let Some(k) = self.settings.keys().get(i) {
                    self.editing_len = Some((i, fmt_len(k.seconds)));
                }
            }
            Action::SetScreen(id) => {
                self.settings.screen = id;
                self.save_settings();
            }
            Action::ResetWaylandScreen => {
                self.settings.restore_token.clear();
                let _ = self.settings.save();
                self.send_daemon_cmd("RESET_SCREEN");
                self.notify("Choose capture monitor in the KDE portal prompt", false);
            }
            Action::SeekBar
            | Action::DragTrimA
            | Action::DragTrimB
            | Action::DragGain
            | Action::PartGainSlider(_)
            | Action::QualitySlider
            | Action::MicVolSlider
            | Action::FpsSlider
            | Action::KeyLengthSlider(_)
            | Action::ScrollBarLib
            | Action::ScrollBarSet => {}
        }
    }

    // ---------------------------------------------------------------- Drawing

    fn hit(&mut self, rect: R, action: Action) -> bool {
        let cursor = match action {
            Action::SeekBar
            | Action::DragTrimA
            | Action::DragTrimB
            | Action::QualitySlider
            | Action::MicVolSlider
            | Action::FpsSlider
            | Action::KeyLengthSlider(_) => CursorIcon::EwResize,
            Action::DragGain | Action::ScrollBarLib | Action::ScrollBarSet => CursorIcon::NsResize,
            Action::SearchBox | Action::KeyLengthEdit(_) => CursorIcon::Text,
            _ => CursorIcon::Pointer,
        };
        self.hit_ex(rect, action, cursor, None)
    }

    fn hit_ex(&mut self, rect: R, action: Action, cursor: CursorIcon, tip: Option<&'static str>) -> bool {
        let hov = rect.has(self.mouse.0, self.mouse.1);
        self.hits.push(Hit { rect, action, cursor, tip });
        hov
    }

    fn is_pressed(&self, b: R) -> bool {
        self.pressed.as_ref().is_some_and(|(pr, _)| (pr.x - b.x).abs() < 1.0 && (pr.y - b.y).abs() < 1.0 && (pr.w - b.w).abs() < 1.0)
    }

    fn btn(&mut self, c: &mut Canvas, b: R, label: &str, icon: Option<&str>, active: bool, primary: bool, act: Action) {
        self.btn_tip(c, b, label, icon, active, primary, act, None);
    }

    fn btn_tip(&mut self, c: &mut Canvas, b: R, label: &str, icon: Option<&str>, active: bool, primary: bool, act: Action, tip: Option<&'static str>) {
        let hov = self.hit_ex(b, act, CursorIcon::Pointer, tip);
        let down = self.is_pressed(b) && hov;
        let h = self.mo.on(("btn", b.x as i32, b.y as i32, label), hov, 14.0);
        let db = if down { r(b.x, b.y + 1.0, b.w, b.h) } else { b };
        if primary {
            let bg = if down { C(0xd0d0d0, 1.0) } else { mix(WHITE, C(0xeaeaea, 1.0), h) };
            c.fill(db, 8.0, bg);
            if h > 0.05 && !down {
                c.ring(db.grow(0.5), 8.5, wa(0.28 * h), 1.0);
            }
            let tc = INK;
            if let Some(ic) = icon {
                c.icon(ic, r(db.x + 8.0, db.y, 18.0, db.h), 15.0, tc);
                c.text(label, r(db.x + 28.0, db.y, db.w - 34.0, db.h), 13.0, true, Al::L, tc);
            } else {
                c.text(label, db, 13.0, true, Al::C, tc);
            }
        } else {
            let bg = if down {
                C(0x2d2d2d, 1.0)
            } else if active {
                mix(C(0x282828, 1.0), C(0x323232, 1.0), h)
            } else {
                mix(C(0x161616, 1.0), C(0x242424, 1.0), h)
            };
            c.fill(db, 8.0, bg);
            let border = if down {
                wa(0.40)
            } else if active {
                wa(0.32 + 0.10 * h)
            } else {
                wa(0.11 + 0.18 * h)
            };
            c.ring(db.grow(-0.5), 7.5, border, 1.0);
            let tc = if active || h > 0.5 { WHITE } else { TEXT };
            if let Some(ic) = icon {
                if label.is_empty() {
                    c.icon(ic, db, 16.0, tc);
                } else {
                    c.icon(ic, r(db.x + 8.0, db.y, 18.0, db.h), 15.0, tc);
                    c.text(label, r(db.x + 28.0, db.y, db.w - 34.0, db.h), 12.5, active, Al::L, tc);
                }
            } else {
                c.text(label, db, 12.5, active, Al::C, tc);
            }
        }
    }

    fn slider(&mut self, c: &mut Canvas, bar: R, frac: f32, act: Action, tip: Option<&'static str>) {
        let hit_r = r(bar.x - 6.0, bar.y - 6.0, bar.w + 12.0, bar.h + 12.0);
        let dragging_this = self.dragging.as_ref() == Some(&act);
        let hov = self.hit_ex(hit_r, act, CursorIcon::EwResize, tip) || dragging_this;
        let h = self.mo.on(("sld", bar.x as i32, bar.y as i32), hov, 14.0);
        let cy = bar.y + bar.h * 0.5;
        let f = frac.clamp(0.0, 1.0);
        c.fill(r(bar.x, cy - 2.5, bar.w, 5.0), 2.5, mix(C(0x2a2a2a, 1.0), C(0x363636, 1.0), h));
        c.fill(r(bar.x, cy - 2.5, bar.w * f, 5.0), 2.5, WHITE);
        let tx = bar.x + bar.w * f;
        if h > 0.05 {
            c.circle(tx, cy, 10.0 + 2.0 * h, wa(0.16 * h));
        }
        c.circle(tx, cy, 6.0 + 1.5 * h, WHITE);
    }

    fn toggle(&mut self, c: &mut Canvas, b: R, on: bool, act: Action) {
        self.toggle_tip(c, b, on, act, None);
    }

    fn toggle_tip(&mut self, c: &mut Canvas, b: R, on: bool, act: Action, tip: Option<&'static str>) {
        // Key by Action discriminant (not screen coordinates) and initialize `first = target` so
        // toggles NEVER flicker to Off while scrolling or when navigating between pages.
        let key = std::mem::discriminant(&act);
        let hov = self.hit_ex(b.grow(3.0), act, CursorIcon::Pointer, tip);
        let h = self.mo.to(("togh", key), if hov { 1.0 } else { 0.0 }, if hov { 1.0 } else { 0.0 }, 14.0);
        let target = if on { 1.0 } else { 0.0 };
        let k = self.mo.to(("tog", key), target, target, 24.0);
        c.fill(b, b.h * 0.5, mix(mix(C(0x222222, 1.0), C(0x2d2d2d, 1.0), h), WHITE, k));
        c.ring(b.grow(-0.5), b.h * 0.5, wa(0.16 + 0.16 * h), 1.0);
        let rad = b.h * 0.5 - 3.0;
        let cx = b.x + 3.0 + rad + k * (b.w - b.h);
        c.circle(cx, b.y + b.h * 0.5, rad, mix(SUB, INK, k));
    }

    fn draw(&mut self, c: &mut Canvas) {
        // Smooth frame-rate-independent inertial scroll easing
        let sdt = self.scroll_tick.elapsed().as_secs_f32().min(0.05);
        self.scroll_tick = Instant::now();
        let sk = 1.0 - (-20.0 * sdt).exp();
        let mut scrolling = false;
        if (self.lib_scroll_target - self.lib_scroll).abs() > 0.25 {
            self.lib_scroll += (self.lib_scroll_target - self.lib_scroll) * sk;
            scrolling = true;
        } else {
            self.lib_scroll = self.lib_scroll_target;
        }
        if (self.set_scroll_target - self.set_scroll).abs() > 0.25 {
            self.set_scroll += (self.set_scroll_target - self.set_scroll) * sk;
            scrolling = true;
        } else {
            self.set_scroll = self.set_scroll_target;
        }

        self.mo.frame();
        if scrolling {
            self.mo.busy = true;
        }
        self.hits.clear();
        c.clear(FRAME);

        if !self.fullscreen {
            self.draw_titlebar(c);
        }

        let main = if self.fullscreen {
            r(0.0, 0.0, self.w, self.h)
        } else {
            r(GAP, TOP, self.w - 2.0 * GAP, self.h - TOP - GAP)
        };
        c.fill(main, if self.fullscreen { 0.0 } else { 12.0 }, PANEL);
        if !self.fullscreen {
            c.edge(main, 12.0, wa(0.10), wa(0.04));
        }

        match self.page {
            Page::Library => self.draw_library(c, main),
            Page::Viewer => self.draw_viewer(c, main),
            Page::Editor => self.draw_editor(c, main),
            Page::Settings => self.draw_settings(c, main),
            Page::Values => self.draw_values(c, main),
        }

        // Dust delete / undo animation overlay
        if let Some((ref mut dust, back)) = self.dust {
            let dt = self.mo.step().max(0.008);
            if back {
                if !dust.back(dt) {
                    self.dust = None;
                } else {
                    dust.draw(c);
                    self.mo.busy = true;
                }
            } else {
                dust.t += dt;
                dust.draw(c);
                if dust.ends() {
                    dust.rest();
                } else {
                    self.mo.busy = true;
                }
            }
        }

        // Export progress bar
        if let Some(ref label) = self.exporting {
            let bw = 260.0;
            let bx = r(self.w - bw - 22.0, self.h - 54.0, bw, 36.0);
            c.shadow(bx, 10.0, 12.0, 0.5);
            c.fill(bx, 10.0, C(0x1a1a1a, 0.98));
            c.ring(bx.grow(-0.5), 9.5, wa(0.18), 1.0);
            c.text(label, bx.grow(-10.0), 12.5, true, Al::C, WHITE);
        }

        // Banner toast inside window
        if let Some((ref msg, t, bad)) = self.banner.clone() {
            if t.elapsed() < Duration::from_secs(4) {
                let tw = (c.measure(msg, 12.5, false) + 32.0).clamp(160.0, 460.0);
                let bx = r((self.w - tw) * 0.5, self.h - 52.0, tw, 34.0);
                c.shadow(bx, 10.0, 12.0, 0.55);
                c.fill(bx, 10.0, if bad { C(0x321413, 0.98) } else { C(0x1b1b1b, 0.98) });
                c.ring(bx.grow(-0.5), 9.5, if bad { C(RED.0, 0.6) } else { wa(0.20) }, 1.0);
                c.text(msg, bx, 12.5, false, Al::C, if bad { RED } else { TEXT });
            } else {
                self.banner = None;
            }
        }

        // Open audio device dropdown menu (rendered unclipped above all page content)
        if self.page == Page::Settings {
            if let Some((which, anchor)) = self.audio_dropdown.clone() {
                self.draw_audio_dropdown(c, which, anchor);
            }
        } else {
            self.audio_dropdown = None;
        }

        // Delete confirmation dialog
        if let Some(ref paths) = self.confirm_delete.clone() {
            c.fill(r(0.0, 0.0, self.w, self.h), 0.0, C(0x000000, 0.55));
            let dlg = r((self.w - 360.0) * 0.5, (self.h - 160.0) * 0.5, 360.0, 160.0);
            c.shadow(dlg, 14.0, 20.0, 0.7);
            c.fill(dlg, 14.0, C(0x161616, 1.0));
            c.ring(dlg.grow(-0.5), 13.5, wa(0.18), 1.0);
            let title = if paths.len() == 1 {
                "Move clip to Trash?".into()
            } else {
                format!("Move {} clips to Trash?", paths.len())
            };
            c.text(&title, r(dlg.x + 20.0, dlg.y + 22.0, dlg.w - 40.0, 24.0), 15.0, true, Al::L, TEXT);
            c.text("Press Ctrl+Z afterwards to restore.", r(dlg.x + 20.0, dlg.y + 52.0, dlg.w - 40.0, 20.0), 12.5, false, Al::L, SUB);
            self.btn(c, r(dlg.right() - 210.0, dlg.bottom() - 52.0, 90.0, 34.0), "Cancel", None, false, false, Action::CancelDelete);
            self.btn(c, r(dlg.right() - 110.0, dlg.bottom() - 52.0, 90.0, 34.0), "Delete", Some(icons::TRASH), false, true, Action::ConfirmDelete);
        }

        // Update active hover cursor + render floating tooltip for hovered controls
        let (mx, my) = self.mouse;
        if let Some(hit) = self.hits.iter().rev().find(|h| h.rect.has(mx, my)) {
            self.cursor = hit.cursor;
            if self.dragging.is_none() && self.confirm_delete.is_none() {
                if let Some(tip) = hit.tip {
                    let tw = (c.measure(tip, 11.5, false) + 18.0).min(320.0);
                    let th = 24.0;
                    let tx = (hit.rect.x + (hit.rect.w - tw) * 0.5).clamp(10.0, (self.w - tw - 10.0).max(10.0));
                    let ty = if hit.rect.bottom() + th + 10.0 < self.h {
                        hit.rect.bottom() + 6.0
                    } else {
                        (hit.rect.y - th - 6.0).max(6.0)
                    };
                    let tr = r(tx, ty, tw, th);
                    c.shadow(tr, 6.0, 8.0, 0.55);
                    c.fill(tr, 6.0, C(0x1f1f1f, 0.98));
                    c.ring(tr.grow(-0.5), 5.5, wa(0.22), 1.0);
                    c.text(tip, tr, 11.5, false, Al::C, TEXT);
                }
            }
        } else {
            self.cursor = CursorIcon::Default;
        }
    }

    fn draw_titlebar(&mut self, c: &mut Canvas) {
        // Quantize clapperboard logo + brand title
        if let Some(ref logo) = self.logo {
            c.image(logo, r(14.0, 9.0, 26.0, 26.0), 4.0);
        } else {
            c.circle(26.0, 22.0, 6.5, if self.daemon_state == 2 { WHITE } else { DIM });
        }
        c.text("Quantize", r(46.0, 10.0, 102.0, 26.0), 15.5, true, Al::L, TEXT);

        // Navigation tabs (Library, Editor, Settings)
        let nav_x = 148.0;
        self.btn_tip(c, r(nav_x, 8.0, 94.0, 30.0), "Library", Some(icons::MOVIE), matches!(self.page, Page::Library | Page::Viewer), false, Action::Page(Page::Library), Some("Clip library (Ctrl+1)"));
        if self.player.is_some() {
            self.btn_tip(c, r(nav_x + 102.0, 8.0, 86.0, 30.0), "Editor", Some(icons::SCISSORS), self.page == Page::Editor, false, Action::Page(Page::Editor), Some("Clip editor (Ctrl+2)"));
        }
        let set_x = if self.player.is_some() { nav_x + 196.0 } else { nav_x + 102.0 };
        self.btn_tip(c, r(set_x, 8.0, 98.0, 30.0), "Settings", Some(icons::SETTINGS), matches!(self.page, Page::Settings | Page::Values), false, Action::Page(Page::Settings), Some("Settings & UI scale (Ctrl+3)"));

        // Animated morphing status Pill on the right (clickable to start daemon when off)
        let filming = self.film_ms > 0;
        let on = self.daemon_state == 2;
        let paused = self.daemon_state == PAUSED;
        let off = self.daemon_state == 0;
        let pill_txt = if filming {
            format!("REC {}", clock((self.film_ms / 1000) as f64))
        } else if on {
            format!("Replay · {}s", self.filled_ms / 1000)
        } else if paused {
            "Paused".into()
        } else if self.daemon_state == 3 {
            "No picture".into()
        } else {
            "Replay off · Start".into()
        };
        let pw_target = (c.measure(&pill_txt, 12.5, true) + 42.0).max(108.0);
        let pw = self.mo.px("pill_w", pw_target, 22.0);
        let px = self.w - pw - 224.0;
        let pill = r(px, 8.0, pw, 30.0);
        let pill_hov = if off {
            self.hit_ex(pill, Action::StartDaemon, CursorIcon::Pointer, Some("Click to start background replay daemon"))
        } else {
            self.hit_ex(pill, Action::Page(Page::Values), CursorIcon::Pointer, Some("View live encoder & capture telemetry"))
        };
        let pill_bg = if filming {
            C(0x3a1413, 1.0)
        } else if pill_hov {
            C(0x222222, 1.0)
        } else {
            C(0x161616, 1.0)
        };
        c.fill(pill, 15.0, pill_bg);
        c.ring(pill.grow(-0.5), 14.5, if filming { C(RED.0, 0.55) } else if pill_hov { wa(0.28) } else { wa(0.14) }, 1.0);
        c.circle(pill.x + 14.0, pill.y + 15.0, 4.0, if filming { RED } else if on { C(0x40d87a, 1.0) } else if paused { C(0xf5b942, 1.0) } else { DIM });
        c.text(&pill_txt, r(pill.x + 24.0, pill.y, pill.w - 30.0, pill.h), 12.5, true, Al::L, if filming { RED } else { TEXT });

        // Quick action buttons: Save Clip, Record, Pause
        let rx = self.w - 214.0;
        self.btn_tip(c, r(rx, 8.0, 98.0, 30.0), "Save clip", Some(icons::MOVIE), false, on, Action::SaveClip, Some("Save instant replay clip"));
        self.btn_tip(c, r(rx + 104.0, 8.0, 46.0, 30.0), "", Some(if filming { icons::PLAYER_STOP } else { icons::PLAYER_RECORD }), filming, false, Action::ToggleRecord, Some(if filming { "Stop continuous recording" } else { "Start continuous recording" }));
        self.btn_tip(c, r(rx + 156.0, 8.0, 46.0, 30.0), "", Some(if paused { icons::PLAYER_PLAY } else { icons::PLAYER_PAUSE }), paused, false, Action::TogglePause, Some(if paused { "Resume replay buffer" } else { "Pause replay buffer" }));
    }

    fn draw_library(&mut self, c: &mut Canvas, area: R) {
        let pad = 18.0;
        let top_y = area.y + pad;

        // Search box
        let sb = r(area.x + pad, top_y, 260.0, 32.0);
        let _hov = self.hit(sb, Action::SearchBox);
        c.sunk(sb, 8.0);
        if self.search_focus {
            c.ring(sb.grow(-0.5), 7.5, wa(0.35), 1.0);
        }
        c.icon(icons::SEARCH, r(sb.x + 8.0, sb.y, 18.0, sb.h), 15.0, SUB);
        let stxt = if self.search.is_empty() { "Search clips (Ctrl+F)" } else { &self.search };
        c.text(stxt, r(sb.x + 30.0, sb.y, sb.w - 38.0, sb.h), 12.5, false, Al::L, if self.search.is_empty() { DIM } else { TEXT });

        // Favorites toggle + Sort dropdown + Multi-select controls
        self.btn(c, r(sb.right() + 10.0, top_y, 100.0, 32.0), "Favorites", Some(icons::STAR), self.fav_only, false, Action::ToggleFavFilter);
        let sort_name = SORTS.get(self.settings.sort as usize).map_or("Newest", |s| s.1);
        self.btn(c, r(sb.right() + 118.0, top_y, 114.0, 32.0), sort_name, Some(icons::CHEVRON_DOWN), false, false, Action::CycleSort);

        if !self.selected.is_empty() {
            let sel_paths: Vec<PathBuf> = self.selected.iter().cloned().collect();
            let sx = area.right() - pad - 270.0;
            self.btn(c, r(sx, top_y, 82.0, 32.0), "All", None, false, false, Action::SelectAll);
            self.btn(c, r(sx + 88.0, top_y, 82.0, 32.0), "None", None, false, false, Action::SelectNone);
            self.btn(c, r(sx + 176.0, top_y, 94.0, 32.0), &format!("Delete ({})", sel_paths.len()), Some(icons::TRASH), false, true, Action::DeleteClips(sel_paths));
        } else if self.undo.is_some() {
            self.btn(c, r(area.right() - pad - 110.0, top_y, 110.0, 32.0), "Undo (Ctrl+Z)", Some(icons::ARROW_BACK_UP), false, false, Action::UndoDelete);
        }

        // Game filter pills (cached on rescan)
        let mut gx = area.x + pad;
        let gy = top_y + 42.0;
        self.btn(c, r(gx, gy, 54.0, 26.0), "All", None, self.game_filter.is_none(), false, Action::GameFilter(None));
        gx += 62.0;
        let games_list: Vec<String> = self.games_seen.iter().take(8).cloned().collect();
        for g in &games_list {
            let gw = (c.measure(g, 12.0, false) + 22.0).clamp(58.0, 170.0);
            if gx + gw > area.right() - pad { break; }
            let act = self.game_filter.as_deref() == Some(g.as_str());
            self.btn(c, r(gx, gy, gw, 26.0), g, None, act, false, Action::GameFilter(Some(g.clone())));
            gx += gw + 8.0;
        }

        // Clip grid (O(visible) virtualized row range, zero per-frame Clip cloning)
        let grid_top = gy + 38.0;
        let grid = r(area.x + pad, grid_top, area.w - 2.0 * pad, area.bottom() - grid_top - pad);
        let vis = self.visible_indices();
        if vis.is_empty() {
            c.text("No clips yet — press your hotkey to save an instant replay", grid, 14.0, false, Al::C, SUB);
            return;
        }

        c.set_clip(Some(grid));
        let cols = ((grid.w / 280.0).floor() as usize).max(2);
        let gap = 14.0;
        let cw = (grid.w - gap * (cols as f32 - 1.0)) / cols as f32;
        let th = cw * 9.0 / 16.0;
        let ch = th + 54.0;
        let row_h = ch + gap;
        let rows = (vis.len() + cols - 1) / cols;
        let max_scroll = (rows as f32 * row_h - grid.h).max(0.0);
        self.lib_max_scroll = max_scroll;
        self.lib_scroll_target = self.lib_scroll_target.clamp(0.0, max_scroll);
        self.lib_scroll = self.lib_scroll.clamp(0.0, max_scroll);

        let first_row = ((self.lib_scroll - 40.0).max(0.0) / row_h).floor() as usize;
        let last_row = (((self.lib_scroll + grid.h + 40.0) / row_h).ceil() as usize).min(rows);
        let first_idx = (first_row * cols).min(vis.len());
        let last_idx = (last_row * cols).min(vis.len());

        let mut want_thumbs: Vec<PathBuf> = Vec::new();
        for idx in first_idx..last_idx {
            let clip_i = vis[idx];
            let clip_path = self.clips[clip_i].path.clone();
            let clip_len = self.clips[clip_i].len;
            let clip_bytes = self.clips[clip_i].bytes;
            let clip_game = self.clips[clip_i].game.clone();
            let clip_name = self.clips[clip_i].name();

            let col = idx % cols;
            let row = idx / cols;
            let cx = grid.x + col as f32 * (cw + gap);
            let cy = grid.y + row as f32 * row_h - self.lib_scroll;
            if !self.thumbs.contains_key(&clip_path) && !self.thumb_req.contains(&clip_path) {
                want_thumbs.push(clip_path.clone());
            }

            let card = r(cx, cy, cw, ch);
            let is_sel = self.selected.contains(&clip_path);
            let hov = self.hit(card, Action::ViewClip(clip_path.clone()));
            let h = self.mo.on(("card", idx), hov, 25.0);
            c.fill(card, 10.0, mix(C(0x161616, 1.0), C(0x1d1d1d, 1.0), h));
            c.ring(card.grow(-0.5), 9.5, if is_sel { WHITE } else { wa(0.08 + 0.14 * h) }, if is_sel { 1.5 } else { 1.0 });

            let tr = r(cx + 4.0, cy + 4.0, cw - 8.0, th - 4.0);
            if let Some(img) = self.thumbs.get(&clip_path) {
                c.image(img, tr, 7.0);
            } else {
                c.fill(tr, 7.0, WELL);
                c.icon(icons::MOVIE, tr, 26.0, DIM);
            }

            // Duration pill in bottom-right of thumbnail
            if let Some(len) = clip_len {
                let dtxt = clock(len);
                let dw = c.measure(&dtxt, 11.0, true) + 12.0;
                let dr = r(tr.right() - dw - 6.0, tr.bottom() - 22.0, dw, 18.0);
                c.fill(dr, 5.0, C(0x000000, 0.72));
                c.text(&dtxt, dr, 11.0, true, Al::C, WHITE);
            }

            // Quick hover buttons on card (Favorite, Edit, Discord, Trash)
            let is_fav = self.favorites.contains(&clip_path);
            if hov || is_fav {
                let fb = r(tr.right() - 28.0, tr.y + 6.0, 22.0, 22.0);
                let _ = self.hit(fb, Action::ToggleFav(clip_path.clone()));
                c.fill(fb, 6.0, C(0x000000, 0.65));
                if is_fav {
                    c.icon_filled(icons::STAR, fb, 13.0, WHITE);
                } else {
                    c.icon(icons::STAR, fb, 13.0, SUB);
                }
            }
            if hov {
                let eb = r(tr.x + 6.0, tr.y + 6.0, 24.0, 22.0);
                let _ = self.hit(eb, Action::EditClip(clip_path.clone()));
                c.fill(eb, 6.0, C(0x000000, 0.65));
                c.icon(icons::SCISSORS, eb, 13.0, WHITE);

                let db = r(tr.x + 34.0, tr.y + 6.0, 24.0, 22.0);
                let _ = self.hit(db, Action::ShareDiscord(clip_path.clone()));
                c.fill(db, 6.0, C(0x000000, 0.65));
                c.icon(icons::BRAND_DISCORD, db, 13.0, WHITE);

                let tb = r(tr.x + 62.0, tr.y + 6.0, 24.0, 22.0);
                let _ = self.hit(tb, Action::DeleteClips(vec![clip_path.clone()]));
                c.fill(tb, 6.0, C(0x000000, 0.65));
                c.icon(icons::TRASH, tb, 13.0, RED);

                let rb = r(tr.x + 90.0, tr.y + 6.0, 24.0, 22.0);
                let _ = self.hit(rb, Action::RenameClip(clip_path.clone()));
                c.fill(rb, 6.0, C(0x000000, 0.65));
                c.icon(icons::PENCIL, rb, 13.0, SUB);
            }

            let title = if let Some((ref rp, ref rtxt)) = self.renaming {
                if rp == &clip_path { format!("{rtxt}|") } else { clip_name }
            } else {
                clip_name
            };
            c.text(&title, r(cx + 10.0, cy + th + 6.0, cw - 20.0, 20.0), 13.0, true, Al::L, TEXT);
            let sub = format!("{} · {}", clip_game.as_deref().unwrap_or(games::DESKTOP), size_name(clip_bytes));
            c.text(&sub, r(cx + 10.0, cy + th + 26.0, cw - 20.0, 18.0), 11.5, false, Al::L, SUB);
        }
        for p in want_thumbs {
            self.request_thumb(&p);
        }
        c.set_clip(None);

        // Slim interactive scrollbar on the right edge of Library
        if max_scroll > 1.0 {
            let track = r(area.right() - 10.0, grid.y + 4.0, 6.0, grid.h - 8.0);
            let view_frac = (grid.h / (grid.h + max_scroll)).clamp(0.12, 1.0);
            let thumb_h = (track.h * view_frac).max(32.0);
            let thumb_y = track.y + (self.lib_scroll / max_scroll) * (track.h - thumb_h);
            let hov = self.hit_ex(r(track.x - 6.0, track.y, 16.0, track.h), Action::ScrollBarLib, CursorIcon::NsResize, None)
                || self.dragging == Some(Action::ScrollBarLib);
            c.fill(r(track.x, thumb_y, if hov { 6.0 } else { 4.0 }, thumb_h), 3.0, if hov { wa(0.45) } else { wa(0.20) });
        }
    }

    fn draw_viewer(&mut self, c: &mut Canvas, area: R) {
        let Some(pl) = self.player.as_ref() else {
            self.page = Page::Library;
            return;
        };
        let (path, dur, pos, playing, muted, vol, parts_present, part_gains, part_names, frame) = (
            pl.path.clone(), pl.duration, pl.pos, pl.playing, pl.muted, pl.volume,
            pl.parts_present, pl.part_gains, pl.part_names.clone(), pl.frame.clone(),
        );
        let pad = if self.fullscreen { 0.0 } else { 16.0 };
        let vid_h = area.h - if self.fullscreen { 64.0 } else { 104.0 };
        let vid = r(area.x + pad, area.y + pad, area.w - 2.0 * pad, vid_h.max(120.0));

        c.fill(vid, if self.fullscreen { 0.0 } else { 10.0 }, C(0x050505, 1.0));
        if let Some(ref img) = frame {
            // Fit aspect ratio cleanly inside `vid`
            let ar = img.w as f32 / img.h.max(1) as f32;
            let (mut dw, mut dh) = (vid.w, vid.w / ar);
            if dh > vid.h { dh = vid.h; dw = dh * ar; }
            let dst = r(vid.x + (vid.w - dw) * 0.5, vid.y + (vid.h - dh) * 0.5, dw, dh);
            c.image(img, dst, if self.fullscreen { 0.0 } else { 8.0 });
        }
        let _ = self.hit(vid, Action::PlayPause);

        // Seek bar
        let bar_y = vid.bottom() + 12.0;
        let bar = r(area.x + 20.0, bar_y, area.w - 40.0, 14.0);
        self.drag_bar = bar;
        let _ = self.hit(bar, Action::SeekBar);
        c.fill(r(bar.x, bar.y + 5.0, bar.w, 4.0), 2.0, C(0x2a2a2a, 1.0));
        let frac = (pos / dur.max(0.01)) as f32;
        c.fill(r(bar.x, bar.y + 5.0, bar.w * frac.clamp(0.0, 1.0), 4.0), 2.0, WHITE);
        c.circle(bar.x + bar.w * frac.clamp(0.0, 1.0), bar.y + 7.0, 6.0, WHITE);

        // Controls row
        let cy = bar_y + 22.0;
        let mut x = area.x + 20.0;
        self.btn_tip(c, r(x, cy, 36.0, 34.0), "", Some(icons::ARROW_LEFT), false, false, Action::Page(Page::Library), Some("Back to Library (Esc)"));
        x += 44.0;
        self.btn_tip(c, r(x, cy, 38.0, 34.0), "", Some(if playing { icons::PLAYER_PAUSE_FILLED } else { icons::PLAYER_PLAY_FILLED }), false, true, Action::PlayPause, Some("Play / Pause (Space)"));
        x += 46.0;
        self.btn_tip(c, r(x, cy, 34.0, 34.0), "", Some(icons::PLAYER_SKIP_BACK_FILLED), false, false, Action::PrevClip, Some("Previous clip (Up)"));
        x += 40.0;
        self.btn_tip(c, r(x, cy, 34.0, 34.0), "", Some(icons::PLAYER_SKIP_FORWARD_FILLED), false, false, Action::NextClip, Some("Next clip (Down)"));
        x += 44.0;
        self.btn_tip(c, r(x, cy, 34.0, 34.0), "", Some(if muted || vol < 0.01 { icons::VOLUME_OFF } else { icons::VOLUME }), muted, false, Action::ToggleMute, Some("Mute / Unmute"));
        x += 42.0;
        c.text(&format!("{} / {}", clock(pos), clock(dur)), r(x, cy, 120.0, 34.0), 12.5, false, Al::L, SUB);

        // Right-side actions: Favorite, Copy, Discord, Reveal, Edit (E), Delete, Fullscreen (F)
        let mut rx = area.right() - 20.0;
        rx -= 36.0;
        self.btn_tip(c, r(rx, cy, 36.0, 34.0), "", Some(if self.fullscreen { icons::MINIMIZE } else { icons::MAXIMIZE }), self.fullscreen, false, Action::ToggleFullscreen, Some("Toggle fullscreen (F)"));
        rx -= 92.0;
        self.btn_tip(c, r(rx, cy, 86.0, 34.0), "Edit (E)", Some(icons::SCISSORS), false, true, Action::EditClip(path.clone()), Some("Trim & mix audio in Editor"));
        if parts_present.iter().filter(|&&b| b).count() >= 2 {
            rx -= 96.0;
            self.btn_tip(c, r(rx, cy, 90.0, 34.0), "Tracks", Some(icons::ADJUSTMENTS_HORIZONTAL), self.mixer_open, false, Action::ToggleMixer, Some("Adjust Game, Voice & Mic track volumes"));
        }
        rx -= 136.0;
        self.btn_tip(c, r(rx, cy, 130.0, 34.0), "Copy for Discord", Some(icons::BRAND_DISCORD), false, false, Action::ShareDiscord(path.clone()), Some("Compress & copy clip for Discord"));
        rx -= 42.0;
        self.btn_tip(c, r(rx, cy, 36.0, 34.0), "", Some(icons::COPY), false, false, Action::CopyClip(path.clone()), Some("Copy clip file to clipboard"));
        rx -= 42.0;
        self.btn_tip(c, r(rx, cy, 36.0, 34.0), "", Some(icons::FOLDER), false, false, Action::RevealClip(path.clone()), Some("Show clip in file manager"));
        rx -= 42.0;
        let is_fav = self.favorites.contains(&path);
        self.btn_tip(c, r(rx, cy, 36.0, 34.0), "", Some(icons::STAR), is_fav, false, Action::ToggleFav(path.clone()), Some("Toggle favorite"));
        rx -= 42.0;
        self.btn_tip(c, r(rx, cy, 36.0, 34.0), "", Some(icons::TRASH), false, false, Action::DeleteClips(vec![path]), Some("Move clip to Trash (Del)"));

        if self.mixer_open {
            self.draw_mixer_popup(c, area.right() - 20.0, cy - 8.0, parts_present, part_gains, &part_names);
        }
    }

    fn track_icon_for(name: &str) -> &'static str {
        let low = name.to_lowercase();
        if low.contains("mic") || low.contains("source") || low.contains("input") {
            icons::MICROPHONE
        } else if low.contains("voice") || low.contains("voip") || low.contains("discord") || low.contains("chat") {
            icons::HEADSET
        } else if low.contains("game") {
            icons::DEVICE_GAMEPAD_2
        } else {
            icons::VOLUME
        }
    }

    fn draw_mixer_popup(
        &mut self,
        c: &mut Canvas,
        anchor_right: f32,
        anchor_bottom: f32,
        parts_present: [bool; crate::audio::MAX_PARTS],
        part_gains: [f32; crate::audio::MAX_PARTS],
        part_names: &[String; crate::audio::MAX_PARTS],
    ) {
        let has_multi = parts_present.iter().filter(|&&b| b).count() >= 2;
        let has_custom = parts_present[3..].iter().any(|&b| b)
            || (0..3).any(|i| parts_present[i] && part_names[i] != crate::audio::PARTS[i]);
        let row_indices: Vec<usize> = if has_custom {
            (0..crate::audio::MAX_PARTS).filter(|&i| parts_present[i]).collect()
        } else {
            vec![0, 1, 2]
        };

        let pw = 388.0;
        let ph = 82.0 + row_indices.len() as f32 * 40.0;
        let pop = r((anchor_right - pw).max(16.0), (anchor_bottom - ph).max(16.0), pw, ph);
        c.shadow(pop, 12.0, 18.0, 0.70);
        c.fill(pop, 12.0, C(0x181818, 0.98));
        c.ring(pop.grow(-0.5), 11.5, wa(0.22), 1.0);
        c.text("Audio Track Mixer", r(pop.x + 14.0, pop.y + 10.0, 200.0, 24.0), 13.5, true, Al::L, TEXT);
        let modified = part_gains.iter().any(|&g| (g - 1.0).abs() > 0.02);
        if modified {
            self.btn_tip(c, r(pop.right() - 74.0, pop.y + 8.0, 60.0, 24.0), "Reset", None, false, false, Action::ResetPartGains, Some("Reset all tracks to 100%"));
        }

        for (row_i, &i) in row_indices.iter().enumerate() {
            let ry = pop.y + 42.0 + row_i as f32 * 40.0;
            let present = parts_present[i];
            let g = part_gains[i];
            let name = part_names[i].as_str();
            let ic = Self::track_icon_for(name);
            let mb = r(pop.x + 14.0, ry, 28.0, 28.0);
            let muted_ic = if g <= 0.01 { icons::VOLUME_OFF } else { ic };
            self.btn_tip(c, mb, "", Some(muted_ic), g > 0.01 && present, false, Action::PartMute(i), Some(if g > 0.01 { "Mute track" } else { "Unmute track" }));
            c.text(name, r(pop.x + 48.0, ry, 108.0, 28.0), 12.0, false, Al::L, if present { TEXT } else { DIM });
            if present {
                let sbar = r(pop.x + 160.0, ry + 7.0, 162.0, 14.0);
                self.slider(c, sbar, (g / 2.0).clamp(0.0, 1.0), Action::PartGainSlider(i), Some("Drag to adjust track volume (0% – 200%)"));
                let pct = format!("{}%", (g * 100.0).round() as u32);
                c.text(&pct, r(pop.x + 328.0, ry, 46.0, 28.0), 12.0, false, Al::R, if (g - 1.0).abs() > 0.02 { WHITE } else { SUB });
            } else {
                c.text("Not recorded in clip", r(pop.x + 160.0, ry, 212.0, 28.0), 11.5, false, Al::L, DIM);
            }
        }

        let foot = if has_multi {
            "Preview updates live. Save or Copy for Discord to export this mix."
        } else {
            "Configure separate audio tracks in Settings to mix tracks independently."
        };
        c.text(foot, r(pop.x + 14.0, pop.bottom() - 28.0, pop.w - 28.0, 20.0), 11.0, false, Al::L, SUB);
    }

    fn dropdown_btn(&mut self, c: &mut Canvas, b: R, label: &str, icon: &'static str, open: bool, dimmed: bool, act: Action, tip: Option<&'static str>) {
        let hov = self.hit_ex(b, act, CursorIcon::Pointer, tip);
        let bg = if open {
            C(0x282828, 1.0)
        } else if hov {
            C(0x222222, 1.0)
        } else {
            C(0x1b1b1b, 1.0)
        };
        c.fill(b, 8.0, bg);
        c.ring(b.grow(-0.5), 7.5, if open { wa(0.36) } else if hov { wa(0.24) } else { wa(0.12) }, 1.0);
        c.icon(icon, r(b.x + 8.0, b.y, 18.0, b.h), 15.0, if dimmed { DIM } else { SUB });
        c.text(label, r(b.x + 30.0, b.y, (b.w - 56.0).max(20.0), b.h), 12.5, false, Al::L, if dimmed { DIM } else { TEXT });
        c.icon(icons::CHEVRON_DOWN, r(b.right() - 24.0, b.y, 18.0, b.h), 14.0, if open { WHITE } else { SUB });
    }

    fn track_spec_display(&self, spec: &str) -> (String, &'static str) {
        if spec.is_empty() {
            ("Same as system (All Desktop)".into(), icons::VOLUME)
        } else if spec == "auto:voice" {
            ("Voice Chat (Auto)".into(), icons::HEADSET)
        } else if let Some(dev) = spec.strip_prefix("mic:") {
            if dev.is_empty() {
                ("Default Microphone".into(), icons::MICROPHONE)
            } else {
                let lbl = self.mic_devs.iter().find(|d| d.0 == dev).map_or_else(|| dev.to_string(), |d| d.1.clone());
                (lbl, icons::MICROPHONE)
            }
        } else {
            let dev = spec.strip_prefix("sink:").unwrap_or(spec);
            let lbl = self.out_devs.iter().find(|d| d.0 == dev).map_or_else(|| dev.to_string(), |d| d.1.clone());
            let ic = Self::track_icon_for(&lbl);
            (lbl, ic)
        }
    }

    fn draw_audio_dropdown(&mut self, c: &mut Canvas, which: AudioDropdown, anchor: R) {
        // Transparent full-window backdrop so clicking anywhere outside closes the menu
        let _ = self.hit_ex(r(0.0, 0.0, self.w, self.h), Action::CloseAudioDropdown, CursorIcon::Default, None);

        enum Item {
            Header(&'static str),
            Option(String, String, &'static str),
        }
        let mut items: Vec<Item> = Vec::new();
        let current_val: String = match &which {
            AudioDropdown::SoundDev => {
                items.push(Item::Option(String::new(), "Same as system".into(), icons::VOLUME));
                for (id, desc) in &self.out_devs {
                    items.push(Item::Option(id.clone(), desc.clone(), Self::track_icon_for(desc)));
                }
                self.settings.sound_device.clone()
            }
            AudioDropdown::MicDev => {
                items.push(Item::Option(String::new(), "Same as system".into(), icons::MICROPHONE));
                for (id, desc) in &self.mic_devs {
                    items.push(Item::Option(id.clone(), desc.clone(), icons::MICROPHONE));
                }
                self.settings.mic_device.clone()
            }
            AudioDropdown::Track(idx) => {
                items.push(Item::Header("OUTPUTS & AUTO"));
                items.push(Item::Option(String::new(), "Same as system (All Desktop)".into(), icons::VOLUME));
                items.push(Item::Option("auto:voice".into(), "Voice Chat (Auto)".into(), icons::HEADSET));
                for (id, desc) in &self.out_devs {
                    items.push(Item::Option(format!("sink:{id}"), desc.clone(), Self::track_icon_for(desc)));
                }
                items.push(Item::Header("MICROPHONES"));
                items.push(Item::Option("mic:".into(), "Default Microphone".into(), icons::MICROPHONE));
                for (id, desc) in &self.mic_devs {
                    items.push(Item::Option(format!("mic:{id}"), desc.clone(), icons::MICROPHONE));
                }
                self.settings.track_devices.get(*idx).cloned().unwrap_or_default()
            }
        };

        let row_h = 30.0f32;
        let hdr_h = 22.0f32;
        let content_h: f32 = items.iter().map(|it| match it { Item::Header(_) => hdr_h, Item::Option(..) => row_h }).sum();
        let mw = anchor.w.max(320.0).min(self.w - 32.0);
        let mh = (content_h + 12.0).min(self.h - 40.0);
        let mx = anchor.x.clamp(16.0, (self.w - mw - 16.0).max(16.0));
        let my = if anchor.bottom() + 4.0 + mh <= self.h - 12.0 {
            anchor.bottom() + 4.0
        } else {
            (anchor.y - 4.0 - mh).max(12.0)
        };
        let menu = r(mx, my, mw, mh);

        c.shadow(menu, 10.0, 18.0, 0.72);
        c.fill(menu, 10.0, C(0x191919, 0.99));
        c.ring(menu.grow(-0.5), 9.5, wa(0.24), 1.0);

        let mut iy = menu.y + 6.0;
        for item in items {
            match item {
                Item::Header(title) => {
                    if iy + hdr_h > menu.bottom() - 4.0 { break; }
                    c.text(title, r(menu.x + 12.0, iy + 2.0, menu.w - 24.0, hdr_h - 2.0), 10.5, true, Al::L, DIM);
                    iy += hdr_h;
                }
                Item::Option(val, label, ic) => {
                    if iy + row_h > menu.bottom() - 4.0 { break; }
                    let row = r(menu.x + 6.0, iy, menu.w - 12.0, row_h);
                    let selected = val == current_val;
                    let hov = self.hit_ex(row, Action::SelectAudioDropdown(which.clone(), val), CursorIcon::Pointer, None);
                    if selected || hov {
                        c.fill(row, 6.0, if selected { C(0x2b2b2b, 1.0) } else { C(0x232323, 1.0) });
                    }
                    c.icon(ic, r(row.x + 6.0, row.y, 18.0, row.h), 14.0, if selected { WHITE } else { SUB });
                    c.text(&label, r(row.x + 28.0, row.y, row.w - 52.0, row.h), 12.5, selected, Al::L, if selected { WHITE } else { TEXT });
                    if selected {
                        c.icon(icons::CHECK, r(row.right() - 22.0, row.y, 16.0, row.h), 14.0, C(0x40d87a, 1.0));
                    }
                    iy += row_h;
                }
            }
        }
    }

    fn draw_editor(&mut self, c: &mut Canvas, area: R) {
        let Some(pl) = self.player.as_ref() else {
            self.page = Page::Library;
            return;
        };
        let (path, dur, pos, playing, gain, parts_present, part_gains, part_names, frame) = (
            pl.path.clone(), pl.duration, pl.pos, pl.playing, pl.gain,
            pl.parts_present, pl.part_gains, pl.part_names.clone(), pl.frame.clone(),
        );

        let side_w = if self.settings.column { 240.0 } else { 0.0 };
        if self.settings.column {
            let side = r(area.x + 12.0, area.y + 12.0, side_w - 12.0, area.h - 24.0);
            c.fill(side, 10.0, WELL);
            c.text("Clips", r(side.x + 12.0, side.y + 10.0, side.w - 24.0, 22.0), 13.0, true, Al::L, SUB);
            let mut y = side.y + 38.0;
            for cl in self.clips.clone().into_iter().take(18) {
                if y + 32.0 > side.bottom() { break; }
                let row = r(side.x + 6.0, y, side.w - 12.0, 30.0);
                let active = cl.path == path;
                let hov = self.hit(row, Action::EditClip(cl.path.clone()));
                if active || hov {
                    c.fill(row, 6.0, if active { C(0x242424, 1.0) } else { C(HOVER, 1.0) });
                }
                c.text(&cl.name(), r(row.x + 8.0, row.y, row.w - 16.0, row.h), 12.0, active, Al::L, if active { WHITE } else { SUB });
                y += 34.0;
            }
        }

        let ex = area.x + side_w + 16.0;
        let ew = area.w - side_w - 32.0;
        let vid_h = (area.h - 210.0).max(180.0);
        let vid = r(ex, area.y + 14.0, ew, vid_h);

        c.fill(vid, 10.0, C(0x050505, 1.0));
        if let Some(ref img) = frame {
            let ar = img.w as f32 / img.h.max(1) as f32;
            let (mut dw, mut dh) = (vid.w, vid.w / ar);
            if dh > vid.h { dh = vid.h; dw = dh * ar; }
            let dst = r(vid.x + (vid.w - dw) * 0.5, vid.y + (vid.h - dh) * 0.5, dw, dh);
            c.image(img, dst, 8.0);
        }
        let _ = self.hit(vid, Action::PlayPause);

        // Editor toolbar row
        let ty = vid.bottom() + 12.0;
        let mut x = ex;
        self.btn_tip(c, r(x, ty, 34.0, 32.0), "", Some(if self.settings.column { icons::LAYOUT_SIDEBAR_LEFT_COLLAPSE } else { icons::LAYOUT_SIDEBAR_LEFT_EXPAND }), false, false, Action::ToggleSidebar, Some("Toggle clip sidebar"));
        x += 42.0;
        self.btn_tip(c, r(x, ty, 36.0, 32.0), "", Some(if playing { icons::PLAYER_PAUSE_FILLED } else { icons::PLAYER_PLAY_FILLED }), false, true, Action::PlayPause, Some("Play / Pause (Space)"));
        x += 44.0;
        c.text(
            &format!("{}  ({} – {}, {:.1}s)", clock(pos), clock(self.trim_a), clock(self.trim_b), (self.trim_b - self.trim_a).max(0.0)),
            r(x, ty, 240.0, 32.0), 12.5, false, Al::L, SUB,
        );

        // Right-side editor actions: Audio Mixer, Copy for Discord, Save New, Overwrite (Ctrl+S)
        let mut rx = ex + ew;
        rx -= 104.0;
        self.btn(c, r(rx, ty, 104.0, 32.0), "Save new", Some(icons::SCISSORS), false, true, Action::CutSaveNew);
        rx -= 102.0;
        self.btn(c, r(rx, ty, 96.0, 32.0), "Overwrite", None, false, false, Action::CutOverwrite);
        rx -= 136.0;
        self.btn(c, r(rx, ty, 130.0, 32.0), "Copy for Discord", Some(icons::BRAND_DISCORD), false, false, Action::ShareDiscord(path.clone()));
        rx -= 96.0;
        self.btn(c, r(rx, ty, 90.0, 32.0), "Tracks", Some(icons::ADJUSTMENTS_HORIZONTAL), self.mixer_open, false, Action::ToggleMixer);

        // 12-frame Timeline Strip + Audio Waveform + Master Gain Line + Draggable A/B Handles
        let tl = r(ex, ty + 44.0, ew, 88.0);
        self.drag_bar = tl;
        c.sunk(tl, 8.0);

        let fw = tl.w / STRIP as f32;
        for (i, thumb) in self.strip.iter().enumerate() {
            let cell = r(tl.x + i as f32 * fw, tl.y + 2.0, fw, 52.0);
            if let Some(img) = thumb {
                c.image(img, cell, 0.0);
            }
        }

        // Waveform below thumbnail strip
        let wf_y = tl.y + 56.0;
        let wf_h = 28.0;
        if !self.waveform.is_empty() {
            let bw = tl.w / self.waveform.len() as f32;
            for (i, &v) in self.waveform.iter().enumerate() {
                let bh = (v * gain).clamp(0.05, 1.0) * wf_h;
                c.fill(r(tl.x + i as f32 * bw, wf_y + (wf_h - bh) * 0.5, (bw - 1.0).max(1.0), bh), 1.0, wa(0.45));
            }
        }

        // Master loudness line (draggable vertical line inside waveform)
        let gain_y = wf_y + wf_h * (1.0 - (gain / 2.0).clamp(0.0, 1.0));
        c.dashed_line(tl.x, gain_y, tl.right(), gain_y, wa(0.7), 1.5);
        let _ = self.hit(r(tl.x, wf_y, tl.w, wf_h), Action::DragGain);
        if (gain - 1.0).abs() > 0.02 {
            self.btn(c, r(tl.right() - 84.0, tl.y + 4.0, 78.0, 22.0), &format!("{}% ×", (gain * 100.0).round() as u32), None, false, false, Action::ResetGain);
        }

        // Trim region dimmers + handles
        let ax = tl.x + (self.trim_a / dur.max(0.01)) as f32 * tl.w;
        let bx = tl.x + (self.trim_b / dur.max(0.01)) as f32 * tl.w;
        c.fill(r(tl.x, tl.y, (ax - tl.x).max(0.0), tl.h), 6.0, C(0x000000, 0.62));
        c.fill(r(bx, tl.y, (tl.right() - bx).max(0.0), tl.h), 6.0, C(0x000000, 0.62));
        c.ring(r(ax, tl.y, (bx - ax).max(2.0), tl.h), 6.0, WHITE, 2.0);

        let ha = r(ax - 7.0, tl.y, 14.0, tl.h);
        let hb = r(bx - 7.0, tl.y, 14.0, tl.h);
        c.fill(r(ax - 4.0, tl.y + 18.0, 8.0, tl.h - 36.0), 4.0, WHITE);
        c.fill(r(bx - 4.0, tl.y + 18.0, 8.0, tl.h - 36.0), 4.0, WHITE);
        let _ = self.hit(ha, Action::DragTrimA);
        let _ = self.hit(hb, Action::DragTrimB);

        // Playhead
        let px = tl.x + (pos / dur.max(0.01)) as f32 * tl.w;
        c.line(px, tl.y - 4.0, px, tl.bottom() + 4.0, RED, 2.0);
        let _ = self.hit(r(tl.x, tl.y, tl.w, 54.0), Action::SeekBar);

        // Snip crop animation overlay
        if let Some(ref mut sn) = self.snip {
            sn.t += self.mo.step().max(0.016);
            if sn.t > 1.1 {
                self.snip = None;
            } else {
                let k = ((sn.t - 0.5) / 0.42).clamp(0.0, 1.0);
                let a2 = sn.a * (1.0 - k);
                let b2 = sn.b + (1.0 - sn.b) * k;
                c.pixels(&sn.px, sn.w, sn.h, r(tl.x + a2 * tl.w, tl.y, (b2 - a2) * tl.w, tl.h));
                self.mo.busy = true;
            }
        }

        // Multi-Track Audio Mixer Popup
        if self.mixer_open {
            self.draw_mixer_popup(c, ex + ew, ty - 8.0, parts_present, part_gains, &part_names);
        }
    }

    fn draw_settings(&mut self, c: &mut Canvas, area: R) {
        c.set_clip(Some(area));
        let pad = 28.0;
        let col_w = (area.w - 2.0 * pad).min(860.0);
        let x0 = area.x + (area.w - col_w) * 0.5;
        let mut y = area.y + 22.0 - self.set_scroll;

        let heading = |c: &mut Canvas, y: &mut f32, title: &str| {
            c.text(title, r(x0, *y, col_w, 24.0), 15.0, true, Al::L, TEXT);
            *y += 30.0;
        };

        // 0. Interface & UI Scaling (for large & ultrawide monitors like 3440x1440 / 4K)
        heading(c, &mut y, "Interface & Display");
        let eff_pct = (self.effective_scale() * 100.0).round() as u32;
        c.text(&format!("UI scale ({eff_pct}%)"), r(x0, y, 160.0, 30.0), 13.0, false, Al::L, SUB);
        for (i, &(pct, lbl)) in UI_SCALES.iter().enumerate() {
            let tip = if pct == 0 {
                Some("Automatically scales on 1440p / 3440x1440 / 4K displays (Ctrl+0)")
            } else {
                Some("Set custom UI scale (Ctrl+ / Ctrl- to adjust anytime)")
            };
            self.btn_tip(c, r(x0 + 170.0 + i as f32 * 78.0, y, 70.0, 30.0), lbl, None, self.settings.ui_scale == pct, false, Action::SetUiScale(pct), tip);
        }
        y += 46.0;

        // 1. Hotkeys & Clip Lengths
        heading(c, &mut y, "Hotkeys & Clip Lengths");
        let keys = self.settings.keys();
        for (i, k) in keys.iter().enumerate() {
            let row = r(x0, y, col_w, 42.0);
            c.fill(row, 8.0, C(0x161616, 1.0));
            let listening = self.listening_key == Some(Some(i));
            let klbl = if listening { "Press key or mouse button...".into() } else { k.name() };
            self.btn_tip(c, r(x0 + 8.0, y + 6.0, 152.0, 30.0), &klbl, Some(icons::KEYBOARD), listening, false, Action::KeyListen(i), Some("Click then press any keyboard combo or Mouse 3/4/5"));

            // Clickable / editable length pill (supports "45", "1:30", "1.5 min")
            let editing_this = self.editing_len.as_ref().is_some_and(|(idx, _)| *idx == i);
            let llbl = if let Some((idx, ref txt)) = self.editing_len {
                if idx == i { format!("{txt}|") } else { fmt_len(k.seconds) }
            } else {
                fmt_len(k.seconds)
            };
            self.btn_tip(c, r(x0 + 168.0, y + 6.0, 76.0, 30.0), &llbl, None, editing_this, false, Action::KeyLengthEdit(i), Some("Click to type custom length (e.g. 45, 1:30, 2 min)"));

            // Smooth clip-length slider mapped to upstream stops (5s .. 10 min)
            let sbar = r(x0 + 258.0, y + 14.0, col_w - 314.0, 14.0);
            self.slider(c, sbar, settings::stop_place(k.seconds), Action::KeyLengthSlider(i), Some("Drag to set clip length (5s – 10 min)"));

            if keys.len() > 1 {
                self.btn_tip(c, r(x0 + col_w - 38.0, y + 6.0, 30.0, 30.0), "", Some(icons::X), false, false, Action::KeyRemove(i), Some("Remove hotkey"));
            }
            y += 48.0;
        }
        if keys.len() < KEYS {
            self.btn(c, r(x0, y, 140.0, 30.0), "Add another key", Some(icons::PLUS), false, false, Action::KeyAdd);
            y += 38.0;
        }
        if keys.iter().any(|k| k.is_mouse()) && app::mouse_needs_input_group() {
            c.text("Hint: add user to the `input` group (`sudo usermod -aG input $USER`) for global Mouse 3/4/5 capture on Wayland.", r(x0, y, col_w, 20.0), 11.5, false, Al::L, RED);
            y += 24.0;
        }

        // Continuous Record key
        let rrec = r(x0, y, col_w, 40.0);
        c.fill(rrec, 8.0, C(0x161616, 1.0));
        c.text("Continuous recording key", r(x0 + 12.0, y, 220.0, 40.0), 13.0, false, Al::L, TEXT);
        let rlist = self.listening_key == Some(None);
        let rlbl = if rlist { "Press key...".into() } else { self.settings.record().map_or("None".into(), |k| k.name()) };
        self.btn(c, r(x0 + col_w - 190.0, y + 6.0, 146.0, 28.0), &rlbl, Some(icons::PLAYER_RECORD), rlist, false, Action::RecordKeyListen);
        if self.settings.record().is_some() {
            self.btn(c, r(x0 + col_w - 36.0, y + 6.0, 28.0, 28.0), "", Some(icons::X), false, false, Action::RecordKeyClear);
        }
        y += 56.0;

        // 2. Video Quality & Presets
        heading(c, &mut y, "Video & Presets");
        for (i, &(pid, pname, ph, pfps, pq)) in PRESETS.iter().enumerate() {
            let active = self.settings.height == ph && self.settings.fps == pfps && self.settings.quality == pq;
            self.btn(c, r(x0 + i as f32 * 116.0, y, 108.0, 32.0), pname, None, active, false, Action::Preset(pid));
        }
        y += 42.0;

        // FPS quick buttons (30/60/120) + custom 10..240 slider
        c.text(&format!("Frame rate: {} fps", self.settings.fps), r(x0, y, 160.0, 30.0), 13.0, false, Al::L, SUB);
        for (i, &(f, lbl)) in RATES.iter().enumerate() {
            self.btn(c, r(x0 + 170.0 + i as f32 * 64.0, y, 56.0, 30.0), lbl, None, self.settings.fps == f, false, Action::SetFps(f));
        }
        let fbar = r(x0 + 372.0, y + 8.0, 240.0, 14.0);
        let ff = (self.settings.fps.clamp(10, 240) as f32 - 10.0) / 230.0;
        self.slider(c, fbar, ff, Action::FpsSlider, Some("Drag for custom FPS (10 – 240)"));
        y += 40.0;

        c.text("Resolution", r(x0, y, 160.0, 30.0), 13.0, false, Al::L, SUB);
        for (i, &(h, lbl)) in HEIGHTS.iter().enumerate() {
            self.btn(c, r(x0 + 170.0 + i as f32 * 82.0, y, 74.0, 30.0), lbl, None, self.settings.height == h, false, Action::SetHeight(h));
        }
        y += 40.0;

        c.text(&format!("Quality: {}", self.settings.quality), r(x0, y, 160.0, 28.0), 13.0, false, Al::L, SUB);
        let qbar = r(x0 + 170.0, y + 7.0, 300.0, 14.0);
        let qf = (self.settings.quality as f32 - 1.0) / 99.0;
        self.slider(c, qbar, qf, Action::QualitySlider, Some("Encoding quality (1 – 100)"));
        y += 44.0;

        // Multi-Monitor & Auto Screen Selection
        c.text("Capture screen", r(x0, y, 160.0, 30.0), 13.0, false, Al::L, SUB);
        let mut sx = x0 + 170.0;
        let auto_on = self.settings.screen.is_empty();
        self.btn_tip(
            c,
            r(sx, y, 138.0, 30.0),
            "Automatic",
            Some(icons::DEVICE_DESKTOP),
            auto_on,
            false,
            Action::SetScreen(String::new()),
            Some("Auto-selects primary / active game monitor seamlessly"),
        );
        sx += 146.0;
        for scr in self.screens.clone() {
            let lbl = format!("{} · {}x{}@{}Hz", scr.name, scr.w, scr.h, scr.hz);
            let bw = (c.measure(&lbl, 12.0, false) + 28.0).clamp(120.0, 230.0);
            if sx + bw > x0 + col_w {
                y += 36.0;
                sx = x0 + 170.0;
            }
            let active = self.settings.screen == scr.id;
            self.btn_tip(
                c,
                r(sx, y, bw, 30.0),
                &lbl,
                None,
                active,
                false,
                Action::SetScreen(scr.id),
                Some("Lock recording to this monitor"),
            );
            sx += bw + 8.0;
        }
        if std::env::var("WAYLAND_DISPLAY").map_or(false, |v| !v.is_empty()) {
            let rw = 166.0;
            if sx + rw > x0 + col_w {
                y += 36.0;
                sx = x0 + 170.0;
            }
            self.btn_tip(
                c,
                r(sx, y, rw, 30.0),
                "Change Wayland screen",
                Some(icons::REFRESH),
                false,
                false,
                Action::ResetWaylandScreen,
                Some("Open KDE portal picker once to switch Wayland capture monitor"),
            );
        }
        y += 42.0;

        c.text("Replay buffer on disk (low RAM)", r(x0, y, 320.0, 28.0), 13.0, false, Al::L, TEXT);
        self.toggle(c, r(x0 + col_w - 46.0, y + 2.0, 46.0, 24.0), self.settings.disk, Action::ToggleDisk);
        y += 46.0;

        // 3. Audio (PipeWire)
        heading(c, &mut y, "Audio (PipeWire)");

        // Track count mode selector: Auto | 1 | 2 | 3 | 4 | 5 | 6
        c.text("Audio tracks", r(x0, y, 160.0, 30.0), 13.0, false, Al::L, SUB);
        let track_opts: [(u32, &str, &str); 7] = [
            (0, "Auto", "Automatically records Game, Voice chat & Mic separately"),
            (1, "1", "Record 1 custom assigned audio track"),
            (2, "2", "Record 2 custom assigned audio tracks (+ full mix)"),
            (3, "3", "Record 3 custom assigned audio tracks (+ full mix)"),
            (4, "4", "Record 4 custom assigned audio tracks (+ full mix)"),
            (5, "5", "Record 5 custom assigned audio tracks (+ full mix)"),
            (6, "6", "Record 6 custom assigned audio tracks (+ full mix)"),
        ];
        let mut tx = x0 + 170.0;
        for &(n, lbl, tip) in &track_opts {
            let bw = if n == 0 { 68.0 } else { 42.0 };
            self.btn_tip(c, r(tx, y, bw, 30.0), lbl, None, self.settings.audio_tracks == n, false, Action::SetAudioTracks(n), Some(tip));
            tx += bw + 8.0;
        }
        y += 42.0;

        if self.settings.audio_tracks == 0 {
            // Card A: Desktop & Game Audio
            let d_on = self.settings.desktop_audio;
            let d_card = r(x0, y, col_w, 86.0);
            c.fill(d_card, 10.0, C(0x161616, 1.0));
            c.ring(d_card.grow(-0.5), 9.5, wa(if d_on { 0.14 } else { 0.07 }), 1.0);
            c.icon(icons::VOLUME, r(d_card.x + 14.0, d_card.y + 12.0, 20.0, 20.0), 17.0, if d_on { TEXT } else { DIM });
            c.text("Record desktop & game audio", r(d_card.x + 40.0, d_card.y + 10.0, 320.0, 24.0), 13.5, true, Al::L, if d_on { TEXT } else { SUB });
            c.text(
                if d_on { "On" } else { "Off" },
                r(d_card.right() - 104.0, d_card.y + 10.0, 38.0, 24.0),
                12.0,
                true,
                Al::R,
                if d_on { C(0x40d87a, 1.0) } else { DIM },
            );
            self.toggle_tip(
                c,
                r(d_card.right() - 60.0, d_card.y + 10.0, 46.0, 24.0),
                d_on,
                Action::ToggleDesktopAudio,
                Some("Turn desktop & game audio recording on or off"),
            );

            c.text("Sound device", r(d_card.x + 14.0, d_card.y + 44.0, 146.0, 30.0), 12.5, false, Al::L, if d_on { SUB } else { DIM });
            let d_lbl = if !d_on {
                "Disabled — click to enable desktop audio".into()
            } else if self.settings.sound_device.is_empty() {
                "Same as system".into()
            } else {
                self.out_devs.iter().find(|d| d.0 == self.settings.sound_device).map_or(self.settings.sound_device.clone(), |d| d.1.clone())
            };
            let d_rect = r(d_card.x + 166.0, d_card.y + 44.0, 360.0, 30.0);
            let d_open = self.audio_dropdown.as_ref().is_some_and(|(w, _)| *w == AudioDropdown::SoundDev);
            self.dropdown_btn(
                c,
                d_rect,
                &d_lbl,
                if d_on { icons::VOLUME } else { icons::VOLUME_OFF },
                d_open,
                !d_on,
                if d_on { Action::ToggleAudioDropdown(AudioDropdown::SoundDev, d_rect) } else { Action::ToggleDesktopAudio },
                Some(if d_on {
                    "Choose output device. Keep on \"Same as system\" so voice chat gets its own track"
                } else {
                    "Desktop & game audio is currently muted. Click to enable"
                }),
            );
            y += 96.0;

            // Card B: Microphone
            let m_on = self.settings.mic;
            let m_card = r(x0, y, col_w, 122.0);
            c.fill(m_card, 10.0, C(0x161616, 1.0));
            c.ring(m_card.grow(-0.5), 9.5, wa(if m_on { 0.14 } else { 0.07 }), 1.0);
            c.icon(icons::MICROPHONE, r(m_card.x + 14.0, m_card.y + 12.0, 20.0, 20.0), 17.0, if m_on { TEXT } else { DIM });
            c.text("Record microphone", r(m_card.x + 40.0, m_card.y + 10.0, 320.0, 24.0), 13.5, true, Al::L, if m_on { TEXT } else { SUB });
            c.text(
                if m_on { "On" } else { "Off" },
                r(m_card.right() - 104.0, m_card.y + 10.0, 38.0, 24.0),
                12.0,
                true,
                Al::R,
                if m_on { C(0x40d87a, 1.0) } else { DIM },
            );
            self.toggle_tip(
                c,
                r(m_card.right() - 60.0, m_card.y + 10.0, 46.0, 24.0),
                m_on,
                Action::ToggleMic,
                Some("Turn microphone recording on or off"),
            );

            c.text("Input device", r(m_card.x + 14.0, m_card.y + 44.0, 146.0, 30.0), 12.5, false, Al::L, if m_on { SUB } else { DIM });
            let m_lbl = if !m_on {
                "Disabled — click to enable microphone".into()
            } else if self.settings.mic_device.is_empty() {
                "Same as system".into()
            } else {
                self.mic_devs.iter().find(|d| d.0 == self.settings.mic_device).map_or(self.settings.mic_device.clone(), |d| d.1.clone())
            };
            let m_rect = r(m_card.x + 166.0, m_card.y + 44.0, 360.0, 30.0);
            let m_open = self.audio_dropdown.as_ref().is_some_and(|(w, _)| *w == AudioDropdown::MicDev);
            self.dropdown_btn(
                c,
                m_rect,
                &m_lbl,
                if m_on { icons::MICROPHONE } else { icons::MICROPHONE_OFF },
                m_open,
                !m_on,
                if m_on { Action::ToggleAudioDropdown(AudioDropdown::MicDev, m_rect) } else { Action::ToggleMic },
                Some(if m_on {
                    "Choose which microphone input to record"
                } else {
                    "Microphone recording is currently off. Click to enable"
                }),
            );

            c.text(&format!("Mic volume: {}%", self.settings.mic_volume), r(m_card.x + 14.0, m_card.y + 84.0, 146.0, 26.0), 12.5, false, Al::L, if m_on { SUB } else { DIM });
            let mbar = r(m_card.x + 166.0, m_card.y + 90.0, 360.0, 14.0);
            let mf = self.settings.mic_volume as f32 / 200.0;
            self.slider(c, mbar, mf, Action::MicVolSlider, Some("Microphone recording gain (0% – 200%)"));
            y += 132.0;

            // Multi-track audio explanation & live status callout
            let voice_sep_on = self.settings.desktop_audio && self.settings.sound_device.is_empty();
            let card = r(x0, y, col_w, 74.0);
            c.fill(card, 10.0, C(0x161616, 1.0));
            c.ring(card.grow(-0.5), 9.5, if voice_sep_on { C(0x3fd87a, 0.25) } else { wa(0.10) }, 1.0);
            c.icon(icons::ADJUSTMENTS_HORIZONTAL, r(card.x + 12.0, card.y + 10.0, 18.0, 18.0), 15.0, if voice_sep_on { C(0x40d87a, 1.0) } else { SUB });
            c.text("Separate audio tracks (Game · Voice · Microphone)", r(card.x + 36.0, card.y + 9.0, 360.0, 20.0), 12.5, true, Al::L, TEXT);
            let badge_txt = if voice_sep_on { "Voice split active" } else { "Voice split off" };
            let badge_col = if voice_sep_on { C(0x40d87a, 1.0) } else { C(0xf5b942, 1.0) };
            c.text(badge_txt, r(card.right() - 140.0, card.y + 9.0, 126.0, 20.0), 11.5, true, Al::R, badge_col);
            c.text(
                "If your friend was too loud, turn them down afterwards. Quantize records the game, the voice chat, and your",
                r(card.x + 14.0, card.y + 32.0, card.w - 28.0, 18.0), 11.5, false, Al::L, SUB,
            );
            c.text(
                "microphone as separate tracks. Voice chat gets its own track only while \"Sound device\" is \"Same as system\".",
                r(card.x + 14.0, card.y + 49.0, card.w - 28.0, 18.0), 11.5, false, Al::L, SUB,
            );
            y += 90.0;
        } else {
            // Custom multi-track assignment card (1..=6 user-assigned PipeWire tracks)
            let n_tracks = self.settings.audio_tracks.clamp(1, crate::audio::MAX_PARTS as u32) as usize;
            let has_mic_track = self.settings.track_devices[..n_tracks].iter().any(|s| s.starts_with("mic:"));
            let card_h = 46.0 + n_tracks as f32 * 40.0 + if has_mic_track { 38.0 } else { 0.0 } + 30.0;
            let t_card = r(x0, y, col_w, card_h);
            c.fill(t_card, 10.0, C(0x161616, 1.0));
            c.ring(t_card.grow(-0.5), 9.5, C(0x3fd87a, 0.25), 1.0);
            c.icon(icons::ADJUSTMENTS_HORIZONTAL, r(t_card.x + 14.0, t_card.y + 12.0, 18.0, 18.0), 16.0, C(0x40d87a, 1.0));
            c.text(
                &format!("Assigned audio tracks ({n_tracks} {})", if n_tracks == 1 { "track" } else { "tracks" }),
                r(t_card.x + 38.0, t_card.y + 10.0, 320.0, 22.0),
                13.5,
                true,
                Al::L,
                TEXT,
            );
            c.text(
                if n_tracks >= 2 { "Saved separately + full mix" } else { "Single track" },
                r(t_card.right() - 210.0, t_card.y + 10.0, 196.0, 22.0),
                11.5,
                true,
                Al::R,
                C(0x40d87a, 1.0),
            );

            let mut ry = t_card.y + 42.0;
            for i in 0..n_tracks {
                let spec = self.settings.track_devices[i].clone();
                let (lbl, ic) = self.track_spec_display(&spec);
                let badge = r(t_card.x + 14.0, ry + 2.0, 74.0, 26.0);
                c.fill(badge, 6.0, C(0x222222, 1.0));
                c.text(&format!("Track {}", i + 1), badge, 12.0, true, Al::C, TEXT);

                let dd_rect = r(t_card.x + 100.0, ry, (col_w - 116.0).min(460.0), 30.0);
                let dd_open = self.audio_dropdown.as_ref().is_some_and(|(w, _)| *w == AudioDropdown::Track(i));
                self.dropdown_btn(
                    c,
                    dd_rect,
                    &lbl,
                    ic,
                    dd_open,
                    false,
                    Action::ToggleAudioDropdown(AudioDropdown::Track(i), dd_rect),
                    Some("Click to assign an audio output, virtual channel, voice chat, or microphone to this track"),
                );
                ry += 40.0;
            }

            if has_mic_track {
                c.text(&format!("Mic volume: {}%", self.settings.mic_volume), r(t_card.x + 14.0, ry + 4.0, 146.0, 26.0), 12.5, false, Al::L, SUB);
                let mbar = r(t_card.x + 166.0, ry + 10.0, 360.0, 14.0);
                let mf = self.settings.mic_volume as f32 / 200.0;
                self.slider(c, mbar, mf, Action::MicVolSlider, Some("Microphone gain applied to microphone tracks (0% – 200%)"));
                ry += 38.0;
            }

            c.text(
                "Each track is recorded separately and mixed into Track 1 (Quantize) for universal playback; adjust levels anytime in Editor.",
                r(t_card.x + 14.0, ry + 2.0, t_card.w - 28.0, 20.0),
                11.0,
                false,
                Al::L,
                SUB,
            );
            y += card_h + 16.0;
        }

        // 4. Clips, Folder & Storage Limit
        heading(c, &mut y, "Clips & Storage");
        c.text("Save folder", r(x0, y, 160.0, 30.0), 13.0, false, Al::L, SUB);
        c.text(&self.settings.folder.display().to_string(), r(x0 + 170.0, y, col_w - 280.0, 30.0), 12.5, false, Al::L, TEXT);
        self.btn(c, r(x0 + col_w - 96.0, y, 96.0, 30.0), "Browse", Some(icons::FOLDER), false, false, Action::BrowseFolder);
        y += 38.0;

        let (_, tok_on) = settings::name_parts(&self.settings.name);
        c.text("Clip name parts", r(x0, y, 160.0, 30.0), 13.0, false, Al::L, SUB);
        for (i, tok) in settings::TOKENS.iter().enumerate() {
            self.btn(c, r(x0 + 170.0 + i as f32 * 88.0, y, 80.0, 28.0), tok, None, tok_on[i], false, Action::ToggleNameToken(i));
        }
        let d_ex = DATES.get(self.settings.date as usize).copied().unwrap_or(DATES[0]);
        self.btn(c, r(x0 + 444.0, y, 118.0, 28.0), d_ex, Some(icons::CALENDAR), false, false, Action::CycleDate);
        y += 38.0;

        c.text("Per-game subfolders", r(x0, y, 300.0, 28.0), 13.0, false, Al::L, TEXT);
        self.toggle(c, r(x0 + col_w - 46.0, y + 2.0, 46.0, 24.0), self.settings.folders, Action::ToggleFolders);
        y += 38.0;

        c.text("Storage limit (Trash oldest)", r(x0, y, 190.0, 30.0), 13.0, false, Al::L, SUB);
        for (i, &(gb, lbl)) in tidy::LIMITS.iter().enumerate() {
            self.btn(c, r(x0 + 200.0 + i as f32 * 78.0, y, 70.0, 28.0), lbl, None, self.settings.limit_gb == gb, false, Action::SetLimitGb(gb));
        }
        y += 46.0;

        // 5. Discord & Notifications
        heading(c, &mut y, "Discord & Notifications");
        c.text("Discord upload limit", r(x0, y, 190.0, 30.0), 13.0, false, Al::L, SUB);
        for (i, &(mb, lbl)) in share::LIMITS.iter().enumerate() {
            self.btn(c, r(x0 + 200.0 + i as f32 * 82.0, y, 74.0, 28.0), lbl, None, self.settings.discord_mb == mb, false, Action::SetDiscordMb(mb));
        }
        y += 38.0;

        c.text("Discord Rich Presence", r(x0, y, 300.0, 28.0), 13.0, false, Al::L, TEXT);
        self.toggle(c, r(x0 + col_w - 46.0, y + 2.0, 46.0, 24.0), self.settings.discord, Action::ToggleDiscord);
        y += 34.0;

        c.text("Show corner popup on save", r(x0, y, 300.0, 28.0), 13.0, false, Al::L, TEXT);
        self.toggle(c, r(x0 + col_w - 46.0, y + 2.0, 46.0, 24.0), self.settings.popup, Action::TogglePopup);
        y += 34.0;

        c.text("Popup corner", r(x0, y, 160.0, 28.0), 13.0, false, Al::L, SUB);
        for (i, lbl) in CORNERS.iter().enumerate() {
            self.btn(c, r(x0 + 170.0 + i as f32 * 108.0, y, 100.0, 28.0), lbl, None, self.settings.corner == i as u32, false, Action::SetCorner(i as u32));
        }
        y += 38.0;

        c.text("Play sound cue on save", r(x0, y, 300.0, 28.0), 13.0, false, Al::L, TEXT);
        self.toggle(c, r(x0 + col_w - 46.0, y + 2.0, 46.0, 24.0), self.settings.sound, Action::ToggleSound);
        y += 46.0;

        // 6. System, Games & Diagnostics
        heading(c, &mut y, "System & Games");
        c.text("Start on login (XDG autostart)", r(x0, y, 300.0, 28.0), 13.0, false, Al::L, TEXT);
        self.toggle(c, r(x0 + col_w - 46.0, y + 2.0, 46.0, 24.0), self.autostart, Action::ToggleAutostart);
        y += 34.0;

        c.text("Check for updates & refresh game list", r(x0, y, 300.0, 28.0), 13.0, false, Al::L, TEXT);
        self.toggle(c, r(x0 + col_w - 46.0, y + 2.0, 46.0, 24.0), self.settings.updates, Action::ToggleUpdates);
        y += 34.0;

        c.text("Write diagnostic log", r(x0, y, 220.0, 28.0), 13.0, false, Al::L, TEXT);
        self.btn(c, r(x0 + col_w - 176.0, y, 118.0, 28.0), "Open log folder", Some(icons::FILE_TEXT), false, false, Action::OpenLogFolder);
        self.toggle(c, r(x0 + col_w - 46.0, y + 2.0, 46.0, 24.0), self.settings.log, Action::ToggleLog);
        y += 42.0;

        // Custom games
        c.text("Custom games", r(x0, y, 160.0, 28.0), 13.0, false, Al::L, SUB);
        self.btn(c, r(x0 + 170.0, y, 160.0, 28.0), "Add a missing game", Some(icons::PLUS), self.add_game_open, false, Action::ToggleAddGameMenu);
        y += 34.0;
        if self.add_game_open {
            for (exe, name) in self.running_apps.clone().into_iter().take(6) {
                self.btn(c, r(x0 + 170.0, y, 300.0, 26.0), &name, Some(icons::DEVICE_GAMEPAD_2), false, false, Action::AddRunningGame(exe, name.clone()));
                y += 30.0;
            }
        }
        for (i, (exe, name)) in self.settings.games.clone().into_iter().enumerate() {
            c.text(&format!("{name} ({exe})"), r(x0 + 170.0, y, 360.0, 26.0), 12.0, false, Al::L, TEXT);
            self.btn(c, r(x0 + col_w - 34.0, y, 28.0, 24.0), "", Some(icons::X), false, false, Action::RemoveGame(i));
            y += 30.0;
        }
        y += 14.0;

        // Footer: Values subpage + Update check
        self.btn(c, r(x0, y, 176.0, 34.0), "Technical values", Some(icons::GAUGE), false, false, Action::Page(Page::Values));
        let ulbl = match &self.update_state {
            update::State::Asking => "Checking...".into(),
            update::State::Newest => format!("Up to date (v{})", update::VERSION),
            update::State::Failed => "Check failed — Retry".into(),
            update::State::New(v) => format!("Install v{v}"),
            update::State::Loading(v, _) => format!("Downloading v{v}..."),
            update::State::Unknown => format!("Check updates (v{})", update::VERSION),
        };
        let uact = if matches!(self.update_state, update::State::New(_)) { Action::InstallUpdate } else { Action::CheckUpdate };
        self.btn(c, r(x0 + 188.0, y, 200.0, 34.0), &ulbl, Some(icons::DOWNLOAD), false, false, uact);
        y += 60.0;

        let max_scroll = ((y + self.set_scroll) - area.bottom()).max(0.0);
        self.set_max_scroll = max_scroll;
        self.set_scroll_target = self.set_scroll_target.clamp(0.0, max_scroll);
        self.set_scroll = self.set_scroll.clamp(0.0, max_scroll);
        c.set_clip(None);

        // Slim interactive scrollbar thumb on the right edge
        if max_scroll > 1.0 {
            let track = r(area.right() - 10.0, area.y + 8.0, 6.0, area.h - 16.0);
            let view_frac = (area.h / (area.h + max_scroll)).clamp(0.12, 1.0);
            let thumb_h = (track.h * view_frac).max(32.0);
            let thumb_y = track.y + (self.set_scroll / max_scroll) * (track.h - thumb_h);
            let hov = self.hit_ex(r(track.x - 6.0, track.y, 16.0, track.h), Action::ScrollBarSet, CursorIcon::NsResize, None)
                || self.dragging == Some(Action::ScrollBarSet);
            c.fill(r(track.x, thumb_y, if hov { 6.0 } else { 4.0 }, thumb_h), 3.0, if hov { wa(0.45) } else { wa(0.20) });
        }
    }

    fn draw_values(&mut self, c: &mut Canvas, area: R) {
        let pad = 28.0;
        let x0 = area.x + pad;
        let mut y = area.y + 20.0;
        self.btn(c, r(x0, y, 110.0, 30.0), "Settings", Some(icons::ARROW_LEFT), false, false, Action::Page(Page::Settings));
        c.text("Technical Values", r(x0 + 124.0, y, 260.0, 30.0), 16.0, true, Al::L, TEXT);
        y += 46.0;

        let mut map: HashMap<&str, &str> = HashMap::new();
        for line in self.stats_text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                map.insert(k, v);
            }
        }
        let get = |k: &str| map.get(k).copied().unwrap_or("—");
        let rows = [
            ("Encoder backend", get("encoder").to_string()),
            ("Conversion pipeline", get("conversion").to_string()),
            ("Active screen", get("screen").to_string()),
            ("Source mode", get("source").to_string()),
            ("Output video", get("video").to_string()),
            ("Bitrate target", format!("{} Mbit/s", get("limit").parse::<f64>().unwrap_or(0.0) / 1e6)),
            ("Frames / Late", format!("{} / {}", get("frames"), get("late"))),
            ("New screen images / Encoded", format!("{} / {}", get("images"), get("encoded"))),
            ("Replay buffer", format!("{} (RAM {}, disk={})", size_name(get("ring").parse().unwrap_or(0)), size_name(get("ram").parse().unwrap_or(0)), get("disk"))),
            ("Capture lost count", get("lost").to_string()),
            ("Audio tracks / buffer", format!("{} tracks, {}", get("tracks"), size_name(get("sound").parse().unwrap_or(0)))),
            ("Audio devices", format!("{} | {}", get("dev0"), get("dev1"))),
            ("Audio opens / resyncs", format!("{} / {}", get("opens"), get("jumps"))),
            ("Last save", format!("{} ms, {}", get("saved_ms"), size_name(get("saved_bytes").parse().unwrap_or(0)))),
        ];
        for (k, v) in rows {
            let row = r(x0, y, (area.w - 2.0 * pad).min(760.0), 34.0);
            c.fill(row, 6.0, C(0x151515, 1.0));
            c.text(k, r(row.x + 12.0, row.y, 240.0, row.h), 12.5, false, Al::L, SUB);
            c.text(&v, r(row.x + 260.0, row.y, row.w - 272.0, row.h), 12.5, true, Al::L, TEXT);
            y += 38.0;
        }
    }

    fn apply_drag(&mut self, mx: f32, my: f32) {
        let Some(ref d) = self.dragging.clone() else { return };
        let b = self.drag_bar;
        let frac = ((mx - b.x) / b.w.max(1.0)).clamp(0.0, 1.0) as f64;
        match d {
            Action::SeekBar => {
                if let Some(ref mut pl) = self.player {
                    let t = frac * pl.duration;
                    pl.seek(t);
                }
            }
            Action::DragTrimA => {
                if let Some(ref mut pl) = self.player {
                    self.trim_a = (frac * pl.duration).clamp(0.0, (self.trim_b - 0.5).max(0.0));
                    pl.loop_a = self.trim_a;
                    pl.seek(self.trim_a);
                }
            }
            Action::DragTrimB => {
                if let Some(ref mut pl) = self.player {
                    self.trim_b = (frac * pl.duration).clamp((self.trim_a + 0.5).min(pl.duration), pl.duration);
                    pl.loop_b = self.trim_b;
                    pl.seek(self.trim_b);
                }
            }
            Action::DragGain => {
                if let Some(ref mut pl) = self.player {
                    let g = (1.0 - ((my - (b.y + 56.0)) / 28.0)).clamp(0.0, 1.0) * 2.0;
                    pl.gain = g;
                    pl.sync_audio(None);
                }
            }
            Action::PartGainSlider(i) => {
                if let Some(ref mut pl) = self.player {
                    pl.part_gains[*i] = ((frac as f32 * 2.0) * 20.0).round() / 20.0;
                    pl.sync_audio(None);
                }
            }
            Action::QualitySlider => {
                self.settings.quality = ((frac * 99.0).round() as u32 + 1).clamp(1, 100);
            }
            Action::MicVolSlider => {
                self.settings.mic_volume = ((frac * 200.0).round() as u32).clamp(0, 200);
            }
            Action::FpsSlider => {
                self.settings.fps = (10.0 + frac as f32 * 230.0).round() as u32;
            }
            Action::KeyLengthSlider(i) => {
                let s = settings::stops();
                let idx = ((frac as f32) * (s.len() - 1) as f32).round() as usize;
                let sec = s[idx.min(s.len() - 1)];
                let mut ks = self.settings.keys();
                if let Some(k) = ks.get_mut(*i) {
                    k.seconds = sec;
                    self.settings.set_keys(ks);
                }
            }
            Action::ScrollBarLib => {
                let vfrac = ((my - b.y) / b.h.max(1.0)).clamp(0.0, 1.0);
                self.lib_scroll = vfrac * self.lib_max_scroll;
                self.lib_scroll_target = self.lib_scroll;
            }
            Action::ScrollBarSet => {
                let vfrac = ((my - b.y) / b.h.max(1.0)).clamp(0.0, 1.0);
                self.set_scroll = vfrac * self.set_max_scroll;
                self.set_scroll_target = self.set_scroll;
            }
            _ => {}
        }
    }

    fn handle_key(&mut self, ev: &KeyEvent, canvas: &Canvas) {
        if ev.state != ElementState::Pressed {
            return;
        }

        // Capturing a hotkey binding in Settings
        if let Some(target) = self.listening_key {
            if let Some(vk) = winit_key_to_vk(&ev.logical_key) {
                let mut m = 0u32;
                if self.mods.alt_key() { m |= 1; }
                if self.mods.control_key() { m |= 2; }
                if self.mods.shift_key() { m |= 4; }
                if self.mods.super_key() { m |= 8; }
                match target {
                    Some(i) => self.settings.set_key(i, vk, m),
                    None => { self.settings.record_vk = vk; self.settings.record_mods = m; }
                }
                self.listening_key = None;
                self.save_settings();
            } else if matches!(ev.logical_key, WKey::Named(NamedKey::Escape)) {
                self.listening_key = None;
            }
            return;
        }

        // Inline clip rename
        if let Some((path, mut text)) = self.renaming.take() {
            match &ev.logical_key {
                WKey::Named(NamedKey::Escape) => {}
                WKey::Named(NamedKey::Enter) => {
                    let clean = settings::file_name(&text);
                    if !clean.is_empty() {
                        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
                        let dst = path.with_file_name(format!("{clean}.{ext}"));
                        if dst != path && !dst.exists() && std::fs::rename(&path, &dst).is_ok() {
                            if self.favorites.remove(&path) {
                                self.favorites.insert(dst.clone());
                                self.save_favorites();
                            }
                            if self.selected.remove(&path) {
                                self.selected.insert(dst);
                            }
                            self.rescan();
                            self.notify("Clip renamed", false);
                        }
                    }
                }
                WKey::Named(NamedKey::Backspace) => {
                    text.pop();
                    self.renaming = Some((path, text));
                }
                WKey::Character(s) if !self.mods.control_key() => {
                    text.push_str(s.as_str());
                    self.renaming = Some((path, text));
                }
                _ => {
                    self.renaming = Some((path, text));
                }
            }
            return;
        }

        // Inline custom clip-length input ("45", "1:30", "1.5 min")
        if let Some((idx, mut text)) = self.editing_len.take() {
            match &ev.logical_key {
                WKey::Named(NamedKey::Escape) => {}
                WKey::Named(NamedKey::Enter) => {
                    if let Some(sec) = settings::parse_length(&text) {
                        let mut ks = self.settings.keys();
                        if let Some(k) = ks.get_mut(idx) {
                            k.seconds = sec;
                            self.settings.set_keys(ks);
                        }
                        self.save_settings();
                    } else {
                        self.notify("Invalid length (try 45, 1:30, or 2 min)", true);
                    }
                }
                WKey::Named(NamedKey::Backspace) => {
                    text.pop();
                    self.editing_len = Some((idx, text));
                }
                WKey::Character(s) if !self.mods.control_key() => {
                    text.push_str(s.as_str());
                    self.editing_len = Some((idx, text));
                }
                _ => {
                    self.editing_len = Some((idx, text));
                }
            }
            return;
        }

        // Inline search typing
        if self.search_focus {
            match &ev.logical_key {
                WKey::Named(NamedKey::Escape) | WKey::Named(NamedKey::Enter) => self.search_focus = false,
                WKey::Named(NamedKey::Backspace) => { self.search.pop(); }
                WKey::Character(s) if !self.mods.control_key() => self.search.push_str(s.as_str()),
                _ => {}
            }
            return;
        }

        // Global UI shortcuts matching upstream 1:1
        let ctrl = self.mods.control_key();
        match &ev.logical_key {
            WKey::Named(NamedKey::Escape) => {
                if self.confirm_delete.is_some() { self.confirm_delete = None; }
                else if self.audio_dropdown.is_some() { self.audio_dropdown = None; }
                else if self.mixer_open { self.mixer_open = false; }
                else if self.fullscreen { self.execute(Action::ToggleFullscreen, canvas); }
                else if self.page == Page::Values { self.page = Page::Settings; }
                else if self.page != Page::Library { self.execute(Action::Page(Page::Library), canvas); }
            }
            WKey::Named(NamedKey::Space) if matches!(self.page, Page::Viewer | Page::Editor) => self.execute(Action::PlayPause, canvas),
            WKey::Named(NamedKey::ArrowLeft) if matches!(self.page, Page::Viewer | Page::Editor) => {
                self.execute(Action::StepSec(if self.page == Page::Editor { -1.0 } else { -5.0 }), canvas);
            }
            WKey::Named(NamedKey::ArrowRight) if matches!(self.page, Page::Viewer | Page::Editor) => {
                self.execute(Action::StepSec(if self.page == Page::Editor { 1.0 } else { 5.0 }), canvas);
            }
            WKey::Named(NamedKey::ArrowUp) => {
                if self.page == Page::Viewer { self.execute(Action::PrevClip, canvas); }
                else if self.page == Page::Editor {
                    if let Some(ref mut pl) = self.player {
                        pl.gain = (pl.gain + 0.1).min(2.0);
                        pl.sync_audio(None);
                    }
                }
            }
            WKey::Named(NamedKey::ArrowDown) => {
                if self.page == Page::Viewer { self.execute(Action::NextClip, canvas); }
                else if self.page == Page::Editor {
                    if let Some(ref mut pl) = self.player {
                        pl.gain = (pl.gain - 0.1).max(0.0);
                        pl.sync_audio(None);
                    }
                }
            }
            WKey::Named(NamedKey::F2) if self.page == Page::Library => {
                if let Some(p) = self.selected.iter().next().cloned() {
                    self.execute(Action::RenameClip(p), canvas);
                }
            }
            WKey::Named(NamedKey::Delete) => {
                if let Some(p) = self.player.as_ref().map(|p| p.path.clone()) {
                    self.execute(Action::DeleteClips(vec![p]), canvas);
                } else if !self.selected.is_empty() {
                    let v: Vec<PathBuf> = self.selected.iter().cloned().collect();
                    self.execute(Action::DeleteClips(v), canvas);
                }
            }
            WKey::Character(ch) => match (ctrl, ch.as_str().to_lowercase().as_str()) {
                (true, "1") => self.execute(Action::Page(Page::Library), canvas),
                (true, "2") if self.player.is_some() => self.execute(Action::Page(Page::Editor), canvas),
                (true, "3") => self.execute(Action::Page(Page::Settings), canvas),
                (true, "+") | (true, "=") => {
                    let cur = if self.settings.ui_scale == 0 { (self.effective_scale() / self.os_scale * 100.0).round() as u32 } else { self.settings.ui_scale };
                    let next = (cur + 25).min(200);
                    self.execute(Action::SetUiScale(next), canvas);
                    self.notify(format!("UI scale: {next}%"), false);
                }
                (true, "-") => {
                    let cur = if self.settings.ui_scale == 0 { (self.effective_scale() / self.os_scale * 100.0).round() as u32 } else { self.settings.ui_scale };
                    let next = cur.saturating_sub(25).max(100);
                    self.execute(Action::SetUiScale(next), canvas);
                    self.notify(format!("UI scale: {next}%"), false);
                }
                (true, "0") => {
                    self.execute(Action::SetUiScale(0), canvas);
                    self.notify("UI scale: Auto", false);
                }
                (true, "f") => { self.page = Page::Library; self.search_focus = true; }
                (true, "z") => self.execute(Action::UndoDelete, canvas),
                (true, "s") if self.page == Page::Editor => self.execute(Action::CutSaveNew, canvas),
                (false, "e") if self.page == Page::Viewer => {
                    if let Some(p) = self.player.as_ref().map(|p| p.path.clone()) {
                        self.execute(Action::EditClip(p), canvas);
                    }
                }
                (false, "f") if self.page == Page::Viewer => self.execute(Action::ToggleFullscreen, canvas),
                _ => {}
            },
            _ => {}
        }
    }
}

fn fmt_len(s: u32) -> String {
    if s < 60 { format!("{s} s") }
    else if s % 60 == 0 { format!("{} min", s / 60) }
    else { format!("{}:{:02}", s / 60, s % 60) }
}

fn winit_key_to_vk(k: &WKey) -> Option<u32> {
    match k {
        WKey::Named(NamedKey::F1) => Some(0x70),
        WKey::Named(NamedKey::F2) => Some(0x71),
        WKey::Named(NamedKey::F3) => Some(0x72),
        WKey::Named(NamedKey::F4) => Some(0x73),
        WKey::Named(NamedKey::F5) => Some(0x74),
        WKey::Named(NamedKey::F6) => Some(0x75),
        WKey::Named(NamedKey::F7) => Some(0x76),
        WKey::Named(NamedKey::F8) => Some(0x77),
        WKey::Named(NamedKey::F9) => Some(0x78),
        WKey::Named(NamedKey::F10) => Some(0x79),
        WKey::Named(NamedKey::F11) => Some(0x7a),
        WKey::Named(NamedKey::F12) => Some(0x7b),
        WKey::Character(s) => {
            let b = s.as_bytes().first().copied()?.to_ascii_uppercase();
            if b.is_ascii_alphanumeric() { Some(b as u32) } else { None }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- Winit Application Runner

struct UiApp {
    state: UiState,
    window: Option<Arc<Window>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    surf_size: (u32, u32),
    canvas: Canvas,
    dirty: bool,
    last_redraw: Instant,
}

impl ApplicationHandler for UiApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        // Detect primary monitor dimensions so Auto UI scale & initial window size feel right on 3440x1440 / 4K
        if let Some(mon) = event_loop.primary_monitor().or_else(|| event_loop.available_monitors().next()) {
            let ms = mon.size();
            self.state.mon_size = (ms.width, ms.height);
            self.state.os_scale = mon.scale_factor() as f32;
        }
        let eff = self.state.effective_scale();
        let init_w = (WIN.0 * (eff / self.state.os_scale)).min(self.state.mon_size.0 as f32 / self.state.os_scale * 0.86);
        let init_h = (WIN.1 * (eff / self.state.os_scale)).min(self.state.mon_size.1 as f32 / self.state.os_scale * 0.86);

        let mut attrs = Window::default_attributes()
            .with_title("Quantize")
            .with_inner_size(LogicalSize::new(init_w.max(MIN.0), init_h.max(MIN.1)))
            .with_min_inner_size(LogicalSize::new(880.0, 560.0));
        if let Some(ref logo) = self.state.logo {
            if let Ok(ic) = Icon::from_rgba(logo.px.to_vec(), logo.w, logo.h) {
                attrs = attrs.with_window_icon(Some(ic));
            }
        }
        let win = Arc::new(event_loop.create_window(attrs).expect("create window"));
        let ctx = softbuffer::Context::new(win.clone()).expect("softbuffer context");
        let surf = softbuffer::Surface::new(&ctx, win.clone()).expect("softbuffer surface");
        let sz = win.inner_size();
        self.state.os_scale = win.scale_factor() as f32;
        if let Some(mon) = win.current_monitor() {
            let ms = mon.size();
            self.state.mon_size = (ms.width, ms.height);
        }
        self.state.phys_w = sz.width.max(1);
        self.state.phys_h = sz.height.max(1);
        let sc = self.state.effective_scale();
        self.state.scale = sc;
        self.state.w = self.state.phys_w as f32 / sc;
        self.state.h = self.state.phys_h as f32 / sc;
        self.canvas.resize(self.state.phys_w, self.state.phys_h, sc);
        self.window = Some(win);
        self.surface = Some(surf);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                // If an export is in progress, hide instead of killing the export mid-write
                if self.state.exporting.is_some() {
                    if let Some(ref w) = self.window { w.set_visible(false); }
                } else {
                    event_loop.exit();
                }
            }
            WindowEvent::Resized(sz) => {
                if let Some(ref w) = self.window {
                    self.state.os_scale = w.scale_factor() as f32;
                    if let Some(mon) = w.current_monitor() {
                        let ms = mon.size();
                        self.state.mon_size = (ms.width, ms.height);
                    }
                    self.state.phys_w = sz.width.max(1);
                    self.state.phys_h = sz.height.max(1);
                    let sc = self.state.effective_scale();
                    self.state.scale = sc;
                    self.state.w = self.state.phys_w as f32 / sc;
                    self.state.h = self.state.phys_h as f32 / sc;
                    self.state.mo.snap = true;
                    self.canvas.resize(self.state.phys_w, self.state.phys_h, sc);
                    w.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.state.os_scale = scale_factor as f32;
                self.state.scale_dirty = true;
                if let Some(ref w) = self.window { w.request_redraw(); }
            }
            WindowEvent::ModifiersChanged(m) => self.state.mods = m.state(),
            WindowEvent::CursorLeft { .. } => {
                self.state.mouse = (-1.0, -1.0);
                if self.state.dragging.is_none() {
                    self.state.pressed = None;
                }
                if let Some(ref w) = self.window {
                    w.set_cursor(CursorIcon::Default);
                    w.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let (mx, my) = (position.x as f32 / self.state.scale, position.y as f32 / self.state.scale);
                self.state.mouse = (mx, my);
                if self.state.dragging.is_some() {
                    self.state.apply_drag(mx, my);
                    self.dirty = true;
                } else {
                    // Only redraw on hover when the hovered hit target actually changed (saves 100% idle mouse CPU)
                    let cur_hit = self.state.hits.iter().rposition(|h| h.rect.has(mx, my));
                    if cur_hit != self.state.last_hover_idx {
                        self.state.last_hover_idx = cur_hit;
                        self.dirty = true;
                    }
                }
                if self.dirty && self.last_redraw.elapsed() >= Duration::from_millis(4) {
                    if let Some(ref w) = self.window { w.request_redraw(); }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => -y * 88.0,
                    MouseScrollDelta::PixelDelta(p) => -(p.y as f32) / self.state.scale * 1.4,
                };
                match self.state.page {
                    Page::Library => {
                        self.state.lib_scroll_target = (self.state.lib_scroll_target + dy).clamp(0.0, self.state.lib_max_scroll);
                    }
                    Page::Settings => {
                        self.state.audio_dropdown = None;
                        self.state.set_scroll_target = (self.state.set_scroll_target + dy).clamp(0.0, self.state.set_max_scroll);
                    }
                    _ => {}
                }
                self.dirty = true;
                if let Some(ref w) = self.window { w.request_redraw(); }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                // Capture Mouse 3/4/5 if listening for a hotkey binding!
                if state == ElementState::Pressed && self.state.listening_key.is_some() {
                    let vk = match button {
                        MouseButton::Middle => Some(4),
                        MouseButton::Back => Some(5),
                        MouseButton::Forward => Some(6),
                        _ => None,
                    };
                    if let Some(vk) = vk {
                        let mut m = 0u32;
                        if self.state.mods.alt_key() { m |= 1; }
                        if self.state.mods.control_key() { m |= 2; }
                        if self.state.mods.shift_key() { m |= 4; }
                        if self.state.mods.super_key() { m |= 8; }
                        match self.state.listening_key.take().unwrap() {
                            Some(i) => self.state.settings.set_key(i, vk, m),
                            None => { self.state.settings.record_vk = vk; self.state.settings.record_mods = m; }
                        }
                        self.state.save_settings();
                        if let Some(ref w) = self.window { w.request_redraw(); }
                        return;
                    }
                }
                if button == MouseButton::Left {
                    let (mx, my) = self.state.mouse;
                    if state == ElementState::Pressed {
                        self.state.search_focus = false;
                        self.state.editing_len = None;
                        // Check topmost matching hit rect
                        let hit = self.state.hits.iter().rev().find(|h| h.rect.has(mx, my)).map(|h| (h.rect, h.action.clone()));
                        if let Some((rect, act)) = hit {
                            if matches!(
                                act,
                                Action::SeekBar
                                    | Action::DragTrimA
                                    | Action::DragTrimB
                                    | Action::DragGain
                                    | Action::PartGainSlider(_)
                                    | Action::QualitySlider
                                    | Action::MicVolSlider
                                    | Action::FpsSlider
                                    | Action::KeyLengthSlider(_)
                                    | Action::ScrollBarLib
                                    | Action::ScrollBarSet
                            ) {
                                if matches!(act, Action::PartGainSlider(_) | Action::QualitySlider | Action::MicVolSlider | Action::FpsSlider | Action::KeyLengthSlider(_)) {
                                    // Convert padded hit rect back to visual bar bounds
                                    self.state.drag_bar = r(rect.x + 6.0, rect.y + 6.0, (rect.w - 12.0).max(1.0), (rect.h - 12.0).max(1.0));
                                } else if matches!(act, Action::ScrollBarLib | Action::ScrollBarSet) {
                                    self.state.drag_bar = rect;
                                }
                                self.state.dragging = Some(act);
                                self.state.apply_drag(mx, my);
                            } else {
                                // Record pressed button for tactile feedback; trigger on release inside bounds
                                self.state.pressed = Some((rect, act));
                            }
                        }
                    } else {
                        if let Some(d) = self.state.dragging.take() {
                            if matches!(d, Action::QualitySlider | Action::MicVolSlider | Action::FpsSlider | Action::KeyLengthSlider(_)) {
                                self.state.save_settings();
                            }
                        } else if let Some((rect, act)) = self.state.pressed.take() {
                            // Forgiving 6px release margin so fast clicks never miss
                            if rect.grow(6.0).has(mx, my) {
                                self.state.execute(act, &self.canvas);
                            }
                        }
                    }
                    if let Some(ref w) = self.window { w.request_redraw(); }
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.state.handle_key(&event, &self.canvas);
                if let Some(ref w) = self.window { w.request_redraw(); }
            }
            WindowEvent::RedrawRequested => {
                self.dirty = false;
                self.last_redraw = Instant::now();
                if self.state.scale_dirty {
                    self.state.scale_dirty = false;
                    let sc = self.state.effective_scale();
                    self.state.scale = sc;
                    self.state.w = self.state.phys_w as f32 / sc;
                    self.state.h = self.state.phys_h as f32 / sc;
                    self.state.mo.snap = true;
                    self.canvas.resize(self.state.phys_w, self.state.phys_h, sc);
                }
                self.state.draw(&mut self.canvas);
                self.state.mo.snap = false;
                if let Some(ref w) = self.window {
                    w.set_cursor(self.state.cursor);
                }
                if let Some(fs) = self.state.need_fullscreen.take() {
                    if let Some(ref w) = self.window {
                        w.set_fullscreen(fs.then_some(Fullscreen::Borderless(None)));
                    }
                }
                if let (Some(ref mut surf), Some(ref win)) = (&mut self.surface, &self.window) {
                    let sz = win.inner_size();
                    if let (Some(nw), Some(nh)) = (NonZeroU32::new(sz.width), NonZeroU32::new(sz.height)) {
                        if self.surf_size != (sz.width, sz.height) {
                            let _ = surf.resize(nw, nh);
                            self.surf_size = (sz.width, sz.height);
                        }
                        if let Ok(mut buf) = surf.buffer_mut() {
                            self.canvas.blit_to_xrgb(&mut buf);
                            let _ = buf.present();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let mut redraw = self.dirty || self.state.poll_worker();
        if self.state.last_ipc.elapsed() >= Duration::from_millis(750) {
            self.state.poll_daemon();
        }
        if let Some(ref mut pl) = self.state.player {
            if pl.tick() {
                redraw = true;
            }
        }
        if self.state.mo.busy || self.state.dust.is_some() || self.state.snip.is_some() || self.state.scale_dirty {
            redraw = true;
        }
        if redraw && self.last_redraw.elapsed() >= Duration::from_millis(4) {
            if let Some(ref w) = self.window { w.request_redraw(); }
        }
        let active = self.dirty || self.state.mo.busy || self.state.dragging.is_some() || self.state.player.as_ref().map_or(false, |p| p.playing);
        let wait_ms = if active { 4 } else { 100 };
        event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(wait_ms)));
    }
}

pub fn run(updated: bool) {
    let event_loop = EventLoop::new().expect("winit event loop");
    let still = !animations_enabled();
    let mut app = UiApp {
        state: UiState::new(updated, still),
        window: None,
        surface: None,
        surf_size: (0, 0),
        canvas: Canvas::new(WIN.0 as u32, WIN.1 as u32, 1.0),
        dirty: true,
        last_redraw: Instant::now() - Duration::from_secs(1),
    };
    let _ = event_loop.run_app(&mut app);
}

/// Headless PNG renderer of all UI views (`quantize --shots <output> <clips>`).
pub fn shots(out_dir: &Path, clips_dir: &Path) {
    let _ = std::fs::create_dir_all(out_dir);
    let mut st = UiState::new(false, true);
    st.settings.folder = clips_dir.to_path_buf();
    st.daemon_state = 2;
    st.filled_ms = 30_000;
    st.stats_text = "screen=DP-1\nsource=3440x1440@240\nvideo=2580x1080@60\nencoder=NVIDIA NVENC H.264\nconversion=PipeWire DMA-BUF -> Vulkan Compute\nlimit=16400000\nms=45000\nframes=2700\nlate=0\nimages=1200\nencoded=1201\nbytes=42000000\nring=28000000\nram=28000000\ndisk=0\nlost=0\nsound=620000\ntracks=3\ndev0=Same as system\ndev1=None\nopens=1\njumps=0\nsaved_ms=48\nsaved_bytes=14000000\n".into();
    st.rescan();

    // Synchronously generate thumbnails for up to 6 clips
    for c in st.clips.clone().into_iter().take(6) {
        if let (Some(img), dur) = media::thumb(&c.path, 360) {
            st.thumbs.insert(c.path.clone(), img);
            if let Some(d) = dur {
                if let Some(x) = st.clips.iter_mut().find(|x| x.path == c.path) {
                    x.len = Some(d);
                }
            }
        }
    }

    let mut canvas = Canvas::new(WIN.0 as u32, WIN.1 as u32, 1.0);
    // 1. Library
    st.page = Page::Library;
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("library.png"));

    // 2. Viewer & 3. Editor (if at least 1 clip exists)
    if let Some(first) = st.clips.first().map(|c| c.path.clone()) {
        st.open_clip(first.clone(), false);
        if let Some(ref mut pl) = st.player { pl.set_playing(false); }
        st.page = Page::Viewer;
        st.draw(&mut canvas);
        let _ = canvas.save_png(&out_dir.join("viewer.png"));

        st.page = Page::Editor;
        let dur = st.player.as_ref().map_or(5.0, |p| p.duration);
        st.trim_a = dur * 0.15;
        st.trim_b = dur * 0.85;
        st.waveform = media::waveform(&first, 120);
        st.strip = (0..STRIP).map(|i| media::thumb_at(&first, 180, (i as f64 + 0.5) * dur / STRIP as f64).0).collect();
        st.mixer_open = true;
        st.draw(&mut canvas);
        let _ = canvas.save_png(&out_dir.join("editor.png"));
        st.mixer_open = false;
        st.player = None;
    }

    // 4. Settings (Auto audio mode)
    st.page = Page::Settings;
    st.out_devs = crate::audio::devices(false);
    st.mic_devs = crate::audio::devices(true);
    st.settings.audio_tracks = 0;
    st.set_scroll = 360.0;
    st.set_scroll_target = 360.0;
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("settings.png"));

    // 4b. Settings (Custom 4 audio tracks + open dropdown menu)
    st.settings.audio_tracks = 4;
    if st.out_devs.len() >= 3 {
        st.settings.track_devices[0] = format!("sink:{}", st.out_devs[0].0);
        st.settings.track_devices[1] = format!("sink:{}", st.out_devs[2].0);
        st.settings.track_devices[2] = format!("sink:{}", st.out_devs[1].0);
    }
    if let Some((mic_id, _)) = st.mic_devs.last() {
        st.settings.track_devices[3] = format!("mic:{mic_id}");
    }
    st.set_scroll = 410.0;
    st.set_scroll_target = 410.0;
    st.draw(&mut canvas);
    // Open Track 2's dropdown at its exact rendered button rect
    if let Some(h) = st.hits.iter().find(|h| matches!(h.action, Action::ToggleAudioDropdown(AudioDropdown::Track(1), _))) {
        st.audio_dropdown = Some((AudioDropdown::Track(1), h.rect));
    }
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("settings_custom_tracks.png"));
    st.audio_dropdown = None;

    // 5. Values
    st.page = Page::Values;
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("values.png"));

    // 6. Toast overlay
    let tw = (toast::W + 2.0 * toast::PAD) as u32;
    let th = (toast::H + 2.0 * toast::PAD) as u32;
    let mut tcanvas = Canvas::new(tw, th, 1.0);
    tcanvas.clear(C(0, 0.0));
    let sample_img = st.thumbs.values().next().cloned();
    let t = toast::Toast {
        kind: toast::Kind::Saved,
        img: sample_img,
        len: Some(30.0),
        hotkey: st.settings.hotkey_name(),
        keys: st.settings.keys_text(),
        record: st.settings.record().map(|k| k.name()),
    };
    t.draw(&mut tcanvas);
    let _ = tcanvas.save_png(&out_dir.join("toast.png"));
    println!("rendered UI shots to {}", out_dir.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_scroll_runs_over_60hz() {
        let (pw, ph, sc) = (2960u32, 1240u32, 1.75f32);
        let mut canvas = Canvas::new(pw, ph, sc);
        let mut st = UiState::new(false, true);
        st.phys_w = pw;
        st.phys_h = ph;
        st.scale = sc;
        st.w = pw as f32 / sc;
        st.h = ph as f32 / sc;
        st.page = Page::Library;
        st.clips.clear();
        st.thumbs.clear();

        // Populate 40 realistic clips with 360x150 thumbnails (3440x1440 ultrawide aspect)
        let mut px = vec![0u8; 360 * 150 * 4];
        for (i, ch) in px.chunks_exact_mut(4).enumerate() {
            ch[0] = (i & 0xff) as u8;
            ch[1] = ((i >> 4) & 0xff) as u8;
            ch[2] = 160;
            ch[3] = 255;
        }
        for i in 0..40 {
            let p = PathBuf::from(format!("/tmp/fake-clip-{i}.mp4"));
            st.clips.push(Clip {
                path: p.clone(),
                time: std::time::SystemTime::UNIX_EPOCH,
                bytes: 28_000_000 + i as u64 * 123_456,
                len: Some(30.0),
                game: Some(format!("Game {}", i % 4)),
            });
            st.thumbs.insert(p, Img::new(360, 150, px.clone()));
        }
        st.games_seen = (0..4).map(|i| format!("Game {i}")).collect();

        // Warm up caches (1 frame)
        let mut xrgb = vec![0u32; (pw * ph) as usize];
        st.draw(&mut canvas);
        canvas.blit_to_xrgb(&mut xrgb);

        // Measure 60 continuous scroll frames (draw + full 3.67M-px XRGB blit)
        let t0 = Instant::now();
        for f in 0..60 {
            st.lib_scroll_target = (f as f32 * 24.0).min(st.lib_max_scroll);
            st.lib_scroll = st.lib_scroll_target;
            st.draw(&mut canvas);
            canvas.blit_to_xrgb(&mut xrgb);
        }
        let elapsed = t0.elapsed().as_secs_f64();
        let ms_per_frame = elapsed * 1000.0 / 60.0;
        let fps = 60.0 / elapsed;
        println!("Library scroll @ {pw}x{ph} (40 clips): {ms_per_frame:.2} ms/frame ({fps:.1} Hz)");
        // In debug builds just verify it runs; in release builds enforce >60 Hz (<16.6 ms/frame)
        if !cfg!(debug_assertions) {
            assert!(ms_per_frame < 16.0, "Library scroll too slow: {ms_per_frame:.2} ms/frame ({fps:.1} Hz)");
        }
    }
}
