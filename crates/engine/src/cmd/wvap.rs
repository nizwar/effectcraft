//! File ▸ Export ▸ WVAP… (`effectcraft-wvap`): the comp as an encrypted `.wvap` video
//! animation (HEVC with its alpha beside the colour, Opus audio, animations, events, slots).
//!
//! Animations and events come from the parameters or from comp markers: a marker with a
//! duration is an animation (`intro next=idle`, `idle loop`), a marker without one commented
//! `event:<name>` is an event. Layers named `{{key}}` are slots. Files use the official `.wanim`
//! key (see [`super::wanim`]) unless the command is given a custom `key`.

use effectcraft_render::RenderOpts;
use effectcraft_wvap::timeline::{animations_from_markers, events_from_markers};
use effectcraft_wvap::{Animation, EncoderChoice, Event, Nonces, Options, Quality, Source};
use serde_json::{Value, json};

use super::wanim::{BUILT_IN_KEY, key};
use super::{CommandSpec, b_p, bad, comp_id, has_comp, str_p};
use crate::{EngineError, Result, Session, cmd};

const CMD: &str = "file.exportWvap";

fn err(e: effectcraft_wvap::Error) -> EngineError {
    EngineError::Other(e.to_string())
}

/// A list parameter's entry `obj[k]` as a whole number.
fn whole(obj: &serde_json::Map<String, Value>, k: &str, what: &str) -> Result<i64> {
    obj.get(k).and_then(Value::as_i64).ok_or_else(|| bad(CMD, format!("`{what}.{k}` must be a whole frame number")))
}

fn only(obj: &serde_json::Map<String, Value>, fields: &[&str], what: &str) -> Result<()> {
    match obj.keys().find(|k| !fields.contains(&k.as_str())) {
        Some(k) => Err(bad(CMD, format!("`{what}` has an unknown field `{k}`; accepted: {}", fields.join(", ")))),
        None => Ok(()),
    }
}

/// `animations`: absent (one animation, `main`), `"markers"`, or `[{key, firstFrame, lastFrame,
/// loop?, next?}]`.
fn animations(comp: &effectcraft_project::Comp, p: &Value) -> Result<Vec<Animation>> {
    let list = match p.get("animations") {
        None | Some(Value::Null) => return Ok(vec![]),
        Some(Value::String(s)) if s == "markers" => return animations_from_markers(comp).map_err(|e| bad(CMD, e)),
        Some(Value::Array(list)) if !list.is_empty() && list.len() <= 256 => list,
        Some(_) => return Err(bad(CMD, "`animations` is a list of 1 to 256 {key, firstFrame, lastFrame, loop?, next?}, or \"markers\"")),
    };
    list.iter()
        .enumerate()
        .map(|(i, a)| {
            let what = format!("animations[{i}]");
            let obj = a.as_object().ok_or_else(|| bad(CMD, format!("`{what}` is not {{key, firstFrame, lastFrame, loop?, next?}}")))?;
            only(obj, &["key", "firstFrame", "lastFrame", "loop", "next"], &what)?;
            let key = obj.get("key").and_then(Value::as_str).ok_or_else(|| bad(CMD, format!("`{what}` has no `key`")))?;
            let looped = match obj.get("loop") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err(bad(CMD, format!("`{what}.loop` must be true or false"))),
            };
            let next = match obj.get("next") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return Err(bad(CMD, format!("`{what}.next` must be an animation key"))),
            };
            Ok(Animation { key: key.into(), first: whole(obj, "firstFrame", &what)?, last: whole(obj, "lastFrame", &what)?, looped, next })
        })
        .collect()
}

/// `events`: absent or `"markers"` (comp markers commented `event:<name>`), or `[{frame, name}]`.
fn events(comp: &effectcraft_project::Comp, p: &Value) -> Result<Vec<Event>> {
    let list = match p.get("events") {
        None | Some(Value::Null) => return Ok(events_from_markers(comp)),
        Some(Value::String(s)) if s == "markers" => return Ok(events_from_markers(comp)),
        Some(Value::Array(list)) if list.len() <= 4096 => list,
        Some(_) => return Err(bad(CMD, "`events` is a list of {frame, name}, or \"markers\"")),
    };
    list.iter()
        .enumerate()
        .map(|(i, e)| {
            let what = format!("events[{i}]");
            let obj = e.as_object().ok_or_else(|| bad(CMD, format!("`{what}` is not {{frame, name}}")))?;
            only(obj, &["frame", "name"], &what)?;
            let name = obj.get("name").and_then(Value::as_str).ok_or_else(|| bad(CMD, format!("`{what}` has no `name`")))?;
            Ok(Event { frame: whole(obj, "frame", &what)?, name: name.into() })
        })
        .collect()
}

fn number(p: &Value, k: &str, lo: f64, hi: f64) -> Result<Option<f64>> {
    match p.get(k).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => {
            v.as_f64().filter(|v| v.is_finite() && (lo..=hi).contains(v)).map(Some).ok_or_else(|| bad(CMD, format!("`{k}` must be a number from {lo} to {hi}")))
        }
    }
}

fn choice<T>(p: &Value, k: &str, parse: fn(&str) -> Option<T>, names: &str) -> Result<Option<T>> {
    match p.get(k).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => v.as_str().and_then(parse).map(Some).ok_or_else(|| bad(CMD, format!("`{k}` is {names}"))),
    }
}

