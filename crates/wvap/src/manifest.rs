//! The rules a manifest's known fields follow (SPEC §Manifest, §Chunks, §Animations, §Slots).
//! Readers refuse a file that breaks one; the writer checks its own output with the same code.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::layout::Rect;
use crate::{Error, Result};

/// One entry of `chunks`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkEntry {
    pub offset: u64,
    pub length: u64,
    pub first_frame: u32,
    pub frame_count: u32,
    pub first_audio_packet: u32,
    pub audio_packets: u32,
}

/// The checked fields of a manifest.
#[derive(Clone, Debug, PartialEq)]
pub struct Manifest {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub frame_count: u32,
    pub content_rect: Rect,
    pub hvcc: Vec<u8>,
    pub coded: (u32, u32),
    pub rgb: Rect,
    pub alpha: Option<Rect>,
    pub masks: Vec<Option<Rect>>,
    pub premultiplied: bool,
    pub audio: bool,
    pub chunks: Vec<ChunkEntry>,
    /// Key → (first, last, loop).
    pub animations: Vec<(String, u32, u32, bool)>,
}

fn bad(msg: impl Into<String>) -> Error {
    Error::Format(msg.into())
}

fn u32_of(v: Option<&Value>, what: &str) -> Result<u32> {
    v.and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()).ok_or_else(|| bad(format!("manifest field `{what}` is missing or out of range")))
}

fn field<'a>(m: &'a Value, k: &str) -> Result<&'a Value> {
    m.get(k).ok_or_else(|| bad(format!("the manifest has no `{k}`")))
}

pub(crate) fn rect_of(v: &Value, what: &str) -> Result<Rect> {
    let a = v.as_array().filter(|a| a.len() == 4).ok_or_else(|| bad(format!("`{what}` is not [x, y, w, h]")))?;
    let n = |i: usize| u32_of(a.get(i), what);
    let r = Rect { x: n(0)?, y: n(1)?, w: n(2)?, h: n(3)? };
    if r.w == 0 || r.h == 0 || r.right().is_none() || r.bottom().is_none() {
        return Err(bad(format!("`{what}` is empty or out of range")));
    }
    Ok(r)
}

