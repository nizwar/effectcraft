//! Rendering a composition into a `.wvap` file.
//!
//! 1. Plan the frames, animations and events ([`crate::timeline`]) and find the slot layers
//!    ([`crate::slots`]); slot layers are left out of the video.
//! 2. Render every frame (CPU renderer, comp size) as premultiplied RGBA and take the union of
//!    the visible pixels over all frames: the `contentRect`. A file whose frames are all opaque
//!    over it has no alpha region.
//! 3. Lay out the colour region (`contentRect` × `scale`), the alpha region (× `alphaScale`)
//!    and the slot masks ([`crate::layout`]) within HEVC level 4.1, convert to BT.709 limited
//!    4:2:0 ([`crate::yuv`]) and encode, an IDR picture at every chunk start ([`crate::encode`]).
//! 4. Encode the audio as Opus ([`crate::audio`]), share it out to the chunks by time, and seal
//!    the manifest and the chunks ([`crate::container`]).

use std::collections::HashMap;
use std::path::PathBuf;

use effectcraft_project::{ItemId, LayerId, MatteKind, Project};
use effectcraft_raster::Image;
use effectcraft_render::{Backend, ExprHost, FootageSource, LayerCache, RenderOpts, Renderer};
use effectcraft_time::Tick;
use serde_json::{Value, json};

use crate::container::{self, Chunk, Sample};
use crate::encode::{self, EncoderChoice, EncoderKind, Quality, VideoParams};
use crate::layout::{self, GAP, Layout, Rect};
use crate::slots::{self, Kind, SlotLayer};
use crate::timeline::{self, Animation, Event, Timeline};
use crate::yuv::{self, Picture};
use crate::{Error, Key, Nonces, Result, audio};

/// Rendered frames kept between the two passes, at most this many bytes; the others are
/// rendered again.
const KEEP_BYTES: usize = 1 << 30;

/// What to export.
#[derive(Clone, Debug)]
pub struct Options {
    pub key: Key,
    pub nonces: Nonces,
    /// Video size relative to the canvas: above 0, at most 2. Above 1 the colour is enlarged
    /// (each pixel repeated), which keeps the chroma of thin coloured details that 4:2:0 would
    /// otherwise average away.
    pub scale: f64,
    /// Alpha region size relative to the colour region: 0.5 (default) or 1.
    pub alpha_scale: f64,
    pub every_nth: u32,
    /// Comp time span of the one animation of a file exported without `animations`.
    pub span: (Tick, Tick),
    pub animations: Vec<Animation>,
    pub events: Vec<Event>,
    pub encoder: EncoderChoice,
    pub x265: Option<PathBuf>,
    pub quality: Quality,
    pub crf: Option<f64>,
    pub chunk_seconds: f64,
    /// Opus bit rate; 0 leaves the audio out.
    pub audio_kbps: u32,
    /// x265 worker threads (`None`: its own choice).
    pub threads: Option<u32>,
}

impl Options {
    pub fn new(key: Key, nonces: Nonces, span: (Tick, Tick)) -> Options {
        Options {
            key,
            nonces,
            scale: 1.0,
            alpha_scale: 0.5,
            every_nth: 1,
            span,
            animations: vec![],
            events: vec![],
            encoder: EncoderChoice::Auto,
            x265: None,
            quality: Quality::Balanced,
            crf: None,
            chunk_seconds: 2.0,
            audio_kbps: 64,
            threads: None,
        }
    }
}

/// Where the comp comes from.
pub struct Source<'a> {
    pub project: &'a Project,
    pub footage: &'a dyn FootageSource,
    pub expr: Option<&'a dyn ExprHost>,
    /// Render options (scale and backend are set by the exporter).
    pub opts: RenderOpts,
}

/// A written file and what it holds.
#[derive(Debug)]
pub struct Written {
    pub file: Vec<u8>,
    pub manifest: Value,
    pub video_bytes: u64,
    pub audio_bytes: u64,
    pub encoder: EncoderKind,
    pub level_idc: u8,
    pub coded: (u32, u32),
    pub average_kbps: u64,
    pub peak_kbps: u64,
    pub frames: u32,
    pub fps: f64,
}

