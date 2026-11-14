//! Building the decoded picture: premultiplied RGBA → BT.709 limited-range 4:2:0, grey regions
//! (alpha, slot masks) in the luma with neutral chroma, the edge-replicated gaps between regions,
//! and an area resampler for scaling the content down.

use crate::layout::Rect;

/// An 8-bit 4:2:0 picture with even sides; chroma planes are half size in each axis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

/// BT.709 luma coefficients.
const KR: f32 = 0.2126;
const KB: f32 = 0.0722;
const KG: f32 = 1.0 - KR - KB;

fn q(v: f32) -> u8 {
    (v + 0.5).clamp(0.0, 255.0) as u8
}

/// Limited-range BT.709 `(Y, Cb, Cr)` of a colour with channels 0..1.
pub fn ycbcr(r: f32, g: f32, b: f32) -> (u8, u8, u8) {
    let y = KR * r + KG * g + KB * b;
    let cb = (b - y) / (2.0 * (1.0 - KB));
    let cr = (r - y) / (2.0 * (1.0 - KR));
    (q(16.0 + 219.0 * y), q(128.0 + 224.0 * cb), q(128.0 + 224.0 * cr))
}

/// Limited-range luma of a grey level 0..1 (alpha, masks).
pub fn grey(v: f32) -> u8 {
    q(16.0 + 219.0 * v.clamp(0.0, 1.0))
}

impl Picture {
    /// A black picture (`Y` 16, neutral chroma): transparent colour, zero alpha.
    pub fn new(width: u32, height: u32) -> Picture {
        let (w, h) = (width as usize, height as usize);
        Picture { width, height, y: vec![16; w * h], u: vec![128; w / 2 * (h / 2)], v: vec![128; w / 2 * (h / 2)] }
    }

    fn cw(&self) -> usize {
        self.width as usize / 2
    }

    /// Put premultiplied RGBA (0..1, `r.w × r.h × 4`) at `r`. Each chroma sample averages the
    /// colour of the region pixels it covers, so a region never takes colour from outside.
    pub fn put_colour(&mut self, r: Rect, rgba: &[f32]) {
        let (w, h, pw) = (r.w as usize, r.h as usize, self.width as usize);
        if rgba.len() < w * h * 4 || r.right().is_none_or(|x| x > self.width) || r.bottom().is_none_or(|y| y > self.height) {
            return;
        }
        for yy in 0..h {
            for xx in 0..w {
                let p = &rgba[(yy * w + xx) * 4..][..3];
                self.y[(r.y as usize + yy) * pw + r.x as usize + xx] = ycbcr(p[0], p[1], p[2]).0;
            }
        }
        let cw = self.cw();
        let (cx0, cy0) = (r.x as usize / 2, r.y as usize / 2);
        for cy in 0..h.div_ceil(2) {
            for cx in 0..w.div_ceil(2) {
                let (mut s, mut n) = ([0f32; 3], 0f32);
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let (xx, yy) = (cx * 2 + dx, cy * 2 + dy);
                    if xx < w && yy < h {
                        let p = &rgba[(yy * w + xx) * 4..][..3];
                        s = [s[0] + p[0], s[1] + p[1], s[2] + p[2]];
                        n += 1.0;
                    }
                }
                let (_, u, v) = ycbcr(s[0] / n, s[1] / n, s[2] / n);
                let i = (cy0 + cy) * cw + cx0 + cx;
                self.u[i] = u;
                self.v[i] = v;
            }
        }
    }

    /// Put grey levels (0..1, `r.w × r.h`) at `r` as luma with neutral chroma.
    pub fn put_grey(&mut self, r: Rect, values: &[f32]) {
        let (w, h, pw) = (r.w as usize, r.h as usize, self.width as usize);
        if values.len() < w * h || r.right().is_none_or(|x| x > self.width) || r.bottom().is_none_or(|y| y > self.height) {
            return;
        }
        for yy in 0..h {
            let row = &mut self.y[(r.y as usize + yy) * pw + r.x as usize..][..w];
            for (o, v) in row.iter_mut().zip(&values[yy * w..][..w]) {
                *o = grey(*v);
            }
        }
        let cw = self.cw();
        for cy in 0..h.div_ceil(2) {
            let i = (r.y as usize / 2 + cy) * cw + r.x as usize / 2;
            self.u[i..i + w.div_ceil(2)].fill(128);
            self.v[i..i + w.div_ceil(2)].fill(128);
        }
    }

    /// Fill the pixels around the regions, up to `band` luma pixels away, by repeating the
    /// nearest region's edge. Pixels further from every region stay black.
    pub fn pad(&mut self, regions: &[Rect], band: u32) {
        let (w, h) = (self.width as usize, self.height as usize);
        pad_plane(&mut self.y, w, h, regions, band, 1);
        let (cw, ch) = (w / 2, h / 2);
        pad_plane(&mut self.u, cw, ch, regions, band / 2, 2);
        pad_plane(&mut self.v, cw, ch, regions, band / 2, 2);
    }
}

