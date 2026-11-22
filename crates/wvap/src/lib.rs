//! # effectcraft-wvap (L3)
//!
//! Writes compositions as `.wvap` files: encrypted video animations with transparency for
//! full-screen effects. Each frame is one HEVC picture that carries the colour (premultiplied)
//! and, beside or below it, the alpha as grey, so that phones decode it in hardware; Opus audio,
//! several animations played by key, events, and slots the app fills with its own picture or
//! text ride along. The format is specified in the WVap repository's `SPEC.md`; this crate
//! follows version 1.
//!
//! ## File layout
//!
//! All integers are little-endian.
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 8 | magic `89 57 56 41 50 0D 0A 1A` |
//! | 8 | 2 | `u16` version 1 |
//! | 10 | 2 | `u16` flags: bit 0 = custom key |
//! | 12 | 4 | `u32` sealed manifest length |
//! | 16 | 16 | salt |
//! | 32 | 8 | nonce prefix |
//! | 40 | … | block 0: the manifest (raw DEFLATE of UTF-8 JSON), then one block per chunk in playback order |
//!
//! Blocks are sealed as in `.wanim` (AES-256-GCM, nonce `noncePrefix ‖ u32(i)`, associated data
//! `header ‖ u32(i)`), with the file key derived by HKDF-SHA256 with the info
//! `wvap/v1/aes-256-gcm`. The official key is the `.wanim` one; files written with any other
//! key set the custom-key flag.
//!
//! A chunk is a closed group of pictures (an IDR picture first) with the Opus packets of its
//! time: `u32 samples, u32 packets, samples × {u32 size, u32 frame, u8 flags}, packets × {u16
//! size}`, then the samples (length-prefixed NAL units, decode order) and the packets.
//!
//! The pipeline is in [`export`]; [`open`] reads a file back and checks every rule of the
//! format; [`reference`] draws a decoded picture the way players do.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod audio;
mod base64;
pub mod container;
pub mod encode;
pub mod export;
pub mod hevc;
pub mod layout;
pub mod manifest;
pub mod reference;
pub mod slots;
pub mod timeline;
pub mod yuv;

pub use container::{Header, Opened, open, read_header};
pub use effectcraft_wanim::{Key, Nonces};
pub use encode::{EncoderChoice, EncoderKind, Quality};
pub use export::{FrameInput, Options, Source, Written, export, export_frames, export_frames_with_audio};
pub use timeline::{Animation, Event};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("wvap key: {0}")]
    Key(String),
    #[error("wvap: {0}")]
    Crypto(String),
    #[error("wvap: {0}")]
    Format(String),
    #[error("wvap: {0}")]
    TooLarge(String),
    #[error("wvap: {0}")]
    Encoder(String),
    #[error("cancelled")]
    Cancelled,
}

impl From<effectcraft_wanim::Error> for Error {
    fn from(e: effectcraft_wanim::Error) -> Error {
        use effectcraft_wanim::Error as W;
        match e {
            W::Key(s) => Error::Key(s),
            W::Crypto(s) => Error::Crypto(s),
            W::Format(s) => Error::Format(s),
            W::TooLarge(s) => Error::TooLarge(s),
            W::Cancelled => Error::Cancelled,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Standard Base64 of `bytes` (the manifest's `video.config`).
pub fn base64(bytes: &[u8]) -> String {
    base64::encode(bytes)
}

#[cfg(test)]
mod tests;
