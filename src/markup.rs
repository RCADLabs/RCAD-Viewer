//! Markup: freehand strokes, shapes, text, dimensions, stamps and threaded comments.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use acadrust::render::View;
use acadrust::types::Vector3;
use eframe::egui::Vec2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MarkKind {
    Free,
    Line,
    Arrow,
    Rect,
    Circle,
    Cloud,
    Dimension,
    Text,
    Stamp,
}

impl MarkKind {
    pub const ALL: [(MarkKind, &'static str); 9] = [
        (MarkKind::Free, "Freehand"),
        (MarkKind::Line, "Line"),
        (MarkKind::Arrow, "Arrow"),
        (MarkKind::Rect, "Rectangle"),
        (MarkKind::Circle, "Ellipse"),
        (MarkKind::Cloud, "Cloud"),
        (MarkKind::Dimension, "Dimension"),
        (MarkKind::Text, "Text"),
        (MarkKind::Stamp, "Stamp"),
    ];
}

#[derive(Clone, Debug)]
pub struct Mark {
    pub space: usize,
    pub pts: Vec<Vector3>,
    pub text: Option<String>,
    pub stamp: Option<PathBuf>,
    /// Stamp width in model units.
    pub size: f64,
}

#[derive(Clone)]
pub struct Comment {
    pub text: String,
    pub replies: Vec<String>,
    pub view: View,
}

#[derive(Default)]
pub struct Marks {
    pub lines: Vec<Mark>,
    pub redo: Vec<Mark>,
    pub comments: Vec<Comment>,
}

/// Outline of a shape dragged from `a` to `b`, in the plane of the view.
pub fn shape(kind: MarkKind, a: Vector3, b: Vector3, view: &View) -> Vec<Vector3> {
    let (right, up, _) = view.basis();
    let d = b - a;
    let (dx, dy) = (d.dot(&right), d.dot(&up));
    let at = |x: f64, y: f64| a + right * x + up * y;
    match kind {
        MarkKind::Arrow => {
            let len = d.length();
            if len < 1e-12 {
                return vec![a, b];
            }
            let (ux, uy) = (dx / len, dy / len);
            let head = (len * 0.3).min(view.height * 0.05);
            let wing = |s: f64| {
                at(
                    dx - head * (ux + s * 0.5 * uy),
                    dy - head * (uy - s * 0.5 * ux),
                )
            };
            vec![a, b, wing(1.), b, wing(-1.)]
        }
        MarkKind::Rect => vec![a, at(dx, 0.), b, at(0., dy), a],
        MarkKind::Circle => (0..=48)
            .map(|i| {
                let t = i as f64 / 48. * std::f64::consts::TAU;
                at(dx * 0.5 * (1. + t.cos()), dy * 0.5 * (1. + t.sin()))
            })
            .collect(),
        MarkKind::Cloud => {
            // Counter-clockwise corners; each edge becomes a row of outward bumps.
            let (sx, sy) = (dx.signum(), dy.signum());
            let corners = if sx * sy >= 0. {
                [(0., 0.), (dx, 0.), (dx, dy), (0., dy)]
            } else {
                [(0., 0.), (0., dy), (dx, dy), (dx, 0.)]
            };
            let bump = (view.height * 0.05).max(1e-9);
            let mut out = vec![];
            for i in 0..4 {
                let (p, q) = (corners[i], corners[(i + 1) % 4]);
                let (ex, ey) = (q.0 - p.0, q.1 - p.1);
                let len = ex.hypot(ey);
                if len < 1e-12 {
                    continue;
                }
                let count = ((len / bump).round() as usize).max(1);
                let (nx, ny) = (ey / len, -ex / len);
                for s in 0..count {
                    let t0 = s as f64 / count as f64;
                    let (cx, cy) = (
                        p.0 + ex * (t0 + 0.5 / count as f64),
                        p.1 + ey * (t0 + 0.5 / count as f64),
                    );
                    let r = len / count as f64 * 0.5;
                    for k in 0..=8 {
                        let th = std::f64::consts::PI * (1. - k as f64 / 8.);
                        let (along, out_) = (th.cos() * r, th.sin() * r);
                        out.push(at(
                            cx + ex / len * along + nx * out_,
                            cy + ey / len * along + ny * out_,
                        ));
                    }
                }
            }
            if let Some(first) = out.first().copied() {
                out.push(first);
            }
            out
        }
        _ => vec![a, b],
    }
}

impl Marks {
    pub fn paint(
        &self,
        image: &mut image::RgbaImage,
        space: usize,
        view: &View,
        scale: f32,
        stamps: &HashMap<PathBuf, image::RgbaImage>,
        font: Option<&ab_glyph::FontArc>,
    ) {
        let (w, h) = image.dimensions();
        let project = |p| {
            let q = view.project(p, w, h);
            Vec2::new(q.x as f32, q.y as f32)
        };
        let radius = 1.25 * scale;
        for mark in self.lines.iter().filter(|m| m.space == space) {
            if let (Some(path), Some(src)) =
                (&mark.stamp, mark.stamp.as_ref().and_then(|p| stamps.get(p)))
            {
                let _ = path;
                let pixel_w = (mark.size / view.height * h as f64) as f32;
                let pixel_h = pixel_w * src.height() as f32 / src.width().max(1) as f32;
                let c = project(mark.pts[0]);
                for y in 0..pixel_h.ceil() as u32 {
                    for x in 0..pixel_w.ceil() as u32 {
                        let (px, py) = (
                            c.x - pixel_w * 0.5 + x as f32,
                            c.y - pixel_h * 0.5 + y as f32,
                        );
                        if px < 0. || py < 0. || px >= w as f32 || py >= h as f32 {
                            continue;
                        }
                        let s = src.get_pixel(
                            ((x as f32 / pixel_w) * src.width() as f32) as u32 % src.width(),
                            ((y as f32 / pixel_h) * src.height() as f32) as u32 % src.height(),
                        );
                        let a = s[3] as f32 / 255.;
                        let d = image.get_pixel_mut(px as u32, py as u32);
                        for i in 0..3 {
                            d[i] = (s[i] as f32 * a + d[i] as f32 * (1. - a)) as u8;
                        }
                        d[3] = 255;
                    }
                }
                continue;
            }
            if let (Some(text), Some(font)) = (&mark.text, font) {
                let a = project(mark.pts[0]);
                let anchor = if mark.pts.len() > 1 {
                    (a + project(mark.pts[1])) * 0.5
                } else {
                    a
                };
                draw_text(
                    image,
                    font,
                    text,
                    anchor.x + 4. * scale,
                    anchor.y - 4. * scale,
                    16. * scale,
                );
            }
            for pair in mark.pts.windows(2) {
                let a = project(pair[0]);
                let b = project(pair[1]);
                let delta = b - a;
                let lo = a.min(b) - Vec2::splat(radius);
                let hi = a.max(b) + Vec2::splat(radius);
                for y in lo.y.max(0.) as u32..h.min(hi.y.ceil().max(0.) as u32) {
                    for x in lo.x.max(0.) as u32..w.min(hi.x.ceil().max(0.) as u32) {
                        let v = Vec2::new(x as f32, y as f32) - a;
                        let t = (v.dot(delta) / delta.length_sq().max(1e-10)).clamp(0., 1.);
                        if (v - delta * t).length_sq() <= radius * radius {
                            image.put_pixel(x, y, image::Rgba([246, 74, 62, 255]));
                        }
                    }
                }
            }
        }
    }

