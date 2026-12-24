//! Minimal in-memory Matroska muxer: one video track, an optional audio track,
//! one cluster per GOP and a cue index so players can seek.

pub enum Kind {
    Video { width: u32, height: u32 },
    Audio { rate: u32, channels: u16, bits: u16 },
}

pub struct Track {
    pub codec_id: &'static str,
    pub private: Vec<u8>,
    pub kind: Kind,
}

pub struct Mkv {
    buf: Vec<u8>,
    seg_start: usize,
    cues_pos_at: usize,
    duration_at: usize,
    cluster: Option<(usize, u64)>, // (offset of the 8-byte size field, cluster timestamp)
    cues: Vec<(u64, u64)>,         // (time ms, cluster position relative to segment data)
    last_ms: u64,
}

const UNKNOWN_SIZE: [u8; 8] = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];

fn id(buf: &mut Vec<u8>, id: u32) {
    let b = id.to_be_bytes();
    let skip = b.iter().take_while(|&&x| x == 0).count();
    buf.extend_from_slice(&b[skip..]);
}

fn size(buf: &mut Vec<u8>, n: u64) {
    for len in 1..=8u32 {
        if n < (1u64 << (7 * len)) - 1 {
            let v = (1u64 << (7 * len)) | n;
            buf.extend_from_slice(&v.to_be_bytes()[(8 - len as usize)..]);
            return;
        }
    }
    unreachable!("element too large");
}