impl Written {
    /// `4.1` for `general_level_idc` 123.
    pub fn level(&self) -> String {
        format!("{}.{}", self.level_idc / 30, self.level_idc % 30 / 3)
    }
}

/// A rendered frame cropped to its visible pixels: premultiplied 8-bit RGBA.
struct Shot {
    rect: Option<Rect>,
    rgba: Vec<u8>,
}

fn q8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

fn shoot(img: &Image) -> (Shot, bool) {
    let w = img.width as usize;
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
    let mut opaque = true;
    for (i, p) in img.data.iter().enumerate() {
        let a = q8(p[3]);
        opaque &= a == 255;
        if a > 0 {
            let (x, y) = (i % w, i / w);
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
        }
    }
    if x0 > x1 || y0 > y1 || w == 0 {
        return (Shot { rect: None, rgba: vec![] }, false);
    }
    let rect = Rect { x: x0 as u32, y: y0 as u32, w: (x1 - x0 + 1) as u32, h: (y1 - y0 + 1) as u32 };
    let mut rgba = Vec::with_capacity(rect.w as usize * rect.h as usize * 4);
    for y in y0..=y1 {
        for p in img.data.get(y * w + x0..=y * w + x1).unwrap_or_default() {
            let a = q8(p[3]);
            rgba.extend_from_slice(&[q8(p[0]).min(a), q8(p[1]).min(a), q8(p[2]).min(a), a]);
        }
    }
    (Shot { rect: Some(rect), rgba }, opaque)
}

fn union(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (Some(a), Some(b)) => {
            let (x0, y0) = (a.x.min(b.x), a.y.min(b.y));
            let (x1, y1) = ((a.x + a.w).max(b.x + b.w), (a.y + a.h).max(b.y + b.h));
            Some(Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
        }
        (a, b) => a.or(b),
    }
}

/// A project copy whose comp `comp` draws only what `keep` says (by layer id), with `video`
/// forced on for those (`None`: every layer as it is but `hide`).
fn variant(project: &Project, comp: ItemId, hide: &[LayerId], solo: Option<LayerId>) -> Project {
    let mut p = project.clone();
    if let Some(c) = p.comp_mut(comp) {
        for l in c.layers.iter_mut() {
            if hide.contains(&l.id) {
                l.switches.video = false;
            }
            if let Some(s) = solo {
                l.switches.solo = l.id == s;
                if l.id == s {
                    l.switches.video = true;
                }
            }
        }
    }
    p
}

fn renderer<'a>(project: &'a Project, src: &Source<'a>, cache: &'a LayerCache) -> Renderer<'a> {
    let mut r = Renderer::new(project, src.footage, RenderOpts { scale: 1.0, backend: Backend::Cpu, roi: None, ..src.opts });
    r.expr = src.expr;
    r.cache = Some(cache);
    r
}

/// A slot's per-frame data.
struct SlotData {
    slot: SlotLayer,
    /// `[frame, a, b, c, d, tx, ty, opacity]`.
    track: Vec<[f64; 8]>,
    mask_size: (u32, u32),
    /// A text slot's style, at the first frame that shows it.
    text: Option<Value>,
    /// Per file frame (frames where the slot is not drawn repeat a drawn one); empty when the
    /// box is always fully visible.
    masks: Vec<Vec<f32>>,
}

