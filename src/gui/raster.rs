//! A CPU rasterizer for egui's tessellated output.
//!
//! This exists because of D7: the GUI renders without OpenGL. eframe is not used —
//! its whole job is binding egui to `glow` (OpenGL) or `wgpu`, and both are ruled out.
//! egui hands us triangles; this turns them into pixels with the CPU and nothing else.
//!
//! Two facts about egui drive the whole file:
//!
//!   * **`Color32` is premultiplied alpha.** Vertex colours and the font atlas both
//!     arrive premultiplied, so the blend is a plain source-over on premultiplied
//!     values: `dst = src + dst * (1 - src.a)`. Multiplying by alpha again anywhere
//!     here would darken every glyph edge.
//!   * **Vertices are in points, not pixels.** They are scaled by `pixels_per_point`
//!     at draw time, along with the clip rectangles.
//!
//! Everything is drawn onto an opaque background, so the destination alpha is always
//! 1 and never needs storing.

use std::collections::HashMap;

use egui::epaint::{ImageDelta, Primitive, Vertex};
use egui::{ClippedPrimitive, Color32, ImageData, Rect, TextureId, TexturesDelta};

/// One texture egui has asked us to hold — in practice the font atlas, plus any
/// images the app registers. Stored premultiplied, exactly as egui produced it.
struct Tex {
    w: usize,
    h: usize,
    px: Vec<Color32>,
}

#[derive(Default)]
pub struct Painter {
    textures: HashMap<TextureId, Tex>,
}

impl Painter {
    /// Apply egui's texture changes. `pos = None` replaces the whole texture; `Some`
    /// patches a sub-rectangle, which is what egui does when the font atlas grows a
    /// glyph — reallocating the atlas on every new character would be wasteful.
    pub fn update_textures(&mut self, delta: &TexturesDelta) {
        for (id, image) in &delta.set {
            self.set(*id, image);
        }
        for id in &delta.free {
            self.textures.remove(id);
        }
    }

    fn set(&mut self, id: TextureId, delta: &ImageDelta) {
        let (w, h, px) = match &delta.image {
            ImageData::Color(img) => (img.size[0], img.size[1], img.pixels.clone()),
            // Font atlases arrive as coverage; `srgba_pixels` converts to premultiplied
            // colour. `None` asks egui for its own default gamma rather than guessing.
            ImageData::Font(img) => (
                img.size[0],
                img.size[1],
                img.srgba_pixels(None).collect::<Vec<_>>(),
            ),
        };

        match delta.pos {
            None => {
                self.textures.insert(id, Tex { w, h, px });
            }
            Some([ox, oy]) => {
                if let Some(tex) = self.textures.get_mut(&id) {
                    for row in 0..h {
                        let dy = oy + row;
                        if dy >= tex.h {
                            break;
                        }
                        for col in 0..w {
                            let dx = ox + col;
                            if dx >= tex.w {
                                break;
                            }
                            tex.px[dy * tex.w + dx] = px[row * w + col];
                        }
                    }
                }
            }
        }
    }

    /// Rasterize into `buf`, a `width * height` framebuffer of `0x00RRGGBB` as softbuffer
    /// expects, touching only pixels inside `area` — the part of the window that changed.
    pub fn paint(
        &self,
        buf: &mut [u32],
        width: usize,
        area: PixelRect,
        pixels_per_point: f32,
        primitives: &[ClippedPrimitive],
    ) {
        for ClippedPrimitive { clip_rect, primitive } in primitives {
            let mesh = match primitive {
                Primitive::Mesh(m) => m,
                // Callbacks are the escape hatch for a GPU renderer to draw custom
                // content. There is no GPU here, so there is nothing sensible to do.
                Primitive::Callback(_) => continue,
            };
            let Some(tex) = self.textures.get(&mesh.texture_id) else { continue };
            let clip = PixelRect::covering(*clip_rect, pixels_per_point).intersect(area);
            if clip.is_empty() || tex.w == 0 || tex.h == 0 {
                continue;
            }
            for tri in mesh.indices.chunks_exact(3) {
                let v = |i: usize| &mesh.vertices[tri[i] as usize];
                triangle(buf, width, pixels_per_point, clip, tex, v(0), v(1), v(2));
            }
        }
    }
}