fn pad_plane(plane: &mut [u8], w: usize, h: usize, regions: &[Rect], band: u32, sub: u32) {
    // Region bounds in this plane's samples (chroma rounds outwards: a half-covered sample
    // belongs to its region).
    let rects: Vec<[usize; 4]> = regions
        .iter()
        .map(|r| [(r.x / sub) as usize, (r.y / sub) as usize, (r.x + r.w).div_ceil(sub) as usize, (r.y + r.h).div_ceil(sub) as usize])
        .map(|[x0, y0, x1, y1]| [x0.min(w), y0.min(h), x1.min(w), y1.min(h)])
        .collect();
    let inside = |x: usize, y: usize| rects.iter().any(|r| x >= r[0] && x < r[2] && y >= r[1] && y < r[3]);
    let mut dist = vec![u32::MAX; w * h];
    let band = band as usize;
    for r in &rects {
        if r[0] >= r[2] || r[1] >= r[3] {
            continue;
        }
        let (x0, y0, x1, y1) = (r[0].saturating_sub(band), r[1].saturating_sub(band), (r[2] + band).min(w), (r[3] + band).min(h));
        for y in y0..y1 {
            for x in x0..x1 {
                if inside(x, y) {
                    continue;
                }
                let (sx, sy) = (x.clamp(r[0], r[2] - 1), y.clamp(r[1], r[3] - 1));
                let d = x.abs_diff(sx).max(y.abs_diff(sy)) as u32;
                let i = y * w + x;
                if d < dist[i] {
                    dist[i] = d;
                    plane[i] = plane[sy * w + sx];
                }
            }
        }
    }
}

/// Resize `src` (`sw × sh` pixels of `ch` channels) to `dw × dh` by area averaging: each output
/// pixel is the mean of the source area it covers, weighted by coverage. Meant for shrinking
/// (and the identity); premultiplied colour keeps transparent pixels from darkening edges.
pub fn resize(src: &[f32], sw: usize, sh: usize, ch: usize, dw: usize, dh: usize) -> Vec<f32> {
    if (sw, sh) == (dw, dh) || sw == 0 || sh == 0 || dw == 0 || dh == 0 || src.len() < sw * sh * ch {
        return if (sw, sh) == (dw, dh) { src.to_vec() } else { vec![0.0; dw * dh * ch] };
    }
    let xw = weights(sw, dw);
    let yw = weights(sh, dh);
    // Horizontal pass into dw × sh, then vertical.
    let mut tmp = vec![0f32; dw * sh * ch];
    for y in 0..sh {
        for (x, taps) in xw.iter().enumerate() {
            for &(sx, wgt) in taps {
                for c in 0..ch {
                    tmp[(y * dw + x) * ch + c] += src[(y * sw + sx) * ch + c] * wgt;
                }
            }
        }
    }
    let mut out = vec![0f32; dw * dh * ch];
    for (y, taps) in yw.iter().enumerate() {
        for &(sy, wgt) in taps {
            for x in 0..dw * ch {
                out[y * dw * ch + x] += tmp[sy * dw * ch + x] * wgt;
            }
        }
    }
    out
}

/// Per output sample, the source samples it covers and their weights (summing to 1).
fn weights(src: usize, dst: usize) -> Vec<Vec<(usize, f32)>> {
    let ratio = src as f64 / dst as f64;
    (0..dst)
        .map(|i| {
            let (a, b) = (i as f64 * ratio, (i + 1) as f64 * ratio);
            let mut taps = vec![];
            let mut s = a.floor() as usize;
            while (s as f64) < b && s < src {
                let cover = (b.min(s as f64 + 1.0) - a.max(s as f64)).max(0.0);
                if cover > 0.0 {
                    taps.push((s, (cover / (b - a)) as f32));
                }
                s += 1;
            }
            if taps.is_empty() {
                taps.push(((a as usize).min(src - 1), 1.0));
            }
            taps
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bt709_limited_range() {
        assert_eq!(ycbcr(0.0, 0.0, 0.0), (16, 128, 128));
        assert_eq!(ycbcr(1.0, 1.0, 1.0), (235, 128, 128));
        assert_eq!(ycbcr(1.0, 0.0, 0.0), (63, 102, 240));
        assert_eq!(ycbcr(0.0, 0.0, 1.0), (32, 240, 118));
        assert_eq!((grey(0.0), grey(1.0), grey(0.5)), (16, 235, 126));
    }

    #[test]
    fn regions_are_padded_with_their_own_edge() {
        let mut p = Picture::new(64, 32);
        let a = Rect { x: 0, y: 0, w: 15, h: 9 };
        let b = Rect { x: 32, y: 0, w: 8, h: 8 };
        p.put_colour(a, &[1.0, 1.0, 1.0, 1.0].repeat(15 * 9));
        p.put_grey(b, &[0.5; 64]);
        p.pad(&[a, b], 16);
        // Between them, each side repeats its own edge up to where the other is nearer.
        assert_eq!(p.y[5 * 64 + 20], 235);
        assert_eq!(p.y[5 * 64 + 28], 126);
        assert_eq!(p.y[20 * 64 + 3], 235, "below a, inside the band");
        assert_eq!(p.y[31 * 64 + 63], 16, "far from both: black");
        assert!(p.u.iter().all(|&u| u == 128));
    }

    #[test]
    fn area_resize_averages_and_keeps_flat_colour() {
        let src: Vec<f32> = (0..16).map(|i| i as f32).collect();
        assert_eq!(resize(&src, 4, 4, 1, 2, 2), vec![2.5, 4.5, 10.5, 12.5]);
        let flat = vec![0.25f32; 7 * 5 * 4];
        assert!(resize(&flat, 7, 5, 4, 3, 2).iter().all(|v| (v - 0.25).abs() < 1e-6));
        assert_eq!(resize(&src, 4, 4, 1, 4, 4), src);
    }
}