fn slot_data(src: &Source, video: &Renderer, comp: ItemId, tl: &Timeline, s: SlotLayer, scale: f64, progress: &mut dyn FnMut() -> bool) -> Result<SlotData> {
    let c = video.project.comp(comp).ok_or_else(|| Error::Format("composition not found".into()))?;
    let layer = c.layer(s.layer).ok_or_else(|| Error::Format("slot layer not found".into()))?;
    let matte: Option<(LayerId, MatteKind)> = layer.track_matte.map(|m| (m.layer, m.kind));
    let matte_project = matte.map(|(id, _)| variant(src.project, comp, &[], Some(id)));
    let cache = LayerCache::default();
    let matte_r = matte_project.as_ref().map(|p| renderer(p, src, &cache));
    let mask_size = (((s.size.0 as f64 * scale).round() as u32).max(1), ((s.size.1 as f64 * scale).round() as u32).max(1));
    let mut track = vec![];
    let mut text = None;
    let mut masks: Vec<Option<Vec<f32>>> = Vec::with_capacity(tl.numbers.len());
    for (f, &n) in tl.numbers.iter().enumerate() {
        if !progress() {
            return Err(Error::Cancelled);
        }
        let t = c.frame_rate.tick_of(n);
        let ctx = video.eval_ctx(comp, t).ok_or_else(|| Error::Format("composition not found".into()))?;
        let Some(e) = slots::track(&ctx, layer, &s) else {
            masks.push(None);
            continue;
        };
        track.push([f as f64, e[0], e[1], e[2], e[3], e[4], e[5], e[6]]);
        if s.kind == Kind::Text && text.is_none() {
            text = Some(slots::text_style(&ctx, layer, &s));
        }
        let matte_img = matte_r.as_ref().map(|r| r.comp_frame(comp, t));
        let m = slots::mask(&ctx, layer, &s, mask_size, matte_img.as_ref().zip(matte.map(|m| m.1)));
        masks.push(Some(m));
    }
    let full = masks.iter().flatten().all(|m| m.iter().all(|&v| v >= 254.5 / 255.0));
    let masks = if full { vec![] } else { fill_gaps(masks) };
    if s.kind == Kind::Text && text.is_none() {
        // Never shown: the style where the layer starts.
        let ctx = video.eval_ctx(comp, layer.in_point.max(Tick::ZERO)).ok_or_else(|| Error::Format("composition not found".into()))?;
        text = Some(slots::text_style(&ctx, layer, &s));
    }
    Ok(SlotData { slot: s, track, mask_size, text, masks })
}

/// Frames without a mask repeat the last one before them (or the first one), which costs the
/// video nothing.
fn fill_gaps(masks: Vec<Option<Vec<f32>>>) -> Vec<Vec<f32>> {
    let first = masks.iter().flatten().next().cloned().unwrap_or_default();
    let mut last = first;
    masks
        .into_iter()
        .map(|m| {
            if let Some(m) = m {
                last = m;
            }
            last.clone()
        })
        .collect()
}

/// The sizes of the regions at `scale`.
struct Sizes {
    rgb: (u32, u32),
    alpha: Option<(u32, u32)>,
}

fn sizes(content: Rect, scale: f64, alpha_scale: f64, alpha: bool) -> Sizes {
    let s = |v: u32, k: f64| ((v as f64 * k).round() as u32).max(1);
    let rgb = (s(content.w, scale), s(content.h, scale));
    let alpha = alpha.then(|| (((rgb.0 as f64 * alpha_scale).ceil() as u32).max(1), ((rgb.1 as f64 * alpha_scale).ceil() as u32).max(1)));
    Sizes { rgb, alpha }
}

/// The layout at `scale`, or an error that names the largest scale that fits level 4.1.
fn plan_layout(content: Rect, o: &Options, alpha: bool, slots: &[(u32, u32)]) -> Result<Layout> {
    let at = |scale: f64| {
        let sz = sizes(content, scale, o.alpha_scale, alpha);
        let masks: Vec<(u32, u32)> =
            slots.iter().map(|&(w, h)| (((w as f64 * scale / o.scale).round() as u32).max(1), ((h as f64 * scale / o.scale).round() as u32).max(1))).collect();
        layout::pack(sz.rgb, sz.alpha, &masks)
    };
    if let Some(l) = at(o.scale) {
        return Ok(l);
    }
    let fits = (1..(o.scale * 100.0).ceil() as u32).rev().map(|k| k as f64 / 100.0).find(|&s| at(s).is_some());
    let sz = sizes(content, o.scale, o.alpha_scale, alpha);
    Err(Error::TooLarge(match fits {
        Some(s) => format!(
            "at scale {} the video ({}×{} colour{}) is larger than HEVC level 4.1 allows (4096 per side, 2 228 224 pixels): export at scale {s} or less",
            o.scale,
            sz.rgb.0,
            sz.rgb.1,
            if alpha { " with its alpha" } else { "" }
        ),
        None => "the video is larger than HEVC level 4.1 allows at any scale".into(),
    }))
}

