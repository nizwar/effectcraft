//! Where the colour, alpha and slot-mask regions go in the decoded picture.
//!
//! Each region starts on a multiple of 16 pixels and keeps 16 pixels from the next one, so that
//! chroma subsampling, motion compensation and the in-loop filters never mix two regions. The
//! alpha and mask regions go either beside the colour region (a column on its right) or below it
//! (a row under it); the writer takes whichever needs fewer coded pixels within HEVC level 4.1.

/// `[x, y, w, h]` in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn right(&self) -> Option<u32> {
        self.x.checked_add(self.w)
    }
    pub fn bottom(&self) -> Option<u32> {
        self.y.checked_add(self.h)
    }
    pub fn overlaps(&self, o: &Rect) -> bool {
        let (r, b, or, ob) = (self.x as u64 + self.w as u64, self.y as u64 + self.h as u64, o.x as u64 + o.w as u64, o.y as u64 + o.h as u64);
        (self.x as u64) < or && (o.x as u64) < r && (self.y as u64) < ob && (o.y as u64) < b
    }
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!([self.x, self.y, self.w, self.h])
    }
}

/// HEVC level 4.1 (Main tier): the largest picture side a writer uses and MaxLumaPs.
pub const MAX_SIDE: u32 = 4096;
pub const MAX_LUMA: u64 = 2_228_224;
/// Region alignment and the gap between regions.
pub const ALIGN: u32 = 16;
pub const GAP: u32 = 16;

fn align(v: u32) -> u32 {
    v.div_ceil(ALIGN).saturating_mul(ALIGN)
}

/// The regions of a picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The decoded picture: multiples of 16, so that no decoder has to crop.
    pub coded: (u32, u32),
    pub rgb: Rect,
    pub alpha: Option<Rect>,
    /// One per mask size given, in order.
    pub masks: Vec<Rect>,
    /// The side regions sit below the colour region (else beside it).
    pub below: bool,
}

impl Layout {
    pub fn area(&self) -> u64 {
        self.coded.0 as u64 * self.coded.1 as u64
    }
    /// Within level 4.1.
    pub fn fits(&self) -> bool {
        self.coded.0 <= MAX_SIDE && self.coded.1 <= MAX_SIDE && self.area() <= MAX_LUMA
    }
    /// Every region, colour first.
    pub fn regions(&self) -> Vec<Rect> {
        std::iter::once(self.rgb).chain(self.alpha).chain(self.masks.iter().copied()).collect()
    }
}

/// Stack `sizes` along one axis from `start` (`down`: vertically), each on a multiple of 16 and
/// 16 pixels from the one before. Returns the rectangles (the other coordinate is `across`) and
/// where the run ends.
fn stack(sizes: &[(u32, u32)], start: u32, across: u32, down: bool) -> (Vec<Rect>, u32) {
    let mut at = start;
    let mut out = Vec::with_capacity(sizes.len());
    let mut end = start;
    for &(w, h) in sizes {
        let r = if down { Rect { x: across, y: at, w, h } } else { Rect { x: at, y: across, w, h } };
        end = if down { at.saturating_add(h) } else { at.saturating_add(w) };
        at = align(end.saturating_add(GAP));
        out.push(r);
    }
    (out, end)
}

fn place(rgb: (u32, u32), alpha: Option<(u32, u32)>, masks: &[(u32, u32)], below: bool) -> Layout {
    let rgb_rect = Rect { x: 0, y: 0, w: rgb.0, h: rgb.1 };
    let side: Vec<(u32, u32)> = alpha.into_iter().chain(masks.iter().copied()).collect();
    if side.is_empty() {
        return Layout { coded: (align(rgb.0), align(rgb.1)), rgb: rgb_rect, alpha: None, masks: vec![], below: false };
    }
    let (rects, end) = if below { stack(&side, 0, align(rgb.1.saturating_add(GAP)), false) } else { stack(&side, 0, align(rgb.0.saturating_add(GAP)), true) };
    let far = rects.iter().map(|r| if below { r.y.saturating_add(r.h) } else { r.x.saturating_add(r.w) }).max().unwrap_or(0);
    let coded = if below { (align(rgb.0.max(end)), align(far)) } else { (align(far), align(rgb.1.max(end))) };
    let mut it = rects.into_iter();
    let alpha_rect = alpha.and_then(|_| it.next());
    Layout { coded, rgb: rgb_rect, alpha: alpha_rect, masks: it.collect(), below }
}

