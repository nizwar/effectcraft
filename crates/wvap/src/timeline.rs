//! Which comp frames a file holds, its animations and events, and where its chunks start.
//!
//! A file holds the union of its animations' frame ranges: ranges that overlap or touch form one
//! run (a segment), and a gap between segments is left out (its audio too). With every n-th
//! frame, each segment keeps every n-th frame from its first, and an animation keeps the kept
//! frames inside its range.

use std::collections::BTreeMap;

use effectcraft_project::Comp;
use effectcraft_time::Tick;

use crate::manifest::{check_next, valid_key};
use crate::{Error, Result};

/// The key of the only animation of a file exported without animations.
pub const DEFAULT_KEY: &str = "main";
/// The most frames one file holds.
pub const MAX_FRAMES: usize = 100_000;
/// The prefix of a comp marker comment that makes the marker an event (`event:impact`).
pub const EVENT_PREFIX: &str = "event:";

/// An animation as comp frames (both included).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Animation {
    pub key: String,
    pub first: i64,
    pub last: i64,
    pub looped: bool,
    pub next: Option<String>,
}

/// A named moment at a comp frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub frame: i64,
    pub name: String,
}

/// A run of kept comp frames: `frames` file frames from `file_first`, comp frames
/// `comp_first + i × nth`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub comp_first: i64,
    pub file_first: u32,
    pub frames: u32,
}

/// An animation as file frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileAnimation {
    pub key: String,
    pub first: u32,
    pub last: u32,
    pub looped: bool,
    pub next: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timeline {
    /// The comp frame of each file frame.
    pub numbers: Vec<i64>,
    pub nth: i64,
    pub segments: Vec<Segment>,
    pub animations: Vec<FileAnimation>,
    pub events: Vec<(u32, String)>,
}

fn bad(msg: String) -> Error {
    Error::Format(msg)
}

/// The comp markers with a duration as animations (`key`, `key loop`, `key next=<key>`).
pub fn animations_from_markers(comp: &Comp) -> std::result::Result<Vec<Animation>, String> {
    let list = effectcraft_wanim::plan::marker_ranges(comp, true, "`animations: \"markers\"`")?;
    Ok(list.into_iter().map(|(r, next)| Animation { key: r.key, first: r.first, last: r.last, looped: r.looped, next }).collect())
}

/// The comp markers without a duration commented `event:<name>`, as events.
pub fn events_from_markers(comp: &Comp) -> Vec<Event> {
    let mut out: Vec<Event> = comp
        .markers
        .iter()
        .filter(|m| m.duration <= Tick::ZERO)
        .filter_map(|m| {
            let name = m.comment.trim().strip_prefix(EVENT_PREFIX)?.trim();
            Some(Event { frame: comp.frame_rate.frame_at(m.time), name: name.to_string() })
        })
        .collect();
    out.sort_by_key(|e| e.frame);
    out
}

fn check(comp_frames: i64, animations: &[Animation]) -> Result<()> {
    let mut seen: Vec<&str> = vec![];
    for a in animations {
        if !valid_key(&a.key) {
            return Err(bad(format!("an animation key is 1 to 64 letters, digits, `_`, `.` or `-`, got `{}`", a.key.chars().take(80).collect::<String>())));
        }
        if seen.contains(&a.key.as_str()) {
            return Err(bad(format!("the animation key `{}` is used twice", a.key)));
        }
        seen.push(&a.key);
        if a.first < 0 || a.last < a.first || a.last >= comp_frames {
            return Err(bad(format!(
                "the animation `{}` is frames {} to {}, which is not a range inside the composition (frames 0 to {})",
                a.key,
                a.first,
                a.last,
                comp_frames - 1
            )));
        }
    }
    let ranges: Vec<(String, u32, u32, bool)> = animations.iter().map(|a| (a.key.clone(), 0, 0, a.looped)).collect();
    let next: BTreeMap<String, String> = animations.iter().filter_map(|a| Some((a.key.clone(), a.next.clone()?))).collect();
    check_next(&ranges, &next)
}

