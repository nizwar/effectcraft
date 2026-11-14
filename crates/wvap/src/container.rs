//! The `.wvap` container: the 40-byte header, the encrypted blocks (block 0 the deflated
//! manifest, block `i + 1` chunk `i`) and the chunk layout. See the crate docs for the format.

use effectcraft_wanim::{BlockCipher, Key, Nonces};
use serde_json::Value;

use crate::manifest::{self, Manifest};
use crate::{Error, Result};

pub const MAGIC: [u8; 8] = [0x89, b'W', b'V', b'A', b'P', 0x0D, 0x0A, 0x1A];
pub const VERSION: u16 = 1;
pub const HEADER_LEN: usize = 40;
pub const TAG_LEN: usize = 16;
pub const FLAG_CUSTOM_KEY: u16 = 1;
/// The HKDF `info` of the file key: `.wvap` and `.wanim` share master keys, never file keys.
pub const HKDF_INFO: &[u8] = b"wvap/v1/aes-256-gcm";
/// A reader stops inflating the manifest after this many bytes.
pub const MAX_MANIFEST: usize = 4 << 20;
/// Bytes per video sample entry (`u32 size, u32 frame, u8 flags`) and audio entry (`u16 size`).
const SAMPLE_ENTRY: usize = 9;
const AUDIO_ENTRY: usize = 2;
const FLAG_IDR: u8 = 1;

/// One coded picture: an access unit as length-prefixed NAL units without parameter sets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sample {
    /// Display frame number in the file.
    pub frame: u32,
    pub idr: bool,
    pub data: Vec<u8>,
}

/// The content of one chunk: video samples in decode order and Opus packets in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chunk {
    pub samples: Vec<Sample>,
    pub audio: Vec<Vec<u8>>,
}

fn u32_len(n: usize, what: &str) -> Result<u32> {
    u32::try_from(n).map_err(|_| Error::TooLarge(format!("{what} is larger than 4 GB")))
}

/// The decrypted bytes of a chunk block.
pub fn encode_chunk(c: &Chunk) -> Result<Vec<u8>> {
    let data: usize = c.samples.iter().map(|s| s.data.len()).sum::<usize>() + c.audio.iter().map(Vec::len).sum::<usize>();
    let mut out = Vec::with_capacity(8 + c.samples.len() * SAMPLE_ENTRY + c.audio.len() * AUDIO_ENTRY + data);
    out.extend_from_slice(&u32_len(c.samples.len(), "a chunk")?.to_le_bytes());
    out.extend_from_slice(&u32_len(c.audio.len(), "a chunk")?.to_le_bytes());
    for s in &c.samples {
        out.extend_from_slice(&u32_len(s.data.len(), "a video sample")?.to_le_bytes());
        out.extend_from_slice(&s.frame.to_le_bytes());
        out.push(if s.idr { FLAG_IDR } else { 0 });
    }
    for p in &c.audio {
        let n = u16::try_from(p.len()).map_err(|_| Error::Format("an Opus packet is larger than 65535 bytes".into()))?;
        out.extend_from_slice(&n.to_le_bytes());
    }
    for s in &c.samples {
        out.extend_from_slice(&s.data);
    }
    for p in &c.audio {
        out.extend_from_slice(p);
    }
    Ok(out)
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let end = self.at.checked_add(n).ok_or_else(|| Error::Format("chunk sizes overflow".into()))?;
        let s = self.bytes.get(self.at..end).ok_or_else(|| Error::Format("a chunk is shorter than its sizes say".into()))?;
        self.at = end;
        Ok(s)
    }
    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
}

/// Whether `data` is a run of 4-byte big-endian length-prefixed NAL units that adds up exactly.
pub fn nal_lengths_add_up(data: &[u8]) -> bool {
    let mut at = 0usize;
    while at < data.len() {
        let Some(b) = data.get(at..at + 4) else { return false };
        let n = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
        if n == 0 {
            return false;
        }
        at = match at.checked_add(4).and_then(|a| a.checked_add(n)) {
            Some(a) => a,
            None => return false,
        };
    }
    at == data.len() && !data.is_empty()
}

