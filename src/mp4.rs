//! Minimal MP4 writer: one video track (H.264, HEVC, or AV1) and up to six AAC audio tracks.
//!
//! The clip is complete in RAM at save time. Thus the index (`moov`) goes
//! before the data (`mdat`), and players can start the clip at once.

use crate::encoder::VideoCodec;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

/// One encoded video frame in MP4 form (each NAL unit has a 4-byte length).
#[derive(Clone)]
pub struct Frame {
    pub data: crate::ring::Data,
    pub key: bool,
    pub index: u64,
}

/// The place of the next 0 0 1 at or after `from`. Looks at each third byte only: when that one
/// is larger than 1, no start code can touch it. This runs over all bytes of the recording.
fn start_code(src: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while let Some(c) = src.get(i + 2) {
        match c {
            0 => i += 1,
            1 if src[i] == 0 && src[i + 1] == 0 => return Some(i),
            _ => i += 3,
        }
    }
    None
}

/// Convert one H.264 access unit from Annex B (start codes) to MP4 form.
/// SPS and PPS go to `sps`/`pps` and not to `out`. Returns true for a keyframe.
pub fn annexb_to_avcc(src: &[u8], out: &mut Vec<u8>, sps: &mut Vec<u8>, pps: &mut Vec<u8>) -> bool {
    let mut key = false;
    let mut start = start_code(src, 0).map(|i| i + 3);
    while let Some(s) = start {
        // Find the next start code, or the end.
        let code = start_code(src, s);
        let mut end = code.unwrap_or(src.len());
        let next = code.map(|i| i + 3);
        // Zero bytes before a start code are not part of the NAL unit.
        while end > s && src[end - 1] == 0 {
            end -= 1;
        }
        let nal = &src[s..end];
        if !nal.is_empty() {
            match nal[0] & 0x1f {
                7 => {
                    if sps.as_slice() != nal {
                        sps.clear();
                        sps.extend_from_slice(nal);
                    }
                }
                8 => {
                    if pps.as_slice() != nal {
                        pps.clear();
                        pps.extend_from_slice(nal);
                    }
                }
                9 => {} // access unit delimiter: not necessary in MP4
                t => {
                    if t == 5 {
                        key = true;
                    }
                    out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    out.extend_from_slice(nal);
                }
            }
        }
        start = next;
    }
    key
}

/// Convert one HEVC access unit from Annex B (start codes) to MP4 HVCC form.
/// VPS, SPS, and PPS go to `vps`/`sps`/`pps` and not to `out`. Returns true for an IRAP keyframe.
pub fn annexb_to_hvcc(
    src: &[u8],
    out: &mut Vec<u8>,
    vps: &mut Vec<u8>,
    sps: &mut Vec<u8>,
    pps: &mut Vec<u8>,
) -> bool {
    let mut key = false;
    let mut start = start_code(src, 0).map(|i| i + 3);
    while let Some(s) = start {
        let code = start_code(src, s);
        let mut end = code.unwrap_or(src.len());
        let next = code.map(|i| i + 3);
        while end > s && src[end - 1] == 0 {
            end -= 1;
        }
        let nal = &src[s..end];
        if nal.len() >= 2 {
            match (nal[0] >> 1) & 0x3f {
                32 => {
                    if vps.as_slice() != nal {
                        vps.clear();
                        vps.extend_from_slice(nal);
                    }
                }
                33 => {
                    if sps.as_slice() != nal {
                        sps.clear();
                        sps.extend_from_slice(nal);
                    }
                }
                34 => {
                    if pps.as_slice() != nal {
                        pps.clear();
                        pps.extend_from_slice(nal);
                    }
                }
                35 => {} // access unit delimiter: omit in MP4
                t => {
                    if matches!(t, 19 | 20 | 21) {
                        key = true;
                    }
                    out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    out.extend_from_slice(nal);
                }
            }
        }
        start = next;
    }
    key
}

fn read_leb128(src: &[u8], pos: &mut usize) -> Option<usize> {
    let mut val = 0usize;
    for i in 0..8 {
        let b = *src.get(*pos)?;
        *pos += 1;
        val |= ((b & 0x7f) as usize) << (i * 7);
        if b & 0x80 == 0 {
            return Some(val);
        }
    }
    None
}

struct Av1Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Av1Bits<'a> {
    fn bit(&mut self) -> Option<u32> {
        let b = *self.data.get(self.pos / 8)?;
        let v = (b >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(v as u32)
    }
    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }
    fn uvlc(&mut self) -> Option<u32> {
        let mut lz = 0u32;
        while self.bit()? == 0 {
            lz += 1;
            if lz >= 32 {
                return Some(u32::MAX);
            }
        }
        let val = self.bits(lz)?;
        Some(val + (1u32 << lz) - 1)
    }
}