fn frames_per_second(c: &effectcraft_project::Comp, nth: i64) -> Result<(u32, u32, f64)> {
    let (num, den) = (c.frame_rate.num, c.frame_rate.den.saturating_mul(nth));
    let (Ok(n), Ok(d)) = (u32::try_from(num), u32::try_from(den)) else {
        return Err(Error::Format("the frame rate cannot be written".into()));
    };
    if n == 0 || d == 0 {
        return Err(Error::Format("the frame rate must be positive".into()));
    }
    Ok((n, d, n as f64 / d as f64))
}

/// Interleaved stereo for the file's frames: each segment's comp audio, one after the other.
fn mix(src: &Source, comp: ItemId, c: &effectcraft_project::Comp, tl: &Timeline, fps: (u32, u32)) -> Vec<f32> {
    let at = |f: u32| (f as u128 * audio::RATE as u128 * fps.1 as u128 + fps.0 as u128 / 2) / fps.0 as u128;
    let mut out = vec![];
    for s in &tl.segments {
        let n = (at(s.file_first + s.frames) - at(s.file_first)) as usize;
        out.extend(effectcraft_render::audio::mix_comp(src.project, src.footage, src.expr, comp, c.frame_rate.tick_of(s.comp_first), n, audio::RATE));
    }
    out
}

/// Per chunk `(first frame, frames)`.
fn chunk_spans(starts: &[u32], frames: u32) -> Vec<(u32, u32)> {
    starts.iter().enumerate().map(|(i, &s)| (s, starts.get(i + 1).copied().unwrap_or(frames) - s)).collect()
}

/// The highest bit rate over any one second of frames, kbit/s.
fn peak_kbps(sizes: &[u64], fps: f64) -> u64 {
    let window = (fps.round() as usize).clamp(1, sizes.len().max(1));
    let mut sum: u64 = sizes.iter().take(window).sum();
    let mut peak = sum;
    for i in window..sizes.len() {
        sum = sum + sizes[i] - sizes[i - window];
        peak = peak.max(sum);
    }
    (peak as f64 * 8.0 / 1000.0 * fps / window as f64).round() as u64
}

/// Everything the encoder pass needs to build a picture.
struct Frames<'a> {
    render: &'a mut dyn FnMut(u32) -> Result<Image>,
    kept: HashMap<u32, Shot>,
    content: Rect,
    layout: &'a Layout,
    slots: &'a [SlotData],
}