/// Fill one triangle, a scanline at a time.
///
/// The obvious loop — walk the bounding box, test each pixel against three edges, sample
/// the texture, blend in floating point — cost 31 ms for an 820×720 window and 125 ms at
/// 2x, on every mouse movement. Two facts make it cheap. Each edge crosses a scanline
/// once, so the covered pixels are one run that can be solved for instead of searched.
/// And nearly all of a window is flat colour: egui points every vertex of a plain shape
/// at one white texel, so such a run is a slice fill, not a per-pixel computation.
#[allow(clippy::too_many_arguments)]
fn triangle(
    buf: &mut [u32],
    stride: usize,
    ppp: f32,
    clip: PixelRect,
    tex: &Tex,
    a: &Vertex,
    b: &Vertex,
    c: &Vertex,
) {
    let (ax, ay) = (a.pos.x * ppp, a.pos.y * ppp);
    let (bx, by) = (b.pos.x * ppp, b.pos.y * ppp);
    let (cx, cy) = (c.pos.x * ppp, c.pos.y * ppp);

    // Twice the signed area. Zero means degenerate — no pixels to fill. The sign tells us
    // the winding, and dividing by it normalises either direction.
    let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
    if !area.is_finite() || area.abs() < f32::EPSILON {
        return;
    }
    let inv = 1.0 / area;

    // Clamp in i64, before the usize casts: a triangle entirely off the left or top edge
    // has a negative max, and `negative as usize` would wrap far past the buffer.
    let y0 = (ay.min(by).min(cy).floor() as i64).max(clip.y0 as i64);
    let y1 = (ay.max(by).max(cy).ceil() as i64).min(clip.y1 as i64);
    let x0 = (ax.min(bx).min(cx).floor() as i64).max(clip.x0 as i64);
    let x1 = (ax.max(bx).max(cx).ceil() as i64).min(clip.x1 as i64);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let flat_colour = a.color == b.color && b.color == c.color;
    let flat_texel = a.uv == b.uv && b.uv == c.uv;
    let rgba = |v: &Vertex| {
        [v.color.r() as f32, v.color.g() as f32, v.color.b() as f32, v.color.a() as f32]
    };
    let (ca, cb, cc) = (rgba(a), rgba(b), rgba(c));
    let texel = if flat_texel { sample(tex, a.uv.x, a.uv.y) } else { [0.0; 4] };
    if flat_texel && texel[3] == 0.0 {
        return;
    }

    for y in y0..y1 {
        let py = y as f32 + 0.5;
        // Barycentric weights at a pixel centre: they sum to 1, and are all non-negative
        // exactly when the centre is inside.
        let weights = |x: i64| {
            let px = x as f32 + 0.5;
            let w0 = ((bx - px) * (cy - py) - (by - py) * (cx - px)) * inv;
            let w1 = ((cx - px) * (ay - py) - (cy - py) * (ax - px)) * inv;
            [w0, w1, 1.0 - w0 - w1]
        };
        let inside = |x: i64| weights(x).iter().all(|w| *w >= 0.0);

        // Solve each edge for where it crosses this scanline, then settle the ends against
        // the exact test so two triangles sharing an edge leave neither gap nor overlap.
        let at0 = weights(x0);
        let step = [(by - cy) * inv, (cy - ay) * inv, (ay - by) * inv];
        let (mut lo, mut hi) = (x0 as f32, (x1 - 1) as f32);
        for i in 0..3 {
            if step[i] > 0.0 {
                lo = lo.max(x0 as f32 - at0[i] / step[i]);
            } else if step[i] < 0.0 {
                hi = hi.min(x0 as f32 - at0[i] / step[i]);
            }
        }
        let mut lo = (lo.floor() as i64 - 1).clamp(x0, x1);
        let mut hi = (hi.ceil() as i64 + 2).clamp(x0, x1);
        while lo < hi && !inside(lo) {
            lo += 1;
        }
        while hi > lo && !inside(hi - 1) {
            hi -= 1;
        }
        if lo >= hi {
            continue;
        }

        let row = y as usize * stride;
        let run = &mut buf[row + lo as usize..row + hi as usize];
        if flat_colour && flat_texel {
            let src = modulate(ca, texel);
            if src[3] >= 1.0 {
                run.fill(blend(src, 0));
            } else if src[3] > 0.0 {
                for px in run {
                    *px = blend(src, *px);
                }
            }
            continue;
        }
        for (i, px) in run.iter_mut().enumerate() {
            let [w0, w1, w2] = weights(lo + i as i64);
            let texel = if flat_texel {
                texel
            } else {
                sample(
                    tex,
                    w0 * a.uv.x + w1 * b.uv.x + w2 * c.uv.x,
                    w0 * a.uv.y + w1 * b.uv.y + w2 * c.uv.y,
                )
            };
            if texel[3] == 0.0 {
                continue;
            }
            let colour = if flat_colour {
                ca
            } else {
                std::array::from_fn(|i| w0 * ca[i] + w1 * cb[i] + w2 * cc[i])
            };
            let src = modulate(colour, texel);
            if src[3] > 0.0 {
                *px = blend(src, *px);
            }
        }
    }
}