/// Build an ISO BMFF `av1C` box body (4-byte header + Sequence Header OBU) from a Sequence Header OBU.
fn av1c_from_seq_obu(full_obu: &[u8], payload: &[u8]) -> Option<Vec<u8>> {
    let mut br = Av1Bits { data: payload, pos: 0 };
    let seq_profile = br.bits(3)? as u8;
    let _still_picture = br.bit()?;
    let reduced = br.bit()?;
    let (seq_level_idx_0, seq_tier_0) = if reduced != 0 {
        (br.bits(5)? as u8, 0u8)
    } else {
        let timing = br.bit()?;
        if timing != 0 {
            br.bits(32)?;
            br.bits(32)?;
            if br.bit()? != 0 {
                br.uvlc()?;
            }
            if br.bit()? != 0 {
                br.bits(5)?;
                br.bits(32)?;
                br.bits(5)?;
                br.bits(5)?;
            }
        }
        let _init_delay = br.bit()?;
        let _op_cnt_m1 = br.bits(5)?;
        let _op_idc_0 = br.bits(12)?;
        let lvl = br.bits(5)? as u8;
        let tier = if lvl > 7 { br.bit()? as u8 } else { 0 };
        (lvl, tier)
    };
    let mut out = Vec::with_capacity(4 + full_obu.len());
    out.push(0x81); // marker=1, version=1
    out.push(((seq_profile & 0x07) << 5) | (seq_level_idx_0 & 0x1f));
    // 8-bit 4:2:0 (high_bitdepth=0, twelve_bit=0, monochrome=0, subsampling_x=1, subsampling_y=1, chroma_pos=0)
    out.push(((seq_tier_0 & 0x01) << 7) | 0x0c);
    out.push(0x00);
    out.extend_from_slice(full_obu);
    Some(out)
}

/// Extract an `av1C` box body from AV1 extradata or an OBU stream if a Sequence Header OBU is present.
pub fn av1_extract_config(src: &[u8], av1c: &mut Vec<u8>) {
    // Already formatted as av1C (marker=1, version=1) when extradata comes from global-header encoders
    if src.len() >= 4 && src[0] == 0x81 {
        let first_obu_type = src.get(4).map(|b| (b >> 3) & 0x0f);
        if src.len() == 4 || first_obu_type == Some(1) {
            if av1c.as_slice() != src {
                av1c.clear();
                av1c.extend_from_slice(src);
            }
            return;
        }
    }
    let mut dummy = Vec::new();
    let _ = av1_parse_packet(src, &mut dummy, av1c);
}

/// Parse an AV1 OBU packet for MP4 `av01` storage:
/// - Strips `OBU_TEMPORAL_DELIMITER` (forbidden in ISO BMFF AV1 samples)
/// - Captures `OBU_SEQUENCE_HEADER` into `av1c`
/// - Copies all remaining OBUs into `out`
/// Returns true if the packet contains a key frame.
pub fn av1_parse_packet(src: &[u8], out: &mut Vec<u8>, av1c: &mut Vec<u8>) -> bool {
    let mut key = false;
    let mut i = 0;
    while i < src.len() {
        let start = i;
        let hdr = src[i];
        i += 1;
        let obu_type = (hdr >> 3) & 0x0f;
        let has_ext = (hdr & 0x04) != 0;
        let has_size = (hdr & 0x02) != 0;
        if has_ext {
            if i >= src.len() {
                break;
            }
            i += 1;
        }
        let payload_start;
        let end;
        if has_size {
            let Some(sz) = read_leb128(src, &mut i) else { break };
            payload_start = i;
            end = (payload_start + sz).min(src.len());
        } else {
            payload_start = i;
            end = src.len();
        }
        let full_obu = &src[start..end];
        let payload = &src[payload_start..end];
        i = end;

        match obu_type {
            2 => continue, // OBU_TEMPORAL_DELIMITER: strip in MP4
            1 => {
                // OBU_SEQUENCE_HEADER
                if let Some(cfg) = av1c_from_seq_obu(full_obu, payload) {
                    if av1c.as_slice() != cfg.as_slice() {
                        av1c.clear();
                        av1c.extend_from_slice(&cfg);
                    }
                }
            }
            3 | 6 => {
                // OBU_FRAME_HEADER or OBU_FRAME: bit 0 = show_existing_frame, bits 1..3 = frame_type (0 = KEY)
                if let Some(&b0) = payload.first() {
                    let show_existing = (b0 >> 7) & 1;
                    let frame_type = (b0 >> 5) & 3;
                    if show_existing == 0 && frame_type == 0 {
                        key = true;
                    }
                }
            }
            _ => {}
        }
        out.extend_from_slice(full_obu);
    }
    key
}

pub fn bx(out: &mut Vec<u8>, name: &[u8; 4], f: impl FnOnce(&mut Vec<u8>)) {
    let s = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(name);
    f(out);
    let n = (out.len() - s) as u32;
    out[s..s + 4].copy_from_slice(&n.to_be_bytes());
}

pub fn u16b(o: &mut Vec<u8>, v: u16) {
    o.extend_from_slice(&v.to_be_bytes());
}
pub fn u32b(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_be_bytes());
}
pub fn zeros(o: &mut Vec<u8>, n: usize) {
    o.resize(o.len() + n, 0);
}

