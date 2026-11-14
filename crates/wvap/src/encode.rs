//! The two HEVC encoders a file can be written with.
//!
//! * **Built-in** (`effectcraft-hevcenc`): pure Rust, I and P pictures. Each chunk is coded by
//!   its own encoder, so it starts with an IDR picture and refers to nothing before it.
//! * **x265**, the external command-line encoder, when it is installed: B-pictures, adaptive
//!   quantisation and psycho-visual tuning give a smaller file at the same quality. Frames go to
//!   it as raw 4:2:0 through a pipe; a qpfile forces an IDR picture at every chunk start, and
//!   closed GOPs keep every chunk on its own. Its Annex-B output is split into access units and
//!   put back into display order by picture order count ([`crate::hevc`]). x265 is run as a
//!   separate program, never linked or shipped.

use std::path::{Path, PathBuf};

use crate::container::Sample;
use crate::hevc;
use crate::yuv::Picture;
use crate::{Error, Result};

/// Which encoder to use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EncoderChoice {
    /// x265 when it is installed, the built-in encoder otherwise.
    #[default]
    Auto,
    Builtin,
    X265,
}

impl EncoderChoice {
    pub fn from_name(s: &str) -> Option<EncoderChoice> {
        match s {
            "auto" => Some(EncoderChoice::Auto),
            "builtin" => Some(EncoderChoice::Builtin),
            "x265" => Some(EncoderChoice::X265),
            _ => None,
        }
    }
}

/// The encoder a file was written with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderKind {
    Builtin,
    X265,
}

impl EncoderKind {
    pub fn name(self) -> &'static str {
        match self {
            EncoderKind::Builtin => "builtin",
            EncoderKind::X265 => "x265",
        }
    }
}

/// Quality presets. Each maps to an x265 CRF and a built-in QP that were chosen by measuring
/// bytes against PSNR and SSIM on full-screen effects (see `docs/wvap.md`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Quality {
    Small,
    #[default]
    Balanced,
    High,
}

impl Quality {
    pub fn from_name(s: &str) -> Option<Quality> {
        match s {
            "small" => Some(Quality::Small),
            "balanced" => Some(Quality::Balanced),
            "high" => Some(Quality::High),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Quality::Small => "small",
            Quality::Balanced => "balanced",
            Quality::High => "high",
        }
    }
    /// x265 constant rate factor.
    pub fn crf(self) -> f64 {
        match self {
            Quality::Small => 34.0,
            Quality::Balanced => 30.0,
            Quality::High => 26.0,
        }
    }
    /// Built-in encoder QP (constant QP; it has no adaptive quantisation).
    pub fn qp(self) -> u8 {
        match self {
            Quality::Small => 32,
            Quality::Balanced => 28,
            Quality::High => 24,
        }
    }
}

/// What to encode.
#[derive(Clone, Debug)]
pub struct VideoParams {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub frames: u32,
    /// Display frames that start a chunk (an IDR picture), ascending, starting with 0.
    pub chunk_starts: Vec<u32>,
    pub quality: Quality,
    /// x265 CRF, or the built-in encoder's QP (rounded), instead of the preset's.
    pub crf: Option<f64>,
    /// The x265 program; `None` looks on `PATH` and in the usual install folders.
    pub x265: Option<PathBuf>,
    /// x265 worker threads (`None`: as many as it likes).
    pub threads: Option<u32>,
}

/// An encoded stream: the `hvcC` record and every picture in decode order.
#[derive(Clone, Debug)]
pub struct Encoded {
    pub kind: EncoderKind,
    pub hvcc: Vec<u8>,
    pub samples: Vec<Sample>,
    /// sps_max_num_reorder_pics: how many pictures a decoder may hold back.
    pub reorder_depth: u32,
    pub level_idc: u8,
}

/// Where x265 is: `configured` if it is a file, else the first `x265` on `PATH`, else the usual
/// install folders (apps started from a desktop do not see the shell's `PATH`).
pub fn find_x265(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = configured {
        return p.is_file().then(|| p.to_path_buf());
    }
    let name = if cfg!(windows) { "x265.exe" } else { "x265" };
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].iter().map(PathBuf::from))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// Encode `p.frames` pictures, asking `picture` for each in display order.
pub fn encode(choice: EncoderChoice, p: &VideoParams, picture: &mut dyn FnMut(u32) -> Result<Picture>) -> Result<Encoded> {
    let x265 = match choice {
        EncoderChoice::Builtin => None,
        EncoderChoice::Auto => find_x265(p.x265.as_deref()),
        EncoderChoice::X265 => Some(find_x265(p.x265.as_deref()).ok_or_else(|| {
            Error::Encoder("x265 was not found: install it (for example `brew install x265`), pass its path as `x265`, or use encoder \"builtin\"".into())
        })?),
    };
    match x265 {
        Some(path) => x265_encode(&path, p, picture),
        None => builtin(p, picture),
    }
}

