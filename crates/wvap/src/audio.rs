//! The comp's audio as Opus: 48 kHz, 20 ms packets, mono when both channels are the same.

use effectcraft_opusenc::{Application, OpusEncoder};

/// Samples per packet (20 ms at 48 kHz).
pub const PACKET: usize = OpusEncoder::FRAME_SIZE;
pub const RATE: u32 = 48_000;
/// Below this peak the mix is silence and the file has no audio.
const SILENCE: f32 = 1e-5;

/// An Opus stream: packet `p` holds stream samples `p × 960 … (p + 1) × 960 - 1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Audio {
    pub channels: u8,
    pub pre_skip: u16,
    pub packets: Vec<Vec<u8>>,
}

impl Audio {
    pub fn bytes(&self) -> usize {
        self.packets.iter().map(Vec::len).sum()
    }
}

/// Encode interleaved stereo samples (`stereo.len() / 2` of them, playback sample 0 first) at
/// `kbps`. `None` when the mix is silent. The stream starts with the encoder's `pre_skip`
/// delay and is padded so that every playback sample is in a packet.
pub fn encode(stereo: &[f32], kbps: u32) -> Option<Audio> {
    let frames = stereo.len() / 2;
    let st = stereo.get(..frames * 2)?;
    if frames == 0 || !st.iter().any(|v| v.abs() >= SILENCE) {
        return None;
    }
    let mono = st.as_chunks::<2>().0.iter().all(|p| (p[0] - p[1]).abs() < 1e-6);
    let channels: u8 = if mono { 1 } else { 2 };
    let mut enc = OpusEncoder::with_application(channels, kbps.clamp(6, 510) * 1000, Application::Audio);
    let pre_skip = enc.pre_skip();
    let clean = |v: f32| if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
    let mut pcm: Vec<f32> = if mono { st.as_chunks::<2>().0.iter().map(|p| clean(p[0])).collect() } else { st.iter().map(|&v| clean(v)).collect() };
    let ch = channels as usize;
    let packets = (frames + pre_skip as usize).div_ceil(PACKET);
    pcm.resize(packets * PACKET * ch, 0.0);
    let out = pcm.chunks_exact(PACKET * ch).map(|f| enc.encode_float(f)).collect();
    Some(Audio { channels, pre_skip, packets: out })
}

/// The packet holding playback time `t` seconds (`pre_skip` stream samples come first).
pub fn packet_at(t: f64, pre_skip: u16) -> u64 {
    let s = (t.max(0.0) * RATE as f64).round() as u64 + pre_skip as u64;
    s / PACKET as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_has_no_audio_and_equal_channels_are_mono() {
        assert!(encode(&[0.0; 9600], 64).is_none());
        let tone: Vec<f32> = (0..4800)
            .flat_map(|i| {
                let v = (i as f32 * 0.05).sin() * 0.5;
                [v, v]
            })
            .collect();
        let a = encode(&tone, 64).unwrap();
        assert_eq!(a.channels, 1);
        // 4800 samples plus the delay, in 960-sample packets.
        assert_eq!(a.packets.len(), (4800 + a.pre_skip as usize).div_ceil(960));
        let wide: Vec<f32> = (0..4800).flat_map(|i| [(i as f32 * 0.05).sin() * 0.5, 0.0]).collect();
        assert_eq!(encode(&wide, 64).unwrap().channels, 2);
        assert_eq!(packet_at(0.0, 312), 0);
        assert_eq!(packet_at(1.0, 312), (48_000 + 312) / 960);
    }
}