    pub fn undo(&mut self, redo: bool) {
        let (from, to) = if redo {
            (&mut self.redo, &mut self.lines)
        } else {
            (&mut self.lines, &mut self.redo)
        };
        if let Some(line) = from.pop() {
            to.push(line);
        }
    }

    /// Plain-text `.markup` file: one mark or comment per line.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut out = String::from("RCADMARKUP 1\n");
        for m in &self.lines {
            let pts: Vec<String> = m
                .pts
                .iter()
                .map(|p| format!("{},{},{}", p.x, p.y, p.z))
                .collect();
            out += &format!(
                "M|{}|{}|{}|{}|{}\n",
                m.space,
                esc(m.text.as_deref().unwrap_or("")),
                esc(&m
                    .stamp
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()),
                m.size,
                pts.join(";")
            );
        }
        for c in &self.comments {
            let v = &c.view;
            out += &format!(
                "C|{}|{}|{},{},{},{},{},{},{},{}\n",
                esc(&c.text),
                c.replies
                    .iter()
                    .map(|r| esc(r))
                    .collect::<Vec<_>>()
                    .join("\u{1f}"),
                v.target.x,
                v.target.y,
                v.target.z,
                v.height,
                v.twist,
                v.direction.x,
                v.direction.y,
                v.direction.z
            );
        }
        std::fs::write(path, out)
    }