/// Vertex colour times texel. Both are premultiplied, so this is a straight product; the
/// colour channels come back in 0..255 and alpha in 0..1.
#[inline]
fn modulate(c: [f32; 4], t: [f32; 4]) -> [f32; 4] {
    [c[0] * t[0] / 255.0, c[1] * t[1] / 255.0, c[2] * t[2] / 255.0, c[3] * t[3] / 255.0 / 255.0]
}

/// Source-over on premultiplied values.
#[inline]
fn blend(src: [f32; 4], dst: u32) -> u32 {
    let inv = 1.0 - src[3];
    let ch = |s: f32, shift: u32| {
        ((s + ((dst >> shift) & 0xFF) as f32 * inv).clamp(0.0, 255.0) as u32) << shift
    };
    ch(src[0], 16) | ch(src[1], 8) | ch(src[2], 0)
}

/// Bilinear sample, returned as premultiplied RGBA in 0..255.
///
/// Bilinear rather than nearest because the window can sit at a fractional scale
/// factor, where nearest makes text shimmer as the atlas is sampled off-centre.
fn sample(tex: &Tex, u: f32, v: f32) -> [f32; 4] {
    if tex.w == 0 || tex.h == 0 {
        return [0.0; 4];
    }
    let x = (u * tex.w as f32 - 0.5).clamp(0.0, tex.w as f32 - 1.0);
    let y = (v * tex.h as f32 - 0.5).clamp(0.0, tex.h as f32 - 1.0);
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(tex.w - 1);
    let y1 = (y0 + 1).min(tex.h - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;

    let p = |px: usize, py: usize| -> [f32; 4] {
        let c = tex.px[py * tex.w + px];
        [
            c.r() as f32,
            c.g() as f32,
            c.b() as f32,
            c.a() as f32,
        ]
    };
    // Text lands exactly on texel centres at whole-number scales; nothing to blend.
    if fx == 0.0 && fy == 0.0 {
        return p(x0, y0);
    }
    let (p00, p10, p01, p11) = (p(x0, y0), p(x1, y0), p(x0, y1), p(x1, y1));

    let mut out = [0.0f32; 4];
    for i in 0..4 {
        let top = p00[i] + (p10[i] - p00[i]) * fx;
        let bot = p01[i] + (p11[i] - p01[i]) * fx;
        out[i] = top + (bot - top) * fy;
    }
    out
}

/// A half-open rectangle of pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelRect {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

impl PixelRect {
    /// Every pixel a rectangle in points touches.
    pub fn covering(r: Rect, ppp: f32) -> Self {
        PixelRect {
            x0: (r.min.x * ppp).floor().max(0.0) as usize,
            y0: (r.min.y * ppp).floor().max(0.0) as usize,
            x1: (r.max.x * ppp).ceil().max(0.0) as usize,
            y1: (r.max.y * ppp).ceil().max(0.0) as usize,
        }
    }

    pub fn intersect(self, o: Self) -> Self {
        PixelRect {
            x0: self.x0.max(o.x0),
            y0: self.y0.max(o.y0),
            x1: self.x1.min(o.x1),
            y1: self.y1.min(o.y1),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }
}

#[cfg(test)]
pub mod reference {
    //! The original per-pixel rasterizer, kept as the definition of a correct picture.
    use super::*;

    struct ClipBox {
        x0: usize,
        y0: usize,
        x1: usize,
        y1: usize,
    }

    impl ClipBox {
        fn is_empty(&self) -> bool {
            self.x0 >= self.x1 || self.y0 >= self.y1
        }
    }

    fn scale_rect(r: Rect, ppp: f32, width: usize, height: usize) -> ClipBox {
        let x0 = (r.min.x * ppp).floor().max(0.0) as usize;
        let y0 = (r.min.y * ppp).floor().max(0.0) as usize;
        let x1 = ((r.max.x * ppp).ceil().max(0.0) as usize).min(width);
        let y1 = ((r.max.y * ppp).ceil().max(0.0) as usize).min(height);
        ClipBox { x0, y0, x1, y1 }
    }

    impl Painter {
        pub fn paint_reference(
            &self,
            buf: &mut [u32],
            width: usize,
            height: usize,
            pixels_per_point: f32,
            primitives: &[ClippedPrimitive],
        ) {
            for ClippedPrimitive {
                clip_rect,
                primitive,
            } in primitives
            {
                let mesh = match primitive {
                    Primitive::Mesh(m) => m,
                    // Callbacks are the escape hatch for a GPU renderer to draw custom
                    // content. There is no GPU here, so there is nothing sensible to do.
                    Primitive::Callback(_) => continue,
                };
                if mesh.indices.is_empty() {
                    continue;
                }
                let Some(tex) = self.textures.get(&mesh.texture_id) else {
                    continue;
                };
                let clip = scale_rect(*clip_rect, pixels_per_point, width, height);
                if clip.is_empty() {
                    continue;
                }

                for tri in mesh.indices.chunks_exact(3) {
                    let (a, b, c) = (
                        &mesh.vertices[tri[0] as usize],
                        &mesh.vertices[tri[1] as usize],
                        &mesh.vertices[tri[2] as usize],
                    );
                    self.triangle_reference(buf, width, pixels_per_point, &clip, tex, a, b, c);
                }
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn triangle_reference(
            &self,
            buf: &mut [u32],
            stride: usize,
            ppp: f32,
            clip: &ClipBox,
            tex: &Tex,
            a: &Vertex,
            b: &Vertex,
            c: &Vertex,
        ) {
            let (ax, ay) = (a.pos.x * ppp, a.pos.y * ppp);
            let (bx, by) = (b.pos.x * ppp, b.pos.y * ppp);
            let (cx, cy) = (c.pos.x * ppp, c.pos.y * ppp);

            // Twice the signed area. Zero means degenerate — no pixels to fill. The sign
            // tells us the winding, and dividing by it below normalises either direction,
            // so both windings rasterize without a separate case.
            let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
            if area.abs() < f32::EPSILON {
                return;
            }
            let inv_area = 1.0 / area;

            // Compare in i64 and bail *before* the usize casts: a triangle entirely off the
            // left/top edge has a negative max, and `negative as usize` wraps to ~1.8e19 —
            // sailing past the min>=max guard and straight into an out-of-bounds panic.
            let min_xi = (ax.min(bx).min(cx).floor() as i64).max(clip.x0 as i64);
            let max_xi = (ax.max(bx).max(cx).ceil() as i64).min(clip.x1 as i64);
            let min_yi = (ay.min(by).min(cy).floor() as i64).max(clip.y0 as i64);
            let max_yi = (ay.max(by).max(cy).ceil() as i64).min(clip.y1 as i64);
            if min_xi >= max_xi || min_yi >= max_yi {
                return;
            }
            let (min_x, max_x) = (min_xi as usize, max_xi as usize);
            let (min_y, max_y) = (min_yi as usize, max_yi as usize);

            for y in min_y..max_y {
                let py = y as f32 + 0.5;
                for x in min_x..max_x {
                    let px = x as f32 + 0.5;

                    // Barycentric weights via edge functions, normalised by the signed
                    // area so they sum to 1 and are all non-negative inside the triangle.
                    let w0 = ((bx - px) * (cy - py) - (by - py) * (cx - px)) * inv_area;
                    let w1 = ((cx - px) * (ay - py) - (cy - py) * (ax - px)) * inv_area;
                    let w2 = 1.0 - w0 - w1;
                    if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                        continue;
                    }

                    let u = w0 * a.uv.x + w1 * b.uv.x + w2 * c.uv.x;
                    let v = w0 * a.uv.y + w1 * b.uv.y + w2 * c.uv.y;
                    let texel = sample(tex, u, v);
                    if texel[3] == 0.0 {
                        continue;
                    }

                    let vc = [
                        w0 * a.color.r() as f32 + w1 * b.color.r() as f32 + w2 * c.color.r() as f32,
                        w0 * a.color.g() as f32 + w1 * b.color.g() as f32 + w2 * c.color.g() as f32,
                        w0 * a.color.b() as f32 + w1 * b.color.b() as f32 + w2 * c.color.b() as f32,
                        w0 * a.color.a() as f32 + w1 * b.color.a() as f32 + w2 * c.color.a() as f32,
                    ];

                    // Both operands premultiplied, so this is a straight modulate.
                    let sr = vc[0] * texel[0] / 255.0;
                    let sg = vc[1] * texel[1] / 255.0;
                    let sb = vc[2] * texel[2] / 255.0;
                    let sa = vc[3] * texel[3] / 255.0 / 255.0;
                    if sa <= 0.0 {
                        continue;
                    }

                    let idx = y * stride + x;
                    let dst = buf[idx];
                    let dr = ((dst >> 16) & 0xFF) as f32;
                    let dg = ((dst >> 8) & 0xFF) as f32;
                    let db = (dst & 0xFF) as f32;

                    let inv = 1.0 - sa;
                    let r = (sr + dr * inv).clamp(0.0, 255.0) as u32;
                    let g = (sg + dg * inv).clamp(0.0, 255.0) as u32;
                    let bl = (sb + db * inv).clamp(0.0, 255.0) as u32;
                    buf[idx] = (r << 16) | (g << 8) | bl;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::Mesh;
    use egui::pos2;

    /// The scanline fill against the original pixel-by-pixel one, over random triangles:
    /// slivers, both windings, off-screen corners, flat and shaded, opaque and not.
    #[test]
    fn scanline_fill_matches_the_original() {
        let mut painter = Painter::default();
        let px = (0..64).map(|i| Color32::from_white_alpha((i * 4) as u8)).collect();
        painter.textures.insert(TextureId::default(), Tex { w: 8, h: 8, px });
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = move |n: f32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 40) as f32 / (1u64 << 24) as f32 * n
        };
        const W: usize = 96;
        for round in 0..6000 {
            let mut mesh = Mesh::default();
            let thin = round % 3 == 0;
            let (ox, oy) = (rnd(120.0) - 12.0, rnd(120.0) - 12.0);
            let flat = Color32::from_rgba_unmultiplied(rnd(255.0) as u8, 90, 200, rnd(256.0) as u8);
            for i in 0..3u32 {
                let pos = if thin {
                    pos2(ox + rnd(90.0), oy + rnd(1.3))
                } else {
                    pos2(rnd(130.0) - 17.0, rnd(130.0) - 17.0)
                };
                let uv = if round % 2 == 0 { pos2(0.9, 0.9) } else { pos2(rnd(1.0), rnd(1.0)) };
                let color = if round % 5 < 3 {
                    flat
                } else {
                    Color32::from_rgba_unmultiplied(rnd(255.0) as u8, 40, 80, rnd(256.0) as u8)
                };
                mesh.vertices.push(Vertex { pos, uv, color });
                mesh.indices.push(i);
            }
            let clip_rect = Rect::from_min_max(pos2(3.0, 2.0), pos2(90.0, 91.0));
            let prims = [ClippedPrimitive { clip_rect, primitive: Primitive::Mesh(mesh) }];
            let (mut a, mut b) = (vec![0x00D0_E0F0u32; W * W], vec![0x00D0_E0F0u32; W * W]);
            painter.paint(&mut a, W, PixelRect { x0: 0, y0: 0, x1: W, y1: W }, 1.0, &prims);
            painter.paint_reference(&mut b, W, W, 1.0, &prims);
            for (i, (a, b)) in a.iter().zip(&b).enumerate() {
                let far = [16, 8, 0].iter().any(|s| ((a >> s) & 255).abs_diff((b >> s) & 255) > 1);
                assert!(!far, "round {round}, pixel {},{}: {a:06x} vs {b:06x}", i % W, i / W);
            }
        }
    }
}