/// Plan the file: `animations` (none: one animation, `main`, repeating over `span`), every
/// `nth` frame, and `events` at comp frames.
pub fn plan(comp: &Comp, animations: &[Animation], events: &[Event], nth: u32, span: (Tick, Tick)) -> Result<Timeline> {
    let rate = comp.frame_rate;
    let comp_frames = rate.frame_at(comp.duration).max(0);
    let nth = nth.max(1) as i64;
    let owned;
    let animations = if animations.is_empty() {
        let (first, end) = (rate.frame_at(span.0).max(0), rate.frame_at(span.1).min(comp_frames));
        if end <= first {
            return Err(bad("the time span holds no frames".into()));
        }
        owned = [Animation { key: DEFAULT_KEY.into(), first, last: end - 1, looped: true, next: None }];
        &owned[..]
    } else {
        animations
    };
    check(comp_frames, animations)?;
    // Merge ranges that overlap or touch into segments.
    let mut spans: Vec<(i64, i64)> = animations.iter().map(|a| (a.first, a.last)).collect();
    spans.sort_unstable();
    let mut merged: Vec<(i64, i64)> = vec![];
    for (a, b) in spans {
        match merged.last_mut() {
            Some(last) if a <= last.1 + 1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    let mut segments = vec![];
    let mut numbers: Vec<i64> = vec![];
    for (a, b) in merged {
        let n = (b - a) / nth + 1;
        if numbers.len() as i64 + n > MAX_FRAMES as i64 {
            return Err(Error::TooLarge(format!(
                "more than {MAX_FRAMES} frames are more than a .wvap file should hold: export shorter animations or every n-th frame"
            )));
        }
        segments.push(Segment { comp_first: a, file_first: numbers.len() as u32, frames: n as u32 });
        numbers.extend((0..n).map(|i| a + i * nth));
    }
    let file_frame = |f: i64, up: bool| -> Option<u32> {
        let s = segments.iter().find(|s| f >= s.comp_first && f < s.comp_first + s.frames as i64 * nth)?;
        let k = f - s.comp_first;
        let i = if up { (k + nth - 1) / nth } else { k / nth };
        (i < s.frames as i64).then(|| s.file_first + i as u32)
    };
    let mut out = Vec::with_capacity(animations.len());
    for a in animations {
        let (Some(first), Some(last)) = (file_frame(a.first, true), file_frame(a.last, false)) else {
            return Err(bad(format!("with every {nth}th frame the animation `{}` keeps no frame", a.key)));
        };
        if last < first {
            return Err(bad(format!("with every {nth}th frame the animation `{}` keeps no frame", a.key)));
        }
        out.push(FileAnimation { key: a.key.clone(), first, last, looped: a.looped, next: a.next.clone() });
    }
    let mut ev = Vec::with_capacity(events.len());
    for e in events {
        if !valid_key(&e.name) {
            return Err(bad(format!("an event name is 1 to 64 letters, digits, `_`, `.` or `-`, got `{}`", e.name.chars().take(80).collect::<String>())));
        }
        let f = file_frame(e.frame, false).ok_or_else(|| bad(format!("the event `{}` at frame {} is outside every animation", e.name, e.frame)))?;
        ev.push((f, e.name.clone()));
    }
    ev.sort();
    Ok(Timeline { numbers, nth, segments, animations: out, events: ev })
}

impl Timeline {
    pub fn frames(&self) -> u32 {
        self.numbers.len() as u32
    }

    /// Chunk starts: every segment and animation start (and the frame after each animation),
    /// then each stretch between them cut into chunks of about `frames_per_chunk`.
    pub fn chunk_starts(&self, frames_per_chunk: u32) -> Vec<u32> {
        let total = self.frames();
        let mut cuts: Vec<u32> = std::iter::once(0)
            .chain(self.segments.iter().map(|s| s.file_first))
            .chain(self.animations.iter().flat_map(|a| [a.first, a.last + 1]))
            .filter(|&f| f < total)
            .collect();
        cuts.sort_unstable();
        cuts.dedup();
        let per = frames_per_chunk.max(1) as f64;
        let mut out = vec![];
        for (i, &a) in cuts.iter().enumerate() {
            let b = cuts.get(i + 1).copied().unwrap_or(total);
            let len = b - a;
            let k = ((len as f64 / per).round() as u32).max(1);
            out.extend((0..k).map(|j| a + (len as u64 * j as u64 / k as u64) as u32));
        }
        out
    }
}

/// A constant frame rate for frames shown for `delays_ms` each (an animated picture), and how
/// many frames of that rate each one covers (a held frame is repeated, which costs the video
/// almost nothing). The lowest common rate (24, 25, 30, 50 or 60 a second, or one frame per
/// delay) is taken whose frame times are within a quarter of a frame of every
/// picture's start and of the end, without dropping a picture; else one frame per greatest
/// common divisor of the delays. Returns `(numerator, denominator, frames per picture)`.
pub fn rate_for_delays(delays_ms: &[u32]) -> (u32, u32, Vec<u32>) {
    let mut bounds = vec![0u64];
    for &d in delays_ms {
        bounds.push(bounds.last().copied().unwrap_or(0) + d.max(1) as u64);
    }
    let gcd = |a: u32, b: u32| {
        let (mut a, mut b) = (a, b);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    };
    let step = delays_ms.iter().fold(0, |g, &d| gcd(g, d.max(1))).max(1);
    let mut candidates: Vec<(u32, u32)> = vec![(24, 1), (25, 1), (30, 1), (50, 1), (60, 1)];
    candidates.extend(delays_ms.iter().map(|&d| (1000, d.max(1))));
    candidates.sort_by(|a, b| (a.0 as u64 * b.1 as u64).cmp(&(b.0 as u64 * a.1 as u64)));
    let frames_at = |ms: u64, (n, d): (u32, u32)| -> u64 { (ms * n as u64 + 500 * d as u64) / (1000 * d as u64) };
    for c in candidates {
        let period = 1000.0 * c.1 as f64 / c.0 as f64;
        let fits = bounds.iter().all(|&ms| (ms as f64 - frames_at(ms, c) as f64 * period).abs() <= period / 4.0);
        let spans: Vec<u32> = bounds.windows(2).map(|w| (frames_at(w[1], c) - frames_at(w[0], c)) as u32).collect();
        if fits && spans.iter().all(|&s| s > 0) {
            return (c.0, c.1, spans);
        }
    }
    (1000, step, delays_ms.iter().map(|&d| (d.max(1) / step).max(1)).collect())
}

#[cfg(test)]
mod tests {
    use effectcraft_project::Marker;
    use effectcraft_time::FrameRate;

    use super::*;

    fn comp(seconds: f64) -> Comp {
        Comp::new(64, 64, FrameRate::FPS_30, Tick::from_seconds_f64(seconds))
    }

    fn anim(key: &str, first: i64, last: i64, looped: bool, next: Option<&str>) -> Animation {
        Animation { key: key.into(), first, last, looped, next: next.map(str::to_string) }
    }

    #[test]
    fn animated_picture_delays_get_the_lowest_rate_that_fits() {
        // 30 frames a second rounded to milliseconds, with held frames.
        let (n, d, spans) = rate_for_delays(&[33, 34, 33, 67, 33, 700, 167]);
        assert_eq!((n, d), (30, 1));
        assert_eq!(spans, vec![1, 1, 1, 2, 1, 21, 5]);
        // 70 ms frames and a longer last one: one frame per 70 ms.
        let (n, d, spans) = rate_for_delays(&[70, 70, 70, 150]);
        assert_eq!((n, d, spans), (1000, 70, vec![1, 1, 1, 2]));
        assert_eq!(rate_for_delays(&[55, 55]), (1000, 55, vec![1, 1]));
        assert_eq!(rate_for_delays(&[40, 40]), (25, 1, vec![1, 1]));
    }

    #[test]
    fn without_animations_the_span_is_main() {
        let t = plan(&comp(2.0), &[], &[], 1, (Tick(0), Tick::from_seconds_f64(2.0))).unwrap();
        assert_eq!(t.frames(), 60);
        assert_eq!(t.animations, vec![FileAnimation { key: "main".into(), first: 0, last: 59, looped: true, next: None }]);
        assert_eq!(t.chunk_starts(60), vec![0]);
        assert_eq!(t.chunk_starts(25), vec![0, 30]);
    }

    #[test]
    fn gaps_are_left_out_and_animations_start_chunks() {
        let a = [anim("intro", 0, 29, false, Some("idle")), anim("idle", 30, 89, true, None), anim("outro", 120, 149, false, None)];
        let ev = [Event { frame: 42, name: "impact".into() }];
        let t = plan(&comp(5.0), &a, &ev, 1, (Tick(0), Tick(0))).unwrap();
        assert_eq!(t.frames(), 120, "frames 90 to 119 are in no animation");
        assert_eq!(t.segments.len(), 2);
        assert_eq!((t.animations[2].first, t.animations[2].last), (90, 119));
        assert_eq!(t.events, vec![(42, "impact".into())]);
        assert_eq!(t.chunk_starts(60), vec![0, 30, 90]);
        // Every n-th frame: animations keep the kept frames inside their range.
        let t = plan(&comp(5.0), &a, &[], 2, (Tick(0), Tick(0))).unwrap();
        assert_eq!((t.animations[1].first, t.animations[1].last), (15, 44));
        assert_eq!(t.numbers[15], 30);
    }

    #[test]
    fn bad_animations_and_events_are_errors() {
        let c = comp(2.0);
        let s = (Tick(0), Tick(0));
        assert!(plan(&c, &[anim("a b", 0, 1, false, None)], &[], 1, s).is_err());
        assert!(plan(&c, &[anim("a", 0, 1, false, None), anim("a", 2, 3, false, None)], &[], 1, s).is_err());
        assert!(plan(&c, &[anim("a", 0, 60, false, None)], &[], 1, s).is_err(), "past the comp");
        assert!(plan(&c, &[anim("a", 0, 1, false, Some("b"))], &[], 1, s).is_err(), "next names nothing");
        let cycle = [anim("a", 0, 9, false, Some("b")), anim("b", 10, 19, false, Some("a"))];
        assert!(plan(&c, &cycle, &[], 1, s).is_err(), "a cycle without a loop");
        let looped = [anim("a", 0, 9, false, Some("b")), anim("b", 10, 19, true, Some("a"))];
        assert!(plan(&c, &looped, &[], 1, s).is_ok(), "a loop ends the chain");
        assert!(plan(&c, &[anim("a", 0, 9, false, None)], &[Event { frame: 20, name: "x".into() }], 1, s).is_err());
    }

    #[test]
    fn markers_give_animations_and_events() {
        let mut c = comp(3.0);
        let m =
            |t: f64, d: f64, s: &str| Marker { time: Tick::from_seconds_f64(t), duration: Tick::from_seconds_f64(d), comment: s.into(), ..Default::default() };
        c.markers = vec![m(0.0, 1.0, "intro next=idle"), m(1.0, 2.0, "idle loop"), m(1.5, 0.0, "event:impact"), m(0.5, 0.0, "a note")];
        let a = animations_from_markers(&c).unwrap();
        assert_eq!(a, vec![anim("intro", 0, 29, false, Some("idle")), anim("idle", 30, 89, true, None)]);
        assert_eq!(events_from_markers(&c), vec![Event { frame: 45, name: "impact".into() }]);
        c.markers.push(m(2.0, 0.5, "x next=y loop extra"));
        assert!(animations_from_markers(&c).unwrap_err().contains("next=<key>"));
    }
}