pub const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

pub struct VideoInfo<'a> {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// H.264: SPS; HEVC: SPS; AV1: `av1C` box body (4-byte header + Sequence Header OBU).
    pub sps: &'a [u8],
    /// H.264: PPS; HEVC: PPS; AV1: unused.
    pub pps: &'a [u8],
    /// H.264: optional second PPS for repeat frames (see h264.rs); HEVC: VPS; AV1: unused.
    pub pps2: Option<&'a [u8]>,
}

impl<'a> VideoInfo<'a> {
    pub fn ready(&self) -> bool {
        match self.codec {
            VideoCodec::H264 => self.sps.len() >= 4 && !self.pps.is_empty(),
            VideoCodec::Hevc => self.sps.len() >= 15 && !self.pps.is_empty() && self.pps2.is_some_and(|v| !v.is_empty()),
            VideoCodec::Av1 => self.sps.len() >= 4,
        }
    }
}

/// AAC-LC, 48 kHz, stereo. One frame has 1024 samples.
pub struct AudioInfo {
    pub frames: Vec<Arc<[u8]>>,
    /// Silence before the first audio sample, in ms.
    pub lead_ms: u32,
    pub bitrate: u32,
    pub name: String,
}

const A_RATE: u32 = 48000;
const A_FRAME: u32 = 1024;
/// AAC frames in one chunk (about 0.5 s).
const A_CHUNK: usize = 24;

/// A run of samples of one track that lie together in the file.
struct Chunk {
    /// 0 = video, then the sound tracks.
    track: usize,
    first: usize,
    count: usize,
    offset: u64,
}

/// Video and audio alternate in the file, in parts of about 0.5 s.
fn layout(vframes: &[Frame], audio: &[AudioInfo], fps: u32, data_start: u64) -> Vec<Chunk> {
    let v_chunk = (fps as usize / 2).max(1);
    let mut chunks = Vec::new();
    let mut next = vec![0usize; audio.len() + 1];
    let mut offset = data_start;
    loop {
        // The track that is the furthest behind comes next.
        let time = |t: usize| -> Option<u64> {
            if t == 0 {
                return vframes.get(next[0]).map(|f| (f.index - vframes[0].index) * 1000 / fps as u64);
            }
            (next[t] < audio[t - 1].frames.len()).then(|| next[t] as u64 * A_FRAME as u64 * 1000 / A_RATE as u64)
        };
        let Some(track) = (0..next.len()).filter(|t| time(*t).is_some()).min_by_key(|t| time(*t)) else { return chunks };
        let first = next[track];
        let (count, bytes) = if track == 0 {
            let f = &vframes[first..vframes.len().min(first + v_chunk)];
            (f.len(), f.iter().map(|f| f.data.len() as u64).sum::<u64>())
        } else {
            let all = &audio[track - 1].frames;
            let f = &all[first..all.len().min(first + A_CHUNK)];
            (f.len(), f.iter().map(|f| f.len() as u64).sum::<u64>())
        };
        chunks.push(Chunk { track, first, count, offset });
        offset += bytes;
        next[track] += count;
    }
}

/// The tables that tell the player where each sample is.
fn sample_tables(m: &mut Vec<u8>, chunks: &[Chunk], track: usize, sizes: &mut dyn Iterator<Item = u32>, count: u32, long: bool) {
    let mine: Vec<&Chunk> = chunks.iter().filter(|c| c.track == track).collect();
    bx(m, b"stsc", |m| {
        u32b(m, 0);
        let per = mine.first().map_or(0, |c| c.count) as u32;
        let last = mine.last().map_or(0, |c| c.count) as u32;
        let two = mine.len() > 1 && last != per;
        u32b(m, if two { 2 } else { 1 });
        u32b(m, 1);
        u32b(m, per);
        u32b(m, 1);
        if two {
            u32b(m, mine.len() as u32);
            u32b(m, last);
            u32b(m, 1);
        }
    });
    bx(m, b"stsz", |m| {
        u32b(m, 0);
        u32b(m, 0);
        u32b(m, count);
        for s in sizes {
            u32b(m, s);
        }
    });
    bx(m, if long { b"co64" } else { b"stco" }, |m| {
        u32b(m, 0);
        u32b(m, mine.len() as u32);
        for c in &mine {
            if long {
                m.extend_from_slice(&c.offset.to_be_bytes());
            } else {
                u32b(m, c.offset as u32);
            }
        }
    });
}

pub fn dinf(m: &mut Vec<u8>) {
    bx(m, b"dinf", |m| {
        bx(m, b"dref", |m| {
            u32b(m, 0);
            u32b(m, 1);
            bx(m, b"url ", |m| u32b(m, 1));
        });
    });
}