fn chunk_ranges(p: &VideoParams) -> Vec<(u32, u32)> {
    let mut starts = p.chunk_starts.clone();
    starts.retain(|&s| s < p.frames);
    if starts.first() != Some(&0) {
        starts.insert(0, 0);
    }
    starts.dedup();
    starts.iter().enumerate().map(|(i, &s)| (s, starts.get(i + 1).copied().unwrap_or(p.frames))).collect()
}

fn builtin(p: &VideoParams, picture: &mut dyn FnMut(u32) -> Result<Picture>) -> Result<Encoded> {
    use effectcraft_hevcenc::{Encoder, EncoderConfig, Frame, RateControl};
    let qp = p.crf.map_or(p.quality.qp(), |c| c.round().clamp(0.0, 51.0) as u8);
    let mut cfg = EncoderConfig::new(p.width, p.height, p.fps_num, p.fps_den);
    cfg.rate = RateControl::ConstantQp(qp);
    cfg.keyint = 0;
    let enc_err = |e: effectcraft_hevcenc::Error| Error::Encoder(e.to_string());
    let probe = Encoder::new(cfg.clone()).map_err(enc_err)?;
    let (hvcc, level_idc) = (probe.hvcc(), probe.level_idc());
    let mut samples = Vec::with_capacity(p.frames as usize);
    for (start, end) in chunk_ranges(p) {
        // A fresh encoder per chunk: an IDR picture first and nothing referenced across chunks.
        // Every encoder has the same configuration, so the parameter sets are the probe's.
        let mut enc = Encoder::new(cfg.clone()).map_err(enc_err)?;
        for f in start..end {
            let pic = picture(f)?;
            let (y, u, v) = (widen(&pic.y), widen(&pic.u), widen(&pic.v));
            let frame = Frame { y: &y, u: &u, v: &v, y_stride: p.width as usize, uv_stride: p.width as usize / 2 };
            let packet = enc.encode(&frame);
            samples.push(Sample { frame: f, idr: packet.keyframe, data: packet.data });
        }
    }
    Ok(Encoded { kind: EncoderKind::Builtin, hvcc, samples, reorder_depth: 0, level_idc })
}

fn widen(p: &[u8]) -> Vec<u16> {
    p.iter().map(|&v| v as u16).collect()
}

/// x265 arguments that trade encoding time for quality per byte.
fn x265_args(p: &VideoParams, qpfile: &Path, out: &Path) -> Vec<String> {
    let crf = p.crf.unwrap_or(p.quality.crf()).clamp(0.0, 51.0);
    let longest = chunk_ranges(p).iter().map(|(s, e)| e - s).max().unwrap_or(1);
    let mut a: Vec<String> = [
        "--input",
        "-",
        "--input-csp",
        "i420",
        "--input-depth",
        "8",
        "--output-depth",
        "8",
        "--profile",
        "main",
        // Quality per byte: the slow presets search harder (more references, rectangular
        // partitions, better motion estimation), B-pictures, auto-variance AQ that also
        // spends bits on dark areas, and psycho-visual RD that keeps texture.
        "--preset",
        "slower",
        "--bframes",
        "4",
        "--b-adapt",
        "2",
        "--aq-mode",
        "3",
        "--psy-rd",
        "2.0",
        "--psy-rdoq",
        "1.0",
        // Every chunk on its own: closed GOPs, no leading pictures, IDRs where the qpfile says.
        "--no-open-gop",
        "--radl",
        "0",
        "--min-keyint",
        "1",
        "--range",
        "limited",
        "--colorprim",
        "bt709",
        "--transfer",
        "bt709",
        "--colormatrix",
        "bt709",
        "--no-info",
        "--no-hrd",
        "--log-level",
        "error",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    a.extend(["--input-res".into(), format!("{}x{}", p.width, p.height)]);
    a.extend(["--fps".into(), format!("{}/{}", p.fps_num, p.fps_den)]);
    a.extend(["--frames".into(), p.frames.to_string()]);
    a.extend(["--keyint".into(), (longest + 1).to_string()]);
    a.extend(["--crf".into(), format!("{crf}")]);
    a.extend(["--qpfile".into(), qpfile.to_string_lossy().into_owned()]);
    if let Some(t) = p.threads {
        a.extend(["--pools".into(), t.max(1).to_string(), "--frame-threads".into(), t.clamp(1, 4).to_string()]);
    }
    a.extend(["--output".into(), out.to_string_lossy().into_owned()]);
    a
}

/// A scratch file removed when dropped.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file(ext: &str) -> TempFile {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    TempFile(std::env::temp_dir().join(format!("effectcraft-wvap-{}-{n}.{ext}", std::process::id())))
}

