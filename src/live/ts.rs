//! Minimal MPEG-TS muxer: one chunk per access unit, keyframe chunks start with PAT+PMT.

use super::wire::Chunk;
use bytes::Bytes;

const PKT: usize = 188;
const PAT_PID: u16 = 0x0000;
pub const PMT_PID: u16 = 0x1000;
pub const VIDEO_PID: u16 = 0x100;
pub const AUDIO_PID: u16 = 0x101;
const PROGRAM: u16 = 1;
const PTS_MASK: u64 = (1 << 33) - 1;

fn crc32_mpeg2(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// 7-byte ADTS header: AAC-LC, 48 kHz, 2 channels, no CRC.
pub fn adts_header(payload_len: usize) -> [u8; 7] {
    let len = payload_len + 7;
    [
        0xFF,
        0xF1,
        0x4C,
        0x80 | ((len >> 11) & 0x03) as u8,
        ((len >> 3) & 0xFF) as u8,
        (((len & 7) << 5) as u8) | 0x1F,
        0xFC,
    ]
}

fn pts_bytes(marker: u8, pts: u64) -> [u8; 5] {
    let p = pts & PTS_MASK;
    [
        (marker << 4) | (((p >> 30) & 7) as u8) << 1 | 1,
        (p >> 22) as u8,
        (((p >> 15) & 0x7F) as u8) << 1 | 1,
        (p >> 7) as u8,
        ((p & 0x7F) as u8) << 1 | 1,
    ]
}

fn pes(stream_id: u8, pts: u64, payload: &[u8], bounded: bool) -> Vec<u8> {
    let mut v = Vec::with_capacity(payload.len() + 14);
    v.extend_from_slice(&[0, 0, 1, stream_id]);
    let len = if bounded { payload.len() + 8 } else { 0 };
    let len = if len > 0xFFFF { 0 } else { len };
    v.extend_from_slice(&(len as u16).to_be_bytes());
    v.extend_from_slice(&[0x80, 0x80, 5]);
    v.extend_from_slice(&pts_bytes(2, pts));
    v.extend_from_slice(payload);
    v
}

fn psi_packet(pid: u16, cc: &mut u8, section: &[u8], out: &mut Vec<u8>) {
    let mut p = [0xFFu8; PKT];
    p[0] = 0x47;
    p[1] = 0x40 | (pid >> 8) as u8;
    p[2] = pid as u8;
    p[3] = 0x10 | *cc;
    *cc = (*cc + 1) & 15;
    p[4] = 0;
    p[5..5 + section.len()].copy_from_slice(section);
    out.extend_from_slice(&p);
}

fn with_crc(mut s: Vec<u8>) -> Vec<u8> {
    let c = crc32_mpeg2(&s);
    s.extend_from_slice(&c.to_be_bytes());
    s
}

fn pat() -> Vec<u8> {
    let mut s = vec![0x00, 0xB0, 13, 0, 1, 0xC1, 0, 0];
    s.extend_from_slice(&PROGRAM.to_be_bytes());
    s.extend_from_slice(&(0xE000 | PMT_PID).to_be_bytes());
    with_crc(s)
}

fn pmt() -> Vec<u8> {
    let mut s = vec![0x02, 0xB0, 23];
    s.extend_from_slice(&PROGRAM.to_be_bytes());
    s.extend_from_slice(&[0xC1, 0, 0]);
    s.extend_from_slice(&(0xE000 | VIDEO_PID).to_be_bytes());
    s.extend_from_slice(&[0xF0, 0]);
    for (ty, pid) in [(0x1Bu8, VIDEO_PID), (0x0F, AUDIO_PID)] {
        s.push(ty);
        s.extend_from_slice(&(0xE000 | pid).to_be_bytes());
        s.extend_from_slice(&[0xF0, 0]);
    }
    with_crc(s)
}

pub struct TsMuxer {
    cc_pat: u8,
    cc_pmt: u8,
    cc_video: u8,
    cc_audio: u8,
}

impl Default for TsMuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl TsMuxer {
    pub fn new() -> Self {
        Self {
            cc_pat: 0,
            cc_pmt: 0,
            cc_video: 0,
            cc_audio: 0,
        }
    }

    pub fn video(&mut self, pts: u64, annexb: &[u8], key: bool) -> Chunk {
        let mut out = Vec::with_capacity(annexb.len() + annexb.len() / 40 + 600);
        if key {
            psi_packet(PAT_PID, &mut self.cc_pat, &pat(), &mut out);
            psi_packet(PMT_PID, &mut self.cc_pmt, &pmt(), &mut out);
        }
        let data = pes(0xE0, pts, annexb, false);
        packetize(
            VIDEO_PID,
            &mut self.cc_video,
            &data,
            Some((pts & PTS_MASK, key)),
            &mut out,
        );
        Chunk {
            pts,
            key,
            data: Bytes::from(out),
        }
    }

    pub fn audio(&mut self, pts: u64, adts_frame: &[u8]) -> Chunk {
        let mut out = Vec::with_capacity(adts_frame.len() + 400);
        let data = pes(0xC0, pts, adts_frame, true);
        packetize(AUDIO_PID, &mut self.cc_audio, &data, None, &mut out);
        Chunk {
            pts,
            key: false,
            data: Bytes::from(out),
        }
    }
}

/// Split a PES into 188-byte packets. `pcr` = (pcr base, random access) for the first packet.
fn packetize(pid: u16, cc: &mut u8, data: &[u8], pcr: Option<(u64, bool)>, out: &mut Vec<u8>) {
    let mut rest = data;
    let mut first = true;
    while !rest.is_empty() {
        let pcr_here = if first { pcr } else { None };
        let af_base = if pcr_here.is_some() { 8 } else { 0 };
        let take = rest.len().min(184 - af_base);
        let af_total = 184 - take;
        let mut p = Vec::with_capacity(PKT);
        p.push(0x47);
        p.push(if first { 0x40 } else { 0 } | (pid >> 8) as u8);
        p.push(pid as u8);
        p.push(if af_total > 0 { 0x30 } else { 0x10 } | *cc);
        *cc = (*cc + 1) & 15;
        if af_total > 0 {
            p.push((af_total - 1) as u8);
            if af_total > 1 {
                let mut flags = 0u8;
                if let Some((_, rai)) = pcr_here {
                    flags = 0x10 | if rai { 0x40 } else { 0 };
                }
                p.push(flags);
                if let Some((base, _)) = pcr_here {
                    p.extend_from_slice(&[
                        (base >> 25) as u8,
                        (base >> 17) as u8,
                        (base >> 9) as u8,
                        (base >> 1) as u8,
                        (((base & 1) as u8) << 7) | 0x7E,
                        0,
                    ]);
                }
                p.resize(4 + af_total, 0xFF);
            }
        }
        p.extend_from_slice(&rest[..take]);
        debug_assert_eq!(p.len(), PKT);
        out.extend_from_slice(&p);
        rest = &rest[take..];
        first = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pid(p: &[u8]) -> u16 {
        (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2])
    }

    fn payload(p: &[u8]) -> &[u8] {
        match (p[3] >> 4) & 3 {
            1 => &p[4..],
            3 => &p[5 + p[4] as usize..],
            _ => &[],
        }
    }

    fn decode_pts(b: &[u8]) -> u64 {
        (u64::from(b[0] >> 1) & 7) << 30
            | u64::from(b[1]) << 22
            | u64::from(b[2] >> 1) << 15
            | u64::from(b[3]) << 7
            | u64::from(b[4] >> 1)
    }

    fn video_pes(chunk: &Chunk) -> Vec<u8> {
        let mut v = Vec::new();
        for p in chunk.data.chunks(PKT).filter(|p| pid(p) == VIDEO_PID) {
            v.extend_from_slice(payload(p));
        }
        v
    }

    #[test]
    fn packets_are_188_bytes_with_sync() {
        let mut m = TsMuxer::new();
        for c in [
            m.video(1, &[1u8; 1000], true),
            m.video(2, &[1u8; 5], false),
            m.audio(3, &[2u8; 300]),
            m.audio(4, &[2u8; 1]),
        ] {
            assert_eq!(c.data.len() % PKT, 0);
            assert!(c.data.chunks(PKT).all(|p| p[0] == 0x47));
        }
    }

    #[test]
    fn key_chunk_starts_with_pat_then_pmt() {
        let c = TsMuxer::new().video(0, &[0, 0, 0, 1, 0x65], true);
        let (p0, p1) = (&c.data[..PKT], &c.data[PKT..2 * PKT]);
        assert_eq!(pid(p0), 0);
        assert_eq!(pid(p1), PMT_PID);
        let pat = &p0[5..5 + 16];
        assert_eq!(pat[0], 0);
        assert_eq!(&pat[8..12], &[0, 1, 0xF0, 0x00]);
        assert_eq!(crc32_mpeg2(pat), 0);
        let pmt = &p1[5..5 + 26];
        assert_eq!(pmt[0], 2);
        assert_eq!(crc32_mpeg2(pmt), 0);
        assert_eq!(&pmt[12..17], &[0x1B, 0xE1, 0x00, 0xF0, 0]);
        assert_eq!(&pmt[17..22], &[0x0F, 0xE1, 0x01, 0xF0, 0]);
    }

    #[test]
    fn non_key_video_has_no_psi() {
        let c = TsMuxer::new().video(0, &[1, 2, 3], false);
        assert_eq!(pid(&c.data[..PKT]), VIDEO_PID);
        assert!(!c.key);
    }

    #[test]
    fn continuity_counters_increment_per_pid() {
        let mut m = TsMuxer::new();
        let mut last: std::collections::HashMap<u16, u8> = Default::default();
        for i in 0..20u64 {
            for c in [m.video(i, &[7u8; 500], i % 5 == 0), m.audio(i, &[9u8; 50])] {
                for p in c.data.chunks(PKT) {
                    let cc = p[3] & 15;
                    if let Some(prev) = last.insert(pid(p), cc) {
                        assert_eq!(cc, (prev + 1) & 15);
                    } else {
                        assert_eq!(cc, 0);
                    }
                }
            }
        }
    }

    #[test]
    fn pes_carries_pts() {
        let c = TsMuxer::new().video(900_000, &[1u8; 10], false);
        let pes = video_pes(&c);
        assert_eq!(&pes[..4], &[0, 0, 1, 0xE0]);
        assert_eq!(decode_pts(&pes[9..14]), 900_000);
        let p0 = &c.data[..PKT];
        assert_eq!(p0[1] & 0x40, 0x40);
        assert_eq!(p0[5] & 0x10, 0x10, "PCR flag");
    }

    #[test]
    fn payload_survives_mux() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        let c = TsMuxer::new().video(5, &data, true);
        let pes = video_pes(&c);
        assert_eq!(&pes[14..], &data[..]);
        let a = TsMuxer::new().audio(5, &data[..300]);
        let mut v = Vec::new();
        for p in a.data.chunks(PKT) {
            v.extend_from_slice(payload(p));
        }
        assert_eq!(u16::from_be_bytes([v[4], v[5]]) as usize, 308);
        assert_eq!(&v[14..], &data[..300]);
    }

    #[test]
    fn pts_wraps_at_33_bits() {
        let c = TsMuxer::new().video((1 << 33) + 5, &[1], false);
        assert_eq!(decode_pts(&video_pes(&c)[9..14]), 5);
    }

    #[test]
    fn adts_header_fields() {
        assert_eq!(adts_header(100), [0xFF, 0xF1, 0x4C, 0x80, 0x0D, 0x7F, 0xFC]);
    }
}