pub fn tkhd(m: &mut Vec<u8>, id: u32, group: u16, duration_ms: u32, volume: u16, width: u32, height: u32) {
    bx(m, b"tkhd", |m| {
        // In the movie. Only the picture and the mix are on: players must not play the parts too.
        u32b(m, if id <= 2 { 3 } else { 2 });
        u32b(m, 0);
        u32b(m, 0);
        u32b(m, id);
        u32b(m, 0);
        u32b(m, duration_ms);
        zeros(m, 8);
        u16b(m, 0);
        u16b(m, group);
        u16b(m, volume);
        u16b(m, 0);
        for x in MATRIX {
            u32b(m, x);
        }
        u32b(m, width << 16);
        u32b(m, height << 16);
    });
}

pub fn mdhd_hdlr(m: &mut Vec<u8>, timescale: u32, duration: u32, kind: &[u8; 4], name: &str) {
    bx(m, b"mdhd", |m| {
        u32b(m, 0);
        u32b(m, 0);
        u32b(m, 0);
        u32b(m, timescale);
        u32b(m, duration);
        u16b(m, 0x55c4); // language: undetermined
        u16b(m, 0);
    });
    bx(m, b"hdlr", |m| {
        u32b(m, 0);
        u32b(m, 0);
        m.extend_from_slice(kind);
        zeros(m, 12);
        m.extend_from_slice(name.as_bytes());
        m.push(0);
    });
}

/// Write standard ISO BMFF / QuickTime track title metadata inside `trak -> udta`:
/// - `name`: QuickTime / VLC / Premiere track name (`TAG:name`)
/// - `meta -> hdlr("mdir") + ilst -> ©nam -> data`: standard track title (`TAG:title`)
///   displayed by mpv, Haruna, Celluloid, VLC, FFmpeg/ffprobe, and MediaInfo.
pub fn udta_name(m: &mut Vec<u8>, name: &str) {
    if name.is_empty() {
        return;
    }
    let tb = name.as_bytes();
    bx(m, b"udta", |m| {
        bx(m, b"name", |m| {
            m.extend_from_slice(tb);
        });
        bx(m, b"meta", |m| {
            u32b(m, 0); // FullBox version + flags
            bx(m, b"hdlr", |m| {
                u32b(m, 0);
                u32b(m, 0);
                m.extend_from_slice(b"mdir");
                m.extend_from_slice(b"appl");
                zeros(m, 8);
                m.push(0);
            });
            bx(m, b"ilst", |m| {
                bx(m, b"\xa9nam", |m| {
                    bx(m, b"data", |m| {
                        u32b(m, 1); // UTF-8 string
                        u32b(m, 0); // default locale
                        m.extend_from_slice(tb);
                    });
                });
            });
        });
    });
}

/// The header of a sound track: AAC-LC, 48 kHz, stereo.
pub fn mp4a(m: &mut Vec<u8>, bitrate: u32) {
    bx(m, b"mp4a", |m| {
        zeros(m, 6);
        u16b(m, 1); // data reference index
        zeros(m, 8);
        u16b(m, 2); // channels
        u16b(m, 16);
        u32b(m, 0);
        u32b(m, A_RATE << 16);
        bx(m, b"esds", |m| {
            u32b(m, 0);
            m.extend_from_slice(&[0x03, 25, 0, 0, 0]); // ES descriptor
            m.extend_from_slice(&[0x04, 17, 0x40, 0x15, 0, 0, 0]); // AAC, audio stream
            u32b(m, bitrate);
            u32b(m, bitrate);
            m.extend_from_slice(&[0x05, 2, 0x11, 0x90]); // AAC-LC, 48 kHz, stereo
            m.extend_from_slice(&[0x06, 1, 0x02]);
        });
    });
}

fn colr_bt709(m: &mut Vec<u8>) {
    bx(m, b"colr", |m| {
        m.extend_from_slice(b"nclx");
        u16b(m, 1); // BT.709 primaries
        u16b(m, 1); // BT.709 transfer
        u16b(m, 1); // BT.709 matrix
        m.push(0);  // limited range (MPEG)
    });
}

fn unescape_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0u32;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// The header of the video track: H.264 (`avc1`).
pub fn avc1(m: &mut Vec<u8>, v: &VideoInfo) {
    bx(m, b"avc1", |m| {
        zeros(m, 6);
        u16b(m, 1); // data reference index
        zeros(m, 16);
        u16b(m, v.width as u16);
        u16b(m, v.height as u16);
        u32b(m, 0x0048_0000); // 72 dpi
        u32b(m, 0x0048_0000);
        u32b(m, 0);
        u16b(m, 1); // frames per sample
        zeros(m, 32); // compressor name
        u16b(m, 0x0018);
        u16b(m, 0xffff);
        bx(m, b"avcC", |m| {
            m.push(1);
            m.push(v.sps[1]);
            m.push(v.sps[2]);
            m.push(v.sps[3]);
            m.push(0xff); // 4-byte NAL lengths
            m.push(0xe1); // 1 SPS
            u16b(m, v.sps.len() as u16);
            m.extend_from_slice(v.sps);
            m.push(if v.pps2.is_some() { 2 } else { 1 });
            u16b(m, v.pps.len() as u16);
            m.extend_from_slice(v.pps);
            if let Some(p) = v.pps2 {
                u16b(m, p.len() as u16);
                m.extend_from_slice(p);
            }
        });
        colr_bt709(m);
    });
}

