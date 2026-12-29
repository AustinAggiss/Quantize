//! Native 2D Canvas renderer built on `tiny-skia` + `ab_glyph` (embedded Funnel Display 400/600 & Tabler SVG icons).
//! Shared identically across the live Wayland/X11 window, click-through Wayland layer-shell toasts,
//! and headless `--shots` PNG verification.

#![allow(dead_code)]

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use std::collections::HashMap;
use std::path::Path;
use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop, LinearGradient, Paint, PathBuilder,
    Pixmap, PixmapPaint, PixmapRef, Point, Rect, SpreadMode, Stroke, StrokeDash, LineCap, LineJoin, Transform,
};

/// Colour: 0xRRGGBB and opacity.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct C(pub u32, pub f32);

pub const FRAME: C = C(0x080808, 1.0);
pub const PANEL: C = C(0x111111, 1.0);
pub const WELL: C = C(0x090909, 1.0);
pub const TEXT: C = C(0xf2f2f2, 1.0);
pub const SUB: C = C(0x9a9a9a, 1.0);
pub const DIM: C = C(0x6e6e6e, 1.0);
pub const WHITE: C = C(0xffffff, 1.0);
pub const INK: C = C(0x0a0a0a, 1.0);
pub const RED: C = C(0xff5c55, 1.0);

pub fn wa(a: f32) -> C {
    C(0xffffff, a)
}

pub fn mix(a: C, b: C, k: f32) -> C {
    let k = k.clamp(0.0, 1.0);
    let f = |s: u32| {
        let (x, y) = ((a.0 >> s & 255) as f32, (b.0 >> s & 255) as f32);
        ((x + (y - x) * k).round() as u32) << s
    };
    C(f(16) | f(8) | f(0), a.1 + (b.1 - a.1) * k)
}