    pub fn load(path: &Path) -> Result<Marks, String> {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let mut lines = text.lines();
        if lines.next() != Some("RCADMARKUP 1") {
            return Err("not an RCAD markup file".into());
        }
        let nums = |s: &str| -> Vec<f64> { s.split(',').filter_map(|v| v.parse().ok()).collect() };
        let mut marks = Marks::default();
        for line in lines {
            let f: Vec<&str> = line.split('|').collect();
            match f.as_slice() {
                ["M", space, text, stamp, size, pts] => {
                    let pts = pts
                        .split(';')
                        .filter_map(|p| match nums(p)[..] {
                            [x, y, z] => Some(Vector3::new(x, y, z)),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if pts.is_empty() {
                        continue;
                    }
                    let (text, stamp) = (unesc(text), unesc(stamp));
                    marks.lines.push(Mark {
                        space: space.parse().unwrap_or(0),
                        pts,
                        text: (!text.is_empty()).then_some(text),
                        stamp: (!stamp.is_empty()).then(|| PathBuf::from(stamp)),
                        size: size.parse().unwrap_or(0.),
                    });
                }
                ["C", text, replies, view] => {
                    if let [tx, ty, tz, height, twist, dx, dy, dz] = nums(view)[..] {
                        let mut v = View::default();
                        v.target = Vector3::new(tx, ty, tz);
                        v.height = height;
                        v.twist = twist;
                        v.direction = Vector3::new(dx, dy, dz);
                        marks.comments.push(Comment {
                            text: unesc(text),
                            replies: replies
                                .split('\u{1f}')
                                .filter(|r| !r.is_empty())
                                .map(unesc)
                                .collect(),
                            view: v,
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(marks)
    }
}

/// Draws one line of text with its baseline starting at (x, y) on a dark label.
fn draw_text(
    image: &mut image::RgbaImage,
    font: &ab_glyph::FontArc,
    text: &str,
    x: f32,
    y: f32,
    px: f32,
) {
    use ab_glyph::{Font, ScaleFont, point};
    let scaled = font.as_scaled(px);
    let width: f32 = text
        .chars()
        .map(|c| scaled.h_advance(scaled.glyph_id(c)))
        .sum();
    let (w, h) = image.dimensions();
    let (top, bottom) = (y - scaled.ascent() - 3., y - scaled.descent() + 3.);
    for py in top.max(0.) as u32..(bottom.max(0.) as u32).min(h) {
        for qx in (x - 3.).max(0.) as u32..((x + width + 3.).max(0.) as u32).min(w) {
            let d = image.get_pixel_mut(qx, py);
            for i in 0..3 {
                d[i] = (d[i] as f32 * 0.33) as u8;
            }
        }
    }
    let mut caret = x;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        let glyph = id.with_scale_and_position(px, point(caret, y));
        caret += scaled.h_advance(id);
        if let Some(outline) = font.outline_glyph(glyph) {
            let b = outline.px_bounds();
            outline.draw(|gx, gy, c| {
                let (ix, iy) = (b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32);
                if ix >= 0 && iy >= 0 && (ix as u32) < w && (iy as u32) < h {
                    let d = image.get_pixel_mut(ix as u32, iy as u32);
                    for (i, v) in [255u8, 120, 105].iter().enumerate() {
                        d[i] = (*v as f32 * c + d[i] as f32 * (1. - c)) as u8;
                    }
                }
            });
        }
    }
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('|', "\\p")
        .replace('\n', "\\n")
        .replace('\u{1f}', "\\u")
}

fn unesc(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('p') => out.push('|'),
            Some('n') => out.push('\n'),
            Some('u') => out.push('\u{1f}'),
            Some(o) => out.push(o),
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_file_round_trips() {
        let mut marks = Marks::default();
        marks.lines.push(Mark {
            space: 1,
            pts: vec![Vector3::new(1., 2., 3.), Vector3::new(4.5, 5., 6.)],
            text: Some("a|b\nc".into()),
            stamp: None,
            size: 0.,
        });
        let mut view = View::default();
        view.height = 42.;
        marks.comments.push(Comment {
            text: "check | this".into(),
            replies: vec!["ok".into(), "r2\nline".into()],
            view,
        });
        let path = std::env::temp_dir().join("rcad-roundtrip.markup");
        marks.save(&path).unwrap();
        let back = Marks::load(&path).unwrap();
        assert_eq!(back.lines.len(), 1);
        assert_eq!(back.lines[0].text.as_deref(), Some("a|b\nc"));
        assert_eq!(back.lines[0].pts[1].x, 4.5);
        assert_eq!(back.comments[0].replies, vec!["ok", "r2\nline"]);
        assert_eq!(back.comments[0].view.height, 42.);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn shapes_close_and_scale() {
        let view = View::default();
        let r = shape(
            MarkKind::Rect,
            Vector3::ZERO,
            Vector3::new(4., 3., 0.),
            &view,
        );
        assert_eq!(r.first(), r.last());
        let c = shape(
            MarkKind::Cloud,
            Vector3::ZERO,
            Vector3::new(40., 30., 0.),
            &view,
        );
        assert!(c.len() > 20 && c.first() == c.last());
    }
}