/// 1 to 64 of `A-Z a-z 0-9 _ . -`, the rule for animation and slot keys and event names.
pub fn valid_key(k: &str) -> bool {
    (1..=64).contains(&k.len()) && k.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

fn inside(r: Rect, w: u32, h: u32) -> bool {
    r.right().is_some_and(|x| x <= w) && r.bottom().is_some_and(|y| y <= h)
}

fn check_video(v: &Value) -> Result<(Vec<u8>, (u32, u32), Rect, Option<Rect>, bool)> {
    if v.get("codec").and_then(Value::as_str) != Some("hevc") {
        return Err(bad("the video codec is not hevc"));
    }
    let hvcc = v.get("config").and_then(Value::as_str).and_then(crate::base64::decode).ok_or_else(|| bad("`video.config` is not Base64"))?;
    if hvcc.len() < 23 || hvcc.first() != Some(&1) || hvcc.get(21).map(|b| b & 3) != Some(3) {
        return Err(bad("`video.config` is not an hvcC record with 4-byte NAL lengths"));
    }
    let coded = (u32_of(v.get("codedWidth"), "codedWidth")?, u32_of(v.get("codedHeight"), "codedHeight")?);
    if coded.0 == 0 || coded.1 == 0 {
        return Err(bad("the coded picture is empty"));
    }
    if !matches!(v.get("colorMatrix").and_then(Value::as_str), Some("bt709" | "bt601")) || v.get("fullRange").and_then(Value::as_bool).is_none() {
        return Err(bad("`colorMatrix` is not bt709 or bt601, or `fullRange` is not true or false"));
    }
    let rgb = rect_of(field(v, "rgb")?, "video.rgb")?;
    let alpha = match field(v, "alpha")? {
        Value::Null => None,
        a => Some(rect_of(a, "video.alpha")?),
    };
    let premultiplied = v.get("premultiplied").and_then(Value::as_bool).ok_or_else(|| bad("`premultiplied` is not true or false"))?;
    u32_of(v.get("reorderDepth"), "reorderDepth")?;
    for k in ["averageKbps", "peakKbps"] {
        v.get(k).and_then(Value::as_f64).filter(|v| v.is_finite() && *v >= 0.0).ok_or_else(|| bad(format!("`video.{k}` is not a number")))?;
    }
    Ok((hvcc, coded, rgb, alpha, premultiplied))
}

fn check_audio(a: &Value) -> Result<bool> {
    if a.is_null() {
        return Ok(false);
    }
    let ok = a.get("codec").and_then(Value::as_str) == Some("opus")
        && a.get("sampleRate").and_then(Value::as_u64) == Some(48000)
        && matches!(a.get("channels").and_then(Value::as_u64), Some(1 | 2))
        && a.get("preSkip").and_then(Value::as_u64).is_some_and(|v| v <= u16::MAX as u64)
        && a.get("frameSamples").and_then(Value::as_u64) == Some(960);
    if !ok {
        return Err(bad("`audio` is not Opus at 48 kHz, 1 or 2 channels, 960 samples per packet"));
    }
    Ok(true)
}

fn check_chunks(m: &Value, frame_count: u32, audio: bool) -> Result<Vec<ChunkEntry>> {
    let list = field(m, "chunks")?.as_array().filter(|l| !l.is_empty()).ok_or_else(|| bad("`chunks` is not a list of chunks"))?;
    let (mut next_frame, mut next_packet) = (0u32, 0u32);
    let mut out = Vec::with_capacity(list.len().min(1 << 16));
    for c in list {
        let n = |k: &str| u32_of(c.get(k), k);
        let u = |k: &str| c.get(k).and_then(Value::as_u64).ok_or_else(|| bad(format!("chunk field `{k}` is missing")));
        let e = ChunkEntry {
            offset: u("offset")?,
            length: u("length")?,
            first_frame: n("firstFrame")?,
            frame_count: n("frameCount")?,
            first_audio_packet: n("firstAudioPacket")?,
            audio_packets: n("audioPackets")?,
        };
        if e.first_frame != next_frame || e.frame_count == 0 || n("samples")? != e.frame_count || e.first_audio_packet != next_packet {
            return Err(bad("the chunks do not cover the frames and packets in order without gaps"));
        }
        if !audio && e.audio_packets != 0 {
            return Err(bad("a silent file has audio packets"));
        }
        next_frame = next_frame.checked_add(e.frame_count).ok_or_else(|| bad("chunk frames overflow"))?;
        next_packet = next_packet.checked_add(e.audio_packets).ok_or_else(|| bad("audio packets overflow"))?;
        out.push(e);
    }
    if next_frame != frame_count {
        return Err(bad("the chunks do not cover every frame"));
    }
    Ok(out)
}

fn check_animations(m: &Value, frame_count: u32, chunks: &[ChunkEntry]) -> Result<Vec<(String, u32, u32, bool)>> {
    let list = field(m, "animations")?.as_array().filter(|l| !l.is_empty()).ok_or_else(|| bad("a file needs at least one animation"))?;
    let mut out: Vec<(String, u32, u32, bool)> = Vec::with_capacity(list.len().min(1024));
    let mut next: BTreeMap<String, String> = BTreeMap::new();
    for a in list {
        let key = a.get("key").and_then(Value::as_str).filter(|k| valid_key(k)).ok_or_else(|| bad("an animation key is not 1 to 64 of A-Z a-z 0-9 _ . -"))?;
        let (first, last) = (u32_of(a.get("firstFrame"), "firstFrame")?, u32_of(a.get("lastFrame"), "lastFrame")?);
        let looped = a.get("loop").and_then(Value::as_bool).ok_or_else(|| bad(format!("animation `{key}` has no `loop`")))?;
        if first > last || last >= frame_count || out.iter().any(|o| o.0 == key) {
            return Err(bad(format!("animation `{key}` is used twice or is not a range of the frames")));
        }
        if !chunks.iter().any(|c| c.first_frame == first) {
            return Err(bad(format!("animation `{key}` does not start a chunk")));
        }
        match a.get("next") {
            None | Some(Value::Null) => {}
            Some(Value::String(n)) => {
                next.insert(key.to_string(), n.clone());
            }
            Some(_) => return Err(bad(format!("animation `{key}` has a `next` that is not a key"))),
        }
        out.push((key.to_string(), first, last, looped));
    }
    check_next(&out, &next)?;
    Ok(out)
}

/// Every `next` names an animation, and no chain of `next` without a `loop` comes back on itself.
pub fn check_next(animations: &[(String, u32, u32, bool)], next: &BTreeMap<String, String>) -> Result<()> {
    let looped = |k: &str| animations.iter().find(|a| a.0 == k).map(|a| a.3);
    for (from, to) in next {
        if looped(to).is_none() {
            return Err(bad(format!("animation `{from}` is followed by `{to}`, which does not exist")));
        }
        let mut at = from.as_str();
        let mut seen = vec![at];
        while let (Some(false), Some(n)) = (looped(at), next.get(at)) {
            if seen.contains(&n.as_str()) {
                return Err(bad(format!("the animations after `{from}` come back to `{n}` without a loop")));
            }
            seen.push(n);
            at = n;
        }
    }
    Ok(())
}

fn check_events(m: &Value, frame_count: u32) -> Result<()> {
    for e in field(m, "events")?.as_array().ok_or_else(|| bad("`events` is not a list"))? {
        let f = u32_of(e.get("frame"), "events.frame")?;
        if f >= frame_count || !e.get("name").and_then(Value::as_str).is_some_and(valid_key) {
            return Err(bad("an event is past the last frame or has no valid name"));
        }
    }
    Ok(())
}

fn check_text(t: &Value) -> Result<()> {
    let colour =
        |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|s| s.len() == 9 && s.starts_with('#') && s[1..].bytes().all(|c| c.is_ascii_hexdigit()));
    let num = |v: Option<&Value>| v.and_then(Value::as_f64).is_some_and(f64::is_finite);
    let ok = t.get("size").and_then(Value::as_f64).is_some_and(|s| s.is_finite() && s > 0.0)
        && t.get("weight").and_then(Value::as_u64).is_some_and(|w| (100..=900).contains(&w))
        && colour(t.get("color"))
        && matches!(t.get("align").and_then(Value::as_str), Some("start" | "center" | "end"))
        && t.get("maxLines").and_then(Value::as_u64).is_some_and(|n| n >= 1)
        && t.get("minScale").and_then(Value::as_f64).is_some_and(|s| s > 0.0 && s <= 1.0)
        && t.get("shadow").is_none_or(|s| s.is_null() || (colour(s.get("color")) && ["radius", "dx", "dy"].iter().all(|k| num(s.get(*k)))))
        && t.get("stroke").is_none_or(|s| s.is_null() || (colour(s.get("color")) && num(s.get("width"))));
    if !ok {
        return Err(bad("a text slot's `text` breaks the format's rules"));
    }
    Ok(())
}