pub static FONTS: [&[u8]; 2] = [
    include_bytes!("../assets/funnel-400.ttf"),
    include_bytes!("../assets/funnel-600.ttf"),
];

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct R {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub fn r(x: f32, y: f32, w: f32, h: f32) -> R {
    R { x, y, w, h }
}

impl R {
    pub fn has(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
    pub fn grow(&self, d: f32) -> R {
        r(self.x - d, self.y - d, self.w + 2.0 * d, self.h + 2.0 * d)
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Al {
    L,
    C,
    R,
}

/// Decoded RGBA image in memory.
#[derive(Clone)]
pub struct Img {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>, // RGBA straight alpha
}

/// Cached rasterized glyph alpha bitmap for fast integer blitting.
struct CachedGlyph {
    dx: i32,
    dy: i32,
    w: i32,
    h: i32,
    alpha: Vec<u8>,
}

pub struct Canvas {
    pub pm: Pixmap,
    pub scale: f32,
    font_reg: FontRef<'static>,
    font_bold: FontRef<'static>,
    alpha: f32,
    clip: Option<R>,
    clip_mask: Option<tiny_skia::Mask>,
    img_mask: Option<tiny_skia::Mask>,
    glyphs: HashMap<(bool, u16, u16), Option<CachedGlyph>>,
    icon_paths: HashMap<usize, Option<tiny_skia::Path>>,
}

fn color_of(c: C, mul_a: f32) -> Color {
    let r = ((c.0 >> 16) & 255) as f32 / 255.0;
    let g = ((c.0 >> 8) & 255) as f32 / 255.0;
    let b = (c.0 & 255) as f32 / 255.0;
    Color::from_rgba(r, g, b, (c.1 * mul_a).clamp(0.0, 1.0)).unwrap()
}

fn rounded_rect_path(b: R, rad: f32) -> Option<tiny_skia::Path> {
    if b.w <= 0.0 || b.h <= 0.0 {
        return None;
    }
    let rad = rad.min(b.w * 0.5).min(b.h * 0.5).max(0.0);
    let mut pb = PathBuilder::new();
    if rad <= 0.01 {
        pb.push_rect(Rect::from_xywh(b.x, b.y, b.w, b.h)?);
    } else {
        let (x, y, w, h) = (b.x, b.y, b.w, b.h);
        let k = rad * 0.55228475;
        pb.move_to(x + rad, y);
        pb.line_to(x + w - rad, y);
        pb.cubic_to(x + w - rad + k, y, x + w, y + rad - k, x + w, y + rad);
        pb.line_to(x + w, y + h - rad);
        pb.cubic_to(x + w, y + h - rad + k, x + w - rad + k, y + h, x + w - rad, y + h);
        pb.line_to(x + rad, y + h);
        pb.cubic_to(x + rad - k, y + h, x, y + h - rad + k, x, y + h - rad);
        pb.line_to(x, y + rad);
        pb.cubic_to(x, y + rad - k, x + rad - k, y, x + rad, y);
        pb.close();
    }
    pb.finish()
}

impl Canvas {
    pub fn new(w: u32, h: u32, scale: f32) -> Self {
        let pm = Pixmap::new(w.max(1), h.max(1)).unwrap();
        let font_reg = FontRef::try_from_slice(FONTS[0]).expect("funnel-400.ttf");
        let font_bold = FontRef::try_from_slice(FONTS[1]).expect("funnel-600.ttf");
        Canvas {
            pm,
            scale: scale.max(0.5),
            font_reg,
            font_bold,
            alpha: 1.0,
            clip: None,
            clip_mask: None,
            img_mask: None,
            glyphs: HashMap::with_capacity(512),
            icon_paths: HashMap::with_capacity(64),
        }
    }

    pub fn resize(&mut self, w: u32, h: u32, scale: f32) {
        let new_scale = scale.max(0.5);
        if (self.scale - new_scale).abs() > 0.01 {
            self.glyphs.clear();
        }
        self.scale = new_scale;
        if self.pm.width() != w.max(1) || self.pm.height() != h.max(1) {
            self.pm = Pixmap::new(w.max(1), h.max(1)).unwrap();
            self.clip_mask = None;
            self.img_mask = None;
        }
    }

    pub fn clear(&mut self, c: C) {
        self.pm.fill(color_of(c, 1.0));
    }

    pub fn set_alpha(&mut self, a: f32) {
        self.alpha = a.clamp(0.0, 1.0);
    }

    /// Set or clear clipping rect — builds/reuses ONE cached `tiny_skia::Mask` instead of allocating per draw call!
    pub fn set_clip(&mut self, c: Option<R>) {
        if self.clip == c && (c.is_none() || self.clip_mask.is_some()) {
            return;
        }
        self.clip = c;
        let Some(cl) = c else {
            return;
        };
        let sb = self.sc(cl);
        let (pw, ph) = (self.pm.width(), self.pm.height());
        let mask = self.clip_mask.get_or_insert_with(|| tiny_skia::Mask::new(pw, ph).unwrap());
        mask.clear();
        let x0 = (sb.x.floor() as i32).clamp(0, pw as i32) as usize;
        let y0 = (sb.y.floor() as i32).clamp(0, ph as i32) as usize;
        let x1 = (sb.right().ceil() as i32).clamp(0, pw as i32) as usize;
        let y1 = (sb.bottom().ceil() as i32).clamp(0, ph as i32) as usize;
        if x1 > x0 && y1 > y0 {
            let data = mask.data_mut();
            let pw_u = pw as usize;
            for y in y0..y1 {
                data[y * pw_u + x0..y * pw_u + x1].fill(255);
            }
        }
    }

    fn sc(&self, b: R) -> R {
        r(b.x * self.scale, b.y * self.scale, b.w * self.scale, b.h * self.scale)
    }

    pub fn fill(&mut self, b: R, rad: f32, c: C) {
        if c.1 * self.alpha <= 0.001 { return; }
        let sb = self.sc(b);
        if let Some(cl) = self.clip {
            let sc = self.sc(cl);
            if sb.right() <= sc.x || sb.x >= sc.right() || sb.bottom() <= sc.y || sb.y >= sc.bottom() {
                return;
            }
        }
        let Some(path) = rounded_rect_path(sb, rad * self.scale) else { return };
        let mut paint = Paint::default();
        paint.set_color(color_of(c, self.alpha));
        paint.anti_alias = true;
        let mask = if self.clip.is_some() { self.clip_mask.as_ref() } else { None };
        self.pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), mask);
    }

    pub fn fill_v(&mut self, b: R, rad: f32, top: C, bot: C) {
        let sb = self.sc(b);
        let Some(path) = rounded_rect_path(sb, rad * self.scale) else { return };
        let stops = vec![
            GradientStop::new(0.0, color_of(top, self.alpha)),
            GradientStop::new(1.0, color_of(bot, self.alpha)),
        ];
        let Some(shader) = LinearGradient::new(
            Point::from_xy(sb.x, sb.y),
            Point::from_xy(sb.x, sb.y + sb.h),
            stops,
            SpreadMode::Pad,
            Transform::identity(),
        ) else { return };
        let mut paint = Paint { shader, anti_alias: true, ..Default::default() };
        paint.anti_alias = true;
        let mask = if self.clip.is_some() { self.clip_mask.as_ref() } else { None };
        self.pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), mask);
    }

    pub fn ring(&mut self, b: R, rad: f32, c: C, w: f32) {
        if c.1 * self.alpha <= 0.001 { return; }
        let sb = self.sc(b);
        if let Some(cl) = self.clip {
            let sc = self.sc(cl);
            if sb.right() <= sc.x || sb.x >= sc.right() || sb.bottom() <= sc.y || sb.y >= sc.bottom() {
                return;
            }
        }
        let Some(path) = rounded_rect_path(sb, rad * self.scale) else { return };
        let mut paint = Paint::default();
        paint.set_color(color_of(c, self.alpha));
        paint.anti_alias = true;
        let stroke = Stroke { width: (w * self.scale).max(1.0), ..Default::default() };
        let mask = if self.clip.is_some() { self.clip_mask.as_ref() } else { None };
        self.pm.stroke_path(&path, &paint, &stroke, Transform::identity(), mask);
    }

    pub fn edge(&mut self, b: R, rad: f32, top: C, bot: C) {
        let sb = self.sc(b.grow(-0.5));
        let Some(path) = rounded_rect_path(sb, (rad - 0.5).max(0.0) * self.scale) else { return };
        let stops = vec![
            GradientStop::new(0.0, color_of(top, self.alpha)),
            GradientStop::new(1.0, color_of(bot, self.alpha)),
        ];
        let Some(shader) = LinearGradient::new(
            Point::from_xy(sb.x, sb.y),
            Point::from_xy(sb.x, sb.y + sb.h),
            stops,
            SpreadMode::Pad,
            Transform::identity(),
        ) else { return };
        let paint = Paint { shader, anti_alias: true, ..Default::default() };
        let stroke = Stroke { width: self.scale.max(1.0), ..Default::default() };
        let mask = if self.clip.is_some() { self.clip_mask.as_ref() } else { None };
        self.pm.stroke_path(&path, &paint, &stroke, Transform::identity(), mask);
    }

    pub fn shadow(&mut self, b: R, rad: f32, blur: f32, a: f32) {
        for i in 1..=2 {
            let f = i as f32 / 2.0;
            let grow = blur * 0.42 * f;
            self.fill(r(b.x - grow, b.y - grow * 0.4 + 3.0 * f, b.w + 2.0 * grow, b.h + 2.0 * grow), rad + grow * 0.5, C(0x000000, a * 0.24 * (1.2 - f * 0.5)));
        }
    }

    pub fn sunk(&mut self, b: R, rad: f32) {
        self.fill(b, rad, WELL);
        self.edge(b, rad, C(0x000000, 0.45), wa(0.08));
    }

    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, c: C, w: f32) {
        let mut pb = PathBuilder::new();
        pb.move_to(x0 * self.scale, y0 * self.scale);
        pb.line_to(x1 * self.scale, y1 * self.scale);
        let Some(path) = pb.finish() else { return };
        let mut paint = Paint::default();
        paint.set_color(color_of(c, self.alpha));
        paint.anti_alias = true;
        let stroke = Stroke {
            width: (w * self.scale).max(1.0),
            line_cap: LineCap::Round,
            ..Default::default()
        };
        let mask = if self.clip.is_some() { self.clip_mask.as_ref() } else { None };
        self.pm.stroke_path(&path, &paint, &stroke, Transform::identity(), mask);
    }

    pub fn dashed_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, c: C, w: f32) {
        let mut pb = PathBuilder::new();
        pb.move_to(x0 * self.scale, y0 * self.scale);
        pb.line_to(x1 * self.scale, y1 * self.scale);
        let Some(path) = pb.finish() else { return };
        let mut paint = Paint::default();
        paint.set_color(color_of(c, self.alpha));
        paint.anti_alias = true;
        let stroke = Stroke {
            width: (w * self.scale).max(1.0),
            dash: StrokeDash::new(vec![4.0 * self.scale, 4.0 * self.scale], 0.0),
            ..Default::default()
        };
        let mask = if self.clip.is_some() { self.clip_mask.as_ref() } else { None };
        self.pm.stroke_path(&path, &paint, &stroke, Transform::identity(), mask);
    }

    pub fn circle(&mut self, cx: f32, cy: f32, rad: f32, c: C) {
        if let Some(cl) = self.clip {
            if cx + rad < cl.x || cx - rad > cl.right() || cy + rad < cl.y || cy - rad > cl.bottom() {
                return;
            }
        }
        if let Some(path) = PathBuilder::from_circle(cx * self.scale, cy * self.scale, rad * self.scale) {
            let mut paint = Paint::default();
            paint.set_color(color_of(c, self.alpha));
            paint.anti_alias = true;
            let mask = if self.clip.is_some() { self.clip_mask.as_ref() } else { None };
            self.pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), mask);
        }
    }

    /// Draw an RGBA image scaled & rounded into `b` without per-frame full-screen mask allocations.
    pub fn image(&mut self, img: &Img, b: R, rad: f32) {
        if img.w == 0 || img.h == 0 || b.w <= 0.0 || b.h <= 0.0 {
            return;
        }
        let sb = self.sc(b);
        if let Some(cl) = self.clip {
            let sc = self.sc(cl);
            if sb.right() <= sc.x || sb.x >= sc.right() || sb.bottom() <= sc.y || sb.y >= sc.bottom() {
                return;
            }
        }
        let has_alpha = img.px.chunks_exact(4).take(64).any(|p| p[3] < 255)
            || img.px.last().is_some_and(|&a| a < 255);
        let premul_owned;
        let src_bytes: &[u8] = if has_alpha {
            let mut p = img.px.clone();
            for px in p.chunks_exact_mut(4) {
                let a = px[3] as u32;
                if a < 255 {
                    px[0] = (px[0] as u32 * a / 255) as u8;
                    px[1] = (px[1] as u32 * a / 255) as u8;
                    px[2] = (px[2] as u32 * a / 255) as u8;
                }
            }
            premul_owned = p;
            &premul_owned
        } else {
            &img.px
        };
        let Some(src) = PixmapRef::from_bytes(src_bytes, img.w, img.h) else { return };
        let sx = sb.w / img.w as f32;
        let sy = sb.h / img.h as f32;
        let tf = Transform::from_scale(sx, sy).post_translate(sb.x, sb.y);
        let paint = PixmapPaint {
            opacity: self.alpha,
            quality: FilterQuality::Bilinear,
            ..Default::default()
        };
        if rad <= 0.5 {
            let mask = if self.clip.is_some() { self.clip_mask.as_ref() } else { None };
            self.pm.draw_pixmap(0, 0, src, &paint, tf, mask);
            return;
        }
        let (pw, ph) = (self.pm.width(), self.pm.height());
        let sc_clip = self.clip.map(|cl| self.sc(cl));
        let sc_rad = rad * self.scale;
        let mask = self.img_mask.get_or_insert_with(|| tiny_skia::Mask::new(pw, ph).unwrap());
        let x0 = (sb.x.floor() as i32 - 2).clamp(0, pw as i32) as usize;
        let y0 = (sb.y.floor() as i32 - 2).clamp(0, ph as i32) as usize;
        let x1 = (sb.right().ceil() as i32 + 2).clamp(0, pw as i32) as usize;
        let y1 = (sb.bottom().ceil() as i32 + 2).clamp(0, ph as i32) as usize;
        if x1 > x0 && y1 > y0 {
            let mdata = mask.data_mut();
            let pw_u = pw as usize;
            for y in y0..y1 {
                mdata[y * pw_u + x0..y * pw_u + x1].fill(0);
            }
        }
        if let Some(p) = rounded_rect_path(sb, sc_rad) {
            mask.fill_path(&p, FillRule::Winding, true, Transform::identity());
            if let Some(sc) = sc_clip {
                let cy0 = (sc.y.floor() as i32).clamp(0, ph as i32) as usize;
                let cy1 = (sc.bottom().ceil() as i32).clamp(0, ph as i32) as usize;
                let mdata = mask.data_mut();
                let pw_u = pw as usize;
                for y in y0..y1 {
                    if y < cy0 || y >= cy1 {
                        mdata[y * pw_u + x0..y * pw_u + x1].fill(0);
                    }
                }
            }
        }
        self.pm.draw_pixmap(0, 0, src, &paint, tf, self.img_mask.as_ref());
    }

    /// Draw raw premultiplied RGBA pixels (used by `dust::Dust` and `Snip`).
    pub fn pixels(&mut self, buf: &[u8], w: usize, h: usize, b: R) {
        if w == 0 || h == 0 || buf.len() < w * h * 4 {
            return;
        }
        let Some(src) = PixmapRef::from_bytes(&buf[..w * h * 4], w as u32, h as u32) else { return };
        let sb = self.sc(b);
        let tf = Transform::from_scale(sb.w / w as f32, sb.h / h as f32).post_translate(sb.x, sb.y);
        let paint = PixmapPaint {
            opacity: self.alpha,
            quality: FilterQuality::Bilinear,
            ..Default::default()
        };
        let mask = if self.clip.is_some() { self.clip_mask.as_ref() } else { None };
        self.pm.draw_pixmap(0, 0, src, &paint, tf, mask);
    }

    /// Measure text width in logical pixels.
    pub fn measure(&self, text: &str, size: f32, bold: bool) -> f32 {
        let font = if bold { &self.font_bold } else { &self.font_reg };
        let scaled = font.as_scaled(PxScale::from(size));
        let mut w = 0.0f32;
        let mut prev = None;
        for ch in text.chars() {
            let gid = font.glyph_id(ch);
            if let Some(p) = prev {
                w += scaled.kern(p, gid);
            }
            w += scaled.h_advance(gid);
            prev = Some(gid);
        }
        w
    }

    /// Draw single-line text aligned inside `b` with glyph caching & fast integer alpha blitting.
    pub fn text(&mut self, text: &str, b: R, size: f32, bold: bool, align: Al, c: C) {
        if text.is_empty() || c.1 * self.alpha <= 0.001 || b.w <= 1.0 {
            return;
        }
        let sb = self.sc(b);
        let clip_rect = self.clip.map(|cl| self.sc(cl));
        if let Some(cl) = clip_rect {
            if sb.right() <= cl.x || sb.x >= cl.right() || sb.bottom() <= cl.y || sb.y >= cl.bottom() {
                return;
            }
        }
        let px_size = (size * self.scale).max(4.0);
        let size_q = (px_size * 4.0).round() as u16;
        let px_scale = PxScale::from(size_q as f32 * 0.25);
        let font = if bold { self.font_bold.clone() } else { self.font_reg.clone() };
        let scaled = font.as_scaled(px_scale);

        let max_w = sb.w;
        let measure_px = |s: &str| -> f32 {
            let mut w = 0.0f32;
            let mut prev = None;
            for ch in s.chars() {
                let g = font.glyph_id(ch);
                if let Some(p) = prev { w += scaled.kern(p, g); }
                w += scaled.h_advance(g);
                prev = Some(g);
            }
            w
        };
        let mut display = text.to_string();
        let mut tw = measure_px(&display);
        if tw > max_w && max_w > 12.0 {
            let ell = "…";
            let ew = measure_px(ell);
            let mut chars: Vec<char> = display.chars().collect();
            while !chars.is_empty() {
                chars.pop();
                let cand: String = chars.iter().collect();
                let cw = measure_px(&cand) + ew;
                if cw <= max_w {
                    display = format!("{cand}{ell}");
                    tw = cw;
                    break;
                }
            }
        }

        let mut pen_x = match align {
            Al::L => sb.x,
            Al::C => sb.x + (sb.w - tw) * 0.5,
            Al::R => sb.x + sb.w - tw,
        };
        let baseline_y = (sb.y + (sb.h + scaled.ascent() + scaled.descent()) * 0.5).round() as i32;

        let cr = ((c.0 >> 16) & 255) as u32;
        let cg = ((c.0 >> 8) & 255) as u32;
        let cb = (c.0 & 255) as u32;
        let ca = ((c.1 * self.alpha).clamp(0.0, 1.0) * 255.0).round() as u32;
        if ca == 0 { return; }

        let pm_w = self.pm.width() as i32;
        let pm_h = self.pm.height() as i32;
        let (cx0, cy0, cx1, cy1) = match clip_rect {
            Some(cl) => (
                (cl.x.floor() as i32).clamp(0, pm_w),
                (cl.y.floor() as i32).clamp(0, pm_h),
                (cl.right().ceil() as i32).clamp(0, pm_w),
                (cl.bottom().ceil() as i32).clamp(0, pm_h),
            ),
            None => (0, 0, pm_w, pm_h),
        };
        if cx1 <= cx0 || cy1 <= cy0 { return; }

        for ch in display.chars() {
            let gid = font.glyph_id(ch);
            let key = (bold, size_q, gid.0);
            if !self.glyphs.contains_key(&key) {
                let g = gid.with_scale_and_position(px_scale, ab_glyph::point(0.0, 0.0));
                let entry = font.outline_glyph(g).map(|outlined| {
                    let bb = outlined.px_bounds();
                    let w = (bb.width().ceil() as i32).max(1);
                    let h = (bb.height().ceil() as i32).max(1);
                    let mut alpha = vec![0u8; (w * h) as usize];
                    outlined.draw(|gx, gy, cov| {
                        let a = (cov * 255.0).round().clamp(0.0, 255.0) as u8;
                        let ix = gx as i32;
                        let iy = gy as i32;
                        if ix >= 0 && iy >= 0 && ix < w && iy < h {
                            alpha[(iy * w + ix) as usize] = a;
                        }
                    });
                    CachedGlyph { dx: bb.min.x.floor() as i32, dy: bb.min.y.floor() as i32, w, h, alpha }
                });
                self.glyphs.insert(key, entry);
            }
        }

        let data = self.pm.data_mut();
        let pm_w_u = pm_w as usize;
        let mut prev = None;
        for ch in display.chars() {
            let gid = font.glyph_id(ch);
            if let Some(p) = prev {
                pen_x += scaled.kern(p, gid);
            }
            if let Some(Some(cg_bm)) = self.glyphs.get(&(bold, size_q, gid.0)) {
                let ox = pen_x.round() as i32 + cg_bm.dx;
                let oy = baseline_y + cg_bm.dy;
                let y_start = (cy0 - oy).max(0);
                let y_end = (cy1 - oy).min(cg_bm.h);
                let x_start = (cx0 - ox).max(0);
                let x_end = (cx1 - ox).min(cg_bm.w);
                for gy in y_start..y_end {
                    let py = (oy + gy) as usize;
                    let src_row = (gy * cg_bm.w) as usize;
                    let dst_row = py * pm_w_u;
                    for gx in x_start..x_end {
                        let cov = cg_bm.alpha[src_row + gx as usize] as u32;
                        if cov == 0 { continue; }
                        let a = (cov * ca + 127) / 255;
                        if a == 0 { continue; }
                        let inv = 255 - a;
                        let idx = (dst_row + (ox + gx) as usize) * 4;
                        data[idx]     = ((cr * a + data[idx] as u32 * inv + 127) / 255) as u8;
                        data[idx + 1] = ((cg * a + data[idx + 1] as u32 * inv + 127) / 255) as u8;
                        data[idx + 2] = ((cb * a + data[idx + 2] as u32 * inv + 127) / 255) as u8;
                        data[idx + 3] = ((255 * a + data[idx + 3] as u32 * inv + 127) / 255) as u8;
                    }
                }
            }
            pen_x += scaled.h_advance(gid);
            prev = Some(gid);
        }
    }

    /// Render a Tabler 24x24 SVG path icon centered in `b` at logical size `size`.
    pub fn icon(&mut self, svg_d: &str, b: R, size: f32, c: C) {
        self.icon_ex(svg_d, b, size, c, false);
    }

    pub fn icon_filled(&mut self, svg_d: &str, b: R, size: f32, c: C) {
        self.icon_ex(svg_d, b, size, c, true);
    }

    fn icon_ex(&mut self, svg_d: &str, b: R, size: f32, c: C, filled: bool) {
        if c.1 * self.alpha <= 0.001 { return; }
        let sb = self.sc(b);
        if let Some(cl) = self.clip {
            let sc = self.sc(cl);
            if sb.right() <= sc.x || sb.x >= sc.right() || sb.bottom() <= sc.y || sb.y >= sc.bottom() {
                return;
            }
        }
        let key = svg_d.as_ptr() as usize;
        if !self.icon_paths.contains_key(&key) {
            self.icon_paths.insert(key, parse_svg_path(svg_d));
        }
        let Some(Some(path)) = self.icon_paths.get(&key) else { return };
        let s = (size / 24.0) * self.scale;
        let ox = (b.x + (b.w - size) * 0.5) * self.scale;
        let oy = (b.y + (b.h - size) * 0.5) * self.scale;
        let tf = Transform::from_scale(s, s).post_translate(ox, oy);
        let mut paint = Paint::default();
        paint.set_color(color_of(c, self.alpha));
        paint.anti_alias = true;
        let mask = if self.clip.is_some() { self.clip_mask.as_ref() } else { None };
        if filled {
            self.pm.fill_path(path, &paint, FillRule::Winding, tf, mask);
        } else {
            let stroke = Stroke {
                width: 2.0,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Default::default()
            };
            self.pm.stroke_path(path, &paint, &stroke, tf, mask);
        }
    }

    /// Export current canvas as PNG (used by `--shots`).
    pub fn save_png(&self, path: &Path) -> std::io::Result<()> {
        if let Some(p) = path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let f = std::fs::File::create(path)?;
        let mut enc = png::Encoder::new(std::io::BufWriter::new(f), self.pm.width(), self.pm.height());
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| std::io::Error::other(e.to_string()))?;
        // Un-premultiply RGBA for clean PNG output
        let src = self.pm.data();
        let mut out = vec![0u8; src.len()];
        for (d, s) in out.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            let a = s[3] as u32;
            if a == 0 {
                d.copy_from_slice(&[0, 0, 0, 0]);
            } else if a == 255 {
                d.copy_from_slice(s);
            } else {
                d[0] = ((s[0] as u32 * 255) / a).min(255) as u8;
                d[1] = ((s[1] as u32 * 255) / a).min(255) as u8;
                d[2] = ((s[2] as u32 * 255) / a).min(255) as u8;
                d[3] = s[3];
            }
        }
        writer.write_image_data(&out).map_err(|e| std::io::Error::other(e.to_string()))
    }

    /// Convert tiny-skia RGBA buffer into softbuffer XRGB `u32` pixels (`0x00RRGGBB`).
    pub fn blit_to_xrgb(&self, dst: &mut [u32]) {
        let src = self.pm.data();
        for (out, px) in dst.iter_mut().zip(src.chunks_exact(4)) {
            *out = ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | (px[2] as u32);
        }
    }

    /// Copy out a rectangular region in premultiplied RGBA (for `dust::Piece` / `Snip`).
    pub fn grab_piece(&self, b: R) -> (Vec<u8>, usize, usize) {
        let sb = self.sc(b);
        let x0 = (sb.x.max(0.0) as usize).min(self.pm.width() as usize);
        let y0 = (sb.y.max(0.0) as usize).min(self.pm.height() as usize);
        let x1 = (sb.right().ceil().max(0.0) as usize).min(self.pm.width() as usize);
        let y1 = (sb.bottom().ceil().max(0.0) as usize).min(self.pm.height() as usize);
        let (w, h) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
        let mut px = vec![0u8; w * h * 4];
        let pw = self.pm.width() as usize;
        let src = self.pm.data();
        for j in 0..h {
            let s = ((y0 + j) * pw + x0) * 4;
            let d = j * w * 4;
            px[d..d + w * 4].copy_from_slice(&src[s..s + w * 4]);
        }
        (px, w, h)
    }
}