fn options(s: &Session, p: &Value, comp: &effectcraft_project::Comp) -> Result<Options> {
    let work_area = b_p(p, "workArea").unwrap_or(false);
    let span = if work_area { comp.work_area } else { (effectcraft_time::Tick(0), comp.duration) };
    let mut o = Options::new(key(s, p, BUILT_IN_KEY)?, Nonces::random().map_err(|e| err(e.into()))?, span);
    o.animations = animations(comp, p)?;
    if work_area && !o.animations.is_empty() {
        return Err(bad(CMD, "`workArea` and `animations` both say which frames to export: pass one of them"));
    }
    o.events = events(comp, p)?;
    o.scale = number(p, "scale", 0.01, 2.0)?.unwrap_or(1.0);
    o.alpha_scale = match number(p, "alphaScale", 0.5, 1.0)? {
        None => 0.5,
        Some(a) if a == 0.5 || a == 1.0 => a,
        Some(_) => return Err(bad(CMD, "`alphaScale` is 0.5 or 1")),
    };
    o.every_nth = number(p, "everyNthFrame", 1.0, 1000.0)?.map_or(1, |v| v as u32);
    o.encoder = choice(p, "encoder", EncoderChoice::from_name, "\"auto\", \"x265\" or \"builtin\"")?.unwrap_or_default();
    o.quality = choice(p, "quality", Quality::from_name, "\"small\", \"balanced\" or \"high\"")?.unwrap_or_default();
    o.crf = number(p, "crf", 0.0, 51.0)?;
    o.chunk_seconds = number(p, "chunkSeconds", 0.1, 60.0)?.unwrap_or(2.0);
    o.audio_kbps = number(p, "audioKbps", 0.0, 510.0)?.map_or(64, |v| v.round() as u32);
    o.x265 = str_p(p, "x265").map(std::path::PathBuf::from);
    Ok(o)
}

fn export_wvap(s: &mut Session, p: &Value) -> Result<Value> {
    let path = str_p(p, "path").ok_or_else(|| bad(CMD, "missing `path`"))?.to_string();
    s.refuse_export(&path)?;
    let cid = comp_id(s, p)?;
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?;
    let o = options(s, p, comp)?;
    let opts = RenderOpts { nested_switches: s.prefs.general.switches_affect_nested_comps, ..Default::default() };
    let src = Source { project: &s.project, footage: s.footage.as_ref(), expr: s.expr.as_deref(), opts };
    let w = effectcraft_wvap::export(&src, cid, &o, &mut |_, _| true).map_err(err)?;
    s.write_output(&path, &w.file)?;
    let kb = w.file.len() as f64 / 1024.0;
    s.toast(format!("Exported .wvap to {path} ({} frames, {kb:.0} KB, {})", w.frames, w.encoder.name()));
    let m = &w.manifest;
    let animations: Vec<Value> = m["animations"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| {
            let frames = a["lastFrame"].as_u64().unwrap_or(0) + 1 - a["firstFrame"].as_u64().unwrap_or(0);
            json!({"key": a["key"], "frameCount": frames, "loop": a["loop"], "next": a.get("next")})
        })
        .collect();
    Ok(json!({
        "path": path,
        "bytes": w.file.len(),
        "videoBytes": w.video_bytes,
        "audioBytes": w.audio_bytes,
        "encoder": w.encoder.name(),
        "quality": o.quality.name(),
        "crf": o.crf,
        "frames": w.frames,
        "fps": w.fps,
        "width": m["width"],
        "height": m["height"],
        "contentRect": m["contentRect"],
        "codedWidth": w.coded.0,
        "codedHeight": w.coded.1,
        "level": w.level(),
        "averageKbps": w.average_kbps,
        "peakKbps": w.peak_kbps,
        "alpha": !m["video"]["alpha"].is_null(),
        "audio": m["audio"],
        "chunks": m["chunks"].as_array().map_or(0, Vec::len),
        "animations": animations,
        "events": m["events"],
        "slots": m["slots"].as_array().map(|l| l.iter().map(|s| s["key"].clone()).collect::<Vec<_>>()),
        "customKey": str_p(p, "key").is_some(),
    }))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![cmd!(
        "file.exportWvap",
        "WVAP...",
        ["File", "Export"],
        None,
        "{comp?, path (.wvap), animations?: [{key, firstFrame, lastFrame, loop?, next?}] | \"markers\" (default one animation `main`), events?: [{frame, name}] | \"markers\" (default: comp markers commented event:<name>), quality?: \"small\" | \"balanced\" | \"high\" (default balanced), crf?: number (x265 CRF or built-in QP, overrides quality), encoder?: \"auto\" | \"x265\" | \"builtin\" (default auto: x265 when installed), x265?: path, scale?: number (0-2, video size; above 1 keeps thin coloured details), alphaScale?: 0.5 | 1 (default 0.5), everyNthFrame?: int, workArea?: bool, chunkSeconds?: number (default 2), audioKbps?: int (default 64; 0 leaves the audio out), key?: 64 hex characters (custom key; default the official .wanim key)}",
        has_comp,
        export_wvap
    )]
}
