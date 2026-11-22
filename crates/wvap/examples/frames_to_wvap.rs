//! Writes a `.wvap` file from raw frames and measures it against them.
//!
//! The frames come from another decoder (for example libwebp through Pillow), so the measurement
//! does not trust EffectCraft's own reading of the source: `frames` holds pictures of
//! `width × height` straight-alpha 8-bit RGBA, back to back, read one at a time. `count` is the
//! number of frames of the file; with `--map map.u32` (one little-endian `u32` per frame), frame
//! `f` shows picture `map[f]`, so a held picture is stored once in `frames`.
//!
//! ```sh
//! WVAP_KEY=<64 hex> cargo run --release -p effectcraft-wvap --example frames_to_wvap -- \
//!     frames.rgba 720 1280 343 30 1 out.wvap --crf 30 --alpha-scale 0.5 --scale 1 --loop
//! ```
//!
//! `--audio sound.f32` adds a sound track: interleaved stereo 32-bit float samples at 48 kHz, sample 0
//! played with frame 0, encoded as Opus at `--audio-kbps` (64). `--threads` caps the encoder (4).
//!
//! Prints one JSON line: the file and video bytes, the coded size, the bit rate, and the PSNR of
//! the drawn frames against the source (premultiplied RGBA, the worst frame and the mean).

use std::fs;

use effectcraft_raster::Image;
use effectcraft_wvap::reference::{self, Decoded, Regions};
use effectcraft_wvap::{EncoderChoice, FrameInput, Key, Nonces, Opened, Options, export_frames_with_audio, open};

struct Args {
    frames: String,
    width: u32,
    height: u32,
    count: u32,
    fps: (u32, u32),
    out: String,
    crf: f64,
    alpha_scale: f64,
    scale: f64,
    looped: bool,
    map: Option<String>,
    audio: Option<String>,
    audio_kbps: u32,
    threads: u32,
}

fn args() -> Args {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let num = |i: usize| a[i].parse::<u32>().unwrap_or_else(|_| panic!("argument {i} is a number"));
    let flag = |name: &str, default: f64| {
        a.iter().position(|s| s == name).map_or(default, |i| a[i + 1].parse().unwrap_or_else(|_| panic!("{name} is a number")))
    };
    Args {
        frames: a[0].clone(),
        width: num(1),
        height: num(2),
        count: num(3),
        fps: (num(4), num(5)),
        out: a[6].clone(),
        crf: flag("--crf", 30.0),
        alpha_scale: flag("--alpha-scale", 0.5),
        scale: flag("--scale", 1.0),
        looped: a.iter().any(|s| s == "--loop"),
        map: a.iter().position(|s| s == "--map").map(|i| a[i + 1].clone()),
        audio: a.iter().position(|s| s == "--audio").map(|i| a[i + 1].clone()),
        audio_kbps: flag("--audio-kbps", 64.0) as u32,
        threads: flag("--threads", 4.0) as u32,
    }
}

/// The source pictures, read from the file one at a time.
struct Frames {
    file: fs::File,
    bytes: usize,
    map: Vec<u32>,
}

impl Frames {
    /// Frame `f` as premultiplied 8-bit RGBA.
    fn get(&self, f: u32) -> Vec<u8> {
        use std::os::unix::fs::FileExt;
        let mut raw = vec![0u8; self.bytes];
        let at = u64::from(self.map[f as usize]) * self.bytes as u64;
        self.file.read_exact_at(&mut raw, at).expect("frames file holds every picture");
        premultiply(&raw)
    }
}

fn premultiply(raw: &[u8]) -> Vec<u8> {
    raw.chunks_exact(4)
        .flat_map(|p| {
            let a = u32::from(p[3]);
            let m = |c: u8| ((u32::from(c) * a + 127) / 255) as u8;
            [m(p[0]), m(p[1]), m(p[2]), p[3]]
        })
        .collect()
}

fn image(w: u32, h: u32, premultiplied: &[u8]) -> Image {
    let data = premultiplied.chunks_exact(4).map(|p| [p[0], p[1], p[2], p[3]].map(|c| f32::from(c) / 255.0)).collect();
    Image { width: w, height: h, data }
}