impl Frames<'_> {
    fn picture(&mut self, f: u32) -> Result<Picture> {
        let shot = match self.kept.remove(&f) {
            Some(s) => s,
            None => shoot(&(self.render)(f)?).0,
        };
        let c = self.content;
        let (cw, ch) = (c.w as usize, c.h as usize);
        let mut buf = vec![0f32; cw * ch * 4];
        if let Some(r) = shot.rect {
            for y in 0..r.h as usize {
                for x in 0..r.w as usize {
                    let (dx, dy) = ((r.x - c.x) as usize + x, (r.y - c.y) as usize + y);
                    if dx < cw && dy < ch {
                        let s = &shot.rgba[(y * r.w as usize + x) * 4..][..4];
                        let d = &mut buf[(dy * cw + dx) * 4..][..4];
                        for k in 0..4 {
                            d[k] = s[k] as f32 / 255.0;
                        }
                    }
                }
            }
        }
        let l = self.layout;
        let mut pic = Picture::new(l.coded.0, l.coded.1);
        pic.put_colour(l.rgb, &yuv::resize(&buf, cw, ch, 4, l.rgb.w as usize, l.rgb.h as usize));
        if let Some(a) = l.alpha {
            let alpha: Vec<f32> = buf.iter().skip(3).step_by(4).copied().collect();
            pic.put_grey(a, &yuv::resize(&alpha, cw, ch, 1, a.w as usize, a.h as usize));
        }
        for (rect, s) in l.masks.iter().zip(self.slots.iter().filter(|s| !s.masks.is_empty())) {
            if let Some(m) = s.masks.get(f as usize) {
                pic.put_grey(*rect, &yuv::resize(m, s.mask_size.0 as usize, s.mask_size.1 as usize, 1, rect.w as usize, rect.h as usize));
            }
        }
        pic.pad(&l.regions(), GAP);
        Ok(pic)
    }
}

/// Render `comp` and write it as a `.wvap` file. `progress` gets (steps done, steps) and stops
/// the export by returning `false`.
pub fn export(src: &Source, comp: ItemId, o: &Options, progress: &mut dyn FnMut(usize, usize) -> bool) -> Result<Written> {
    let c = src.project.comp(comp).ok_or_else(|| Error::Format("composition not found".into()))?;
    check_options(o)?;
    let tl = timeline::plan(c, &o.animations, &o.events, o.every_nth, o.span)?;
    let fps = frames_per_second(c, tl.nth)?;
    let frames = tl.frames();
    let cache = LayerCache::default();
    let probe = renderer(src.project, src, &cache);
    let found = slots::find(&probe.eval_ctx(comp, Tick::ZERO).ok_or_else(|| Error::Format("composition not found".into()))?)?;
    let hide: Vec<LayerId> = found.iter().map(|s| s.layer).collect();
    let video_project = variant(src.project, comp, &hide, None);
    let video_cache = LayerCache::default();
    let video = renderer(&video_project, src, &video_cache);
    let steps = frames as usize * (2 + found.len());
    let mut done = 0usize;
    let mut tick = |n: usize| {
        done += n;
        progress(done, steps)
    };
    let mut slot_list = Vec::with_capacity(found.len());
    for s in found {
        slot_list.push(slot_data(src, &video, comp, &tl, s, o.scale, &mut || tick(1))?);
    }
    let job = Job { canvas: (c.width, c.height), name: src.project.item(comp).map(|it| it.name.clone()), tl: &tl, fps, slots: &slot_list, o };
    let mut render = |f: u32| -> Result<Image> {
        let n = *tl.numbers.get(f as usize).ok_or_else(|| Error::Format("frame out of range".into()))?;
        Ok(video.comp_frame(comp, c.frame_rate.tick_of(n)))
    };
    let sound = || {
        if o.audio_kbps > 0 && effectcraft_render::audio::comp_has_audio(src.project, comp) {
            audio::encode(&mix(src, comp, c, &tl, (fps.0, fps.1)), o.audio_kbps)
        } else {
            None
        }
    };
    job.write(&mut render, sound, &mut tick)
}

fn check_options(o: &Options) -> Result<()> {
    if !(o.scale.is_finite() && o.scale > 0.0 && o.scale <= 2.0) || !(o.alpha_scale == 0.5 || o.alpha_scale == 1.0) {
        return Err(Error::Format("`scale` is above 0 and at most 2, `alphaScale` 0.5 or 1".into()));
    }
    Ok(())
}

/// Frames that come from somewhere else than a comp (an animated picture, a frame sequence):
/// `frames` pictures of the canvas at `fps_num / fps_den`, played as one animation, `main`.
pub struct FrameInput<'a> {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub frames: u32,
    pub looped: bool,
    pub name: Option<String>,
    /// Frame `f` as a premultiplied image of the canvas. It is asked for in ascending order,
    /// twice (once to find the visible pixels, once to encode), except for frames kept in
    /// memory in between.
    pub render: &'a mut dyn FnMut(u32) -> Result<Image>,
}