/// The header of the video track: HEVC (`hvc1` + `hvcC`).
pub fn hvc1(m: &mut Vec<u8>, v: &VideoInfo) {
    let vps = v.pps2.unwrap_or(&[]);
    let rbsp = unescape_rbsp(v.sps);
    // In HEVC SPS RBSP: [0..2] NAL hdr, [2] vps_id(4)|max_sub_layers(3)|nested(1), [3..15] profile_tier_level (12 bytes)
    let ptl: [u8; 12] = if rbsp.len() >= 15 {
        rbsp[3..15].try_into().unwrap()
    } else {
        [0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x99]
    };
    bx(m, b"hvc1", |m| {
        zeros(m, 6);
        u16b(m, 1);
        zeros(m, 16);
        u16b(m, v.width as u16);
        u16b(m, v.height as u16);
        u32b(m, 0x0048_0000);
        u32b(m, 0x0048_0000);
        u32b(m, 0);
        u16b(m, 1);
        zeros(m, 32);
        u16b(m, 0x0018);
        u16b(m, 0xffff);
        bx(m, b"hvcC", |m| {
            m.push(1); // configurationVersion
            m.extend_from_slice(&ptl);
            u16b(m, 0xf000); // min_spatial_segmentation_idc = 0
            m.push(0xfc);    // parallelismType = 0
            m.push(0xfd);    // chromaFormat = 1 (4:2:0)
            m.push(0xf8);    // bitDepthLumaMinus8 = 0 (8-bit)
            m.push(0xf8);    // bitDepthChromaMinus8 = 0 (8-bit)
            u16b(m, 0);      // avgFrameRate = 0
            m.push(0x0f);    // constantFrameRate=0, numTemporalLayers=1, temporalIdNested=1, lengthSizeMinusOne=3 (4-byte)
            m.push(3);       // numOfArrays: VPS, SPS, PPS
            for (nal_type, data) in [(32u8, vps), (33u8, v.sps), (34u8, v.pps)] {
                m.push(0x80 | nal_type);
                u16b(m, 1);
                u16b(m, data.len() as u16);
                m.extend_from_slice(data);
            }
        });
        colr_bt709(m);
    });
}

/// The header of the video track: AV1 (`av01` + `av1C`).
pub fn av01(m: &mut Vec<u8>, v: &VideoInfo) {
    bx(m, b"av01", |m| {
        zeros(m, 6);
        u16b(m, 1);
        zeros(m, 16);
        u16b(m, v.width as u16);
        u16b(m, v.height as u16);
        u32b(m, 0x0048_0000);
        u32b(m, 0x0048_0000);
        u32b(m, 0);
        u16b(m, 1);
        zeros(m, 32);
        u16b(m, 0x0018);
        u16b(m, 0xffff);
        bx(m, b"av1C", |m| {
            m.extend_from_slice(v.sps);
        });
        colr_bt709(m);
    });
}

/// Write the appropriate MP4 visual sample entry box (`avc1`, `hvc1`, or `av01`).
pub fn video_sample_entry(m: &mut Vec<u8>, v: &VideoInfo) {
    match v.codec {
        VideoCodec::H264 => avc1(m, v),
        VideoCodec::Hevc => hvc1(m, v),
        VideoCodec::Av1 => av01(m, v),
    }
}

pub fn ftyp_brands(codec: VideoCodec) -> &'static [u8; 16] {
    match codec {
        VideoCodec::H264 => b"isomiso2avc1mp41",
        VideoCodec::Hevc => b"isomiso2hvc1mp41",
        VideoCodec::Av1 => b"isomiso2av01mp41",
    }
}