fn check_slots(m: &Value, frame_count: u32) -> Result<Vec<Option<Rect>>> {
    let slots = field(m, "slots")?.as_array().ok_or_else(|| bad("`slots` is not a list"))?;
    let mut keys: Vec<&str> = vec![];
    let mut masks = vec![];
    for s in slots {
        let key =
            s.get("key").and_then(Value::as_str).filter(|k| valid_key(k) && !keys.contains(k)).ok_or_else(|| bad("a slot key is invalid or used twice"))?;
        keys.push(key);
        let kind = s.get("kind").and_then(Value::as_str);
        let sized = u32_of(s.get("width"), "slot width")? > 0 && u32_of(s.get("height"), "slot height")? > 0;
        let z = matches!(s.get("z").and_then(Value::as_str), Some("below" | "above"));
        let fit = s.get("fit").is_none_or(|f| matches!(f.as_str(), Some("cover" | "contain" | "fill")));
        if !sized || !z || !fit || !matches!(kind, Some("image" | "text")) {
            return Err(bad(format!("slot `{key}` breaks the format's rules")));
        }
        if kind == Some("text") {
            check_text(s.get("text").ok_or_else(|| bad(format!("text slot `{key}` has no `text`")))?)?;
        }
        masks.push(match field(s, "mask")? {
            Value::Null => None,
            r => Some(rect_of(r, "slot mask")?),
        });
    }
    for t in field(m, "slotTracks")?.as_array().ok_or_else(|| bad("`slotTracks` is not a list"))? {
        let slot = u32_of(t.get("slot"), "slotTracks.slot")? as usize;
        if slot >= slots.len() {
            return Err(bad("a slot track names a slot that does not exist"));
        }
        let mut last: Option<u32> = None;
        for f in t.get("frames").and_then(Value::as_array).ok_or_else(|| bad("a slot track has no frames"))? {
            let a = f
                .as_array()
                .filter(|a| a.len() == 8 && a.iter().all(|v| v.as_f64().is_some_and(f64::is_finite)))
                .ok_or_else(|| bad("a slot track entry is not 8 numbers"))?;
            let frame = u32_of(a.first(), "slot track frame")?;
            if frame >= frame_count || last.is_some_and(|l| frame <= l) {
                return Err(bad("slot track frames are not ascending frames of the file"));
            }
            last = Some(frame);
        }
    }
    Ok(masks)
}

