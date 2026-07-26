//! Turns egui's output into pixels, repainting only what changed.
//!
//! egui describes the whole window every frame. Drawing all of it, and handing all of it
//! to the display server, is what made the window drag behind the pointer: moving the
//! mouse one pixel repainted and re-sent every pixel. Consecutive frames are nearly
//! identical, so this keeps the last frame's shapes, finds the ones that differ, and
//! repaints just the rectangle around them. A frame that changed nothing costs nothing.

use egui::epaint::ClippedShape;
use egui::{Color32, Rect, Shape, TexturesDelta};

use super::raster::{Painter, PixelRect};

#[derive(Default)]
pub struct Canvas {
    painter: Painter,
    /// The finished picture, `0x00RRGGBB`. Kept between frames: the window system's own
    /// buffer may come back with anything in it.
    pub buf: Vec<u32>,
    pub size: (usize, usize),
    ppp: f32,
    ground: u32,
    last: Vec<ClippedShape>,
}

impl Canvas {
    /// Draw a frame. Returns the pixels that changed, or `None` if none did.
    pub fn render(
        &mut self,
        ctx: &egui::Context,
        size: (usize, usize),
        ppp: f32,
        ground: Color32,
        shapes: Vec<ClippedShape>,
        textures: &TexturesDelta,
    ) -> Option<PixelRect> {
        self.painter.update_textures(textures);
        let ground = (ground.r() as u32) << 16 | (ground.g() as u32) << 8 | ground.b() as u32;
        let whole = PixelRect { x0: 0, y0: 0, x1: size.0, y1: size.1 };

        // A replaced texture means the font atlas was rebuilt and every glyph moved in it;
        // a patched one only added glyphs, which nothing already drawn refers to.
        let all = self.size != size
            || self.ppp != ppp
            || self.ground != ground
            || textures.set.iter().any(|(_, d)| d.pos.is_none())
            || !textures.free.is_empty();
        let area = if all {
            self.buf.resize(size.0 * size.1, 0);
            (self.size, self.ppp, self.ground) = (size, ppp, ground);
            whole
        } else {
            changed(&self.last, &shapes, ppp).intersect(whole)
        };
        self.last = shapes;
        if area.is_empty() {
            return None;
        }

        for y in area.y0..area.y1 {
            self.buf[y * size.0 + area.x0..y * size.0 + area.x1].fill(ground);
        }
        let touched = self
            .last
            .iter()
            .filter(|s| !extent(s, ppp).intersect(area).is_empty())
            .cloned()
            .collect();
        let primitives = ctx.tessellate(touched, ppp);
        self.painter.paint(&mut self.buf, size.0, area, ppp, &primitives);
        Some(area)
    }
}

/// The pixels a shape can touch: its bounds, a margin for the anti-aliased edge that is
/// drawn just outside them, cut to its clip rectangle.
fn extent(s: &ClippedShape, ppp: f32) -> PixelRect {
    let r = s.shape.visual_bounding_rect();
    if !r.is_positive() && !r.is_finite() {
        return PixelRect { x0: 0, y0: 0, x1: 0, y1: 0 };
    }
    let r: Rect = r.expand(1.0 + 1.0 / ppp).intersect(s.clip_rect);
    PixelRect::covering(r, ppp)
}

/// The rectangle around everything that differs between two frames.
///
/// Shapes come out in drawing order, so a change — a highlighted row, a new number — sits
/// between a run that matches at the start and a run that matches at the end.
fn changed(old: &[ClippedShape], new: &[ClippedShape], ppp: f32) -> PixelRect {
    let same = |a: &ClippedShape, b: &ClippedShape| {
        a.clip_rect == b.clip_rect && same_shape(&a.shape, &b.shape)
    };
    let head = old.iter().zip(new).take_while(|(a, b)| same(a, b)).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| same(a, b))
        .count();
    let mut area = PixelRect { x0: usize::MAX, y0: usize::MAX, x1: 0, y1: 0 };
    let middle = |v: &[ClippedShape]| head..v.len() - tail;
    for s in old[middle(old)].iter().chain(&new[middle(new)]) {
        let e = extent(s, ppp);
        if !e.is_empty() {
            area = PixelRect {
                x0: area.x0.min(e.x0),
                y0: area.y0.min(e.y0),
                x1: area.x1.max(e.x1),
                y1: area.y1.max(e.y1),
            };
        }
    }
    area
}

fn same_shape(a: &Shape, b: &Shape) -> bool {
    match (a, b) {
        // egui hands back the same laid-out text while it is unchanged, so the pointer
        // usually settles it without comparing every glyph.
        (Shape::Text(x), Shape::Text(y)) => {
            x.pos == y.pos
                && x.fallback_color == y.fallback_color
                && x.override_text_color == y.override_text_color
                && x.opacity_factor == y.opacity_factor
                && x.angle == y.angle
                && x.underline == y.underline
                && (std::sync::Arc::ptr_eq(&x.galley, &y.galley) || x.galley == y.galley)
        }
        (Shape::Vec(x), Shape::Vec(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same_shape(a, b))
        }
        _ => a == b,
    }
}