fn build_moov(v: &VideoInfo, frames: &[Frame], audio: &[AudioInfo], data_start: u64, long: bool) -> Vec<u8> {
    let count = frames.len() as u32;
    // Frame numbers follow the real clock. A missing number means the frame before it stays longer.
    let span = (frames[frames.len() - 1].index - frames[0].index + 1) as u32;
    let duration_ms = (span as u64 * 1000 / v.fps as u64) as u32;
    let chunks = layout(frames, audio, v.fps, data_start);
    let mut m = Vec::with_capacity(4096 + (frames.len() + audio.iter().map(|a| a.frames.len()).sum::<usize>()) * 4);
    bx(&mut m, b"moov", |m| {
        bx(m, b"mvhd", |m| {
            u32b(m, 0);
            u32b(m, 0);
            u32b(m, 0);
            u32b(m, 1000);
            u32b(m, duration_ms);
            u32b(m, 0x10000); // rate 1.0
            u16b(m, 0x0100); // volume 1.0
            zeros(m, 10);
            for x in MATRIX {
                u32b(m, x);
            }
            zeros(m, 24);
            u32b(m, audio.len() as u32 + 2); // next track id
        });
        bx(m, b"trak", |m| {
            tkhd(m, 1, 0, duration_ms, 0, v.width, v.height);
            bx(m, b"mdia", |m| {
                mdhd_hdlr(m, v.fps * 1000, span * 1000, b"vide", "Quantize");
                bx(m, b"minf", |m| {
                    bx(m, b"vmhd", |m| {
                        u32b(m, 1);
                        zeros(m, 8);
                    });
                    dinf(m);
                    bx(m, b"stbl", |m| {
                        bx(m, b"stsd", |m| {
                            u32b(m, 0);
                            u32b(m, 1);
                            video_sample_entry(m, v);
                        });
                        // Frame lengths. With no missing frame this is one entry: constant frame rate.
                        bx(m, b"stts", |m| {
                            u32b(m, 0);
                            let mut runs: Vec<(u32, u32)> = Vec::new();
                            for i in 0..frames.len() {
                                let len = match frames.get(i + 1) {
                                    Some(next) => (next.index - frames[i].index) as u32,
                                    None => 1,
                                };
                                match runs.last_mut() {
                                    Some(r) if r.1 == len => r.0 += 1,
                                    _ => runs.push((1, len)),
                                }
                            }
                            u32b(m, runs.len() as u32);
                            for (n, len) in runs {
                                u32b(m, n);
                                u32b(m, len * 1000);
                            }
                        });
                        bx(m, b"stss", |m| {
                            u32b(m, 0);
                            let keys: Vec<u32> =
                                frames.iter().enumerate().filter(|(_, f)| f.key).map(|(i, _)| i as u32 + 1).collect();
                            u32b(m, keys.len() as u32);
                            for k in keys {
                                u32b(m, k);
                            }
                        });
                        sample_tables(m, &chunks, 0, &mut frames.iter().map(|f| f.data.len() as u32), count, long);
                    });
                });
            });
        });
        // The mix is the first one in `audio`, but the last one in the file. Players look at flags
        // or track order; this order ensures universal compatibility across Linux, Windows, browsers, and Discord.
        for (i, a) in audio.iter().enumerate().skip(1).chain(audio.iter().enumerate().take(1)) {
            let a_count = a.frames.len() as u32;
            let a_samples = a_count * A_FRAME;
            let playable_ms = (a_samples as u64 * 1000 / A_RATE as u64) as u32;
            let a_ms = playable_ms.min(duration_ms.saturating_sub(a.lead_ms));
            bx(m, b"trak", |m| {
                tkhd(m, i as u32 + 2, 1, a.lead_ms + a_ms, 0x0100, 0, 0);
                // The edit list tells the player the exact start point of the sound.
                bx(m, b"edts", |m| {
                    bx(m, b"elst", |m| {
                        u32b(m, 0);
                        u32b(m, if a.lead_ms > 0 { 2 } else { 1 });
                        if a.lead_ms > 0 {
                            u32b(m, a.lead_ms);
                            u32b(m, 0xffff_ffff); // empty edit: silence
                            u32b(m, 0x10000);
                        }
                        u32b(m, a_ms);
                        u32b(m, 0);
                        u32b(m, 0x10000);
                    });
                });
                bx(m, b"mdia", |m| {
                    mdhd_hdlr(m, A_RATE, a_samples, b"soun", &a.name);
                    bx(m, b"minf", |m| {
                        bx(m, b"smhd", |m| zeros(m, 8));
                        dinf(m);
                        bx(m, b"stbl", |m| {
                            bx(m, b"stsd", |m| {
                                u32b(m, 0);
                                u32b(m, 1);
                                mp4a(m, a.bitrate);
                            });
                            bx(m, b"stts", |m| {
                                u32b(m, 0);
                                u32b(m, 1);
                                u32b(m, a_count);
                                u32b(m, A_FRAME);
                            });
                            sample_tables(m, &chunks, i + 1, &mut a.frames.iter().map(|f| f.len() as u32), a_count, long);
                        });
                    });
                });
                udta_name(m, &a.name);
            });
        }
    });
    m
}

/// All that is in the file before the data, and the length of the data.
pub fn header(v: &VideoInfo, frames: &[Frame], audio: &[AudioInfo]) -> (Vec<u8>, u64) {
    let data_len: u64 =
        frames.iter().map(|f| f.data.len() as u64).sum::<u64>() + audio.iter().flat_map(|a| &a.frames).map(|f| f.len() as u64).sum::<u64>();
    // From 4 GB on, the places in the file need 64 bits.
    let long = data_len > 0xf000_0000;
    let mut head = Vec::new();
    bx(&mut head, b"ftyp", |m| {
        m.extend_from_slice(b"isom");
        u32b(m, 0x200);
        m.extend_from_slice(ftyp_brands(v.codec));
    });
    // The index size does not depend on the offsets. Build it one time to learn its size.
    let moov_len = build_moov(v, frames, audio, 0, long).len();
    let data_start = (head.len() + moov_len + if long { 16 } else { 8 }) as u64;
    head.extend_from_slice(&build_moov(v, frames, audio, data_start, long));
    u32b(&mut head, if long { 1 } else { data_len as u32 + 8 });
    head.extend_from_slice(b"mdat");
    if long {
        head.extend_from_slice(&(data_len + 16).to_be_bytes());
    }
    (head, data_len)
}

