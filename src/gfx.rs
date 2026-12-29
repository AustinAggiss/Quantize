//! Native 2D Canvas renderer built on `tiny-skia` + `ab_glyph` (embedded Funnel Display 400/600 & Tabler SVG icons).
//! Shared identically across the live Wayland/X11 window, click-through Wayland layer-shell toasts,
//! and headless `--shots` PNG verification.

#![allow(dead_code)]

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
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

pub struct Canvas {
    pub pm: Pixmap,
    pub scale: f32,
    font_reg: FontRef<'static>,
    font_bold: FontRef<'static>,
    alpha: f32,
    clip: Option<R>,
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
        Canvas { pm, scale: scale.max(0.5), font_reg, font_bold, alpha: 1.0, clip: None }
    }

    pub fn resize(&mut self, w: u32, h: u32, scale: f32) {
        self.scale = scale.max(0.5);
        if self.pm.width() != w.max(1) || self.pm.height() != h.max(1) {
            self.pm = Pixmap::new(w.max(1), h.max(1)).unwrap();
        }
    }

    pub fn clear(&mut self, c: C) {
        self.pm.fill(color_of(c, 1.0));
    }

    pub fn set_alpha(&mut self, a: f32) {
        self.alpha = a.clamp(0.0, 1.0);
    }

    pub fn set_clip(&mut self, c: Option<R>) {
        self.clip = c;
    }

    fn sc(&self, b: R) -> R {
        r(b.x * self.scale, b.y * self.scale, b.w * self.scale, b.h * self.scale)
    }

    fn mask_for_clip(&self) -> Option<tiny_skia::Mask> {
        let cl = self.clip?;
        let sb = self.sc(cl);
        let mut mask = tiny_skia::Mask::new(self.pm.width(), self.pm.height())?;
        if let Some(path) = rounded_rect_path(sb, 0.0) {
            mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
            Some(mask)
        } else {
            None
        }
    }

    pub fn fill(&mut self, b: R, rad: f32, c: C) {
        if c.1 * self.alpha <= 0.001 { return; }
        let sb = self.sc(b);
        let Some(path) = rounded_rect_path(sb, rad * self.scale) else { return };
        let mut paint = Paint::default();
        paint.set_color(color_of(c, self.alpha));
        paint.anti_alias = true;
        let mask = self.mask_for_clip();
        self.pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), mask.as_ref());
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
        let mask = self.mask_for_clip();
        self.pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), mask.as_ref());
    }

    pub fn ring(&mut self, b: R, rad: f32, c: C, w: f32) {
        if c.1 * self.alpha <= 0.001 { return; }
        let sb = self.sc(b);
        let Some(path) = rounded_rect_path(sb, rad * self.scale) else { return };
        let mut paint = Paint::default();
        paint.set_color(color_of(c, self.alpha));
        paint.anti_alias = true;
        let stroke = Stroke { width: (w * self.scale).max(1.0), ..Default::default() };
        let mask = self.mask_for_clip();
        self.pm.stroke_path(&path, &paint, &stroke, Transform::identity(), mask.as_ref());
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
        let mask = self.mask_for_clip();
        self.pm.stroke_path(&path, &paint, &stroke, Transform::identity(), mask.as_ref());
    }

    pub fn shadow(&mut self, b: R, rad: f32, blur: f32, a: f32) {
        for i in 1..=4 {
            let f = i as f32 / 4.0;
            let grow = blur * 0.45 * f;
            self.fill(r(b.x - grow, b.y - grow * 0.5 + 3.0 * f, b.w + 2.0 * grow, b.h + 2.0 * grow), rad + grow * 0.5, C(0x000000, a * 0.16 * (1.1 - f)));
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
        let mask = self.mask_for_clip();
        self.pm.stroke_path(&path, &paint, &stroke, Transform::identity(), mask.as_ref());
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
        let mask = self.mask_for_clip();
        self.pm.stroke_path(&path, &paint, &stroke, Transform::identity(), mask.as_ref());
    }

    pub fn circle(&mut self, cx: f32, cy: f32, rad: f32, c: C) {
        if let Some(path) = PathBuilder::from_circle(cx * self.scale, cy * self.scale, rad * self.scale) {
            let mut paint = Paint::default();
            paint.set_color(color_of(c, self.alpha));
            paint.anti_alias = true;
            let mask = self.mask_for_clip();
            self.pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), mask.as_ref());
        }
    }

    /// Draw a straight-alpha RGBA image scaled & rounded into `b`.
    pub fn image(&mut self, img: &Img, b: R, rad: f32) {
        if img.w == 0 || img.h == 0 || b.w <= 0.0 || b.h <= 0.0 {
            return;
        }
        // Premultiply RGBA for tiny-skia
        let mut premul = img.px.clone();
        for px in premul.chunks_exact_mut(4) {
            let a = px[3] as u32;
            if a < 255 {
                px[0] = (px[0] as u32 * a / 255) as u8;
                px[1] = (px[1] as u32 * a / 255) as u8;
                px[2] = (px[2] as u32 * a / 255) as u8;
            }
        }
        let Some(src) = PixmapRef::from_bytes(&premul, img.w, img.h) else { return };
        let sb = self.sc(b);
        let sx = sb.w / img.w as f32;
        let sy = sb.h / img.h as f32;
        let tf = Transform::from_scale(sx, sy).post_translate(sb.x, sb.y);
        let paint = PixmapPaint {
            opacity: self.alpha,
            quality: FilterQuality::Bilinear,
            ..Default::default()
        };
        let mut mask = tiny_skia::Mask::new(self.pm.width(), self.pm.height());
        if let Some(ref mut m) = mask {
            if let Some(p) = rounded_rect_path(sb, rad * self.scale) {
                m.fill_path(&p, FillRule::Winding, true, Transform::identity());
            }
        }
        self.pm.draw_pixmap(0, 0, src, &paint, tf, mask.as_ref());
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
        let mask = self.mask_for_clip();
        self.pm.draw_pixmap(0, 0, src, &paint, tf, mask.as_ref());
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

    /// Draw single-line text aligned inside `b` with ellipsis truncation when exceeding `b.w`.
    pub fn text(&mut self, text: &str, b: R, size: f32, bold: bool, align: Al, c: C) {
        if text.is_empty() || c.1 * self.alpha <= 0.001 || b.w <= 1.0 {
            return;
        }
        let font = if bold { &self.font_bold } else { &self.font_reg };
        let px_scale = PxScale::from(size * self.scale);
        let scaled = font.as_scaled(px_scale);

        // Truncate with ellipsis if wider than b.w
        let max_w = b.w * self.scale;
        let mut display = text.to_string();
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

        let sx = b.x * self.scale;
        let sy = b.y * self.scale;
        let sw = b.w * self.scale;
        let sh = b.h * self.scale;
        let mut pen_x = match align {
            Al::L => sx,
            Al::C => sx + (sw - tw) * 0.5,
            Al::R => sx + sw - tw,
        };
        let baseline_y = sy + (sh + scaled.ascent() + scaled.descent()) * 0.5;

        let cr = ((c.0 >> 16) & 255) as f32;
        let cg = ((c.0 >> 8) & 255) as f32;
        let cb = (c.0 & 255) as f32;
        let ca = (c.1 * self.alpha).clamp(0.0, 1.0);

        let pm_w = self.pm.width() as i32;
        let pm_h = self.pm.height() as i32;
        let clip_rect = self.clip.map(|cl| self.sc(cl));
        let data = self.pm.data_mut();

        let mut prev = None;
        for ch in display.chars() {
            let gid = font.glyph_id(ch);
            if let Some(p) = prev {
                pen_x += scaled.kern(p, gid);
            }
            let glyph = gid.with_scale_and_position(px_scale, ab_glyph::point(pen_x, baseline_y));
            if let Some(outlined) = font.outline_glyph(glyph) {
                let bb = outlined.px_bounds();
                outlined.draw(|gx, gy, cov| {
                    let px = bb.min.x as i32 + gx as i32;
                    let py = bb.min.y as i32 + gy as i32;
                    if px < 0 || py < 0 || px >= pm_w || py >= pm_h {
                        return;
                    }
                    if let Some(cl) = clip_rect {
                        if (px as f32) < cl.x || (py as f32) < cl.y || (px as f32) >= cl.right() || (py as f32) >= cl.bottom() {
                            return;
                        }
                    }
                    let a = (cov * ca).clamp(0.0, 1.0);
                    if a <= 0.002 {
                        return;
                    }
                    let idx = (py as usize * pm_w as usize + px as usize) * 4;
                    let inv = 1.0 - a;
                    // tiny-skia stores premultiplied RGBA
                    data[idx]     = (cr * a + data[idx] as f32 * inv).min(255.0) as u8;
                    data[idx + 1] = (cg * a + data[idx + 1] as f32 * inv).min(255.0) as u8;
                    data[idx + 2] = (cb * a + data[idx + 2] as f32 * inv).min(255.0) as u8;
                    data[idx + 3] = (255.0 * a + data[idx + 3] as f32 * inv).min(255.0) as u8;
                });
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
        let Some(path) = parse_svg_path(svg_d) else { return };
        let s = (size / 24.0) * self.scale;
        let ox = (b.x + (b.w - size) * 0.5) * self.scale;
        let oy = (b.y + (b.h - size) * 0.5) * self.scale;
        let tf = Transform::from_scale(s, s).post_translate(ox, oy);
        let mut paint = Paint::default();
        paint.set_color(color_of(c, self.alpha));
        paint.anti_alias = true;
        let mask = self.mask_for_clip();
        if filled {
            self.pm.fill_path(&path, &paint, FillRule::Winding, tf, mask.as_ref());
        } else {
            let stroke = Stroke {
                width: 2.0,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Default::default()
            };
            self.pm.stroke_path(&path, &paint, &stroke, tf, mask.as_ref());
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