/// Every decoded picture drawn as players draw it, handed to `each` with its display frame, one
/// at a time so that a long animation never sits in memory.
fn drawn(o: &Opened, each: &mut dyn FnMut(usize, &[u8])) {
    let p = &o.parsed;
    let regions = Regions { canvas: (p.width, p.height), content: p.content_rect, rgb: p.rgb, alpha: p.alpha };
    for chunk in &o.chunks {
        let mut dec = filmcraft_hevc::Decoder::from_hvcc(&p.hvcc).expect("hvcC");
        let mut pics = Vec::new();
        for s in &chunk.samples {
            pics.extend(dec.decode(&s.data, i64::from(s.frame)).expect("decodes"));
        }
        pics.extend(dec.flush());
        for pic in pics {
            let (w, h) = (pic.width as usize, pic.height as usize);
            let plane = |pl: &filmcraft_hevc::Plane, stride: usize, w: usize, h: usize| -> Vec<u8> {
                let d = pl.as_u8().expect("8-bit");
                (0..h).flat_map(|r| d[r * stride..r * stride + w].to_vec()).collect()
            };
            let (y, u, v) = (plane(&pic.y, pic.y_stride, w, h), plane(&pic.u, pic.uv_stride, w / 2, h / 2), plane(&pic.v, pic.uv_stride, w / 2, h / 2));
            let d = Decoded { width: w as u32, height: h as u32, y: &y, u: &u, v: &v, y_stride: w, uv_stride: w / 2 };
            each(pic.pts as usize, &reference::draw(&regions, &d));
        }
    }
}

/// The 32 bytes of a key written as 64 hexadecimal characters.
fn key_bytes(hex: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("hexadecimal key");
    }
    out
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let mse = a.iter().zip(b).map(|(x, y)| (f64::from(*x) - f64::from(*y)).powi(2)).sum::<f64>() / a.len() as f64;
    if mse == 0.0 { 99.0 } else { 10.0 * (255.0f64 * 255.0 / mse).log10() }
}

fn main() {
    let a = args();
    let hex = std::env::var("WVAP_KEY").expect("WVAP_KEY holds the official key");
    let bytes = a.width as usize * a.height as usize * 4;
    let map: Vec<u32> = match &a.map {
        Some(path) => fs::read(path).expect("map file").chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect(),
        None => (0..a.count).collect(),
    };
    assert_eq!(map.len(), a.count as usize, "one map entry per frame");
    let frames = Frames { file: fs::File::open(&a.frames).expect("frames file"), bytes, map };

    let key = Key::official(&hex).expect("key");
    let mut o = Options::new(key, Nonces::random().expect("random"), (effectcraft_time::Tick(0), effectcraft_time::Tick(i64::MAX)));
    o.encoder = EncoderChoice::X265;
    o.crf = Some(a.crf);
    o.alpha_scale = a.alpha_scale;
    o.scale = a.scale;
    o.audio_kbps = a.audio_kbps;
    o.threads = Some(a.threads);
    let stereo: Vec<f32> = match &a.audio {
        Some(path) => fs::read(path).expect("audio file").chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect(),
        None => Vec::new(),
    };
    let name = std::path::Path::new(&a.out).file_stem().map(|s| s.to_string_lossy().into_owned());
    let mut render = |f: u32| Ok(image(a.width, a.height, &frames.get(f)));
    let input = FrameInput { width: a.width, height: a.height, fps_num: a.fps.0, fps_den: a.fps.1, frames: a.count, looped: a.looped, name, render: &mut render };
    let written = export_frames_with_audio(input, &stereo, &o, &mut |_, _| true).expect("export");
    fs::write(&a.out, &written.file).expect("write");

    let opened = open(&written.file, &key_bytes(&hex)).expect("reads back");
    let mut scores = vec![0.0; a.count as usize];
    drawn(&opened, &mut |f, d| scores[f] = psnr(d, &frames.get(f as u32)));
    let (worst, at) = scores.iter().enumerate().fold((f64::MAX, 0), |m, (i, &s)| if s < m.0 { (s, i) } else { m });
    let mean = scores.iter().sum::<f64>() / scores.len() as f64;
    println!(
        "{{\"bytes\":{},\"audioBytes\":{},\"videoBytes\":{},\"coded\":[{},{}],\"averageKbps\":{},\"peakKbps\":{},\"crf\":{},\"alphaScale\":{},\"scale\":{},\"worstPsnr\":{:.2},\"worstFrame\":{},\"meanPsnr\":{:.2}}}",
        written.file.len(), written.audio_bytes, written.video_bytes, written.coded.0, written.coded.1, written.average_kbps, written.peak_kbps, a.crf, a.alpha_scale, a.scale, worst, at, mean
    );
}