/// Write a clip. `frames` must start with a keyframe.
pub fn write(path: &Path, v: &VideoInfo, frames: &[Frame], audio: &[AudioInfo]) -> io::Result<(u64, std::path::PathBuf)> {
    if frames.is_empty() || !v.ready() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no video data"));
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let (head, data_len) = header(v, frames, audio);
    // Write to a temporary name first. A crash leaves no broken .mp4 file. Two saves can run at the same moment,
    // so each one has its own name.
    static NR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let tmp = path.with_file_name(format!("quantize-{}-{}.mp4.part", std::process::id(), NR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    if let Err(e) = write_data(&tmp, &head, v, frames, audio) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // The clip is complete now. An error with the name must not delete it.
    Ok((head.len() as u64 + data_len, settle_well(&tmp, path)?))
}

fn write_data(tmp: &Path, head: &[u8], v: &VideoInfo, frames: &[Frame], audio: &[AudioInfo]) -> io::Result<()> {
    let mut f = io::BufWriter::with_capacity(1 << 20, File::create(tmp)?);
    f.write_all(head)?;
    for c in layout(frames, audio, v.fps, head.len() as u64) {
        if c.track > 0 {
            for a in &audio[c.track - 1].frames[c.first..c.first + c.count] {
                f.write_all(a)?;
            }
        } else {
            for fr in &frames[c.first..c.first + c.count] {
                f.write_all(&fr.data.read()?)?;
            }
        }
    }
    f.flush()?;
    // After a power cut the name must not be there without the data.
    f.get_ref().sync_all()
}

/// The same as `settle`, but it does not give up at once.
pub fn settle_well(from: &Path, to: &Path) -> io::Result<std::path::PathBuf> {
    for _ in 0..20 {
        if let Ok(p) = settle(from, to) {
            return Ok(p);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // The filesystem rejected that name or folder. The file is complete, so it gets a plain name.
    let name = from.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    settle(from, &from.with_file_name(format!("{}.mp4", name.trim_end_matches(".mp4"))))
}

/// Atomic move without replacing an existing destination file.
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let a = CString::new(from.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul in path"))?;
    let b = CString::new(to.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul in path"))?;
    let rc = unsafe {
        libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_NOREPLACE)
    };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    // Some filesystems (e.g., FUSE/FAT/older NFS) return EINVAL/ENOSYS for RENAME_NOREPLACE.
    // Fallback to link + unlink, or checked rename when hard links aren't supported.
    if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)) {
        if unsafe { libc::link(a.as_ptr(), b.as_ptr()) } == 0 {
            let _ = unsafe { libc::unlink(a.as_ptr()) };
            return Ok(());
        }
        let link_err = io::Error::last_os_error();
        if matches!(link_err.raw_os_error(), Some(libc::EPERM | libc::EOPNOTSUPP | libc::EXDEV)) {
            if to.exists() {
                return Err(io::Error::from_raw_os_error(libc::EEXIST));
            }
            return std::fs::rename(from, to);
        }
        return Err(link_err);
    }
    Err(err)
}

/// Give a complete file its name. It never replaces a file: a clip and a recording can get the same name at the
/// same moment. Then the second one gets a number.
pub fn settle(from: &Path, to: &Path) -> io::Result<std::path::PathBuf> {
    let stem = to.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = to.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let mut at = to.to_path_buf();
    for i in 2.. {
        match rename_noreplace(from, &at) {
            Ok(()) => return Ok(at),
            Err(e) if (e.kind() == io::ErrorKind::AlreadyExists || at.exists()) && i < 1000 => {
                at = to.with_file_name(format!("{stem} {i}.{ext}"));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

#[cfg(test)]
mod start_code_tests {
    use super::*;

    /// The version before, that looked at each byte.
    fn old(src: &[u8], out: &mut Vec<u8>, sps: &mut Vec<u8>, pps: &mut Vec<u8>) -> bool {
        let mut key = false;
        let mut i = 0;
        let n = src.len();
        let mut start = None;
        while i + 3 <= n {
            if src[i] == 0 && src[i + 1] == 0 && src[i + 2] == 1 {
                start = Some(i + 3);
                i += 3;
                break;
            }
            i += 1;
        }
        while let Some(s) = start {
            let mut end = n;
            let mut next = None;
            while i + 3 <= n {
                if src[i] == 0 && src[i + 1] == 0 && src[i + 2] == 1 {
                    end = i;
                    next = Some(i + 3);
                    i += 3;
                    break;
                }
                i += 1;
            }
            while end > s && src[end - 1] == 0 {
                end -= 1;
            }
            let nal = &src[s..end];
            if !nal.is_empty() {
                match nal[0] & 0x1f {
                    7 => {
                        if sps.as_slice() != nal {
                            sps.clear();
                            sps.extend_from_slice(nal);
                        }
                    }
                    8 => {
                        if pps.as_slice() != nal {
                            pps.clear();
                            pps.extend_from_slice(nal);
                        }
                    }
                    9 => {}
                    t => {
                        if t == 5 {
                            key = true;
                        }
                        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                        out.extend_from_slice(nal);
                    }
                }
            }
            start = next;
        }
        key
    }

    fn noise(n: usize, small: bool, seed: &mut u32) -> Vec<u8> {
        (0..n).map(|_| {
            *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = (*seed >> 23) as u8;
            if small { v % 3 } else { v }
        }).collect()
    }

    #[test]
    fn same_as_each_byte() {
        let mut seed = 3;
        let mut found = 0;
        for i in 0..200_000 {
            let v = noise(i % 40, true, &mut seed);
            let (mut a, mut b) = ((vec![], vec![], vec![]), (vec![], vec![], vec![]));
            let k = (old(&v, &mut a.0, &mut a.1, &mut a.2), annexb_to_avcc(&v, &mut b.0, &mut b.1, &mut b.2));
            assert!(a == b && k.0 == k.1, "{v:?}");
            found += !a.0.is_empty() as u32;
        }
        assert!(found > 10_000);
    }

    #[test]
    fn settle_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("quantize-settle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("clip.mp4");
        let a = dir.join("a.part");
        let b = dir.join("b.part");
        std::fs::write(&a, b"first").unwrap();
        std::fs::write(&b, b"second").unwrap();
        let p1 = settle(&a, &dst).unwrap();
        let p2 = settle(&b, &dst).unwrap();
        assert_eq!(p1, dst);
        assert_eq!(p2, dir.join("clip 2.mp4"));
        assert_eq!(std::fs::read(&p1).unwrap(), b"first");
        assert_eq!(std::fs::read(&p2).unwrap(), b"second");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hevc_and_av1_muxing_headers() {
        // Minimal Annex B HEVC packet with VPS(32), SPS(33), PPS(34), IDR_W_RADL(19)
        let mut hevc_pkt = Vec::new();
        hevc_pkt.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0c, 0x01]); // VPS (32 << 1 = 0x40)
        hevc_pkt.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 0x99]); // SPS (33 << 1 = 0x42)
        hevc_pkt.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xc0, 0xf2]); // PPS (34 << 1 = 0x44)
        hevc_pkt.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xaa, 0xbb]); // IDR_W_RADL (19 << 1 = 0x26)
        let (mut out, mut vps, mut sps, mut pps) = (vec![], vec![], vec![], vec![]);
        let key = annexb_to_hvcc(&hevc_pkt, &mut out, &mut vps, &mut sps, &mut pps);
        assert!(key);
        assert!(!vps.is_empty() && sps.len() >= 15 && !pps.is_empty());
        assert_eq!(out, [0, 0, 0, 4, 0x26, 0x01, 0xaa, 0xbb]);
        let info = VideoInfo { codec: VideoCodec::Hevc, width: 1920, height: 1080, fps: 60, sps: &sps, pps: &pps, pps2: Some(&vps) };
        assert!(info.ready());
        let (hdr, _) = header(&info, &[Frame { data: out.into(), key: true, index: 0 }], &[]);
        assert!(hdr.windows(4).any(|w| w == b"hvc1"));
        assert!(hdr.windows(4).any(|w| w == b"hvcC"));

        // Minimal AV1 packet with Temporal Delimiter (type 2, stripped) + Sequence Header (type 1) + Key Frame (type 6)
        let mut av1_pkt = Vec::new();
        av1_pkt.extend_from_slice(&[0x12, 0x00]); // OBU_TEMPORAL_DELIMITER (type=2, has_size=1, size=0)
        // OBU_SEQUENCE_HEADER (type=1, has_size=1, size=4): profile=0, still=0, reduced=1, level=8 (01000) -> 0b000_0_1_010, 0b00...
        av1_pkt.extend_from_slice(&[0x0a, 0x04, 0x0a, 0x00, 0x00, 0x00]);
        av1_pkt.extend_from_slice(&[0x32, 0x02, 0x00, 0x11]); // OBU_FRAME (type=6, has_size=1, size=2, show_existing=0, KEY=0)
        let (mut av1_out, mut av1c) = (vec![], vec![]);
        let av1_key = av1_parse_packet(&av1_pkt, &mut av1_out, &mut av1c);
        assert!(av1_key);
        assert_eq!(av1c[0], 0x81);
        assert_eq!(av1c[1], 8); // profile 0, level 8
        assert!(!av1_out.starts_with(&[0x12, 0x00]), "TD OBU must be stripped");
        let av1_info = VideoInfo { codec: VideoCodec::Av1, width: 1920, height: 1080, fps: 60, sps: &av1c, pps: &[], pps2: None };
        assert!(av1_info.ready());
        let (av1_hdr, _) = header(&av1_info, &[Frame { data: av1_out.into(), key: true, index: 0 }], &[]);
        assert!(av1_hdr.windows(4).any(|w| w == b"av01"));
        assert!(av1_hdr.windows(4).any(|w| w == b"av1C"));
    }
}
