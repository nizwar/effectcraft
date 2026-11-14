//! The reference drawing of a decoded picture (SPEC §Rendering, step 4, with empty slots): what
//! a player shows, computed on the CPU for the conformance fixtures and the tests.
//!
//! The colour region is sampled bilinearly from the luma plane and, at half the coordinates,
//! from the chroma planes (as a GPU samples separate Y and CbCr textures), each region's edges
//! moved in by half a texel plus 1/64 in its own plane; alpha is the luma of the alpha region.

use crate::layout::Rect;

/// A decoded 8-bit 4:2:0 picture.
#[derive(Clone, Copy, Debug)]
pub struct Decoded<'a> {
    pub width: u32,
    pub height: u32,
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    pub uv_stride: usize,
}

/// What the reference drawing needs from the manifest.
#[derive(Clone, Copy, Debug)]
pub struct Regions {
    pub canvas: (u32, u32),
    pub content: Rect,
    pub rgb: Rect,
    pub alpha: Option<Rect>,
}

fn texel(plane: &[u8], stride: usize, w: usize, h: usize, x: i64, y: i64) -> f32 {
    let (x, y) = (x.clamp(0, w as i64 - 1) as usize, y.clamp(0, h as i64 - 1) as usize);
    plane.get(y * stride + x).copied().unwrap_or(0) as f32
}

/// Bilinear sample at `(x, y)` in texel units (texel `i` covers `i … i + 1`), clamped to the
/// region `[x0, x1] × [y0, y1]` moved in by half a texel plus 1/64.
fn sample(plane: &[u8], stride: usize, w: usize, h: usize, x: f64, y: f64, region: [f64; 4]) -> f32 {
    let inset = 0.5 + 1.0 / 64.0;
    let clamp = |v: f64, a: f64, b: f64| if b - a <= 2.0 * inset { (a + b) / 2.0 } else { v.clamp(a + inset, b - inset) };
    let (x, y) = (clamp(x, region[0], region[2]) - 0.5, clamp(y, region[1], region[3]) - 0.5);
    let (x0, y0) = (x.floor(), y.floor());
    let (tx, ty) = ((x - x0) as f32, (y - y0) as f32);
    let (xi, yi) = (x0 as i64, y0 as i64);
    let t = |dx: i64, dy: i64| texel(plane, stride, w, h, xi + dx, yi + dy);
    (t(0, 0) * (1.0 - tx) + t(1, 0) * tx) * (1.0 - ty) + (t(0, 1) * (1.0 - tx) + t(1, 1) * tx) * ty
}

/// BT.709 limited range to RGB (0 … 1).
pub fn rgb_of(y: f32, cb: f32, cr: f32) -> [f32; 3] {
    let (y, cb, cr) = ((y - 16.0) * (255.0 / 219.0), (cb - 128.0) * (255.0 / 224.0), (cr - 128.0) * (255.0 / 224.0));
    let r = y + 1.5748 * cr;
    let g = y - 0.1873 * cb - 0.4681 * cr;
    let b = y + 1.8556 * cb;
    [r / 255.0, g / 255.0, b / 255.0].map(|v| v.clamp(0.0, 1.0))
}

/// The canvas as premultiplied 8-bit RGBA: transparent outside `contentRect`.
pub fn draw(r: &Regions, p: &Decoded) -> Vec<u8> {
    let (cw, ch) = (r.canvas.0 as usize, r.canvas.1 as usize);
    let mut out = vec![0u8; cw * ch * 4];
    let (w, h) = (p.width as usize, p.height as usize);
    let (wc, hc) = (w.div_ceil(2), h.div_ceil(2));
    let reg = |q: Rect, s: f64| [q.x as f64 / s, q.y as f64 / s, (q.x + q.w) as f64 / s, (q.y + q.h) as f64 / s];
    let c = r.content;
    for py in c.y as usize..(c.y + c.h).min(r.canvas.1) as usize {
        for px in c.x as usize..(c.x + c.w).min(r.canvas.0) as usize {
            let u = (px as f64 + 0.5 - c.x as f64) / c.w as f64;
            let v = (py as f64 + 0.5 - c.y as f64) / c.h as f64;
            let (x, y) = (r.rgb.x as f64 + u * r.rgb.w as f64, r.rgb.y as f64 + v * r.rgb.h as f64);
            let yy = sample(p.y, p.y_stride, w, h, x, y, reg(r.rgb, 1.0));
            let cb = sample(p.u, p.uv_stride, wc, hc, x / 2.0, y / 2.0, reg(r.rgb, 2.0));
            let cr = sample(p.v, p.uv_stride, wc, hc, x / 2.0, y / 2.0, reg(r.rgb, 2.0));
            let rgb = rgb_of(yy, cb, cr);
            let a = match r.alpha {
                Some(al) => {
                    let (x, y) = (al.x as f64 + u * al.w as f64, al.y as f64 + v * al.h as f64);
                    ((sample(p.y, p.y_stride, w, h, x, y, reg(al, 1.0)) - 16.0) / 219.0).clamp(0.0, 1.0)
                }
                None => 1.0,
            };
            let q = |v: f32| (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            let o = &mut out[(py * cw + px) * 4..][..4];
            o.copy_from_slice(&[q(rgb[0].min(a)), q(rgb[1].min(a)), q(rgb[2].min(a)), q(a)]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limited_range_round_trips_with_the_writer() {
        for c in [[0.0, 0.0, 0.0], [1.0, 1.0, 1.0], [1.0, 0.0, 0.0], [0.2, 0.6, 0.9]] {
            let (y, cb, cr) = crate::yuv::ycbcr(c[0], c[1], c[2]);
            let back = rgb_of(y as f32, cb as f32, cr as f32);
            for k in 0..3 {
                assert!((back[k] - c[k]).abs() < 0.01, "{c:?} → {back:?}");
            }
        }
    }
}