/// Parse and check a decrypted chunk that holds frames `first .. first + count` and
/// `audio_packets` Opus packets.
pub fn decode_chunk(bytes: &[u8], first: u32, count: u32, audio_packets: u32) -> Result<Chunk> {
    let mut r = Reader { bytes, at: 0 };
    let (n, na) = (r.u32()?, r.u32()?);
    if n != count || na != audio_packets {
        return Err(Error::Format("a chunk holds a different number of samples or packets than the manifest says".into()));
    }
    // Every entry is at least its table row, so a count past the block's size is refused before
    // anything is allocated for it.
    let rows = (n as usize).saturating_mul(SAMPLE_ENTRY).saturating_add((na as usize).saturating_mul(AUDIO_ENTRY));
    if rows > bytes.len() {
        return Err(Error::Format("a chunk is shorter than its tables".into()));
    }
    let mut table = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let (size, frame) = (r.u32()?, r.u32()?);
        let flags = r.take(1)?[0];
        table.push((size as usize, frame, flags & FLAG_IDR != 0));
    }
    let audio_sizes: Vec<usize> = (0..na).map(|_| r.u16().map(usize::from)).collect::<Result<_>>()?;
    let mut samples = Vec::with_capacity(table.len());
    for (size, frame, idr) in table {
        let data = r.take(size)?.to_vec();
        if !nal_lengths_add_up(&data) {
            return Err(Error::Format(format!("the sample of frame {frame} is not length-prefixed NAL units")));
        }
        samples.push(Sample { frame, idr, data });
    }
    let audio = audio_sizes.into_iter().map(|s| r.take(s).map(<[u8]>::to_vec)).collect::<Result<Vec<_>>>()?;
    if r.at != bytes.len() {
        return Err(Error::Format("a chunk's sizes do not add up to its length".into()));
    }
    if !samples.first().is_some_and(|s| s.idr) {
        return Err(Error::Format("a chunk does not start with an IDR picture".into()));
    }
    let mut frames: Vec<u32> = samples.iter().map(|s| s.frame).collect();
    frames.sort_unstable();
    if frames.iter().enumerate().any(|(i, &f)| first.checked_add(i as u32) != Some(f)) {
        return Err(Error::Format(format!("a chunk's frames are not exactly {first} to {}", first as u64 + count as u64 - 1)));
    }
    Ok(Chunk { samples, audio })
}

fn header(custom: bool, manifest_len: u32, n: &Nonces) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[..8].copy_from_slice(&MAGIC);
    h[8..10].copy_from_slice(&VERSION.to_le_bytes());
    h[10..12].copy_from_slice(&(if custom { FLAG_CUSTOM_KEY } else { 0 }).to_le_bytes());
    h[12..16].copy_from_slice(&manifest_len.to_le_bytes());
    h[16..32].copy_from_slice(&n.salt);
    h[32..40].copy_from_slice(&n.nonce_prefix);
    h
}

/// Encrypt and lay out a file. `manifest` is called with each chunk block's `(offset, length)`
/// in the data section (the sealed size is known up front) and returns the manifest, which is
/// deflated and sealed as block 0.
pub fn write_file(key: &Key, nonces: &Nonces, chunks: &[Vec<u8>], manifest: impl FnOnce(&[(u64, u64)]) -> Value) -> Result<(Vec<u8>, Value)> {
    let mut spans = Vec::with_capacity(chunks.len());
    let mut offset = 0u64;
    for c in chunks {
        let len = c.len() as u64 + TAG_LEN as u64;
        spans.push((offset, len));
        offset = offset.checked_add(len).ok_or_else(|| Error::TooLarge("file too large".into()))?;
    }
    let m = manifest(&spans);
    let json = serde_json::to_vec(&m).map_err(|e| Error::Format(e.to_string()))?;
    if json.len() > MAX_MANIFEST {
        return Err(Error::TooLarge(format!("the manifest is {} bytes, more than the {MAX_MANIFEST} a reader accepts", json.len())));
    }
    let sealed_manifest = effectcraft_wanim::container::deflate(&json);
    let manifest_len = u32_len(sealed_manifest.len() + TAG_LEN, "the manifest")?;
    let head = header(key.is_custom(), manifest_len, nonces);
    let cipher = key.cipher(head, HKDF_INFO)?;
    let mut out = Vec::with_capacity(HEADER_LEN + manifest_len as usize + offset as usize);
    out.extend_from_slice(&head);
    out.extend_from_slice(&cipher.seal(0, &sealed_manifest)?);
    for (i, c) in chunks.iter().enumerate() {
        let index = u32::try_from(i + 1).map_err(|_| Error::TooLarge("too many chunks".into()))?;
        out.extend_from_slice(&cipher.seal(index, c)?);
    }
    Ok((out, m))
}