/// Write frames as a `.wvap` file with one animation, `main`, no audio, events or slots.
/// `animations`, `events`, `span`, `every_nth` and `audio_kbps` of `o` are not used.
pub fn export_frames(input: FrameInput, o: &Options, progress: &mut dyn FnMut(usize, usize) -> bool) -> Result<Written> {
    export_frames_with_audio(input, &[], o, progress)
}

/// [`export_frames`] with a sound track: `stereo` is interleaved stereo at 48 kHz, its sample 0
/// played with frame 0, encoded as Opus at `audio_kbps` of `o` (mono when both channels are the
/// same). Empty or silent samples, or `audio_kbps` 0, leave the audio out.
pub fn export_frames_with_audio(input: FrameInput, stereo: &[f32], o: &Options, progress: &mut dyn FnMut(usize, usize) -> bool) -> Result<Written> {
    check_options(o)?;
    if input.frames == 0 || input.fps_num == 0 || input.fps_den == 0 || input.width == 0 || input.height == 0 {
        return Err(Error::Format("no frames, no frame rate or an empty canvas".into()));
    }
    let n = input.frames;
    let tl = Timeline {
        numbers: (0..n as i64).collect(),
        nth: 1,
        segments: vec![timeline::Segment { comp_first: 0, file_first: 0, frames: n }],
        animations: vec![timeline::FileAnimation { key: timeline::DEFAULT_KEY.into(), first: 0, last: n - 1, looped: input.looped, next: None }],
        events: vec![],
    };
    let fps = (input.fps_num, input.fps_den, input.fps_num as f64 / input.fps_den as f64);
    let job = Job { canvas: (input.width, input.height), name: input.name, tl: &tl, fps, slots: &[], o };
    let steps = n as usize * 2;
    let mut done = 0usize;
    let mut tick = |k: usize| {
        done += k;
        progress(done, steps)
    };
    let sound = || if o.audio_kbps > 0 && !stereo.is_empty() { audio::encode(stereo, o.audio_kbps) } else { None };
    job.write(input.render, sound, &mut tick)
}

/// One file to write: the canvas, the frames' timeline and slots, and the options.
struct Job<'a> {
    canvas: (u32, u32),
    name: Option<String>,
    tl: &'a Timeline,
    /// Frame rate numerator, denominator and value.
    fps: (u32, u32, f64),
    slots: &'a [SlotData],
    o: &'a Options,
}

impl Job<'_> {
    /// Find the visible pixels, lay the picture out, encode, add the audio and seal the file.
    fn write(
        &self,
        render: &mut dyn FnMut(u32) -> Result<Image>,
        sound: impl FnOnce() -> Option<audio::Audio>,
        tick: &mut dyn FnMut(usize) -> bool,
    ) -> Result<Written> {
        let (o, tl) = (self.o, self.tl);
        let frames = tl.frames();
        // Pass 1: render, find the visible pixels.
        let (mut content, mut opaque, mut kept, mut kept_bytes) = (None, true, HashMap::new(), 0usize);
        for f in 0..frames {
            if !tick(1) {
                return Err(Error::Cancelled);
            }
            let img = render(f)?;
            if (img.width, img.height) != self.canvas {
                return Err(Error::Format("a frame is not the size of the canvas".into()));
            }
            let (shot, full) = shoot(&img);
            opaque &= full;
            content = union(content, shot.rect);
            if kept_bytes + shot.rgba.len() <= KEEP_BYTES {
                kept_bytes += shot.rgba.len();
                kept.insert(f, shot);
            }
        }
        let content = content.ok_or_else(|| Error::Format("the composition shows nothing in the exported frames".into()))?;
        // Opaque only when every frame covers the whole content rectangle.
        let opaque = opaque && content == Rect { x: 0, y: 0, w: self.canvas.0, h: self.canvas.1 };
        let mask_sizes: Vec<(u32, u32)> = self.slots.iter().filter(|s| !s.masks.is_empty()).map(|s| s.mask_size).collect();
        let layout = plan_layout(content, o, !opaque, &mask_sizes)?;

        // Pass 2: pictures to the encoder.
        let (fps_num, fps_den, fps) = self.fps;
        let starts = tl.chunk_starts(((o.chunk_seconds.clamp(0.1, 60.0) * fps).round() as u32).max(1));
        let params = VideoParams {
            width: layout.coded.0,
            height: layout.coded.1,
            fps_num,
            fps_den,
            frames,
            chunk_starts: starts.clone(),
            quality: o.quality,
            crf: o.crf,
            x265: o.x265.clone(),
            threads: o.threads,
        };
        let mut source = Frames { render, kept, content, layout: &layout, slots: self.slots };
        let encoded = encode::encode(o.encoder, &params, &mut |f| {
            if !tick(1) {
                return Err(Error::Cancelled);
            }
            source.picture(f)
        })?;
        drop(source);
        let plan = Plan { canvas: self.canvas, name: self.name.clone(), o, tl, layout: &layout, content, slots: self.slots, fps, starts: &starts };
        plan.assemble(encoded, sound())
    }
}