/// Minimal SVG path parser covering all Tabler icon commands (`M m L l H h V v C c A a Z z`).
fn parse_svg_path(d: &str) -> Option<tiny_skia::Path> {
    let mut pb = PathBuilder::new();
    let bytes = d.as_bytes();
    let mut i = 0;
    let mut cmd = b'M';
    let (mut cx, mut cy) = (0.0f32, 0.0f32);
    let (mut sx, mut sy) = (0.0f32, 0.0f32);

    let skip = |i: &mut usize| {
        while *i < bytes.len() && (bytes[*i].is_ascii_whitespace() || bytes[*i] == b',') {
            *i += 1;
        }
    };
    let next_num = |i: &mut usize| -> Option<f32> {
        skip(i);
        let start = *i;
        if *i < bytes.len() && (bytes[*i] == b'-' || bytes[*i] == b'+') {
            *i += 1;
        }
        let mut dot = false;
        while *i < bytes.len() {
            let b = bytes[*i];
            if b.is_ascii_digit() {
                *i += 1;
            } else if b == b'.' && !dot {
                dot = true;
                *i += 1;
            } else {
                break;
            }
        }
        if *i == start { return None; }
        std::str::from_utf8(&bytes[start..*i]).ok()?.parse().ok()
    };

    while { skip(&mut i); i < bytes.len() } {
        if bytes[i].is_ascii_alphabetic() {
            cmd = bytes[i];
            i += 1;
            if cmd == b'Z' || cmd == b'z' {
                pb.close();
                cx = sx;
                cy = sy;
                continue;
            }
        }
        match cmd {
            b'M' | b'm' => {
                let (Some(x), Some(y)) = (next_num(&mut i), next_num(&mut i)) else { break };
                if cmd == b'm' { cx += x; cy += y; } else { cx = x; cy = y; }
                sx = cx; sy = cy;
                pb.move_to(cx, cy);
                cmd = if cmd == b'm' { b'l' } else { b'L' };
            }
            b'L' | b'l' => {
                let (Some(x), Some(y)) = (next_num(&mut i), next_num(&mut i)) else { break };
                if cmd == b'l' { cx += x; cy += y; } else { cx = x; cy = y; }
                pb.line_to(cx, cy);
            }
            b'H' | b'h' => {
                let Some(x) = next_num(&mut i) else { break };
                cx = if cmd == b'h' { cx + x } else { x };
                pb.line_to(cx, cy);
            }
            b'V' | b'v' => {
                let Some(y) = next_num(&mut i) else { break };
                cy = if cmd == b'v' { cy + y } else { y };
                pb.line_to(cx, cy);
            }
            b'C' | b'c' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    next_num(&mut i), next_num(&mut i), next_num(&mut i),
                    next_num(&mut i), next_num(&mut i), next_num(&mut i),
                ) else { break };
                if cmd == b'c' {
                    pb.cubic_to(cx + x1, cy + y1, cx + x2, cy + y2, cx + x, cy + y);
                    cx += x; cy += y;
                } else {
                    pb.cubic_to(x1, y1, x2, y2, x, y);
                    cx = x; cy = y;
                }
            }
            b'A' | b'a' => {
                let (Some(rx), Some(ry), Some(rot), Some(large), Some(sweep), Some(x), Some(y)) = (
                    next_num(&mut i), next_num(&mut i), next_num(&mut i),
                    next_num(&mut i), next_num(&mut i), next_num(&mut i), next_num(&mut i),
                ) else { break };
                let (nx, ny) = if cmd == b'a' { (cx + x, cy + y) } else { (x, y) };
                svg_arc_to_cubic(&mut pb, cx, cy, rx.abs(), ry.abs(), rot, large != 0.0, sweep != 0.0, nx, ny);
                cx = nx; cy = ny;
            }
            _ => break,
        }
    }
    pb.finish()
}