fn elem(buf: &mut Vec<u8>, i: u32, data: &[u8]) {
    id(buf, i);
    size(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

fn uint(buf: &mut Vec<u8>, i: u32, v: u64) {
    let b = v.to_be_bytes();
    let skip = b.iter().take_while(|&&x| x == 0).count().min(7);
    elem(buf, i, &b[skip..]);
}

fn master(buf: &mut Vec<u8>, i: u32, f: impl FnOnce(&mut Vec<u8>)) {
    let mut inner = Vec::new();
    f(&mut inner);
    elem(buf, i, &inner);
}

impl Mkv {
    pub fn new(tracks: &[Track], capacity: usize) -> Self {
        let mut buf = Vec::with_capacity(capacity);
        master(&mut buf, 0x1A45DFA3, |b| {
            uint(b, 0x4286, 1); // EBMLVersion
            uint(b, 0x42F7, 1); // EBMLReadVersion
            uint(b, 0x42F2, 4); // EBMLMaxIDLength
            uint(b, 0x42F3, 8); // EBMLMaxSizeLength
            elem(b, 0x4282, b"matroska");
            uint(b, 0x4287, 4); // DocTypeVersion
            uint(b, 0x4285, 2); // DocTypeReadVersion
        });
        id(&mut buf, 0x18538067); // Segment, size patched in finish()
        buf.extend_from_slice(&UNKNOWN_SIZE);
        let seg_start = buf.len();

        // SeekHead with one entry pointing at Cues (position patched in finish()).
        let mut seek = Vec::new();
        elem(&mut seek, 0x53AB, &[0x1C, 0x53, 0xBB, 0x6B]);
        elem(&mut seek, 0x53AC, &[0; 8]);
        let mut head = Vec::new();
        elem(&mut head, 0x4DBB, &seek);
        elem(&mut buf, 0x114D9B74, &head);
        let cues_pos_at = buf.len() - 8;

        let mut info = Vec::new();
        uint(&mut info, 0x2AD7B1, 1_000_000); // TimestampScale: 1 ms
        elem(&mut info, 0x4D80, b"camera-recorder");
        elem(&mut info, 0x5741, b"camera-recorder");
        elem(&mut info, 0x4489, &[0; 8]); // Duration (f64), patched in finish()
        elem(&mut buf, 0x1549A966, &info);
        let duration_at = buf.len() - 8;

        master(&mut buf, 0x1654AE6B, |b| {
            for (n, t) in tracks.iter().enumerate() {
                master(b, 0xAE, |b| {
                    uint(b, 0xD7, n as u64 + 1); // TrackNumber
                    uint(b, 0x73C5, n as u64 + 1); // TrackUID
                    uint(b, 0x9C, 0); // FlagLacing
                    elem(b, 0x86, t.codec_id.as_bytes());
                    if !t.private.is_empty() {
                        elem(b, 0x63A2, &t.private);
                    }
                    match t.kind {
                        Kind::Video { width, height } => {
                            uint(b, 0x83, 1);
                            master(b, 0xE0, |b| {
                                uint(b, 0xB0, width as u64);
                                uint(b, 0xBA, height as u64);
                            });
                        }
                        Kind::Audio { rate, channels, bits } => {
                            uint(b, 0x83, 2);
                            master(b, 0xE1, |b| {
                                elem(b, 0xB5, &(rate as f64).to_be_bytes());
                                uint(b, 0x9F, channels as u64);
                                if bits > 0 {
                                    uint(b, 0x6264, bits as u64);
                                }
                            });
                        }
                    }
                });
            }
        });

        Mkv { buf, seg_start, cues_pos_at, duration_at, cluster: None, cues: Vec::new(), last_ms: 0 }
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    fn close_cluster(&mut self) {
        if let Some((at, _)) = self.cluster.take() {
            let n = (self.buf.len() - at - 8) as u64;
            self.buf[at..at + 8].copy_from_slice(&((1u64 << 56) | n).to_be_bytes());
        }
    }

    /// `track` is 1-based, `ms` is relative to the start of the segment.
    /// `new_gop` starts a new cluster (pass it for video keyframes).
    pub fn write(&mut self, track: u8, ms: u64, keyframe: bool, new_gop: bool, data: &[u8]) {
        let need_new = match self.cluster {
            None => true,
            Some((_, ts)) => new_gop || ms.saturating_sub(ts) > 20_000,
        };
        if need_new {
            self.close_cluster();
            let pos = (self.buf.len() - self.seg_start) as u64;
            id(&mut self.buf, 0x1F43B675);
            let at = self.buf.len();
            self.buf.extend_from_slice(&UNKNOWN_SIZE);
            uint(&mut self.buf, 0xE7, ms);
            self.cluster = Some((at, ms));
            self.cues.push((ms, pos));
        }
        let ts = self.cluster.map(|c| c.1).unwrap_or(ms);
        let rel = (ms as i64 - ts as i64).clamp(i16::MIN as i64, i16::MAX as i64) as i16;
        id(&mut self.buf, 0xA3); // SimpleBlock
        size(&mut self.buf, data.len() as u64 + 4);
        self.buf.push(0x80 | track);
        self.buf.extend_from_slice(&rel.to_be_bytes());
        self.buf.push(if keyframe { 0x80 } else { 0 });
        self.buf.extend_from_slice(data);
        self.last_ms = self.last_ms.max(ms);
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.close_cluster();
        let cues_pos = (self.buf.len() - self.seg_start) as u64;
        let cues = std::mem::take(&mut self.cues);
        master(&mut self.buf, 0x1C53BB6B, |b| {
            for (t, pos) in cues {
                master(b, 0xBB, |b| {
                    uint(b, 0xB3, t);
                    master(b, 0xB7, |b| {
                        uint(b, 0xF7, 1);
                        uint(b, 0xF1, pos);
                    });
                });
            }
        });
        let at = self.cues_pos_at;
        self.buf[at..at + 8].copy_from_slice(&cues_pos.to_be_bytes());
        let at = self.duration_at;
        self.buf[at..at + 8].copy_from_slice(&(self.last_ms as f64).to_be_bytes());
        let n = (self.buf.len() - self.seg_start) as u64;
        let at = self.seg_start - 8;
        self.buf[at..at + 8].copy_from_slice(&((1u64 << 56) | n).to_be_bytes());
        self.buf
    }
}