fn io(what: &str) -> impl Fn(std::io::Error) -> Error + '_ {
    move |e| Error::Encoder(format!("{what}: {e}"))
}

fn x265_encode(exe: &Path, p: &VideoParams, picture: &mut dyn FnMut(u32) -> Result<Picture>) -> Result<Encoded> {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    let (qpfile, out) = (temp_file("qp"), temp_file("hevc"));
    let qp: String = chunk_ranges(p).iter().map(|(s, _)| format!("{s} I\n")).collect();
    std::fs::write(&qpfile.0, qp).map_err(io("cannot write the x265 qpfile"))?;
    let mut child = Command::new(exe)
        .args(x265_args(p, &qpfile.0, &out.0))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(io("cannot start x265"))?;
    // x265 only reports errors, but its stderr is drained on a thread so that it never blocks.
    let mut stderr = child.stderr.take();
    let log = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    let fed = (|| -> Result<()> {
        let stdin = child.stdin.take().ok_or_else(|| Error::Encoder("x265 has no input pipe".into()))?;
        let mut w = std::io::BufWriter::with_capacity(1 << 20, stdin);
        for f in 0..p.frames {
            let pic = picture(f)?;
            for plane in [&pic.y, &pic.u, &pic.v] {
                w.write_all(plane).map_err(io("x265 stopped reading frames"))?;
            }
        }
        w.flush().map_err(io("x265 stopped reading frames"))
    })();
    let status = child.wait().map_err(io("x265 did not finish"))?;
    let log = log.join().unwrap_or_default();
    if let Err(e) = fed {
        return Err(if status.success() { e } else { Error::Encoder(format!("x265 failed: {}", log.trim())) });
    }
    if !status.success() {
        return Err(Error::Encoder(format!("x265 failed ({status}): {}", log.trim())));
    }
    let stream = std::fs::read(&out.0).map_err(io("cannot read x265's output"))?;
    from_annexb(&stream, p)
}

/// Turn x265's Annex-B output into samples with display frame numbers, and check that every
/// chunk starts with an IDR picture and holds exactly its own frames.
pub fn from_annexb(stream: &[u8], p: &VideoParams) -> Result<Encoded> {
    let s = hevc::parse_stream(stream)?;
    if (s.sps_info.width, s.sps_info.height) != (p.width, p.height) || s.sps_info.chroma_format_idc != 1 || s.sps_info.bit_depth_luma != 8 {
        return Err(Error::Encoder("x265 wrote a stream of another size or format than asked for".into()));
    }
    if s.units.len() != p.frames as usize {
        return Err(Error::Encoder(format!("x265 wrote {} pictures for {} frames", s.units.len(), p.frames)));
    }
    // Each IDR starts a period whose pictures, in POC order, are the next display frames.
    let mut frame_of = vec![0u32; s.units.len()];
    let mut start = 0usize;
    let mut base = 0u32;
    while start < s.units.len() {
        let end = s.units.iter().skip(start + 1).position(|u| u.idr).map_or(s.units.len(), |i| start + 1 + i);
        let mut order: Vec<usize> = (start..end).collect();
        order.sort_by_key(|&i| s.units.get(i).map_or(0, |u| u.poc));
        for (rank, i) in order.into_iter().enumerate() {
            if let Some(f) = frame_of.get_mut(i) {
                *f = base + rank as u32;
            }
        }
        base += (end - start) as u32;
        start = end;
    }
    let samples: Vec<Sample> = s.units.into_iter().zip(frame_of).map(|(u, frame)| Sample { frame, idr: u.idr, data: u.data }).collect();
    check_chunks(&samples, p)?;
    let hvcc = hevc::hvcc(&s.vps, &s.sps, &s.pps, &s.sps_info)?;
    Ok(Encoded { kind: EncoderKind::X265, hvcc, samples, reorder_depth: s.sps_info.max_num_reorder, level_idc: s.sps_info.level_idc() })
}

/// In decode order, each chunk's samples come together, the first is an IDR picture and
/// their frames are exactly the chunk's.
pub fn check_chunks(samples: &[Sample], p: &VideoParams) -> Result<()> {
    let mut at = 0usize;
    for (s, e) in chunk_ranges(p) {
        let n = (e - s) as usize;
        let part = samples.get(at..at + n).ok_or_else(|| Error::Encoder("the stream has fewer pictures than frames".into()))?;
        let mut frames: Vec<u32> = part.iter().map(|x| x.frame).collect();
        frames.sort_unstable();
        if !part.first().is_some_and(|x| x.idr) || frames.iter().enumerate().any(|(i, &f)| f != s + i as u32) {
            return Err(Error::Encoder(format!("the encoder did not start a closed group of pictures at frame {s}")));
        }
        at += n;
    }
    Ok(())
}
