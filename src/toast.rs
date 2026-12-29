//! Click-through Wayland `zwlr_layer_surface_v1` overlay toast (`openclip --toast <kind> [clip]`),
//! using our shared `gfx::Canvas` renderer + synthesized audio cue (`sound.rs`),
//! with `org.freedesktop.Notifications` fallback when layer-shell is unavailable.

#![allow(dead_code)]

use crate::gfx::*;
use crate::settings::Settings;
use crate::{icons, media};
use std::ffi::CString;
use std::os::unix::io::{AsFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use wayland_client::protocol::{wl_buffer, wl_compositor, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

pub const SCREEN: &str = "OPENCLIP_SCREEN";
pub const PAD: f32 = 24.0;
pub const W: f32 = 264.0;
pub const H: f32 = 76.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Saved,
    Failed,
    Hotkey,
    Ready,
    Stopped,
    Again,
    Update,
    Filming,
    Filmed,
    FilmFull,
    FilmFailed,
    FilmKept,
}

impl Kind {
    pub fn from_arg(kind: &str) -> Self {
        match kind {
            "saved" => Kind::Saved,
            "failed" => Kind::Failed,
            "hotkey" => Kind::Hotkey,
            "stopped" => Kind::Stopped,
            "again" => Kind::Again,
            "update" => Kind::Update,
            "filming" => Kind::Filming,
            "filmed" => Kind::Filmed,
            "filmfull" => Kind::FilmFull,
            "filmfailed" => Kind::FilmFailed,
            "filmkept" => Kind::FilmKept,
            _ => Kind::Ready,
        }
    }

    pub fn is_bad(self) -> bool {
        matches!(self, Kind::Failed | Kind::Hotkey | Kind::Stopped | Kind::FilmFull | Kind::FilmFailed | Kind::FilmKept)
    }

    pub fn text(self, hotkey: &str, keys: &str, record: Option<&str>, len: Option<f64>) -> (String, String, &'static str) {
        match self {
            Kind::Saved => ("Clip saved".into(), len.map_or(String::new(), crate::ui::clock), icons::CHECK),
            Kind::Failed => ("Clip not saved".into(), "Check the save folder".into(), icons::ALERT_TRIANGLE),
            Kind::Hotkey => (format!("{hotkey} is in use"), "Choose another hotkey".into(), icons::KEYBOARD),
            Kind::Ready => ("Replay is on".into(), keys.to_string(), icons::PLAYER_RECORD),
            Kind::Stopped => ("Replay stopped".into(), "It starts again by itself".into(), icons::ALERT_TRIANGLE),
            Kind::Again => ("Replay is on again".into(), "The buffer starts from zero".into(), icons::PLAYER_RECORD),
            Kind::Update => ("Update available".into(), format!("Open OpenClip to get {hotkey}"), icons::DOWNLOAD),
            Kind::Filming => ("Recording started".into(), record.map_or("Stop it in OpenClip".into(), |k| format!("{k} stops it")), icons::PLAYER_RECORD),
            Kind::Filmed => ("Recording saved".into(), len.map_or(String::new(), crate::ui::clock), icons::CHECK),
            Kind::FilmFull => ("Recording stopped".into(), "It is saved. The disk is full".into(), icons::ALERT_TRIANGLE),
            Kind::FilmKept => ("Recording not ready yet".into(), "It is safe. OpenClip tries again".into(), icons::ALERT_TRIANGLE),
            Kind::FilmFailed => ("Recording not possible".into(), "Check the save folder".into(), icons::ALERT_TRIANGLE),
        }
    }
}

pub struct Toast {
    pub kind: Kind,
    pub img: Option<Img>,
    pub len: Option<f64>,
    pub hotkey: String,
    pub keys: String,
    pub record: Option<String>,
}

impl Toast {
    pub fn draw(&self, c: &mut Canvas) {
        let b = r(PAD, PAD, W, H);
        c.shadow(b, 12.0, 18.0, 0.55);
        c.fill_v(b, 12.0, C(0x1d1d1d, 1.0), C(0x121212, 1.0));
        let bad = self.kind.is_bad();
        if bad {
            c.edge(b, 12.0, C(RED.0, 0.75), C(RED.0, 0.30));
        } else {
            c.edge(b, 12.0, wa(0.24), wa(0.09));
        }
        let (title, sub, icon) = self.kind.text(&self.hotkey, &self.keys, self.record.as_deref(), self.len);
        let mut x = PAD + 10.0;
        if let (Kind::Saved | Kind::Filmed, Some(img)) = (self.kind, &self.img) {
            let t = r(x, PAD + 10.0, 100.0, 56.0);
            c.image(img, t, 6.0);
            c.edge(t, 6.0, wa(0.22), wa(0.10));
            x += 112.0;
        } else {
            let t = r(x, PAD + 14.0, 48.0, 48.0);
            if bad {
                c.fill(t, 10.0, C(0x351413, 1.0));
                c.ring(t.grow(-0.5), 9.5, C(RED.0, 0.4), 1.0);
            } else {
                c.sunk(t, 10.0);
            }
            c.icon(icon, t, 22.0, if bad { RED } else { WHITE });
            x += 62.0;
        }
        let right = PAD + W - 12.0;
        c.text(&title, r(x, PAD + 17.0, right - x, 22.0), 14.0, true, Al::L, TEXT);
        c.text(&sub, r(x, PAD + 38.0, right - x, 20.0), 12.0, false, Al::L, SUB);
    }
}

#[derive(Default)]
struct LayerState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    configured: bool,
    closed: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for LayerState {
    fn event(state: &mut Self, reg: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_compositor" => state.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_shm" => state.shm = Some(reg.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" => state.layer_shell = Some(reg.bind(name, version.min(4), qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for LayerState {
    fn event(_: &mut Self, _: &wl_compositor::WlCompositor, _: wl_compositor::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_surface::WlSurface, ()> for LayerState {
    fn event(_: &mut Self, _: &wl_surface::WlSurface, _: wl_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_region::WlRegion, ()> for LayerState {
    fn event(_: &mut Self, _: &wl_region::WlRegion, _: wl_region::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_shm::WlShm, ()> for LayerState {
    fn event(_: &mut Self, _: &wl_shm::WlShm, _: wl_shm::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_shm_pool::WlShmPool, ()> for LayerState {
    fn event(_: &mut Self, _: &wl_shm_pool::WlShmPool, _: wl_shm_pool::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_buffer::WlBuffer, ()> for LayerState {
    fn event(_: &mut Self, _: &wl_buffer::WlBuffer, _: wl_buffer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for LayerState {
    fn event(_: &mut Self, _: &zwlr_layer_shell_v1::ZwlrLayerShellV1, _: zwlr_layer_shell_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for LayerState {
    fn event(state: &mut Self, surf: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, event: zwlr_layer_surface_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                surf.ack_configure(serial);
                state.configured = true;
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

/// Show a 100% click-through Wayland layer-shell overlay on the Overlay layer.
fn show_layer_shell(toast: &Toast, corner: u32) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let mut eq = conn.new_event_queue();
    let qh = eq.handle();
    let display = conn.display();
    let _reg = display.get_registry(&qh, ());
    let mut st = LayerState::default();
    eq.roundtrip(&mut st).map_err(|e| e.to_string())?;

    let comp = st.compositor.clone().ok_or("no wl_compositor")?;
    let shm = st.shm.clone().ok_or("no wl_shm")?;
    let shell = st.layer_shell.clone().ok_or("no zwlr_layer_shell_v1")?;

    let pw = (W + 2.0 * PAD) as u32;
    let ph = (H + 2.0 * PAD) as u32;
    let mut canvas = Canvas::new(pw, ph, 1.0);
    canvas.clear(C(0, 0.0));
    toast.draw(&mut canvas);

    // Create memfd with premultiplied ARGB8888 (little-endian BGRA) for wl_shm
    let name = CString::new("openclip-toast").unwrap();
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err("memfd_create failed".into());
    }
    let ofd = unsafe { OwnedFd::from_raw_fd(fd) };
    let byte_len = (pw * ph * 4) as usize;
    unsafe {
        if libc::ftruncate(fd, byte_len as libc::off_t) != 0 {
            return Err("ftruncate failed".into());
        }
        let ptr = libc::mmap(std::ptr::null_mut(), byte_len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
        if ptr == libc::MAP_FAILED {
            return Err("mmap failed".into());
        }
        let dst = std::slice::from_raw_parts_mut(ptr as *mut u8, byte_len);
        // tiny-skia RGBA premultiplied -> Wayland ARGB8888 (B, G, R, A in memory on LE)
        for (d, s) in dst.chunks_exact_mut(4).zip(canvas.pm.data().chunks_exact(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
        libc::munmap(ptr, byte_len);
    }

    let surf = comp.create_surface(&qh, ());
    // Empty input region = 100% click-through to fullscreen games!
    let empty = comp.create_region(&qh, ());
    surf.set_input_region(Some(&empty));
    empty.destroy();

    let layer_surf = shell.get_layer_surface(&surf, None, zwlr_layer_shell_v1::Layer::Overlay, "openclip-toast".into(), &qh, ());
    let anchor = match corner {
        1 => zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left,
        2 => zwlr_layer_surface_v1::Anchor::Bottom | zwlr_layer_surface_v1::Anchor::Right,
        3 => zwlr_layer_surface_v1::Anchor::Bottom | zwlr_layer_surface_v1::Anchor::Left,
        _ => zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Right,
    };
    layer_surf.set_anchor(anchor);
    layer_surf.set_size(pw, ph);
    layer_surf.set_exclusive_zone(-1);
    layer_surf.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    layer_surf.set_margin(16, 16, 16, 16);
    surf.commit();

    let start = Instant::now();
    while !st.configured && !st.closed && start.elapsed() < Duration::from_secs(2) {
        let _ = eq.roundtrip(&mut st);
    }
    if !st.configured {
        return Err("layer surface never configured".into());
    }

    let pool = shm.create_pool(ofd.as_fd(), byte_len as i32, &qh, ());
    let buf = pool.create_buffer(0, pw as i32, ph as i32, (pw * 4) as i32, wl_shm::Format::Argb8888, &qh, ());
    surf.attach(Some(&buf), 0, 0);
    surf.damage_buffer(0, 0, pw as i32, ph as i32);
    surf.commit();
    let _ = conn.flush();

    let show_start = Instant::now();
    while !st.closed && show_start.elapsed() < Duration::from_secs(4) {
        let _ = eq.dispatch_pending(&mut st);
        std::thread::sleep(Duration::from_millis(50));
    }

    buf.destroy();
    pool.destroy();
    layer_surf.destroy();
    surf.destroy();
    let _ = conn.flush();
    Ok(())
}

pub fn run(kind_str: &str, path: Option<PathBuf>) {
    let kind = Kind::from_arg(kind_str);
    let s = Settings::load();
    let good = matches!(kind, Kind::Saved | Kind::Filmed);
    let always = matches!(kind, Kind::Hotkey | Kind::Stopped | Kind::Again | Kind::Update | Kind::FilmFull | Kind::FilmFailed | Kind::FilmKept);

    if s.sound && (good || matches!(kind, Kind::Failed | Kind::Stopped | Kind::FilmFull | Kind::FilmFailed | Kind::FilmKept)) {
        crate::sound::play(good, !s.popup && !always);
    }
    if !s.popup && !always {
        return;
    }

    let hotkey = path
        .as_ref()
        .filter(|_| matches!(kind, Kind::Hotkey | Kind::Update))
        .map_or_else(|| s.hotkey_name(), |p| p.display().to_string());
    let (img, len) = path.as_ref().filter(|_| good).map_or((None, None), |p| media::thumb(p, 200));

    let toast = Toast {
        kind,
        img,
        len,
        hotkey: hotkey.clone(),
        keys: s.keys_text(),
        record: s.record().map(|k| k.name()),
    };

    if show_layer_shell(&toast, s.corner).is_err() {
        // Fallback to org.freedesktop.Notifications
        let (title, sub, _) = kind.text(&hotkey, &toast.keys, toast.record.as_deref(), len);
        let c_title = CString::new(title).unwrap_or_default();
        let c_sub = CString::new(sub).unwrap_or_default();
        unsafe {
            crate::app::oc_kde_notify(c_title.as_ptr(), c_sub.as_ptr(), kind.is_bad() as i32);
        }
    }
}