/// The header fields a reader can see without a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub custom_key: bool,
    pub manifest_len: u32,
}

pub fn read_header(file: &[u8]) -> Result<Header> {
    let h = file.get(..HEADER_LEN).ok_or_else(|| Error::Format("not a .wvap file: too short".into()))?;
    if h.get(..8) != Some(&MAGIC[..]) {
        return Err(Error::Format("not a .wvap file: wrong magic".into()));
    }
    let version = u16::from_le_bytes([h[8], h[9]]);
    if version != VERSION {
        return Err(Error::Format(format!("unsupported .wvap version {version}")));
    }
    let flags = u16::from_le_bytes([h[10], h[11]]);
    if flags & !FLAG_CUSTOM_KEY != 0 {
        return Err(Error::Format(format!("unknown .wvap flags {flags:#x}")));
    }
    Ok(Header { custom_key: flags & FLAG_CUSTOM_KEY != 0, manifest_len: u32::from_le_bytes([h[12], h[13], h[14], h[15]]) })
}

/// A decrypted, checked file.
#[derive(Clone, Debug)]
pub struct Opened {
    pub header: Header,
    pub manifest: Value,
    /// The manifest fields the format's rules are about.
    pub parsed: Manifest,
    /// Every chunk's decrypted block, in order.
    pub blocks: Vec<Vec<u8>>,
    pub chunks: Vec<Chunk>,
}

/// Decrypt a file with the 32-byte master key (official or custom, as the header says) and
/// check every rule of the format.
pub fn open(file: &[u8], key: &[u8; 32]) -> Result<Opened> {
    let header = read_header(file)?;
    let mlen = header.manifest_len as usize;
    if !(TAG_LEN..=MAX_MANIFEST + TAG_LEN).contains(&mlen) {
        return Err(Error::Format("manifest length out of range".into()));
    }
    let mut head = [0u8; HEADER_LEN];
    head.copy_from_slice(file.get(..HEADER_LEN).ok_or_else(|| Error::Format("short header".into()))?);
    let cipher = BlockCipher::with_info(key, head, HKDF_INFO)?;
    let sealed = file.get(HEADER_LEN..HEADER_LEN + mlen).ok_or_else(|| Error::Format("the manifest runs past the end of the file".into()))?;
    let json = effectcraft_wanim::container::inflate(&cipher.open(0, sealed)?, MAX_MANIFEST)?;
    let value: Value = serde_json::from_slice(&json).map_err(|e| Error::Format(format!("the manifest is not JSON: {e}")))?;
    let parsed = manifest::check(&value)?;
    let data_start = HEADER_LEN + mlen;
    let (mut blocks, mut chunks) = (Vec::with_capacity(parsed.chunks.len()), Vec::with_capacity(parsed.chunks.len()));
    for (i, c) in parsed.chunks.iter().enumerate() {
        let start = usize::try_from(c.offset).ok().and_then(|o| o.checked_add(data_start));
        let end = start.and_then(|s| usize::try_from(c.length).ok().and_then(|l| s.checked_add(l)));
        let sealed = start.zip(end).and_then(|(s, e)| file.get(s..e)).ok_or_else(|| Error::Format(format!("chunk {i} runs past the end of the file")))?;
        let index = u32::try_from(i + 1).map_err(|_| Error::Format("too many chunks".into()))?;
        let plain = cipher.open(index, sealed)?;
        chunks.push(decode_chunk(&plain, c.first_frame, c.frame_count, c.audio_packets)?);
        blocks.push(plain);
    }
    Ok(Opened { header, manifest: value, parsed, blocks, chunks })
}