/// What the file holds, before its chunks are filled.
struct Plan<'a> {
    canvas: (u32, u32),
    name: Option<String>,
    o: &'a Options,
    tl: &'a Timeline,
    layout: &'a Layout,
    content: Rect,
    slots: &'a [SlotData],
    fps: f64,
    starts: &'a [u32],
}

impl Plan<'_> {
    /// Share the samples and packets out to the chunks, write the manifest and seal the file.
    fn assemble(&self, encoded: encode::Encoded, sound: Option<audio::Audio>) -> Result<Written> {
        let Plan { canvas, ref name, o, tl, layout, content, slots: slot_list, fps, starts } = *self;
        let frames = tl.frames();
        let spans = chunk_spans(starts, frames);
        let total_packets = sound.as_ref().map_or(0, |a| a.packets.len()) as u64;
        let pre_skip = sound.as_ref().map_or(0, |a| a.pre_skip);
        let first_packet = |i: usize, first: u32| if i == 0 { 0 } else { audio::packet_at(first as f64 / fps, pre_skip).min(total_packets) };
        let mut frame_bytes = vec![0u64; frames as usize];
        let video_bytes: u64 = encoded.samples.iter().map(|s| s.data.len() as u64).sum();
        for s in &encoded.samples {
            if let Some(b) = frame_bytes.get_mut(s.frame as usize) {
                *b = s.data.len() as u64;
            }
        }
        let mut samples = encoded.samples.into_iter();
        let mut packets = sound.as_ref().map(|a| a.packets.clone()).unwrap_or_default().into_iter();
        let (mut blocks, mut entries) = (vec![], vec![]);
        for (i, &(first, count)) in spans.iter().enumerate() {
            let (p0, p1) = (first_packet(i, first), spans.get(i + 1).map_or(total_packets, |n| first_packet(i + 1, n.0)));
            let chunk =
                Chunk { samples: samples.by_ref().take(count as usize).collect::<Vec<Sample>>(), audio: packets.by_ref().take((p1 - p0) as usize).collect() };
            blocks.push(container::encode_chunk(&chunk)?);
            entries.push((first, count, p0, p1 - p0));
        }
        let average_kbps = (video_bytes as f64 * 8.0 / 1000.0 / (frames as f64 / fps)).round() as u64;
        let peak = peak_kbps(&frame_bytes, fps);
        let slots_json: Vec<Value> = slot_list
        .iter()
        .map(|s| {
            let mask = layout.masks.iter().zip(slot_list.iter().filter(|x| !x.masks.is_empty())).find(|(_, x)| x.slot.key == s.slot.key).map(|(r, _)| r.json());
            let mut j = json!({"key": s.slot.key, "kind": if s.slot.kind == Kind::Text { "text" } else { "image" }, "width": s.slot.size.0, "height": s.slot.size.1, "z": if s.slot.below { "below" } else { "above" }, "mask": mask});
            if let Some(m) = j.as_object_mut() {
                if s.slot.kind == Kind::Image {
                    m.insert("fit".into(), json!("cover"));
                } else if let Some(t) = &s.text {
                    m.insert("text".into(), t.clone());
                }
            }
            j
        })
        .collect();
        let tracks: Vec<Value> = slot_list
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.track.is_empty())
            .map(|(i, s)| json!({"slot": i, "frames": s.track.iter().map(track_json).collect::<Vec<_>>()}))
            .collect();
        let audio_json = sound.as_ref().map_or(
            Value::Null,
            |a| json!({"codec": "opus", "sampleRate": audio::RATE, "channels": a.channels, "preSkip": a.pre_skip, "frameSamples": audio::PACKET}),
        );
        let manifest = |spans: &[(u64, u64)]| -> Value {
            json!({
                "format": "wvap",
                "version": 1,
                "compositionId": name,
                "width": canvas.0,
                "height": canvas.1,
                "fps": fps,
                "frameCount": frames,
                "contentRect": content.json(),
                "video": {
                    "codec": "hevc",
                    "config": crate::base64::encode(&encoded.hvcc),
                    "codedWidth": layout.coded.0,
                    "codedHeight": layout.coded.1,
                    "colorMatrix": "bt709",
                    "fullRange": false,
                    "rgb": layout.rgb.json(),
                    "alpha": layout.alpha.map_or(Value::Null, |a| a.json()),
                    "premultiplied": true,
                    "reorderDepth": encoded.reorder_depth,
                    "averageKbps": average_kbps,
                    "peakKbps": peak,
                },
                "audio": audio_json,
                "chunks": entries.iter().zip(spans).map(|(&(first, count, p0, np), &(offset, length))| json!({
                    "offset": offset, "length": length, "firstFrame": first, "frameCount": count, "samples": count,
                    "firstAudioPacket": p0, "audioPackets": np,
                })).collect::<Vec<_>>(),
                "animations": tl.animations.iter().map(|a| {
                    let mut j = json!({"key": a.key, "firstFrame": a.first, "lastFrame": a.last, "loop": a.looped});
                    if let (Some(n), Some(m)) = (&a.next, j.as_object_mut()) {
                        m.insert("next".into(), json!(n));
                    }
                    j
                }).collect::<Vec<_>>(),
                "events": tl.events.iter().map(|(f, n)| json!({"frame": f, "name": n})).collect::<Vec<_>>(),
                "slots": slots_json,
                "slotTracks": tracks,
            })
        };
        let (file, manifest) = container::write_file(&o.key, &o.nonces, &blocks, manifest)?;
        // The writer holds itself to the reader's rules.
        let parsed = crate::manifest::check(&manifest)?;
        for (b, e) in blocks.iter().zip(&parsed.chunks) {
            container::decode_chunk(b, e.first_frame, e.frame_count, e.audio_packets)?;
        }
        Ok(Written {
            file,
            manifest,
            video_bytes,
            audio_bytes: sound.as_ref().map_or(0, |a| a.bytes() as u64),
            encoder: encoded.kind,
            level_idc: encoded.level_idc,
            coded: layout.coded,
            average_kbps,
            peak_kbps: peak,
            frames,
            fps,
        })
    }
}

/// Matrix entries rounded to 1/10000 and pixels to 1/100: plenty for drawing, and a smaller
/// manifest.
fn track_json(e: &[f64; 8]) -> Value {
    let r = |v: f64, k: f64| (v * k).round() / k;
    json!([e[0] as u64, r(e[1], 1e4), r(e[2], 1e4), r(e[3], 1e4), r(e[4], 1e4), r(e[5], 1e2), r(e[6], 1e2), r(e[7], 1e4)])
}