/// The smaller of the two layouts that fits level 4.1, or `None` when neither does.
pub fn pack(rgb: (u32, u32), alpha: Option<(u32, u32)>, masks: &[(u32, u32)]) -> Option<Layout> {
    let beside = place(rgb, alpha, masks, false);
    let below = place(rgb, alpha, masks, true);
    [beside, below].into_iter().filter(Layout::fits).min_by_key(Layout::area)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_goes_beside_or_below_whichever_is_smaller() {
        let beside = place((750, 1200), Some((375, 600)), &[], false);
        assert_eq!(beside.rgb, Rect { x: 0, y: 0, w: 750, h: 1200 });
        assert_eq!(beside.alpha, Some(Rect { x: 768, y: 0, w: 375, h: 600 }));
        assert_eq!(beside.coded, (1152, 1200));
        let below = place((750, 1200), Some((375, 600)), &[], true);
        assert_eq!(below.alpha, Some(Rect { x: 0, y: 1216, w: 375, h: 600 }));
        assert_eq!(below.coded, (752, 1824));
        // 752 × 1824 is fewer pixels than 1152 × 1200.
        assert_eq!(pack((750, 1200), Some((375, 600)), &[]), Some(below));
        // A wide picture: beside (1824 × 400) beats below (1200 × 624).
        let l = pack((1200, 400), Some((600, 200)), &[]).unwrap();
        assert!(!l.below);
        assert_eq!((l.alpha, l.coded), (Some(Rect { x: 1216, y: 0, w: 600, h: 200 }), (1824, 400)));
        // Opaque: just the colour, padded to 16.
        assert_eq!(pack((750, 1200), None, &[]).unwrap().coded, (752, 1200));
    }

    #[test]
    fn regions_are_aligned_apart_and_never_overlap() {
        let l = pack((333, 517), Some((167, 259)), &[(60, 60), (101, 17)]).unwrap();
        let r = l.regions();
        for (i, a) in r.iter().enumerate() {
            assert_eq!((a.x % 16, a.y % 16), (0, 0), "{a:?}");
            assert!(a.right().unwrap() <= l.coded.0 && a.bottom().unwrap() <= l.coded.1);
            for b in &r[i + 1..] {
                assert!(!a.overlaps(b));
                // 16 pixels apart along the axis that separates them.
                let gap_x = b.x.saturating_sub(a.x + a.w).max(a.x.saturating_sub(b.x + b.w));
                let gap_y = b.y.saturating_sub(a.y + a.h).max(a.y.saturating_sub(b.y + b.h));
                assert!(gap_x >= 16 || gap_y >= 16, "{a:?} {b:?}");
            }
        }
        assert_eq!((l.coded.0 % 16, l.coded.1 % 16), (0, 0));
    }

    #[test]
    fn level_4_1_limits_the_picture() {
        assert!(pack((1920, 1080), None, &[]).is_some());
        assert!(pack((4097, 16), None, &[]).is_none(), "wider than 4096");
        assert!(pack((1500, 1500), None, &[]).is_none(), "2 250 000 luma samples");
        // 1080 × 1920 with half alpha beside: 1648 × 1920 is above MaxLumaPs, below too.
        assert!(pack((1080, 1920), Some((540, 960)), &[]).is_none());
        assert!(pack((750, 1624), Some((375, 812)), &[]).is_some());
    }
}