/// Check a decrypted manifest against the format's rules.
pub fn check(m: &Value) -> Result<Manifest> {
    if m.get("format").and_then(Value::as_str) != Some("wvap") || m.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(bad("the manifest is not a version 1 wvap manifest"));
    }
    let (width, height) = (u32_of(m.get("width"), "width")?, u32_of(m.get("height"), "height")?);
    let fps = m.get("fps").and_then(Value::as_f64).filter(|f| f.is_finite() && *f > 0.0).ok_or_else(|| bad("`fps` is not a positive number"))?;
    let frame_count = u32_of(m.get("frameCount"), "frameCount")?;
    if width == 0 || height == 0 || frame_count == 0 {
        return Err(bad("the canvas or the frames are empty"));
    }
    let content_rect = rect_of(field(m, "contentRect")?, "contentRect")?;
    if !inside(content_rect, width, height) {
        return Err(bad("`contentRect` reaches outside the canvas"));
    }
    let (hvcc, coded, rgb, alpha, premultiplied) = check_video(field(m, "video")?)?;
    let audio = check_audio(field(m, "audio")?)?;
    let chunks = check_chunks(m, frame_count, audio)?;
    let animations = check_animations(m, frame_count, &chunks)?;
    check_events(m, frame_count)?;
    let masks = check_slots(m, frame_count)?;
    let regions: Vec<Rect> = std::iter::once(rgb).chain(alpha).chain(masks.iter().flatten().copied()).collect();
    if regions.iter().any(|r| !inside(*r, coded.0, coded.1)) {
        return Err(bad("a region reaches outside the decoded picture"));
    }
    for (i, a) in regions.iter().enumerate() {
        if regions.iter().skip(i + 1).any(|b| a.overlaps(b)) {
            return Err(bad("two regions of the decoded picture overlap"));
        }
    }
    Ok(Manifest { width, height, fps, frame_count, content_rect, hvcc, coded, rgb, alpha, masks, premultiplied, audio, chunks, animations })
}
