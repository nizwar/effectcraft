use effectcraft_color::Label;
use effectcraft_keyframe::{Keyframe, TextDoc, Value};
use effectcraft_project::build::{self, Ids};
use effectcraft_project::{Comp, ItemId, ItemKind, Layer, LayerSource, MaskMode, Project, Solid};
use effectcraft_render::{Backend, LayerCache, NoFootage, RenderOpts, Renderer};
use effectcraft_time::{FrameRate, Tick};
use sha2::Digest;

use crate::container::{self, Opened};
use crate::encode::{EncoderChoice, Quality, find_x265};
use crate::export::{Options, Source, Written, export};
use crate::reference::{self, Decoded, Regions};
use crate::timeline::{Animation, Event};
use crate::{Error, Key, Nonces};

const KEY_HEX: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

fn key_bytes(hex: &str) -> [u8; 32] {
    effectcraft_wanim::container::parse_hex_key(hex).unwrap()
}

fn s(x: f64) -> Tick {
    Tick::from_seconds_f64(x)
}

// ---- Building comps ----

fn comp_of(w: u32, h: u32, seconds: f64, layers: impl FnOnce(&mut Project, &Comp) -> Vec<Layer>) -> (Project, ItemId) {
    let mut p = Project::default();
    let comp = Comp::new(w, h, FrameRate::FPS_30, s(seconds));
    let cid = p.add_item("Royal Entry", Label::Sandstone, None, ItemKind::Comp(comp.into()));
    let c = p.comp(cid).unwrap().clone();
    let ls = layers(&mut p, &c);
    p.comp_mut(cid).unwrap().layers.extend(ls);
    (p, cid)
}

fn solid(p: &mut Project, c: &Comp, name: &str, color: [f32; 3], w: u32, h: u32) -> Layer {
    let sid = p.add_item("Solid", Label::Red, None, ItemKind::Solid(Solid { color, width: w, height: h, pixel_aspect: 1.0 }));
    build::layer(p, c, name, LayerSource::Solid { item: sid }, (w, h), None)
}

fn keys(l: &mut Layer, prop: &str, k: &[(f64, Value)]) {
    let pr = l.props.sub_mut("transform").unwrap().get_mut(prop).unwrap();
    pr.keys = k.iter().map(|(t, v)| Keyframe::new(s(*t), v.clone())).collect();
}

fn ellipse_mask(p: &mut Project, l: &mut Layer, size: [f64; 2], center: [f64; 2]) {
    let path = effectcraft_path::from_kurbo(&effectcraft_path::ellipse(size, center)).remove(0);
    let mut next = p.next_id;
    let g = build::mask(&mut Ids(&mut next), "Mask 1", path, MaskMode::Add, [255, 0, 0]);
    p.next_id = next;
    l.props.sub_mut("masks").unwrap().children.push(g.into());
}

fn effect(p: &mut Project, l: &mut Layer, id: &str, vals: &[(&str, Value)]) {
    let spec = effectcraft_effects::find(id).unwrap();
    let mut next = p.next_id;
    let mut g = effectcraft_effects::instantiate(spec, &mut Ids(&mut next), spec.name, [64.0, 64.0]);
    p.next_id = next;
    for (k, v) in vals {
        g.prop_mut(k).unwrap_or_else(|| panic!("{k}")).value = v.clone();
    }
    l.props.sub_mut("effects").unwrap().children.push(g.into());
}

fn text(p: &mut Project, c: &Comp, name: &str, words: &str, size: f64, at: [f64; 2]) -> Layer {
    let mut l = build::layer(p, c, name, LayerSource::Text, (0, 0), None);
    let doc = TextDoc { text: words.into(), size, style: "Bold".into(), justify: effectcraft_keyframe::Justify::Center, ..Default::default() };
    l.props.prop_mut("text/sourceText").unwrap().value = Value::Text(Box::new(doc));
    l.props.sub_mut("transform").unwrap().get_mut("position").unwrap().value = Value::Vec3([at[0], at[1], 0.0]);
    l
}

/// A badge that grows in, turns and fades over a transparent canvas.
fn badge(w: u32, h: u32, seconds: f64) -> (Project, ItemId) {
    comp_of(w, h, seconds, |p, c| {
        let (cx, cy) = (w as f64 / 2.0, h as f64 / 2.0);
        let mut glow = solid(p, c, "Glow", [1.0, 0.75, 0.2], w * 3 / 4, w * 3 / 4);
        ellipse_mask(p, &mut glow, [w as f64 * 0.75, w as f64 * 0.75], [w as f64 * 0.375, w as f64 * 0.375]);
        keys(&mut glow, "opacity", &[(0.0, Value::Scalar(0.0)), (seconds * 0.4, Value::Scalar(70.0)), (seconds, Value::Scalar(20.0))]);
        let mut card = solid(p, c, "Card", [0.6, 0.1, 0.8], w / 2, w / 3);
        keys(&mut card, "scale", &[(0.0, Value::Vec3([20.0, 20.0, 100.0])), (seconds * 0.5, Value::Vec3([110.0, 110.0, 100.0]))]);
        keys(&mut card, "rotation", &[(0.0, Value::Scalar(-30.0)), (seconds, Value::Scalar(15.0))]);
        keys(&mut card, "position", &[(0.0, Value::Vec3([cx, cy + h as f64 * 0.2, 0.0])), (seconds, Value::Vec3([cx, cy - h as f64 * 0.1, 0.0]))]);
        vec![card, glow]
    })
}