/// Convert SVG endpoint-parameterized arc into smooth cubic Bezier segments.
fn svg_arc_to_cubic(pb: &mut PathBuilder, x1: f32, y1: f32, mut rx: f32, mut ry: f32, rot_deg: f32, large: bool, sweep: bool, x2: f32, y2: f32) {
    if (x1 - x2).abs() < 1e-4 && (y1 - y2).abs() < 1e-4 {
        return;
    }
    if rx < 1e-4 || ry < 1e-4 {
        pb.line_to(x2, y2);
        return;
    }
    let phi = rot_deg.to_radians();
    let (sin_p, cos_p) = phi.sin_cos();
    let dx2 = (x1 - x2) * 0.5;
    let dy2 = (y1 - y2) * 0.5;
    let x1p = cos_p * dx2 + sin_p * dy2;
    let y1p = -sin_p * dx2 + cos_p * dy2;

    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }
    let num = (rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p).max(0.0);
    let den = (rx * rx * y1p * y1p + ry * ry * x1p * x1p).max(1e-6);
    let sign = if large == sweep { -1.0 } else { 1.0 };
    let coef = sign * (num / den).sqrt();
    let cxp = coef * (rx * y1p / ry);
    let cyp = coef * (-ry * x1p / rx);
    let cx = cos_p * cxp - sin_p * cyp + (x1 + x2) * 0.5;
    let cy = sin_p * cxp + cos_p * cyp + (y1 + y2) * 0.5;

    let angle = |ux: f32, uy: f32, vx: f32, vy: f32| -> f32 {
        let dot = ux * vx + uy * vy;
        let mag = ((ux * ux + uy * uy) * (vx * vx + vy * vy)).sqrt().max(1e-6);
        let c = (dot / mag).clamp(-1.0, 1.0).acos();
        if ux * vy - uy * vx < 0.0 { -c } else { c }
    };
    let theta1 = angle(1.0, 0.0, (x1p - cxp) / rx, (y1p - cyp) / ry);
    let mut dtheta = angle((x1p - cxp) / rx, (y1p - cyp) / ry, (-x1p - cxp) / rx, (-y1p - cyp) / ry);
    if !sweep && dtheta > 0.0 { dtheta -= std::f32::consts::TAU; }
    if sweep && dtheta < 0.0 { dtheta += std::f32::consts::TAU; }

    let segs = ((dtheta.abs() / (std::f32::consts::FRAC_PI_2)).ceil() as usize).max(1);
    let delta = dtheta / segs as f32;
    let alpha = (4.0 / 3.0) * (delta * 0.25).tan();
    for s in 0..segs {
        let t1 = theta1 + s as f32 * delta;
        let t2 = t1 + delta;
        let (s1, c1) = t1.sin_cos();
        let (s2, c2) = t2.sin_cos();
        let pt = |x: f32, y: f32| (cos_p * x - sin_p * y + cx, sin_p * x + cos_p * y + cy);
        let (p1x, p1y) = pt(rx * (c1 - alpha * s1), ry * (s1 + alpha * c1));
        let (p2x, p2y) = pt(rx * (c2 + alpha * s2), ry * (s2 - alpha * c2));
        let (ex, ey) = pt(rx * c2, ry * s2);
        pb.cubic_to(p1x, p1y, p2x, p2y, ex, ey);
    }
}