// ---- Exporting and reading back ----

fn opts(custom: bool) -> Options {
    let key = if custom { Key::custom(KEY_HEX) } else { Key::official(KEY_HEX) }.unwrap();
    let mut o = Options::new(key, Nonces { salt: [3; 16], nonce_prefix: [5; 8] }, (Tick(0), Tick(i64::MAX)));
    o.encoder = EncoderChoice::Builtin;
    o.threads = Some(4);
    o
}

fn src(p: &Project) -> Source<'_> {
    Source { project: p, footage: &NoFootage, expr: None, opts: RenderOpts::default() }
}

fn write(p: &Project, cid: ItemId, o: &Options) -> Written {
    export(&src(p), cid, o, &mut |_, _| true).unwrap()
}

/// Decoded pictures by display frame, each chunk on a decoder of its own.
struct Pic {
    w: usize,
    h: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

fn decode(o: &Opened) -> Vec<Pic> {
    let mut out: Vec<Option<Pic>> = (0..o.parsed.frame_count).map(|_| None).collect();
    for (chunk, entry) in o.chunks.iter().zip(&o.parsed.chunks) {
        let mut dec = filmcraft_hevc::Decoder::from_hvcc(&o.parsed.hvcc).unwrap();
        let mut pics = vec![];
        for smp in &chunk.samples {
            pics.extend(dec.decode(&smp.data, smp.frame as i64).unwrap());
        }
        pics.extend(dec.flush());
        let order: Vec<i64> = pics.iter().map(|p| p.pts).collect();
        let want: Vec<i64> = (entry.first_frame as i64..(entry.first_frame + entry.frame_count) as i64).collect();
        assert_eq!(order, want, "a chunk decodes on its own, in display order");
        for p in pics {
            let (w, h) = (p.width as usize, p.height as usize);
            let crop = |pl: &filmcraft_hevc::Plane, stride: usize, w: usize, h: usize| -> Vec<u8> {
                let d = pl.as_u8().unwrap();
                (0..h).flat_map(|r| d[r * stride..r * stride + w].to_vec()).collect()
            };
            out[p.pts as usize] =
                Some(Pic { w, h, y: crop(&p.y, p.y_stride, w, h), u: crop(&p.u, p.uv_stride, w / 2, h / 2), v: crop(&p.v, p.uv_stride, w / 2, h / 2) });
        }
    }
    out.into_iter().map(Option::unwrap).collect()
}

fn regions(o: &Opened) -> Regions {
    Regions { canvas: (o.parsed.width, o.parsed.height), content: o.parsed.content_rect, rgb: o.parsed.rgb, alpha: o.parsed.alpha }
}

fn drawn(o: &Opened, p: &Pic) -> Vec<u8> {
    reference::draw(&regions(o), &Decoded { width: p.w as u32, height: p.h as u32, y: &p.y, u: &p.u, v: &p.v, y_stride: p.w, uv_stride: p.w / 2 })
}

/// The comp frame as premultiplied 8-bit RGBA, slot layers left out.
fn rendered(p: &Project, cid: ItemId, frame: i64) -> Vec<u8> {
    let mut p = p.clone();
    for l in p.comp_mut(cid).unwrap().layers.iter_mut() {
        if crate::slots::slot_key(&l.name).is_some() {
            l.switches.video = false;
        }
    }
    let cache = LayerCache::default();
    let mut r = Renderer::new(&p, &NoFootage, RenderOpts { backend: Backend::Cpu, ..Default::default() });
    r.cache = Some(&cache);
    let img = r.comp_frame(cid, FrameRate::FPS_30.tick_of(frame));
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    img.data
        .iter()
        .flat_map(|px| {
            let a = q(px[3]);
            [q(px[0]).min(a), q(px[1]).min(a), q(px[2]).min(a), a]
        })
        .collect()
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let mse = a.iter().zip(b).map(|(x, y)| (*x as f64 - *y as f64).powi(2)).sum::<f64>() / a.len() as f64;
    if mse == 0.0 { 99.0 } else { 10.0 * (255.0f64 * 255.0 / mse).log10() }
}

/// Mean SSIM over 8×8 windows of a channel extracted by `f` from premultiplied RGBA.
fn ssim(a: &[u8], b: &[u8], w: usize, h: usize, f: impl Fn(&[u8]) -> f64) -> f64 {
    let (c1, c2) = ((0.01f64 * 255.0).powi(2), (0.03f64 * 255.0).powi(2));
    let px = |d: &[u8], x: usize, y: usize| f(&d[(y * w + x) * 4..][..4]);
    let (mut sum, mut n) = (0.0f64, 0.0f64);
    for by in (0..h.saturating_sub(7)).step_by(8) {
        for bx in (0..w.saturating_sub(7)).step_by(8) {
            let (mut ma, mut mb, mut va, mut vb, mut cov) = (0.0, 0.0, 0.0, 0.0, 0.0);
            for y in by..by + 8 {
                for x in bx..bx + 8 {
                    let (p, q) = (px(a, x, y), px(b, x, y));
                    ma += p;
                    mb += q;
                    va += p * p;
                    vb += q * q;
                    cov += p * q;
                }
            }
            let k = 64.0;
            let (ma, mb) = (ma / k, mb / k);
            let (va, vb, cov) = (va / k - ma * ma, vb / k - mb * mb, cov / k - ma * mb);
            sum += ((2.0 * ma * mb + c1) * (2.0 * cov + c2)) / ((ma * ma + mb * mb + c1) * (va + vb + c2));
            n += 1.0;
        }
    }
    sum / n.max(1.0)
}

fn luma(p: &[u8]) -> f64 {
    0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64
}

// ---- Tests ----

#[test]
fn round_trip_with_the_builtin_encoder() {
    let (p, cid) = badge(96, 128, 1.0);
    let mut o = opts(false);
    o.chunk_seconds = 0.5;
    o.quality = Quality::High;
    let w = write(&p, cid, &o);
    assert_eq!(w.encoder, crate::EncoderKind::Builtin);
    assert_eq!(w.frames, 30);
    let f = crate::open(&w.file, &key_bytes(KEY_HEX)).unwrap();
    assert!(!f.header.custom_key);
    assert_eq!(f.manifest, w.manifest);
    let m = &f.manifest;
    assert_eq!((m["width"].as_u64(), m["height"].as_u64(), m["fps"].as_f64()), (Some(96), Some(128), Some(30.0)));
    assert_eq!(m["compositionId"], "Royal Entry");
    assert_eq!(m["video"]["reorderDepth"], 0);
    assert_eq!(m["animations"], serde_json::json!([{"key": "main", "firstFrame": 0, "lastFrame": 29, "loop": true}]));
    assert_eq!(f.parsed.chunks.len(), 2, "two chunks of half a second");
    assert!(f.parsed.alpha.is_some());
    assert_eq!((f.parsed.alpha.unwrap().w, f.parsed.alpha.unwrap().h), (f.parsed.rgb.w.div_ceil(2), f.parsed.rgb.h.div_ceil(2)));
    assert!(m["audio"].is_null(), "a silent comp has no audio");
    // Every region starts on a multiple of 16; the coded picture needs no cropping.
    for r in [f.parsed.rgb, f.parsed.alpha.unwrap()] {
        assert_eq!((r.x % 16, r.y % 16), (0, 0));
    }
    assert_eq!((f.parsed.coded.0 % 16, f.parsed.coded.1 % 16), (0, 0));
    // The pictures decode with the first-party decoder and look like the comp.
    let pics = decode(&f);
    for frame in [0usize, 14, 29] {
        let q = psnr(&drawn(&f, &pics[frame]), &rendered(&p, cid, frame as i64));
        // A tiny frame that is mostly sharp edges of a saturated colour: 4:2:0 chroma (blue
        // around 28 dB whatever the QP) and the half-size alpha (around 29 dB) set the ceiling.
        assert!(q > 28.0, "frame {frame}: {q:.1} dB");
    }
    // The chunk blocks hold the decoded samples exactly.
    for (b, c) in f.blocks.iter().zip(&f.chunks) {
        assert_eq!(&container::encode_chunk(c).unwrap(), b);
    }
}

#[test]
fn round_trip_with_x265() {
    let Some(_) = find_x265(None) else {
        eprintln!("x265 is not installed: skipped");
        return;
    };
    let (p, cid) = badge(96, 128, 2.0);
    let mut o = opts(false);
    o.encoder = EncoderChoice::X265;
    let w = write(&p, cid, &o);
    assert_eq!(w.encoder, crate::EncoderKind::X265);
    let f = crate::open(&w.file, &key_bytes(KEY_HEX)).unwrap();
    assert!(f.manifest["video"]["reorderDepth"].as_u64().unwrap() > 0, "B-pictures");
    assert_eq!(f.parsed.chunks.iter().map(|c| c.first_frame).collect::<Vec<_>>(), vec![0]);
    // Some pictures are decoded out of display order.
    let samples = &f.chunks[0].samples;
    assert!(samples.windows(2).any(|w| w[1].frame < w[0].frame));
    let pics = decode(&f);
    for frame in [0usize, 31, 59] {
        let q = psnr(&drawn(&f, &pics[frame]), &rendered(&p, cid, frame as i64));
        assert!(q > 30.0, "frame {frame}: {q:.1} dB");
    }
    // Animations start chunks with an IDR picture even inside x265's groups of pictures.
    o.animations = vec![
        Animation { key: "intro".into(), first: 0, last: 16, looped: false, next: Some("idle".into()) },
        Animation { key: "idle".into(), first: 17, last: 59, looped: true, next: None },
    ];
    let f = crate::open(&write(&p, cid, &o).file, &key_bytes(KEY_HEX)).unwrap();
    assert_eq!(f.parsed.chunks.iter().map(|c| c.first_frame).collect::<Vec<_>>(), vec![0, 17]);
    decode(&f);
}

#[test]
fn a_wrong_key_or_a_changed_byte_is_an_error() {
    let (p, cid) = badge(64, 64, 0.2);
    let w = write(&p, cid, &opts(true));
    assert!(crate::read_header(&w.file).unwrap().custom_key);
    assert!(crate::open(&w.file, &key_bytes(KEY_HEX)).is_ok());
    let other = key_bytes(&"ab".repeat(32));
    assert!(matches!(crate::open(&w.file, &other), Err(Error::Crypto(_))));
    for i in [0usize, 9, 12, 20, 45, w.file.len() - 1] {
        let mut f = w.file.clone();
        f[i] ^= 0x10;
        assert!(crate::open(&f, &key_bytes(KEY_HEX)).is_err(), "byte {i}");
    }
    // The official key derives another file key than .wanim's for the same salt.
    let head: [u8; 40] = w.file[..40].try_into().unwrap();
    let a = effectcraft_wanim::BlockCipher::with_info(&key_bytes(KEY_HEX), head, b"wanim/v1/aes-256-gcm").unwrap();
    assert!(a.open(0, &w.file[40..40 + crate::read_header(&w.file).unwrap().manifest_len as usize]).is_err());
}

#[test]
fn damaged_files_never_panic() {
    let (p, cid) = badge(64, 64, 0.2);
    let w = write(&p, cid, &opts(false));
    let k = key_bytes(KEY_HEX);
    for n in [0, 7, 39, 40, 41, 100, w.file.len() / 2, w.file.len() - 1] {
        assert!(crate::open(&w.file[..n], &k).is_err());
    }
    for i in (0..w.file.len()).step_by(97) {
        let mut f = w.file.clone();
        f[i] = f[i].wrapping_add(1);
        let _ = crate::open(&f, &k);
    }
    // A chunk whose sizes don't add up, or that doesn't start with an IDR, is refused.
    let f = crate::open(&w.file, &k).unwrap();
    let mut b = f.blocks[0].clone();
    b.push(0);
    let e = &f.parsed.chunks[0];
    assert!(container::decode_chunk(&b, e.first_frame, e.frame_count, e.audio_packets).is_err());
    let mut c = f.chunks[0].clone();
    c.samples[0].idr = false;
    assert!(container::decode_chunk(&container::encode_chunk(&c).unwrap(), e.first_frame, e.frame_count, 0).is_err());
    c.samples[0].idr = true;
    c.samples[0].frame = 99;
    assert!(container::decode_chunk(&container::encode_chunk(&c).unwrap(), e.first_frame, e.frame_count, 0).is_err());
}

#[test]
fn an_opaque_comp_has_no_alpha_region() {
    let (p, cid) = comp_of(64, 48, 0.2, |p, c| {
        let mut bar = solid(p, c, "Bar", [0.1, 0.2, 0.9], 20, 48);
        keys(&mut bar, "position", &[(0.0, Value::Vec3([10.0, 24.0, 0.0])), (0.2, Value::Vec3([54.0, 24.0, 0.0]))]);
        vec![bar, solid(p, c, "Back", [1.0, 1.0, 1.0], 64, 48)]
    });
    let w = write(&p, cid, &opts(false));
    let f = crate::open(&w.file, &key_bytes(KEY_HEX)).unwrap();
    assert!(f.manifest["video"]["alpha"].is_null());
    assert_eq!(f.manifest["contentRect"], serde_json::json!([0, 0, 64, 48]));
    assert_eq!(f.parsed.coded, (64, 48));
    let pics = decode(&f);
    assert!(psnr(&drawn(&f, &pics[3]), &rendered(&p, cid, 3)) > 33.0);
}

#[test]
fn the_content_rect_crops_to_the_pixels_ever_visible_and_scale_shrinks_the_video() {
    let (p, cid) = comp_of(200, 300, 0.2, |p, c| {
        let mut dot = solid(p, c, "Dot", [1.0, 0.0, 0.0], 20, 20);
        keys(&mut dot, "position", &[(0.0, Value::Vec3([50.0, 100.0, 0.0])), (0.2, Value::Vec3([150.0, 100.0, 0.0]))]);
        vec![dot]
    });
    let mut o = opts(false);
    let f = crate::open(&write(&p, cid, &o).file, &key_bytes(KEY_HEX)).unwrap();
    let r = f.parsed.content_rect;
    assert_eq!((r.y, r.h), (90, 20));
    assert!(r.x >= 40 && r.x + r.w <= 160 && r.w > 80, "{r:?}");
    assert_eq!((f.parsed.rgb.w, f.parsed.rgb.h), (r.w, r.h));
    o.scale = 0.5;
    let f = crate::open(&write(&p, cid, &o).file, &key_bytes(KEY_HEX)).unwrap();
    assert_eq!(f.parsed.content_rect, r, "the canvas stays the comp's");
    assert_eq!((f.parsed.rgb.w, f.parsed.rgb.h), ((r.w as f64 / 2.0).round() as u32, 10));
    o.alpha_scale = 1.0;
    let f = crate::open(&write(&p, cid, &o).file, &key_bytes(KEY_HEX)).unwrap();
    assert_eq!((f.parsed.alpha.unwrap().w, f.parsed.alpha.unwrap().h), (f.parsed.rgb.w, f.parsed.rgb.h));
}

#[test]
fn a_video_above_level_4_1_names_a_scale_that_fits() {
    let (p, cid) = comp_of(1600, 1800, 1.0 / 30.0, |p, c| vec![solid(p, c, "Full", [0.5, 0.5, 0.5], 1600, 1800)]);
    let e = export(&src(&p), cid, &opts(false), &mut |_, _| true).unwrap_err().to_string();
    assert!(e.contains("level 4.1") && e.contains("export at scale 0.87"), "{e}");
    let mut o = opts(false);
    o.scale = 0.87;
    assert!(export(&src(&p), cid, &o, &mut |_, _| true).is_ok());
    for bad in [0.0, -1.0, 2.5, f64::NAN] {
        o.scale = bad;
        assert!(export(&src(&p), cid, &o, &mut |_, _| true).is_err());
    }
}

/// A comp with an avatar slot (a circle that moves and fades in), a name slot (text with a drop
/// shadow) and a ribbon that is drawn into the video.
fn slots_comp(w: u32, h: u32, seconds: f64) -> (Project, ItemId) {
    comp_of(w, h, seconds, |p, c| {
        let (cx, cy) = (w as f64 / 2.0, h as f64 / 2.0);
        let side = (w / 3).max(16);
        let mut avatar = solid(p, c, "{{avatar}}", [0.5, 0.5, 0.5], side, side);
        ellipse_mask(p, &mut avatar, [side as f64, side as f64], [side as f64 / 2.0, side as f64 / 2.0]);
        keys(&mut avatar, "position", &[(0.0, Value::Vec3([cx, cy - h as f64 * 0.25, 0.0])), (seconds, Value::Vec3([cx, cy - h as f64 * 0.15, 0.0]))]);
        keys(&mut avatar, "opacity", &[(0.0, Value::Scalar(0.0)), (seconds * 0.3, Value::Scalar(100.0))]);
        let mut name = text(p, c, "{{name}}", "Player Name", (w as f64 / 12.0).round(), [cx, cy + h as f64 * 0.05]);
        effect(
            p,
            &mut name,
            "ec.perspective.dropshadow",
            &[("opacity", Value::Scalar(50.0)), ("distance", Value::Scalar(2.0)), ("softness", Value::Scalar(4.0))],
        );
        let mut ribbon = solid(p, c, "Ribbon", [0.85, 0.15, 0.3], w * 4 / 5, h / 8);
        keys(&mut ribbon, "position", &[(0.0, Value::Vec3([cx, cy + h as f64 * 0.04, 0.0]))]);
        keys(&mut ribbon, "scale", &[(0.0, Value::Vec3([0.0, 100.0, 100.0])), (seconds * 0.4, Value::Vec3([100.0, 100.0, 100.0]))]);
        vec![name, avatar, ribbon]
    })
}

#[test]
fn slots_become_tracks_masks_and_text_styles() {
    let (p, cid) = slots_comp(120, 160, 0.5);
    let w = write(&p, cid, &opts(false));
    let f = crate::open(&w.file, &key_bytes(KEY_HEX)).unwrap();
    let m = &f.manifest;
    let slots = m["slots"].as_array().unwrap();
    assert_eq!(slots.len(), 2);
    let (name, avatar) = (&slots[0], &slots[1]);
    assert_eq!((&name["key"], &name["kind"], &name["z"]), (&serde_json::json!("name"), &serde_json::json!("text"), &serde_json::json!("above")));
    assert!(name["mask"].is_null(), "no masks: the box is fully visible");
    assert_eq!(name["text"]["weight"], 700);
    assert_eq!(name["text"]["align"], "center");
    assert_eq!(name["text"]["color"], "#FFFFFFFF");
    assert_eq!(name["text"]["shadow"]["color"], "#80000000");
    assert_eq!(name["text"]["shadow"]["radius"], 4.0);
    assert_eq!((&avatar["key"], &avatar["kind"], &avatar["fit"]), (&serde_json::json!("avatar"), &serde_json::json!("image"), &serde_json::json!("cover")));
    assert_eq!((avatar["width"].as_u64(), avatar["height"].as_u64()), (Some(40), Some(40)));
    assert_eq!(avatar["z"], "above", "the ribbon is below it");
    let mask = crate::manifest::rect_of(&avatar["mask"], "mask").unwrap();
    assert_eq!((mask.w, mask.h), (40, 40));
    // The avatar fades in from 0: frame 0 is not drawn; every other frame is, with its matrix.
    let tracks = m["slotTracks"].as_array().unwrap();
    let avatar_track = tracks.iter().find(|t| t["slot"] == 1).unwrap()["frames"].as_array().unwrap();
    assert_eq!(avatar_track[0][0], 1);
    assert_eq!(avatar_track.len(), 14);
    let e = &avatar_track[13];
    assert_eq!((e[1].as_f64(), e[4].as_f64()), (Some(1.0), Some(1.0)), "not scaled");
    // The slot's corner: position − anchor (20, 20).
    assert!((e[5].as_f64().unwrap() - 40.0).abs() < 0.01);
    // The slot is not in the video; the mask region holds the circle (centre white, corner black).
    let pics = decode(&f);
    let pic = &pics[13];
    let at = |x: u32, y: u32| pic.y[(y as usize) * pic.w + x as usize];
    assert!(at(mask.x + 20, mask.y + 20) > 230 && at(mask.x + 1, mask.y + 1) < 30);
    let video = drawn(&f, pic);
    let r = rendered(&p, cid, 13);
    assert!(psnr(&video, &r) > 33.0);
}

#[test]
fn animations_events_and_audio() {
    let (mut p, cid) = badge(64, 96, 2.0);
    let tone = {
        let c = p.comp(cid).unwrap().clone();
        let mut l = solid(&mut p, &c, "Tone", [0.0; 3], 4, 4);
        l.switches.video = false;
        effect(&mut p, &mut l, "ec.audio.tone", &[]);
        l
    };
    p.comp_mut(cid).unwrap().layers.push(tone);
    let mut o = opts(false);
    o.animations = vec![
        Animation { key: "intro".into(), first: 0, last: 19, looped: false, next: Some("idle".into()) },
        Animation { key: "idle".into(), first: 20, last: 39, looped: true, next: None },
        Animation { key: "outro".into(), first: 50, last: 59, looped: false, next: None },
    ];
    o.events = vec![Event { frame: 25, name: "impact".into() }, Event { frame: 55, name: "end".into() }];
    let w = write(&p, cid, &o);
    assert!(w.audio_bytes > 0);
    let f = crate::open(&w.file, &key_bytes(KEY_HEX)).unwrap();
    let m = &f.manifest;
    assert_eq!(m["frameCount"], 50, "frames 40 to 49 are in no animation");
    assert_eq!(m["animations"][0]["next"], "idle");
    assert_eq!(m["animations"][2]["firstFrame"], 40);
    assert_eq!(m["events"], serde_json::json!([{"frame": 25, "name": "impact"}, {"frame": 45, "name": "end"}]));
    let starts: Vec<u32> = f.parsed.chunks.iter().map(|c| c.first_frame).collect();
    assert_eq!(starts, vec![0, 20, 40]);
    let a = &m["audio"];
    assert_eq!((a["codec"].as_str(), a["sampleRate"].as_u64(), a["frameSamples"].as_u64()), (Some("opus"), Some(48000), Some(960)));
    // The packets cover the 50 frames (1 2/3 s) plus the encoder delay, shared out by time.
    let packets: u32 = f.parsed.chunks.iter().map(|c| c.audio_packets).sum();
    let pre = a["preSkip"].as_u64().unwrap() as u32;
    assert_eq!(packets, (80_000 + pre).div_ceil(960));
    let second = &f.parsed.chunks[1];
    assert_eq!(second.first_audio_packet, (32_000 + pre) / 960, "the packet that plays at 20 / 30 s");
}

/// The four conformance fixtures of the WVap repository, `expected.json` and the reference
/// renderings, written when the official key and an output folder are given
/// (`EFFECTCRAFT_WANIM_OFFICIAL_KEY`, `EFFECTCRAFT_WVAP_FIXTURES`). The key is never part of the
/// repository.
#[test]
fn writes_the_conformance_fixtures() {
    let (Ok(hex), Ok(out)) = (std::env::var("EFFECTCRAFT_WANIM_OFFICIAL_KEY"), std::env::var("EFFECTCRAFT_WVAP_FIXTURES")) else { return };
    let out = std::path::Path::new(&out);
    let custom = "c0ffee00".repeat(8);
    let (w, h) = (360, 640);
    let mut expected = serde_json::Map::new();
    let animations = vec![
        Animation { key: "intro".into(), first: 0, last: 29, looped: false, next: Some("idle".into()) },
        Animation { key: "idle".into(), first: 30, last: 89, looped: true, next: None },
        Animation { key: "outro".into(), first: 90, last: 119, looped: false, next: None },
    ];
    let events = vec![Event { frame: 12, name: "burst".into() }, Event { frame: 95, name: "impact".into() }];
    let (mut badge_p, badge_c) = badge(w, h, 4.0);
    let tone = {
        let c = badge_p.comp(badge_c).unwrap().clone();
        let mut l = solid(&mut badge_p, &c, "Tone", [0.0; 3], 4, 4);
        l.switches.video = false;
        effect(&mut badge_p, &mut l, "ec.audio.tone", &[("level", Value::Scalar(30.0))]);
        l
    };
    badge_p.comp_mut(badge_c).unwrap().layers.push(tone);
    let (slots_p, slots_c) = slots_comp(w, h, 3.0);
    let (opaque_p, opaque_c) = comp_of(w, h, 2.0, |p, c| {
        let mut bar = solid(p, c, "Bar", [0.95, 0.8, 0.1], w / 3, h);
        keys(&mut bar, "position", &[(0.0, Value::Vec3([0.0, h as f64 / 2.0, 0.0])), (2.0, Value::Vec3([w as f64, h as f64 / 2.0, 0.0]))]);
        vec![bar, solid(p, c, "Back", [0.05, 0.1, 0.3], w, h)]
    });
    let official = Key::official(&hex).unwrap();
    let files: [(&str, &Project, ItemId, Key, bool, EncoderChoice, &[u32]); 4] = [
        ("sample", &badge_p, badge_c, official.clone(), true, EncoderChoice::X265, &[0, 45, 119]),
        ("sample-custom-key", &badge_p, badge_c, Key::custom(&custom).unwrap(), true, EncoderChoice::X265, &[0, 60]),
        ("sample-slots", &slots_p, slots_c, official.clone(), false, EncoderChoice::X265, &[0, 45, 89]),
        ("sample-opaque", &opaque_p, opaque_c, official.clone(), false, EncoderChoice::Builtin, &[0, 30, 59]),
    ];
    for (name, p, cid, key, keyed, encoder, frames) in files {
        let mut o = Options::new(key.clone(), Nonces::random().unwrap(), (Tick(0), Tick(i64::MAX)));
        o.encoder = encoder;
        o.threads = Some(4);
        if keyed {
            o.animations = animations.clone();
            o.events = events.clone();
        }
        if name == "sample-opaque" {
            o.audio_kbps = 0;
        }
        let written = export(&src(p), cid, &o, &mut |_, _| true).unwrap();
        std::fs::write(out.join(format!("{name}.wvap")), &written.file).unwrap();
        let k = key_bytes(if key.is_custom() { &custom } else { &hex });
        let f = crate::open(&written.file, &k).unwrap();
        let pics = decode(&f);
        let mut shown = serde_json::Map::new();
        for &n in frames {
            let pic = &pics[n as usize];
            let png = format!("{name}-frame-{n}.png");
            let rgba = drawn(&f, pic);
            image::RgbaImage::from_raw(f.parsed.width, f.parsed.height, rgba).unwrap().save(out.join(&png)).unwrap();
            shown.insert(n.to_string(), serde_json::json!({"lumaSha256": format!("{:x}", sha2::Sha256::digest(&pic.y)), "png": png}));
        }
        let chunk_sha: Vec<String> = f.blocks.iter().map(|b| format!("{:x}", sha2::Sha256::digest(b))).collect();
        expected.insert(
            format!("{name}.wvap"),
            serde_json::json!({"encoder": written.encoder.name(), "bytes": written.file.len(), "manifest": written.manifest, "chunkSha256": chunk_sha, "frames": shown}),
        );
    }
    let doc = serde_json::json!({
        "customKey": custom,
        "about": "Per file: the manifest, the SHA-256 of every decrypted chunk, and for selected frames the SHA-256 of the decoded luma plane (codedWidth × codedHeight, rows without padding) and the reference rendering: the canvas as premultiplied RGBA (PNG pixels are the premultiplied values), slots empty. A player matches it within ±3 per channel.",
        "files": expected,
    });
    std::fs::write(out.join("expected.json"), serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
}

/// Bytes against quality on a full-screen effect for both encoders and every preset (run by
/// hand: `cargo test -p effectcraft-wvap --release measure -- --ignored --nocapture`).
#[test]
#[ignore]
fn measure_quality_per_byte() {
    let (p, cid) = full_screen_effect();
    let frames = 90;
    let originals: Vec<Vec<u8>> = (0..frames).map(|f| rendered(&p, cid, f)).collect();
    let crf = std::env::var("WVAP_CRF").ok();
    let mut runs: Vec<(EncoderChoice, Quality, Option<f64>)> = vec![];
    for e in [EncoderChoice::X265, EncoderChoice::Builtin] {
        for q in [Quality::Small, Quality::Balanced, Quality::High] {
            runs.push((e, q, None));
        }
    }
    if let Some(list) = crf {
        runs = list.split(',').map(|v| (EncoderChoice::X265, Quality::Balanced, v.parse().ok())).collect();
    }
    for (e, q, c) in runs {
        let mut o = opts(false);
        (o.encoder, o.quality, o.crf, o.threads) = (e, q, c, Some(4));
        let t = std::time::Instant::now();
        let w = write(&p, cid, &o);
        let secs = t.elapsed().as_secs_f64();
        let f = crate::open(&w.file, &key_bytes(KEY_HEX)).unwrap();
        let pics = decode(&f);
        let (mut ps, mut ss, mut sa) = (0.0, 0.0, 0.0);
        for (i, pic) in pics.iter().enumerate() {
            let d = drawn(&f, pic);
            ps += psnr(&d, &originals[i]);
            ss += ssim(&d, &originals[i], 750, 1624, luma);
            sa += ssim(&d, &originals[i], 750, 1624, |p| p[3] as f64);
        }
        let n = pics.len() as f64;
        println!(
            "{:8} {:9} crf {:5} | {:7} B video {:7} B | {:5} kbps avg {:5} peak | PSNR {:.2} dB | SSIM colour {:.4} alpha {:.4} | coded {}x{} | {:.0} s",
            w.encoder.name(),
            q.name(),
            c.map_or("-".into(), |c| c.to_string()),
            w.file.len(),
            w.video_bytes,
            w.average_kbps,
            w.peak_kbps,
            ps / n,
            ss / n,
            sa / n,
            w.coded.0,
            w.coded.1,
            secs
        );
    }
}

/// A full-screen entrance (750 × 1624, 3 s): a soft light burst, a sweeping ribbon, a card that
/// lands with a bounce, sparkles and a title, over a transparent canvas.
fn full_screen_effect() -> (Project, ItemId) {
    let (w, h) = (750u32, 1624u32);
    comp_of(w, h, 3.0, |p, c| {
        let (cx, cy) = (w as f64 / 2.0, h as f64 / 2.0);
        let mut burst = solid(p, c, "Burst", [1.0, 0.8, 0.35], 700, 700);
        ellipse_mask(p, &mut burst, [700.0, 700.0], [350.0, 350.0]);
        if let Some(g) = burst.props.sub_mut("masks").and_then(|m| m.children.last_mut()).and_then(|n| n.as_group_mut()) {
            g.prop_mut("feather").unwrap().value = Value::Vec2([160.0, 160.0]);
        }
        keys(
            &mut burst,
            "scale",
            &[(0.0, Value::Vec3([10.0, 10.0, 100.0])), (0.6, Value::Vec3([130.0, 130.0, 100.0])), (3.0, Value::Vec3([115.0, 115.0, 100.0]))],
        );
        keys(&mut burst, "opacity", &[(0.0, Value::Scalar(0.0)), (0.5, Value::Scalar(90.0)), (3.0, Value::Scalar(60.0))]);
        let mut ribbon = solid(p, c, "Ribbon", [0.9, 0.1, 0.35], 900, 140);
        keys(&mut ribbon, "rotation", &[(0.0, Value::Scalar(-25.0)), (3.0, Value::Scalar(-12.0))]);
        keys(&mut ribbon, "position", &[(0.0, Value::Vec3([-500.0, cy + 260.0, 0.0])), (0.9, Value::Vec3([cx, cy + 260.0, 0.0]))]);
        let mut card = solid(p, c, "Card", [0.35, 0.15, 0.75], 520, 300);
        ellipse_mask(p, &mut card, [600.0, 420.0], [260.0, 150.0]);
        keys(
            &mut card,
            "position",
            &[
                (0.0, Value::Vec3([cx, -200.0, 0.0])),
                (0.8, Value::Vec3([cx, cy + 20.0, 0.0])),
                (1.0, Value::Vec3([cx, cy - 30.0, 0.0])),
                (1.2, Value::Vec3([cx, cy, 0.0])),
            ],
        );
        keys(&mut card, "rotation", &[(0.0, Value::Scalar(8.0)), (1.2, Value::Scalar(0.0)), (3.0, Value::Scalar(-3.0))]);
        let mut layers = vec![];
        for i in 0..14 {
            let k = i as f64;
            let mut dot = solid(p, c, "Sparkle", [1.0, 0.95 - 0.03 * k as f32, 0.6 + 0.02 * k as f32], 26, 26);
            ellipse_mask(p, &mut dot, [26.0, 26.0], [13.0, 13.0]);
            let (x0, y0) = (cx + (k * 1.7).sin() * 120.0, cy + (k * 2.3).cos() * 90.0);
            let (x1, y1) = (cx + (k * 1.7).sin() * 360.0, cy + (k * 2.3).cos() * 700.0);
            keys(&mut dot, "position", &[(0.3 + 0.05 * k, Value::Vec3([x0, y0, 0.0])), (2.6, Value::Vec3([x1, y1, 0.0]))]);
            keys(&mut dot, "opacity", &[(0.3 + 0.05 * k, Value::Scalar(100.0)), (2.8, Value::Scalar(0.0))]);
            layers.push(dot);
        }
        let mut title = text(p, c, "Title", "WELCOME", 96.0, [cx, cy + 270.0]);
        keys(&mut title, "scale", &[(0.6, Value::Vec3([0.0, 0.0, 100.0])), (1.1, Value::Vec3([100.0, 100.0, 100.0]))]);
        effect(p, &mut title, "ec.perspective.dropshadow", &[("distance", Value::Scalar(6.0)), ("softness", Value::Scalar(12.0))]);
        layers.extend([title, card, ribbon, burst]);
        layers
    })
}

#[test]
fn frames_from_elsewhere_are_one_animation() {
    let mut render = |f: u32| -> crate::Result<effectcraft_raster::Image> {
        let mut img = effectcraft_raster::Image::new(48, 32);
        for (i, p) in img.data.iter_mut().enumerate() {
            let (x, y) = (i % 48, i / 48);
            if (f as usize..f as usize + 10).contains(&x) && (8..24).contains(&y) {
                *p = [0.4, 0.16, 0.08, 0.8];
            }
        }
        Ok(img)
    };
    let input = crate::FrameInput { width: 48, height: 32, fps_num: 30, fps_den: 1, frames: 12, looped: false, name: Some("bar".into()), render: &mut render };
    let w = crate::export_frames(input, &opts(false), &mut |_, _| true).unwrap();
    let f = crate::open(&w.file, &key_bytes(KEY_HEX)).unwrap();
    let m = &f.manifest;
    assert_eq!((m["width"].as_u64(), m["frameCount"].as_u64(), m["fps"].as_f64()), (Some(48), Some(12), Some(30.0)));
    assert_eq!(m["animations"], serde_json::json!([{"key": "main", "firstFrame": 0, "lastFrame": 11, "loop": false}]));
    assert_eq!(m["contentRect"], serde_json::json!([0, 8, 21, 16]));
    assert!(m["audio"].is_null() && m["slots"].as_array().unwrap().is_empty());
    assert_eq!(decode(&f).len(), 12);
}

#[test]
fn frames_from_elsewhere_carry_their_sound() {
    let mut render = |_: u32| -> crate::Result<effectcraft_raster::Image> {
        let mut img = effectcraft_raster::Image::new(32, 32);
        img.data.iter_mut().for_each(|p| *p = [0.3, 0.2, 0.1, 1.0]);
        Ok(img)
    };
    // 0.4 s of a 440 Hz tone, left only: stereo stays stereo.
    let stereo: Vec<f32> = (0..19_200).flat_map(|i| [(i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5, 0.0]).collect();
    let input = crate::FrameInput { width: 32, height: 32, fps_num: 30, fps_den: 1, frames: 12, looped: false, name: None, render: &mut render };
    let w = crate::export_frames_with_audio(input, &stereo, &opts(false), &mut |_, _| true).unwrap();
    let f = crate::open(&w.file, &key_bytes(KEY_HEX)).unwrap();
    let a = &f.manifest["audio"];
    assert_eq!((a["codec"].as_str(), a["sampleRate"].as_u64(), a["channels"].as_u64()), (Some("opus"), Some(48_000), Some(2)));
    assert!(w.audio_bytes > 0);
    let silent = crate::FrameInput { width: 32, height: 32, fps_num: 30, fps_den: 1, frames: 12, looped: false, name: None, render: &mut render };
    let w = crate::export_frames_with_audio(silent, &[0.0; 9_600], &opts(false), &mut |_, _| true).unwrap();
    assert!(crate::open(&w.file, &key_bytes(KEY_HEX)).unwrap().manifest["audio"].is_null());
}
