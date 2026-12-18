//! Lossless repacking of MP3 files (MPEG-1, 2 and 2.5 audio, layer III).
//!
//! An MP3 frame holds, for each granule and channel, scale factors and 576 quantized
//! frequency values written with fixed Huffman tables. Those codes see each value
//! alone (or in pairs and fours), not what the neighbouring frequencies, the granule
//! before or the other channel say about it. Here each frame is decoded to those
//! numbers, the decoder is checked to give back the very same bits when it writes them
//! again, and the numbers are coded with a context model and an arithmetic coder
//! instead ([`crate::rc`]). Unpacking writes the Huffman codes and the frames again,
//! bit for bit.
//!
//! The bit reservoir lets a frame's data start in the frames before it, so the data
//! of a run of frames is one stream: each granule takes the bits its side information
//! says, where its frame's `main_data_begin` puts it, and whatever lies between
//! granules (or in frames that cannot be read) is kept as it is. A frame's data always
//! starts on a byte, so the stream can be cut there into lanes, coded side by side,
//! each with a model of its own.
//!
//! A block of the archive holds whole files. Anything that is not a run of frames
//! (tags, cover pictures, other files) is kept in a side stream, packed with LZMA.

mod tables;

use crate::jpeg::{Lane, PackLane, UnpackLane};
use crate::rc::Bit;
use anyhow::{Result, ensure};

// ---------------------------------------------------------------- frame headers

/// Kilobits a second, by bitrate index: MPEG-1, then MPEG-2 and 2.5.
const BITRATE: [[u32; 15]; 2] = [
    [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
];
/// Samples a second, by version (MPEG-1, 2, 2.5) and index.
const RATE: [[u32; 3]; 3] = [[44100, 48000, 32000], [22050, 24000, 16000], [11025, 12000, 8000]];

/// A frame header (its four bytes, big-endian).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Head(u32);

impl Head {
    /// 0 for MPEG-1, 1 for MPEG-2, 2 for MPEG-2.5
    fn version(self) -> usize {
        match (self.0 >> 19) & 3 {
            3 => 0,
            2 => 1,
            _ => 2,
        }
    }
    fn lsf(self) -> bool {
        self.version() != 0
    }
    fn rate_index(self) -> usize {
        ((self.0 >> 10) & 3) as usize
    }
    /// which of the nine sample rates (for the scale factor band tables)
    fn rate(self) -> usize {
        3 * self.version() + self.rate_index()
    }
    fn bitrate(self) -> usize {
        ((self.0 >> 12) & 15) as usize
    }
    fn padding(self) -> u32 {
        (self.0 >> 9) & 1
    }
    /// a CRC follows the header
    fn crc(self) -> bool {
        (self.0 >> 16) & 1 == 0
    }
    fn mode(self) -> u32 {
        (self.0 >> 6) & 3
    }
    fn mode_ext(self) -> u32 {
        (self.0 >> 4) & 3
    }
    fn channels(self) -> usize {
        if self.mode() == 3 { 1 } else { 2 }
    }
    fn granules(self) -> usize {
        if self.lsf() { 1 } else { 2 }
    }
    fn side_len(self) -> usize {
        match (self.lsf(), self.channels()) {
            (false, 1) => 17,
            (false, _) => 32,
            (true, 1) => 9,
            (true, _) => 17,
        }
    }
    fn len(self) -> usize {
        let br = BITRATE[self.lsf() as usize][self.bitrate()] * 1000;
        let sr = RATE[self.version()][self.rate_index()];
        let per = if self.lsf() { 72 } else { 144 };
        (per * br / sr + self.padding()) as usize
    }
    /// bytes of main data the frame carries
    fn payload(self) -> usize {
        self.len() - 4 - 2 * self.crc() as usize - self.side_len()
    }
}

/// The header of a layer III frame at the start of `d`, if it reads as one (free
/// bitrate, which says no length, is not taken).
fn head_at(d: &[u8]) -> Option<Head> {
    let v = u32::from_be_bytes(d.get(..4)?.try_into().ok()?);
    let h = Head(v);
    let ok = v >> 21 == 0x7FF && (v >> 19) & 3 != 1 && (v >> 17) & 3 == 1 && (1..15).contains(&h.bitrate()) && h.rate_index() != 3 && v & 3 != 2;
    (ok && h.len() > 4 + 2 * h.crc() as usize + h.side_len()).then_some(h)
}

/// CRC-16 of MPEG audio (polynomial 0x8005, from all ones) over the header's last two
/// bytes and the side information.
fn crc16(head: Head, side: &[u8]) -> u16 {
    let mut c: u16 = 0xFFFF;
    let b = head.0.to_be_bytes();
    for &byte in b[2..].iter().chain(side) {
        for i in (0..8).rev() {
            let bit = ((byte >> i) & 1) as u16;
            let top = c >> 15;
            c <<= 1;
            if top ^ bit != 0 {
                c ^= 0x8005;
            }
        }
    }
    c
}

// ---------------------------------------------------------------- bits

struct BitReader<'a> {
    d: &'a [u8],
    /// bit position
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(d: &'a [u8], pos: usize) -> Self {
        BitReader { d, pos }
    }
    /// The next 24 bits (zeros past the end), without taking them.
    #[inline]
    fn peek24(&self) -> u32 {
        let i = self.pos >> 3;
        let get = |k: usize| self.d.get(i + k).copied().unwrap_or(0) as u32;
        let w = get(0) << 24 | get(1) << 16 | get(2) << 8 | get(3);
        (w << (self.pos & 7)) >> 8
    }
    #[inline]
    fn bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        debug_assert!(n <= 24);
        let v = self.peek24() >> (24 - n);
        self.pos += n as usize;
        v
    }
}

struct BitWriter {
    out: Vec<u8>,
    /// bytes taken from the front of `out`
    done: usize,
    acc: u64,
    n: u32,
}

impl BitWriter {
    fn new() -> Self {
        BitWriter { out: Vec::new(), done: 0, acc: 0, n: 0 }
    }
    /// bits written
    fn len(&self) -> usize {
        (self.done + self.out.len()) * 8 + self.n as usize
    }
    /// Move the whole bytes still held to `out` (all of them, if the bits written come
    /// to whole bytes).
    fn settle(&mut self) {
        while self.n >= 8 {
            self.n -= 8;
            self.out.push((self.acc >> self.n) as u8);
        }
    }
    /// Write the low `n` bits of `v` (at most 32).
    #[inline(always)]
    fn put(&mut self, v: u32, n: u32) {
        self.acc = (self.acc << n) | (v as u64 & ((1u64 << n) - 1));
        self.n += n;
        if self.n >= 32 {
            self.n -= 32;
            self.out.extend_from_slice(&((self.acc >> self.n) as u32).to_be_bytes());
        }
    }
    /// The bytes, the last one filled with zeros.
    fn finish(mut self) -> Vec<u8> {
        while self.n >= 8 {
            self.n -= 8;
            self.out.push((self.acc >> self.n) as u8);
        }
        if self.n > 0 {
            self.out.push((self.acc << (8 - self.n)) as u8);
        }
        self.out
    }
}

// ---------------------------------------------------------------- Huffman codes

/// How a big-values table writes a pair: its codes, values per axis, escape bits.
struct Table {
    codes: &'static [(u16, u8)],
    dim: u32,
    linbits: u32,
}

const fn t(codes: &'static [(u16, u8)], dim: u32, linbits: u32) -> Table {
    Table { codes, dim, linbits }
}

use tables::*;

/// The 32 big-values tables by number (0, 4 and 14 have no codes: 0 says all zero).
static TABLES: [Table; 32] = [
    t(&[], 1, 0),
    t(&T1, 2, 0),
    t(&T2, 3, 0),
    t(&T3, 3, 0),
    t(&[], 1, 0),
    t(&T5, 4, 0),
    t(&T6, 4, 0),
    t(&T7, 6, 0),
    t(&T8, 6, 0),
    t(&T9, 6, 0),
    t(&T10, 8, 0),
    t(&T11, 8, 0),
    t(&T12, 8, 0),
    t(&T13, 16, 0),
    t(&[], 1, 0),
    t(&T15, 16, 0),
    t(&T16, 16, 1),
    t(&T16, 16, 2),
    t(&T16, 16, 3),
    t(&T16, 16, 4),
    t(&T16, 16, 6),
    t(&T16, 16, 8),
    t(&T16, 16, 10),
    t(&T16, 16, 13),
    t(&T24, 16, 4),
    t(&T24, 16, 5),
    t(&T24, 16, 6),
    t(&T24, 16, 7),
    t(&T24, 16, 8),
    t(&T24, 16, 9),
    t(&T24, 16, 11),
    t(&T24, 16, 13),
];

/// Bits looked up at once when reading a code.
const LUT_BITS: u32 = 10;

/// A table for reading codes: by the next LUT_BITS bits, the value and length of a
/// short code, or where the longer codes that start so are listed.
struct Reader {
    lut: Vec<u32>,
    long: Vec<(u32, u8, u16)>,
}

impl Reader {
    fn new(codes: &[(u16, u8)]) -> Reader {
        let mut lut = vec![u32::MAX; 1 << LUT_BITS];
        let mut long: Vec<(u32, u8, u16)> = Vec::new();
        for (sym, &(code, len)) in codes.iter().enumerate() {
            let len = len as u32;
            if len <= LUT_BITS {
                let first = (code as usize) << (LUT_BITS - len);
                for e in &mut lut[first..first + (1 << (LUT_BITS - len))] {
                    *e = (len << 16) | sym as u32;
                }
            } else {
                long.push((code as u32, len as u8, sym as u16));
            }
        }
        long.sort_by_key(|&(code, len, _)| code >> (len as u32 - LUT_BITS));
        let mut k = 0;
        while k < long.len() {
            let prefix = long[k].0 >> (long[k].1 as u32 - LUT_BITS);
            let n = long[k..].iter().take_while(|&&(c, l, _)| c >> (l as u32 - LUT_BITS) == prefix).count();
            lut[prefix as usize] = 0x8000_0000 | (n as u32) << 16 | k as u32;
            k += n;
        }
        Reader { lut, long }
    }
    #[inline]
    fn read(&self, r: &mut BitReader) -> u32 {
        let w = r.peek24();
        let e = self.lut[(w >> (24 - LUT_BITS)) as usize];
        if e & 0x8000_0000 == 0 {
            r.pos += (e >> 16) as usize;
            return e & 0xFFFF;
        }
        let (k, n) = ((e & 0xFFFF) as usize, ((e >> 16) & 0x7FFF) as usize);
        for &(code, len, sym) in &self.long[k..k + n] {
            if w >> (24 - len as u32) == code {
                r.pos += len as usize;
                return sym as u32;
            }
        }
        // (the tables are complete: every run of bits starts with a code)
        unreachable!()
    }
}

/// Readers for the distinct tables: big values by table number, then count1 A and B.
fn readers() -> &'static [Reader; 34] {
    static R: std::sync::OnceLock<[Reader; 34]> = std::sync::OnceLock::new();
    R.get_or_init(|| {
        std::array::from_fn(|k| match k {
            32 => Reader::new(&TA),
            33 => Reader::new(&TB),
            _ if TABLES[k].codes.is_empty() => Reader::new(&[(0, 1), (1, 1)]),
            _ => Reader::new(TABLES[k].codes),
        })
    })
}

// ---------------------------------------------------------------- scale factor bands

/// Where each long-block scale factor band starts, by sample rate (and 576).
const LONG: [[u16; 23]; 9] = [
    [0, 4, 8, 12, 16, 20, 24, 30, 36, 44, 52, 62, 74, 90, 110, 134, 162, 196, 238, 288, 342, 418, 576],
    [0, 4, 8, 12, 16, 20, 24, 30, 36, 42, 50, 60, 72, 88, 106, 128, 156, 190, 230, 276, 330, 384, 576],
    [0, 4, 8, 12, 16, 20, 24, 30, 36, 44, 54, 66, 82, 102, 126, 156, 194, 240, 296, 364, 448, 550, 576],
    [0, 6, 12, 18, 24, 30, 36, 44, 54, 66, 80, 96, 116, 140, 168, 200, 238, 284, 336, 396, 464, 522, 576],
    [0, 6, 12, 18, 24, 30, 36, 44, 54, 66, 80, 96, 114, 136, 162, 194, 232, 278, 332, 394, 464, 540, 576],
    [0, 6, 12, 18, 24, 30, 36, 44, 54, 66, 80, 96, 116, 140, 168, 200, 238, 284, 336, 396, 464, 522, 576],
    [0, 6, 12, 18, 24, 30, 36, 44, 54, 66, 80, 96, 116, 140, 168, 200, 238, 284, 336, 396, 464, 522, 576],
    [0, 6, 12, 18, 24, 30, 36, 44, 54, 66, 80, 96, 116, 140, 168, 200, 238, 284, 336, 396, 464, 522, 576],
    [0, 12, 24, 36, 48, 60, 72, 88, 108, 132, 160, 192, 232, 280, 336, 400, 476, 566, 568, 570, 572, 574, 576],
];
/// Where the fourth short-block band starts (in one window), by sample rate: three
/// windows of the first three bands make region 0 of a short block.
const SHORT3: [u16; 9] = [12, 12, 12, 12, 12, 12, 12, 12, 24];

/// Lengths of MPEG-1 scale factors by `scalefac_compress`.
const SLEN: [[u8; 16]; 2] = [[0, 0, 0, 0, 3, 1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4], [0, 1, 2, 3, 0, 1, 2, 3, 1, 2, 3, 1, 2, 3, 2, 3]];

/// MPEG-2 scale factors: how many there are of each of four lengths, by the kind of
/// `scalefac_compress` and of block (long, short, mixed).
const NR_SFB: [[[u8; 4]; 3]; 6] = [
    [[6, 5, 5, 5], [9, 9, 9, 9], [6, 9, 9, 9]],
    [[6, 5, 7, 3], [9, 9, 12, 6], [6, 9, 12, 6]],
    [[11, 10, 0, 0], [18, 18, 0, 0], [15, 18, 0, 0]],
    [[7, 7, 7, 0], [12, 12, 12, 0], [6, 15, 12, 0]],
    [[6, 6, 6, 3], [12, 9, 9, 6], [6, 12, 9, 6]],
    [[8, 8, 5, 0], [15, 12, 9, 0], [6, 18, 9, 0]],
];

/// Most scale factors a granule's channel has.
const MAX_SF: usize = 39;

// ---------------------------------------------------------------- side information

#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Gr {
    part23: u32,
    big_values: u32,
    gain: u32,
    sfc: u32,
    switched: bool,
    block_type: u32,
    mixed: bool,
    tables: [u32; 3],
    subgain: [u32; 3],
    region0: u32,
    region1: u32,
    preflag: bool,
    sf_scale: bool,
    count1_b: bool,
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Side {
    begin: u32,
    private: u32,
    scfsi: [u32; 2],
    gr: [[Gr; 2]; 2],
}

fn read_side(h: Head, d: &[u8]) -> Side {
    let mut r = BitReader::new(d, 0);
    let (lsf, nch) = (h.lsf(), h.channels());
    let mut s = Side { begin: r.bits(if lsf { 8 } else { 9 }), ..Side::default() };
    s.private = r.bits(match (lsf, nch) {
        (false, 1) => 5,
        (false, _) => 3,
        (true, 1) => 1,
        (true, _) => 2,
    });
    if !lsf {
        for ch in 0..nch {
            s.scfsi[ch] = r.bits(4);
        }
    }
    for gr in 0..h.granules() {
        for ch in 0..nch {
            let g = &mut s.gr[gr][ch];
            g.part23 = r.bits(12);
            g.big_values = r.bits(9);
            g.gain = r.bits(8);
            g.sfc = r.bits(if lsf { 9 } else { 4 });
            g.switched = r.bits(1) == 1;
            if g.switched {
                g.block_type = r.bits(2);
                g.mixed = r.bits(1) == 1;
                g.tables[0] = r.bits(5);
                g.tables[1] = r.bits(5);
                for w in &mut g.subgain {
                    *w = r.bits(3);
                }
            } else {
                for t in &mut g.tables {
                    *t = r.bits(5);
                }
                g.region0 = r.bits(4);
                g.region1 = r.bits(3);
            }
            if !lsf {
                g.preflag = r.bits(1) == 1;
            }
            g.sf_scale = r.bits(1) == 1;
            g.count1_b = r.bits(1) == 1;
        }
    }
    s
}

fn write_side(h: Head, s: &Side) -> Vec<u8> {
    let mut w = BitWriter::new();
    let (lsf, nch) = (h.lsf(), h.channels());
    w.put(s.begin, if lsf { 8 } else { 9 });
    w.put(
        s.private,
        match (lsf, nch) {
            (false, 1) => 5,
            (false, _) => 3,
            (true, 1) => 1,
            (true, _) => 2,
        },
    );
    if !lsf {
        for ch in 0..nch {
            w.put(s.scfsi[ch], 4);
        }
    }
    for gr in 0..h.granules() {
        for ch in 0..nch {
            let g = &s.gr[gr][ch];
            w.put(g.part23, 12);
            w.put(g.big_values, 9);
            w.put(g.gain, 8);
            w.put(g.sfc, if lsf { 9 } else { 4 });
            w.put(g.switched as u32, 1);
            if g.switched {
                w.put(g.block_type, 2);
                w.put(g.mixed as u32, 1);
                w.put(g.tables[0], 5);
                w.put(g.tables[1], 5);
                for &x in &g.subgain {
                    w.put(x, 3);
                }
            } else {
                for &t in &g.tables {
                    w.put(t, 5);
                }
                w.put(g.region0, 4);
                w.put(g.region1, 3);
            }
            if !lsf {
                w.put(g.preflag as u32, 1);
            }
            w.put(g.sf_scale as u32, 1);
            w.put(g.count1_b as u32, 1);
        }
    }
    let out = w.finish();
    debug_assert_eq!(out.len(), h.side_len());
    out
}

// ---------------------------------------------------------------- granule data

/// What a granule's channel holds: scale factors (in the order written, `slot` where
/// each sits among the channel's at most 39), the frequency values, how many count1
/// quadruples are written, and bits after them up to `part2_3_length`.
#[derive(Clone)]
struct Data {
    sf: [u8; MAX_SF],
    x: [i16; 576],
    count1: u32,
    /// bits after the count1 values, and what they hold (first bit at the top)
    stuff_bits: u32,
    stuffing: Vec<u8>,
}

impl Default for Data {
    fn default() -> Self {
        Data { sf: [0; MAX_SF], x: [0; 576], count1: 0, stuff_bits: 0, stuffing: Vec::new() }
    }
}

/// The scale factors a granule's channel writes: (length in bits, slot) of each, in
/// order. MPEG-1 granule 1 leaves out the groups `scfsi` says it shares with granule 0.
fn sf_layout(h: Head, g: &Gr, gr: usize, ch: usize, scfsi: u32, out: &mut Vec<(u8, u8)>) {
    out.clear();
    let short = g.switched && g.block_type == 2;
    if !h.lsf() {
        let (s1, s2) = (SLEN[0][g.sfc as usize], SLEN[1][g.sfc as usize]);
        if short {
            let first = if g.mixed { 17 } else { 18 };
            for k in 0..first + 18 {
                out.push((if k < first { s1 } else { s2 }, k as u8));
            }
        } else {
            const GROUPS: [(usize, usize); 4] = [(0, 6), (6, 11), (11, 16), (16, 21)];
            for (i, &(a, b)) in GROUPS.iter().enumerate() {
                if gr == 1 && scfsi & (8 >> i) != 0 {
                    continue;
                }
                for k in a..b {
                    out.push((if i < 2 { s1 } else { s2 }, k as u8));
                }
            }
        }
        return;
    }
    let intensity = ch == 1 && h.mode() == 1 && h.mode_ext() & 1 != 0;
    let sfc = g.sfc;
    let (slen, kind) = if !intensity {
        if sfc < 400 {
            ([(sfc >> 4) / 5, (sfc >> 4) % 5, (sfc & 15) >> 2, sfc & 3], 0)
        } else if sfc < 500 {
            let s = sfc - 400;
            ([(s >> 2) / 5, (s >> 2) % 5, s & 3, 0], 1)
        } else {
            let s = sfc - 500;
            ([s / 3, s % 3, 0, 0], 2)
        }
    } else {
        let s = sfc >> 1;
        if s < 180 {
            ([s / 36, (s % 36) / 6, (s % 36) % 6, 0], 3)
        } else if s < 244 {
            let s = s - 180;
            ([(s & 63) >> 4, (s & 15) >> 2, s & 3, 0], 4)
        } else {
            let s = s - 244;
            ([s / 3, s % 3, 0, 0], 5)
        }
    };
    let block = if short { if g.mixed { 2 } else { 1 } } else { 0 };
    let mut k = 0u8;
    for (i, &n) in NR_SFB[kind][block].iter().enumerate() {
        for _ in 0..n {
            if (k as usize) < MAX_SF {
                out.push((slen[i] as u8, k));
            }
            k += 1;
        }
    }
}

/// Where regions 1 and 2 of a granule's big values start.
fn regions(h: Head, g: &Gr) -> (usize, usize) {
    let long = &LONG[h.rate()];
    if g.switched {
        let r1 = if g.block_type == 2 && !g.mixed { 3 * SHORT3[h.rate()] as usize } else { long[8] as usize };
        (r1, 576)
    } else {
        let a = (g.region0 as usize + 1).min(22);
        let b = (g.region0 as usize + g.region1 as usize + 2).min(22);
        (long[a] as usize, long[b] as usize)
    }
}

/// Read a granule's channel from `r`, which ends at bit `end`. `prev` holds the
/// channel's scale factors of granule 0 (MPEG-1 granule 1 shares groups of them).
fn read_data(h: Head, g: &Gr, gr: usize, ch: usize, scfsi: u32, r: &mut BitReader, end: usize, layout: &mut Vec<(u8, u8)>, out: &mut Data) -> Result<()> {
    sf_layout(h, g, gr, ch, scfsi, layout);
    for &(w, k) in layout.iter() {
        out.sf[k as usize] = r.bits(w as u32) as u8;
    }
    ensure!(r.pos <= end, "scale factors past the granule");
    out.x = [0; 576];
    let bv = 2 * g.big_values as usize;
    ensure!(bv <= 576, "too many big values");
    let (r1, r2) = regions(h, g);
    let rd = readers();
    let mut i = 0;
    while i < bv {
        let t = g.tables[if i < r1 { 0 } else if i < r2 { 1 } else { 2 }] as usize;
        let tab = &TABLES[t];
        ensure!(t != 4 && t != 14, "unused Huffman table");
        let (mut x, mut y) = if t == 0 {
            (0, 0)
        } else {
            let s = rd[t].read(r);
            (s / tab.dim, s % tab.dim)
        };
        if tab.linbits > 0 && x == 15 {
            x += r.bits(tab.linbits);
        }
        let sx = x != 0 && r.bits(1) == 1;
        if tab.linbits > 0 && y == 15 {
            y += r.bits(tab.linbits);
        }
        let sy = y != 0 && r.bits(1) == 1;
        out.x[i] = if sx { -(x as i16) } else { x as i16 };
        out.x[i + 1] = if sy { -(y as i16) } else { y as i16 };
        i += 2;
        ensure!(r.pos <= end, "big values past the granule");
    }
    let quad = &rd[if g.count1_b { 33 } else { 32 }];
    let mut n = 0;
    while i + 4 <= 576 && r.pos < end {
        let back = r.pos;
        let q = quad.read(r);
        let mut v = [0i16; 4];
        for (k, v) in v.iter_mut().enumerate() {
            if q & (8 >> k) != 0 {
                *v = if r.bits(1) == 1 { -1 } else { 1 };
            }
        }
        if r.pos > end {
            // (a quadruple cut short by the granule's end is no part of it)
            r.pos = back;
            break;
        }
        out.x[i..i + 4].copy_from_slice(&v);
        i += 4;
        n += 1;
    }
    out.count1 = n;
    out.stuff_bits = (end - r.pos) as u32;
    out.stuffing.clear();
    while r.pos < end {
        let k = (end - r.pos).min(8) as u32;
        out.stuffing.push((r.bits(k) << (8 - k)) as u8);
    }
    Ok(())
}

/// Write a granule's channel as [`read_data`] read it; the bits it takes.
fn write_data(h: Head, g: &Gr, gr: usize, ch: usize, scfsi: u32, w: &mut BitWriter, layout: &mut Vec<(u8, u8)>, d: &Data) -> usize {
    let start = w.len();
    sf_layout(h, g, gr, ch, scfsi, layout);
    for &(n, k) in layout.iter() {
        w.put(d.sf[k as usize] as u32, n as u32);
    }
    let bv = 2 * g.big_values as usize;
    let (r1, r2) = regions(h, g);
    let (r1, r2) = (r1.min(bv), r2.min(bv));
    for (lo, hi, t) in [(0, r1, g.tables[0]), (r1, r2, g.tables[1]), (r2, bv, g.tables[2])] {
        if t == 0 {
            continue;
        }
        let tab = &TABLES[t as usize];
        let lin = tab.linbits;
        for i in (lo..hi).step_by(2) {
            let (x, y) = (d.x[i], d.x[i + 1]);
            let (ax, ay) = (x.unsigned_abs() as u32, y.unsigned_abs() as u32);
            if lin == 0 {
                // the code and the signs at once
                let (code, len) = tab.codes[(ax * tab.dim + ay) as usize];
                let (nx, ny) = ((ax != 0) as u32, (ay != 0) as u32);
                let signs = ((x < 0) as u32) << ny & (nx << ny).wrapping_neg() | (y < 0) as u32 & ny;
                w.put((code as u32) << (nx + ny) | signs, len as u32 + nx + ny);
            } else {
                let (cx, cy) = (ax.min(15), ay.min(15));
                let (code, len) = tab.codes[(cx * 16 + cy) as usize];
                w.put(code as u32, len as u32);
                if ax >= 15 {
                    w.put(ax - 15, lin);
                }
                if ax != 0 {
                    w.put((x < 0) as u32, 1);
                }
                if ay >= 15 {
                    w.put(ay - 15, lin);
                }
                if ay != 0 {
                    w.put((y < 0) as u32, 1);
                }
            }
        }
    }
    let mut i = bv;
    let quad: &[(u16, u8)] = if g.count1_b { &TB } else { &TA };
    for _ in 0..d.count1 {
        let (mut q, mut signs, mut n) = (0usize, 0u32, 0u32);
        for &x in &d.x[i..i + 4] {
            q = q << 1 | (x != 0) as usize;
            if x != 0 {
                signs = signs << 1 | (x < 0) as u32;
                n += 1;
            }
        }
        let (code, len) = quad[q];
        w.put((code as u32) << n | signs, len as u32 + n);
        i += 4;
    }
    let mut left = d.stuff_bits as usize;
    for &b in &d.stuffing {
        let k = left.min(8) as u32;
        w.put((b >> (8 - k)) as u32, k);
        left -= k as usize;
    }
    w.len() - start
}

/// Whether the values `d` holds can be written as `g` says: each within its region's
/// table, none past the count1 region.
fn fits(h: Head, g: &Gr, d: &Data) -> bool {
    let bv = 2 * g.big_values as usize;
    let (r1, r2) = regions(h, g);
    for (i, &x) in d.x.iter().enumerate() {
        let a = x.unsigned_abs() as u32;
        let ok = if i < bv {
            let tab = &TABLES[g.tables[if i < r1 { 0 } else if i < r2 { 1 } else { 2 }] as usize];
            if tab.linbits > 0 { a < 15 + (1 << tab.linbits) } else { a < tab.dim }
        } else if i < bv + 4 * d.count1 as usize {
            a <= 1
        } else {
            a == 0
        };
        if !ok {
            return false;
        }
    }
    bv + 4 * d.count1 as usize <= 576
}

// ---------------------------------------------------------------- the model

/// Bits of the adaptive Elias-gamma code [`gamma`] uses: the length in unary, then the
/// top bit after the leading one, by length.
const GAMMA: usize = 50;

/// Buckets of a small number, for contexts.
#[inline(always)]
fn q(v: u32) -> usize {
    const Q: [u8; 32] = [0, 1, 2, 3, 4, 4, 5, 5, 6, 6, 6, 6, 7, 7, 7, 7, 7, 7, 7, 7, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8];
    Q[v.min(31) as usize] as usize
}

/// Bands of frequency, for contexts.
const BAND: [u8; 576] = {
    let mut t = [3u8; 576];
    let mut i = 0;
    while i < 192 {
        t[i] = if i < 16 { 0 } else if i < 64 { 1 } else { 2 };
        i += 1;
    }
    t
};
const QN: usize = 9;

/// The kind of values a table codes (by the most it can hold), for contexts: the last
/// two kinds are the count1 tables.
fn class(t: usize) -> usize {
    match t {
        1 => 0,
        2 | 3 => 1,
        5 | 6 => 2,
        7..=9 => 3,
        10..=12 => 4,
        13 | 15 => 5,
        16..=23 => 6,
        _ => 7,
    }
}
const CLASSES: usize = 10;

/// The largest value table `t` can write.
fn most(t: usize) -> u32 {
    let tab = &TABLES[t];
    if tab.linbits > 0 { 15 + (1 << tab.linbits) - 1 } else { tab.dim - 1 }
}

const ZERO: usize = CLASSES * QN * QN * 3 * 4;
const MAG: usize = CLASSES * QN * QN * 15;

/// Low bits of a value's size that are coded by themselves, by how big its neighbours
/// are (twice the one before and the one before that, twice the same value of the
/// granule before and its neighbours).
const K: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = if i < 24 { 0 } else if i < 60 { 1 } else if i < 200 { 2 } else { 3 };
        i += 1;
    }
    t
};

struct Model {
    // the values
    zero: Vec<Bit>,
    mag: Vec<Bit>,
    esc: [[Bit; GAMMA]; CLASSES],
    low: Vec<Bit>,
    sf: Vec<Bit>,
    sf_top: [Bit; 2],
    count1: [[Bit; GAMMA]; 2],
    stuff: [Bit; GAMMA],
    stuffed: [Bit; 4],
    // what is between them
    gap: [Bit; 256],
    // headers and side information
    rest: Bit,
    bitrate: [[Bit; 16]; 16],
    pad: [Bit; 256],
    modeled: Bit,
    crc: Bit,
    begin_same: Bit,
    begin: [Bit; 512],
    scfsi: [[Bit; 16]; 16],
    gain: [[Bit; GAMMA]; 2],
    big: [[Bit; GAMMA]; 2],
    sfc: [[Bit; 16]; 16],
    sfc_same: Bit,
    sfc_lsf: [Bit; 512],
    switched: [Bit; 2],
    block_type: [[Bit; 4]; 4],
    mixed: [Bit; 2],
    table: Vec<Bit>,
    subgain: [[[Bit; 8]; 8]; 3],
    region0: [[Bit; 16]; 16],
    region1: [[Bit; 8]; 8],
    preflag: [Bit; 2],
    sf_scale: [Bit; 2],
    count1_b: [Bit; 2],
    // what came before
    last_head: Option<Head>,
    pads: usize,
    last_gr: [Gr; 2],
    last: [Data; 2],
    /// sizes of the values of each channel's last granule, one zero on each side
    last_ab: [[u8; 578]; 2],
    /// and of the first channel's, while the second is coded
    first_ab: [u8; 576],
    layout: Vec<(u8, u8)>,
}

impl Model {
    fn new() -> Box<Model> {
        const N: Bit = Bit::NEW;
        Box::new(Model {
            zero: vec![N; ZERO],
            mag: vec![N; MAG],
            esc: [[N; GAMMA]; CLASSES],
            low: vec![N; CLASSES * 4 * 16 * 8],
            sf: vec![N; 4 * 16 * 16 * 16],
            sf_top: [N; 2],
            count1: [[N; GAMMA]; 2],
            stuff: [N; GAMMA],
            stuffed: [N; 4],
            gap: [N; 256],
            rest: N,
            bitrate: [[N; 16]; 16],
            pad: [N; 256],
            modeled: N,
            crc: N,
            begin_same: N,
            begin: [N; 512],
            scfsi: [[N; 16]; 16],
            gain: [[N; GAMMA]; 2],
            big: [[N; GAMMA]; 2],
            sfc: [[N; 16]; 16],
            sfc_same: N,
            sfc_lsf: [N; 512],
            switched: [N; 2],
            block_type: [[N; 4]; 4],
            mixed: [N; 2],
            table: vec![N; 3 * 32 * 32],
            subgain: [[[N; 8]; 8]; 3],
            region0: [[N; 16]; 16],
            region1: [[N; 8]; 8],
            preflag: [N; 2],
            sf_scale: [N; 2],
            count1_b: [N; 2],
            last_head: None,
            pads: 0,
            last_gr: [Gr::default(); 2],
            last: [Data::default(), Data::default()],
            last_ab: [[0; 578]; 2],
            first_ab: [0; 576],
            layout: Vec::with_capacity(MAX_SF),
        })
    }
}

fn corrupt() -> anyhow::Error {
    anyhow::anyhow!("MP3 block corrupt")
}

/// Code the `n` low bits of `v`, top first, each in the context of the bits before it
/// (`b` holds `1 << n` of them); the decoder returns them.
#[inline]
fn tree<L: Lane>(c: &mut L, b: &mut [Bit], v: u32, n: u32) -> u32 {
    let mut node = 1usize;
    for i in (0..n).rev() {
        let bit = c.code(&mut b[node], (v >> i) & 1);
        node = node * 2 + bit as usize;
    }
    node as u32 - (1 << n)
}

#[inline]
fn flag<L: Lane>(c: &mut L, b: &mut Bit, v: bool) -> bool {
    c.code(b, v as u32) == 1
}

/// Code a whole number below 2^24: how many bits it takes after its leading one (of
/// `v + 1`), in unary, the bit after the leading one, and the rest as they are.
fn gamma<L: Lane>(c: &mut L, b: &mut [Bit; GAMMA], v: u32) -> Result<u32> {
    let w = v.wrapping_add(1);
    let k = if L::PACKS { 31 - w.leading_zeros() } else { 0 };
    let mut n = 0u32;
    while c.code(&mut b[n as usize], (n < k) as u32) == 1 {
        n += 1;
        ensure!(n < 24, "MP3 block corrupt");
    }
    if n == 0 {
        return Ok(0);
    }
    let top = c.code(&mut b[25 + n as usize], (w >> (n - 1)) & 1);
    let x = (1 << n) | top << (n - 1) | if n > 1 { c.raw(w, n - 1) } else { 0 };
    Ok(x - 1)
}

#[inline]
fn zigzag(d: i32) -> u32 {
    ((d << 1) ^ (d >> 31)) as u32
}

#[inline]
fn unzigzag(z: u32) -> i32 {
    (z >> 1) as i32 ^ -((z & 1) as i32)
}

/// Code `v` as how far it is from `last`; the decoder's value is held to `0..=most`.
fn near<L: Lane>(c: &mut L, b: &mut [Bit; GAMMA], v: u32, last: u32, most: u32) -> Result<u32> {
    let z = gamma(c, b, zigzag(v as i32 - last as i32))?;
    let v = last as i64 + unzigzag(z) as i64;
    ensure!((0..=most as i64).contains(&v), "MP3 block corrupt");
    Ok(v as u32)
}

/// Code a granule's channel of the side information but its `part2_3_length` (which
/// the data it holds says).
fn code_gr<L: Lane>(c: &mut L, m: &mut Model, lsf: bool, g: &mut Gr, ch: usize) -> Result<()> {
    let last = m.last_gr[ch];
    g.big_values = near(c, &mut m.big[ch], g.big_values, last.big_values, 288)?;
    g.gain = near(c, &mut m.gain[ch], g.gain, last.gain, 255)?;
    g.sfc = if !lsf {
        tree(c, &mut m.sfc[(last.sfc & 15) as usize], g.sfc, 4)
    } else if flag(c, &mut m.sfc_same, g.sfc == last.sfc) {
        last.sfc
    } else {
        tree(c, &mut m.sfc_lsf, g.sfc, 9)
    };
    g.switched = flag(c, &mut m.switched[last.switched as usize], g.switched);
    let tables = if g.switched { 2 } else { 3 };
    if g.switched {
        g.block_type = tree(c, &mut m.block_type[last.block_type as usize], g.block_type, 2);
        g.mixed = flag(c, &mut m.mixed[last.mixed as usize], g.mixed);
    }
    for r in 0..tables {
        let at = (r * 32 + last.tables[r] as usize) * 32;
        g.tables[r] = tree(c, &mut m.table[at..at + 32], g.tables[r], 5);
    }
    if g.switched {
        for w in 0..3 {
            g.subgain[w] = tree(c, &mut m.subgain[w][last.subgain[w] as usize], g.subgain[w], 3);
        }
    } else {
        g.region0 = tree(c, &mut m.region0[last.region0 as usize], g.region0, 4);
        g.region1 = tree(c, &mut m.region1[last.region1 as usize], g.region1, 3);
    }
    if !lsf {
        g.preflag = flag(c, &mut m.preflag[last.preflag as usize], g.preflag);
    }
    g.sf_scale = flag(c, &mut m.sf_scale[last.sf_scale as usize], g.sf_scale);
    g.count1_b = flag(c, &mut m.count1_b[last.count1_b as usize], g.count1_b);
    m.last_gr[ch] = *g;
    Ok(())
}

/// Code a granule's channel: its scale factors, how many count1 values it has, the
/// values and the bits after them. `other` is the first channel's values of the same
/// granule, for the second.
#[allow(clippy::too_many_arguments)]
fn code_data<L: Lane>(c: &mut L, m: &mut Model, h: Head, g: &Gr, gr: usize, ch: usize, scfsi: u32, d: &mut Data) -> Result<()> {
    // ---- scale factors, by the same slot of the granule before and the one before
    c.mark(1);
    let mut layout = std::mem::take(&mut m.layout);
    sf_layout(h, g, gr, ch, scfsi, &mut layout);
    let mut prior = 0usize;
    for &(w, k) in &layout {
        let k = k as usize;
        if w == 0 {
            d.sf[k] = 0;
            prior = 0;
            continue;
        }
        // (5 bits only for intensity stereo's second channel in MPEG-2: the top one
        // by itself, the rest as 4)
        let (w, top) = if w == 5 {
            let top = c.code(&mut m.sf_top[(m.last[ch].sf[k] >> 4).min(1) as usize], (d.sf[k] >> 4) as u32 & 1);
            (4, top << 4)
        } else {
            (w, 0)
        };
        ensure!(w <= 4, "MP3 block corrupt");
        let at = (((w as usize - 1) * 16 + m.last[ch].sf[k].min(15) as usize) * 16 + prior.min(15)) * 16;
        let v = tree(c, &mut m.sf[at..at + 16], d.sf[k] as u32, w as u32) | top;
        d.sf[k] = v as u8;
        prior = v as usize;
    }
    m.layout = layout;

    // ---- the values
    let bv = 2 * g.big_values as usize;
    c.mark(7);
    d.count1 = near(c, &mut m.count1[ch], d.count1, m.last[ch].count1, 144)?;
    let end = bv + 4 * d.count1 as usize;
    ensure!(end <= 576, "MP3 block corrupt");
    let (r1, r2) = regions(h, g);
    if !L::PACKS {
        d.x = [0; 576];
    }
    // (sizes of the values so far, two zeros first; of the granule before, one zero on
    // each side; of the first channel)
    let mut ab = [0u8; 578];
    let pb = &m.last_ab[ch];
    let ob = if ch == 1 { &m.first_ab } else { &[0u8; 576] };
    let quad = if g.count1_b { 9 } else { 8 };
    let (r1, r2) = (r1.min(bv), r2.min(bv));
    for (lo, hi, t) in [(0, r1, g.tables[0] as usize), (r1, r2, g.tables[1] as usize), (r2, bv, g.tables[2] as usize), (bv, end, 32 + g.count1_b as usize)] {
        if lo >= hi || t == 0 {
            continue;
        }
        ensure!(t != 4 && t != 14, "MP3 block corrupt");
        let (cls, max) = if t < 32 { (class(t), most(t)) } else { (quad, 1) };
        c.mark(if t < 32 { 2 } else { 5 });
        for i in lo..hi {
            let (n1, n2) = (ab[i + 1] as u32, ab[i] as u32);
            let p = 2 * pb[i + 1] as u32 + pb[i] as u32 + pb[i + 2] as u32;
            let o = ob[i].min(2) as usize;
            let base = (cls * QN + q(2 * n1 + n2)) * QN + q(p);
            let a = d.x[i].unsigned_abs() as u32;
            let z = (base * 3 + o) * 4 + BAND[i] as usize;
            let mut v = c.code(&mut m.zero[z], (a != 0) as u32);
            if v == 0 {
                continue;
            }
            if max > 1 {
                c.mark(3);
                // a - 1 in an adaptive Golomb code: the part above the k low bits in
                // unary, then those (k by how big the neighbours are)
                let k = K[(2 * n1 + n2 + p).min(K.len() as u32 - 1) as usize] as u32;
                let r = a.wrapping_sub(1);
                let top = (max - 1) >> k;
                let cap = top.min(15);
                let mut u = 0;
                while u < cap && c.code(&mut m.mag[base * 15 + u as usize], (r >> k > u) as u32) == 1 {
                    u += 1;
                }
                v = if u == 15 && top > 15 {
                    (15 << k) + gamma(c, &mut m.esc[cls], r.wrapping_sub(15 << k))?
                } else {
                    let at = ((cls * 4 + k as usize) * 16 + u as usize) * 8;
                    (u << k) | tree(c, &mut m.low[at..at + 8], r, k)
                } + 1;
                ensure!(v <= max, "MP3 block corrupt");
                c.mark(if t < 32 { 2 } else { 5 });
            }
            c.mark(4);
            let neg = c.raw((d.x[i] < 0) as u32, 1);
            c.mark(if t < 32 { 2 } else { 5 });
            if !L::PACKS {
                d.x[i] = if neg == 1 { -(v as i16) } else { v as i16 };
            }
            ab[i + 2] = v.min(255) as u8;
        }
    }
    m.last_ab[ch][1..577].copy_from_slice(&ab[2..]);
    if ch == 0 {
        m.first_ab.copy_from_slice(&ab[2..]);
    }

    // ---- what is left of part2_3_length
    c.mark(7);
    // (silent granules are often filled with ones: zero quadruples of table A, past
    // the 576 values)
    d.stuff_bits = near(c, &mut m.stuff, d.stuff_bits, m.last[ch].stuff_bits, (1 << 12) - 1)?;
    if !L::PACKS {
        d.stuffing = vec![0; d.stuff_bits.div_ceil(8) as usize];
    }
    let mut left = d.stuff_bits;
    let mut prior = 1usize;
    for b in d.stuffing.iter_mut() {
        let k = left.min(8);
        let mut v = 0u8;
        for j in 0..k {
            let bit = c.code(&mut m.stuffed[prior], (*b >> (7 - j)) as u32 & 1);
            v |= (bit as u8) << (7 - j);
            prior = (prior << 1 | bit as usize) & 3;
        }
        *b = v;
        left -= k;
    }
    c.mark(0);
    m.last[ch].sf = d.sf;
    m.last[ch].count1 = d.count1;
    m.last[ch].stuff_bits = d.stuff_bits;
    Ok(())
}

/// Code bits of the main data that no granule holds (the reservoir's slack, extra data
/// after granules, frames that are not modeled), from bit `from` of `bits` to `to`;
/// the decoder writes them to `out`.
fn code_gap<L: Lane>(c: &mut L, m: &mut Model, bits: &[u8], from: usize, to: usize, out: &mut BitWriter) {
    let mut node = 1usize;
    for p in from..to {
        if p % 8 == 0 {
            node = 1;
        }
        let bit = if L::PACKS { (bits[p >> 3] >> (7 - (p & 7))) as u32 & 1 } else { 0 };
        let bit = c.code(&mut m.gap[node & 255], bit);
        node = node * 2 + bit as usize;
        if !L::PACKS {
            out.put(bit, 1);
        }
    }
}

/// Code a frame header (the decoder's is checked to be one).
fn code_head<L: Lane>(c: &mut L, m: &mut Model, head: Head) -> Result<Head> {
    const REST: u32 = !0xF200;
    let v = match m.last_head {
        Some(last) if flag(c, &mut m.rest, (head.0 ^ last.0) & REST == 0) => last.0 & REST,
        _ => (c.raw(head.0 >> 16, 16) << 16 | c.raw(head.0, 16)) & REST,
    };
    let last = m.last_head.map_or(0, |h| h.bitrate());
    let br = tree(c, &mut m.bitrate[last], head.bitrate() as u32, 4);
    let pad = c.code(&mut m.pad[m.pads & 255], head.padding());
    m.pads = m.pads << 1 | pad as usize;
    let head = head_at(&(v | br << 12 | pad << 9).to_be_bytes()).ok_or_else(corrupt)?;
    m.last_head = Some(head);
    Ok(head)
}

// ---------------------------------------------------------------- frames

/// Code a frame's side information (all of it raw for a frame that is not modeled):
/// what `main_data_begin` is said by where the data before it ended (`floor`, a bit of
/// the main data; `off`, where the frame's own starts).
fn code_side<L: Lane>(c: &mut L, m: &mut Model, h: Head, s: &mut Side, floor: usize, off: usize) -> Result<()> {
    let lsf = h.lsf();
    let max = if lsf { 255 } else { 511 };
    let guess = off.checked_sub(floor.div_ceil(8)).filter(|&g| g <= max);
    s.begin = match guess {
        Some(g) if flag(c, &mut m.begin_same, s.begin as usize == g) => g as u32,
        _ => tree(c, &mut m.begin, s.begin, if lsf { 8 } else { 9 }),
    };
    let private = match (lsf, h.channels()) {
        (false, 1) => 5,
        (false, _) => 3,
        (true, 1) => 1,
        (true, _) => 2,
    };
    s.private = c.raw(s.private, private);
    if !lsf {
        // (the second channel's in the context of the first's)
        for ch in 0..h.channels() {
            let ctx = if ch == 1 { s.scfsi[0] as usize } else { 0 };
            s.scfsi[ch] = tree(c, &mut m.scfsi[ctx], s.scfsi[ch], 4);
        }
    }
    for gr in 0..h.granules() {
        for ch in 0..h.channels() {
            code_gr(c, m, lsf, &mut s.gr[gr][ch], ch)?;
        }
    }
    Ok(())
}

type Frame = [[Data; 2]; 2];

fn new_frame() -> Box<Frame> {
    Box::new([[Data::default(), Data::default()], [Data::default(), Data::default()]])
}

/// Code the data of a frame's granules; the decoder writes them to `out` and sets each
/// granule's `part2_3_length` by what it wrote.
fn code_granules<L: Lane>(c: &mut L, m: &mut Model, h: Head, s: &mut Side, f: &mut Frame, mut out: Option<&mut BitWriter>, layout: &mut Vec<(u8, u8)>) -> Result<()> {
    for gr in 0..h.granules() {
        let (first, second) = f[gr].split_at_mut(1);
        for ch in 0..h.channels() {
            let d = if ch == 0 { &mut first[0] } else { &mut second[0] };
            if gr == 1 && !L::PACKS {
                d.sf = m.last[ch].sf;
            }
            let g = &mut s.gr[gr][ch];
            code_data(c, m, h, g, gr, ch, s.scfsi[ch], d)?;
            if let Some(out) = out.as_deref_mut() {
                let bits = write_data(h, g, gr, ch, s.scfsi[ch], out, layout, d);
                ensure!(bits < 1 << 12, "MP3 block corrupt");
                g.part23 = bits as u32;
            }
        }
    }
    Ok(())
}

/// Whether a frame can be modeled: its side information reads as it is written, its
/// granules lie between `floor` and `top` (bits of the main data `bits`), they read,
/// and they are written again as they are. Then how many bits they take; the granules
/// are read into `f`.
#[allow(clippy::too_many_arguments)]
fn modeled(h: Head, s: &Side, side: &[u8], bits: &[u8], off: usize, floor: usize, top: usize, f: &mut Frame, layout: &mut Vec<(u8, u8)>) -> Option<usize> {
    if write_side(h, s) != side {
        return None;
    }
    let start = off.checked_sub(s.begin as usize)? * 8;
    let total: usize = (0..h.granules()).flat_map(|gr| (0..h.channels()).map(move |ch| s.gr[gr][ch].part23 as usize)).sum();
    if start < floor || start + total > top {
        return None;
    }
    let mut r = BitReader::new(bits, start);
    for gr in 0..h.granules() {
        for ch in 0..h.channels() {
            if gr == 1 {
                f[1][ch].sf = f[0][ch].sf;
            }
            let g = &s.gr[gr][ch];
            let end = r.pos + g.part23 as usize;
            read_data(h, g, gr, ch, s.scfsi[ch], &mut r, end, layout, &mut f[gr][ch]).ok()?;
            debug_assert!(fits(h, g, &f[gr][ch]));
        }
    }
    let mut w = BitWriter::new();
    for gr in 0..h.granules() {
        for ch in 0..h.channels() {
            write_data(h, &s.gr[gr][ch], gr, ch, s.scfsi[ch], &mut w, layout, &f[gr][ch]);
        }
    }
    if w.len() != total {
        return None;
    }
    let again = w.finish();
    let (full, rem) = (total / 8, total % 8);
    let was = &bits[start / 8..];
    if again[..full] != was[..full] || rem > 0 && (again[full] ^ was[full]) >> (8 - rem) != 0 {
        return None;
    }
    Some(total)
}

/// A run of frames in a block: where each starts (and where the last ends), their
/// main data one after the other, and where each frame's starts in it (and its end).
struct Run {
    frames: Vec<usize>,
    bits: Vec<u8>,
    offs: Vec<usize>,
}

/// Part of a run that a lane codes: frames `a..b`, the main data from byte `s` to
/// byte `end`, of which frame `a`'s own starts at `off` (and frame `b`'s at `off_end`);
/// the frames are bytes `at..to` of the run.
#[derive(Clone, Debug)]
struct Piece {
    run: usize,
    a: usize,
    b: usize,
    s: usize,
    end: usize,
    off: usize,
    off_end: usize,
    at: usize,
    to: usize,
}

fn pack_piece(c: &mut PackLane, m: &mut Model, data: &[u8], run: &Run, p: &Piece) -> Result<()> {
    pack_piece_generic(c, m, data, run, p, &mut 0)
}

fn pack_piece_generic<L: Lane>(c: &mut L, m: &mut Model, data: &[u8], run: &Run, p: &Piece, count: &mut usize) -> Result<()> {
    let bits = &run.bits;
    let (mut floor, top) = (p.s * 8, p.end * 8);
    let mut f = new_frame();
    let mut layout = Vec::with_capacity(MAX_SF);
    for i in p.a..p.b {
        let d = &data[run.frames[i]..run.frames[i + 1]];
        let h = head_at(d).ok_or_else(corrupt)?;
        let hl = 4 + 2 * h.crc() as usize;
        let side = &d[hl..hl + h.side_len()];
        let mut s = read_side(h, side);
        let off = run.offs[i];
        code_head(c, m, h)?;
        let total = modeled(h, &s, side, bits, off, floor, top, &mut f, &mut layout);
        if flag(c, &mut m.modeled, total.is_some()) {
            *count += 1;
            code_side(c, m, h, &mut s, floor, off)?;
            let start = (off - s.begin as usize) * 8;
            c.mark(6);
            code_gap(c, m, bits, floor, start, &mut BitWriter::new());
            code_granules(c, m, h, &mut s, &mut f, None, &mut layout)?;
            c.mark(0);
            floor = start + total.unwrap();
        } else {
            for &b in side {
                c.raw(b as u32, 8);
            }
        }
        if h.crc() {
            let crc = u16::from_be_bytes([d[4], d[5]]);
            if !flag(c, &mut m.crc, crc == crc16(h, side)) {
                c.raw(crc as u32, 16);
            }
        }
    }
    c.mark(6);
    code_gap(c, m, bits, floor, top, &mut BitWriter::new());
    c.mark(0);
    Ok(())
}

/// Where a piece's main data goes as it is decoded: before the piece's first frame's
/// own, kept for the piece before; then into the frames, as their headers say where.
struct Placer<'a> {
    place: &'a mut [u8],
    /// the main data's byte that the writer's first byte is
    from: usize,
    /// where the piece's first frame's main data starts
    off: usize,
    /// (in `place`, bytes) of the frames' main data not written yet, in order
    open: std::collections::VecDeque<(usize, usize)>,
    prefix: Vec<u8>,
}

impl Placer<'_> {
    fn flush(&mut self, w: &mut BitWriter) {
        let bytes = &w.out;
        let mut k = 0;
        if self.from < self.off {
            k = (self.off - self.from).min(bytes.len());
            self.prefix.extend_from_slice(&bytes[..k]);
        }
        while k < bytes.len() {
            let Some((at, n)) = self.open.front_mut() else { break };
            let take = (*n).min(bytes.len() - k);
            self.place[*at..*at + take].copy_from_slice(&bytes[k..k + take]);
            k += take;
            if take == *n {
                self.open.pop_front();
            } else {
                (*at, *n) = (*at + take, *n - take);
            }
        }
        w.out.drain(..k);
        w.done += k;
        self.from += k;
    }
}

/// Decode a piece into `place` (its frames' bytes, at `at` in the block): their heads
/// and side information, and their main data from byte `s` to `end`. The main data
/// before the piece's first frame's own (for the piece before), and where the bytes of
/// its frames' main data past `end` go (from the piece after).
fn unpack_piece(c: &mut UnpackLane, m: &mut Model, p: &Piece, place: &mut [u8], at: usize) -> Result<(Vec<u8>, Vec<(usize, usize)>)> {
    let (mut floor, top) = (p.s * 8, p.end * 8);
    let mut off = p.off;
    let mut f = new_frame();
    let mut layout = Vec::with_capacity(MAX_SF);
    let mut out = BitWriter::new();
    let mut put = Placer { place, from: p.s, off: p.off, open: Default::default(), prefix: Vec::new() };
    let mut w = 0usize;
    for _ in p.a..p.b {
        let h = code_head(c, m, Head(0))?;
        let mut s = Side::default();
        let side = if flag(c, &mut m.modeled, false) {
            code_side(c, m, h, &mut s, floor, off)?;
            let start = off.checked_sub(s.begin as usize).ok_or_else(corrupt)? * 8;
            ensure!(start >= floor && start <= top, "MP3 block corrupt");
            code_gap(c, m, &[], floor, start, &mut out);
            code_granules(c, m, h, &mut s, &mut f, Some(&mut out), &mut layout)?;
            floor = p.s * 8 + out.len();
            ensure!(floor <= top && !c.overran(), "MP3 block corrupt");
            write_side(h, &s)
        } else {
            (0..h.side_len()).map(|_| c.raw(0, 8) as u8).collect()
        };
        let (hl, n) = (h.len() - h.payload(), h.payload());
        ensure!(put.place.len() - w >= hl + n, "MP3 block corrupt");
        let head = &mut put.place[w..w + hl];
        head[..4].copy_from_slice(&h.0.to_be_bytes());
        if h.crc() {
            let crc = if flag(c, &mut m.crc, false) { crc16(h, &side) } else { c.raw(0, 16) as u16 };
            head[4..6].copy_from_slice(&crc.to_be_bytes());
        }
        head[hl - side.len()..].copy_from_slice(&side);
        put.open.push_back((w + hl, n));
        w += hl + n;
        off += n;
        ensure!(off <= p.off_end && !c.overran(), "MP3 block corrupt");
        put.flush(&mut out);
    }
    ensure!(off == p.off_end && w == put.place.len(), "MP3 block corrupt");
    code_gap(c, m, &[], floor, top, &mut out);
    out.settle();
    ensure!(out.len() == (p.end - p.s) * 8, "MP3 block corrupt");
    put.flush(&mut out);
    ensure!(out.out.is_empty() && put.prefix.len() == p.off - p.s, "MP3 block corrupt");
    Ok((put.prefix, put.open.into_iter().map(|(w, n)| (at + w, n)).collect()))
}

// ---------------------------------------------------------------- blocks

/// Fewest frames one after the other that are taken as a run.
const MIN_RUN: usize = 4;

/// Bytes of frames a lane gets before a new one may start. Lanes are coded and decoded
/// at the same time, each with a model of its own.
const LANE_BYTES: usize = 1 << 19;

/// What frames of one stream share: version, layer, CRC or not, sample rate, mono or not.
fn kind(h: Head) -> u32 {
    (h.0 & 0xFFFF_0C00) | h.channels() as u32
}

/// The runs of frames in `d`: where each frame starts, and where the last one ends.
fn find_runs(d: &[u8]) -> Vec<Vec<usize>> {
    let mut runs = Vec::new();
    let mut pos = 0;
    while pos + 4 <= d.len() {
        let Some(j) = d[pos..d.len() - 3].iter().position(|&b| b == 0xFF) else { break };
        let at = pos + j;
        pos = at + 1;
        let Some(h) = head_at(&d[at..]) else { continue };
        let k = kind(h);
        let mut frames = vec![at];
        let mut end = at + h.len();
        if end > d.len() {
            continue;
        }
        while let Some(n) = head_at(&d[end..]).filter(|n| kind(*n) == k && end + n.len() <= d.len()) {
            frames.push(end);
            end += n.len();
        }
        if frames.len() >= MIN_RUN {
            frames.push(end);
            runs.push(frames);
            pos = end;
        }
    }
    runs
}

fn gather(d: &[u8], frames: Vec<usize>) -> Run {
    let mut bits = Vec::with_capacity(frames[frames.len() - 1] - frames[0]);
    let mut offs = Vec::with_capacity(frames.len());
    for w in frames.windows(2) {
        let f = &d[w[0]..w[1]];
        let h = head_at(f).unwrap();
        offs.push(bits.len());
        bits.extend_from_slice(&f[f.len() - h.payload()..]);
    }
    offs.push(bits.len());
    Run { frames, bits, offs }
}

/// Where a lane may start in a run: at a frame whose data starts after all data of the
/// frames before it ends (the byte where it starts, by frame).
fn cut_points(d: &[u8], r: &Run) -> Vec<Option<usize>> {
    let len = r.bits.len() * 8;
    let mut reach = 0usize;
    let mut out = Vec::with_capacity(r.frames.len());
    for i in 0..r.frames.len() - 1 {
        let f = &d[r.frames[i]..];
        let h = head_at(f).unwrap();
        let hl = 4 + 2 * h.crc() as usize;
        let s = read_side(h, &f[hl..hl + h.side_len()]);
        let total: usize = (0..h.granules()).flat_map(|gr| (0..h.channels()).map(move |ch| s.gr[gr][ch].part23 as usize)).sum();
        let start = r.offs[i].checked_sub(s.begin as usize).map(|b| b * 8);
        out.push(start.filter(|&st| st >= reach && st <= len).map(|st| st / 8));
        if let Some(st) = start {
            reach = reach.max((st + total).min(len));
        }
    }
    out
}

/// Where lanes start: in each run, (frame, byte of the main data) — frame 0 for a lane
/// that starts with the run.
fn plan(runs: &[Run], points: &[Vec<Option<usize>>]) -> Vec<Vec<(usize, usize)>> {
    let mut lane = 0usize;
    let mut all = Vec::with_capacity(runs.len());
    for (ri, (r, pts)) in runs.iter().zip(points).enumerate() {
        let mut cuts = Vec::new();
        let last = r.frames[r.frames.len() - 1];
        // (a piece's main data reaches at least to where its first frame's own starts)
        let mut floor = 0;
        for (i, p) in pts.iter().enumerate() {
            let at = r.frames[i];
            let ok = if i == 0 { ri > 0 } else { p.is_some_and(|s| s >= floor) && last - at >= LANE_BYTES / 4 };
            if ok && lane >= LANE_BYTES {
                cuts.push((i, p.unwrap_or(0)));
                floor = r.offs[i];
                lane = 0;
            }
            lane += r.frames[i + 1] - at;
        }
        all.push(cuts);
    }
    all
}

/// A run as the side stream tells it: frames, bytes of main data, bytes in all, where
/// lanes start (frame, where its data starts, byte of the main data, byte of the run).
struct Shape {
    frames: usize,
    len: usize,
    bytes: usize,
    cuts: Vec<(usize, usize, usize, usize)>,
}

/// The lanes of a block, each a list of pieces.
fn lanes(runs: &[Shape]) -> Result<Vec<Vec<Piece>>> {
    let mut lanes: Vec<Vec<Piece>> = Vec::new();
    for (ri, r) in runs.iter().enumerate() {
        if lanes.is_empty() {
            lanes.push(Vec::new());
        }
        let (mut a, mut s, mut off, mut at) = (0usize, 0usize, 0usize, 0usize);
        for (k, &(f, foff, fs, fat)) in r.cuts.iter().enumerate() {
            let first = k == 0 && f == 0 && ri > 0;
            ensure!(first || f > a && f < r.frames && foff > off && fs >= off && fs <= foff && foff <= r.len && fat > at && fat < r.bytes, "MP3 block corrupt");
            if first {
                ensure!(foff == 0 && fs == 0 && fat == 0, "MP3 block corrupt");
            } else {
                lanes.last_mut().unwrap().push(Piece { run: ri, a, b: f, s, end: fs, off, off_end: foff, at, to: fat });
            }
            lanes.push(Vec::new());
            (a, s, off, at) = (f, fs, foff, fat);
        }
        ensure!(a < r.frames, "MP3 block corrupt");
        lanes.last_mut().unwrap().push(Piece { run: ri, a, b: r.frames, s, end: r.len, off, off_end: r.len, at, to: r.bytes });
    }
    Ok(lanes)
}

fn put_uv(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_uv(d: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let b = *d.get(*pos).ok_or_else(corrupt)?;
        *pos += 1;
        v |= ((b & 0x7F) as u64) << shift;
        if b < 0x80 {
            return Ok(v);
        }
    }
    Err(corrupt())
}

fn side_params() -> crate::sdk::Params {
    crate::sdk::Params { lc: 3, lp: 0, pb: 2, fb: 64, threads: 1, level: 5, dict_max: 1 << 22, block_threads: 1, hash_bytes: 4, lean_hash: false, chain: false }
}

/// Where a file's MP3 frames may start: after its ID3v2 tag, if it has one.
pub fn tag_end(head: &[u8]) -> usize {
    if !id3_tag(head) {
        return 0;
    }
    let size = head[6..10].iter().fold(0usize, |a, &b| a << 7 | b as usize);
    10 + size + if head[5] & 0x10 != 0 { 10 } else { 0 }
}

/// Whether `head` starts with an ID3v2 tag's header (version 2 to 4, its size in
/// 7-bit bytes).
pub fn id3_tag(head: &[u8]) -> bool {
    head.len() >= 10 && &head[..3] == b"ID3" && (2..=4).contains(&head[3]) && head[4] != 0xFF && head[6..10].iter().all(|&b| b < 0x80)
}

/// Whether `head` starts as an MP3 file does: with an ID3v2 tag or a layer III frame.
pub fn starts_like(head: &[u8]) -> bool {
    id3_tag(head) || head_at(head).is_some()
}

/// Whether a file whose first bytes are `head` (all of it if `whole`) holds runs of MP3
/// frames after its tag: `None` when `head` stops too soon to tell (see [`tag_end`]).
pub fn repackable(head: &[u8], whole: bool) -> Option<bool> {
    // (a run's first frames take at most this many bytes)
    const NEED: usize = MIN_RUN * 1441;
    let start = tag_end(head);
    if !whole && head.len() < start + NEED {
        return None;
    }
    Some(head.get(start..).is_some_and(|d| !find_runs(d).is_empty()))
}

/// Pack a block of the archive: the runs of MP3 frames in it by what their granules
/// hold, the rest as it is in the side stream.
pub fn encode(data: &[u8]) -> Result<Vec<u8>> {
    use rayon::prelude::*;
    let runs: Vec<Run> = find_runs(data).into_par_iter().map(|f| gather(data, f)).collect();
    let points: Vec<Vec<Option<usize>>> = runs.par_iter().map(|r| cut_points(data, r)).collect();
    let cuts = plan(&runs, &points);
    drop(points);

    let (mut table, mut bytes, mut segments) = (Vec::new(), Vec::new(), 0u64);
    let mut raw_from = 0usize;
    let raw = |table: &mut Vec<u8>, bytes: &mut Vec<u8>, segments: &mut u64, d: &[u8]| {
        if !d.is_empty() {
            put_uv(table, (d.len() as u64) << 1);
            bytes.extend_from_slice(d);
            *segments += 1;
        }
    };
    let mut shapes = Vec::with_capacity(runs.len());
    for (r, cuts) in runs.iter().zip(&cuts) {
        raw(&mut table, &mut bytes, &mut segments, &data[raw_from..r.frames[0]]);
        let frames = r.frames.len() - 1;
        let bytes = r.frames[frames] - r.frames[0];
        put_uv(&mut table, (frames as u64) << 1 | 1);
        put_uv(&mut table, r.bits.len() as u64);
        put_uv(&mut table, bytes as u64);
        put_uv(&mut table, cuts.len() as u64);
        let (mut pf, mut po) = (0, 0);
        let mut shape = Shape { frames, len: r.bits.len(), bytes, cuts: Vec::with_capacity(cuts.len()) };
        for &(f, s) in cuts {
            let off = r.offs[f];
            put_uv(&mut table, (f - pf) as u64);
            put_uv(&mut table, (off - po) as u64);
            put_uv(&mut table, (off - s) as u64);
            put_uv(&mut table, (r.frames[f] - r.frames[pf]) as u64);
            (pf, po) = (f, off);
            shape.cuts.push((f, off, s, r.frames[f] - r.frames[0]));
        }
        shapes.push(shape);
        segments += 1;
        raw_from = r.frames[frames];
    }
    raw(&mut table, &mut bytes, &mut segments, &data[raw_from..]);

    let streams: Vec<(Vec<u8>, Vec<u8>)> = lanes(&shapes)?
        .par_iter()
        .map(|lane| -> Result<(Vec<u8>, Vec<u8>)> {
            let mut c = PackLane::new();
            let mut m = Model::new();
            for p in lane {
                pack_piece(&mut c, &mut m, data, &runs[p.run], p)?;
            }
            Ok(c.finish())
        })
        .collect::<Result<_>>()?;
    drop(runs);

    let mut side = Vec::with_capacity(table.len() + bytes.len() + 10);
    put_uv(&mut side, segments);
    side.extend_from_slice(&table);
    side.extend_from_slice(&bytes);
    let packed = if side.is_empty() { Vec::new() } else { crate::sdk::encode(&side, &side_params())? };
    let mut out = vec![0u8];
    put_uv(&mut out, side.len() as u64);
    if packed.len() < side.len() {
        put_uv(&mut out, packed.len() as u64);
        out.extend_from_slice(&packed);
    } else {
        put_uv(&mut out, 0);
        out.extend_from_slice(&side);
    }
    put_uv(&mut out, streams.len() as u64);
    for (rc, raw) in &streams {
        put_uv(&mut out, rc.len() as u64);
        put_uv(&mut out, raw.len() as u64);
    }
    for (rc, raw) in &streams {
        out.extend_from_slice(rc);
        out.extend_from_slice(raw);
    }
    Ok(out)
}

/// How many lanes a block made by [`encode`] has (for tests).
#[doc(hidden)]
pub fn lanes_of(packed: &[u8]) -> Result<usize> {
    let mut pos = 1;
    let side_len = get_uv(packed, &mut pos)? as usize;
    let stored = get_uv(packed, &mut pos)? as usize;
    pos += if stored == 0 { side_len } else { stored };
    Ok(get_uv(packed, &mut pos)? as usize)
}

/// Unpack a block made by [`encode`] into exactly `raw_len` bytes.
pub fn decode(packed: &[u8], raw_len: usize) -> Result<Vec<u8>> {
    use rayon::prelude::*;
    ensure!(packed.first() == Some(&0), "MP3 block corrupt");
    let mut pos = 1;
    let side_len = get_uv(packed, &mut pos)? as usize;
    let stored = get_uv(packed, &mut pos)? as usize;
    // (the side stream holds the bytes that are not frames and a few bytes for each
    // segment and lane: each run of frames takes far more bytes of the block than it
    // takes there; so it and the output stay within what unpacking counts, twice the
    // block)
    ensure!(side_len <= raw_len + raw_len / 4096 + 64, "MP3 block corrupt");
    let side = if stored == 0 {
        ensure!(packed.len() - pos >= side_len, "MP3 block cut short");
        pos += side_len;
        packed[pos - side_len..pos].to_vec()
    } else {
        ensure!(packed.len() - pos >= stored, "MP3 block cut short");
        pos += stored;
        crate::sdk::decode(&packed[pos - stored..pos], side_len, crate::codec::lzma_dict_max(side_len as u64))?
    };

    // ---- the segments: raw bytes, or runs of frames and where their lanes start
    let mut sp = 0;
    let segments = get_uv(&side, &mut sp)?;
    ensure!(segments <= side.len() as u64, "MP3 block corrupt");
    // (where each segment starts in the block, and its bytes; for raw ones, where they
    // are in the side stream)
    let mut raws: Vec<(usize, usize)> = Vec::new();
    let mut shapes = Vec::new();
    let mut run_at = Vec::new();
    let (mut held, mut at, mut cuts_left) = (0usize, 0usize, raw_len / (LANE_BYTES / 4) + 1);
    let mut last_raw = false;
    for _ in 0..segments {
        let v = get_uv(&side, &mut sp)?;
        if v & 1 == 0 {
            let len = (v >> 1) as usize;
            held = held.checked_add(len).filter(|&h| h <= side.len()).ok_or_else(corrupt)?;
            ensure!(len > 0 && !last_raw, "MP3 block corrupt");
            raws.push((at, len));
            at = at.checked_add(len).ok_or_else(corrupt)?;
            last_raw = true;
            continue;
        }
        last_raw = false;
        let frames = (v >> 1) as usize;
        let len = get_uv(&side, &mut sp)? as usize;
        let bytes = get_uv(&side, &mut sp)? as usize;
        let n = get_uv(&side, &mut sp)? as usize;
        ensure!(frames >= MIN_RUN && frames <= raw_len / 16 && len <= bytes && bytes <= raw_len && n <= cuts_left, "MP3 block corrupt");
        cuts_left -= n;
        let mut cuts = Vec::with_capacity(n);
        let (mut f, mut off, mut fat) = (0usize, 0usize, 0usize);
        for _ in 0..n {
            f = f.checked_add(get_uv(&side, &mut sp)? as usize).ok_or_else(corrupt)?;
            off = off.checked_add(get_uv(&side, &mut sp)? as usize).ok_or_else(corrupt)?;
            let s = off.checked_sub(get_uv(&side, &mut sp)? as usize).ok_or_else(corrupt)?;
            fat = fat.checked_add(get_uv(&side, &mut sp)? as usize).ok_or_else(corrupt)?;
            cuts.push((f, off, s, fat));
        }
        run_at.push(at);
        at = at.checked_add(bytes).ok_or_else(corrupt)?;
        shapes.push(Shape { frames, len, bytes, cuts });
    }
    ensure!(side.len() - sp == held && at == raw_len, "MP3 block corrupt");
    let lanes = lanes(&shapes)?;

    // ---- the lanes' streams
    let count = get_uv(packed, &mut pos)? as usize;
    ensure!(count == lanes.len(), "MP3 block corrupt");
    let mut sizes = Vec::with_capacity(count);
    for _ in 0..count {
        let rc = get_uv(packed, &mut pos)? as usize;
        let raw = get_uv(packed, &mut pos)? as usize;
        sizes.push((rc, raw));
    }
    let mut parts = Vec::with_capacity(count);
    for &(rc, raw) in &sizes {
        ensure!(packed.len() - pos >= rc && packed.len() - pos - rc >= raw, "MP3 block cut short");
        parts.push((&packed[pos..pos + rc], &packed[pos + rc..pos + rc + raw]));
        pos += rc + raw;
    }
    ensure!(pos == packed.len(), "MP3 block corrupt");

    // ---- decode them side by side, each straight into its frames' place in the block
    let mut out = vec![0u8; raw_len];
    let mut bytes = &side[sp..];
    for &(at, len) in &raws {
        out[at..at + len].copy_from_slice(&bytes[..len]);
        bytes = &bytes[len..];
    }
    let ranges: Vec<(usize, usize)> = lanes.iter().flatten().map(|p| (run_at[p.run] + p.at, run_at[p.run] + p.to)).collect();
    let mut slices = crate::jpeg::carve(&mut out, &ranges)?.into_iter();
    let mut work = Vec::with_capacity(lanes.len());
    for (lane, part) in lanes.iter().zip(parts) {
        let mine: Vec<&mut [u8]> = slices.by_ref().take(lane.len()).collect();
        work.push((lane, part, mine));
    }
    // (per piece: the main data before its first frame's own, and where the bytes of
    // its frames' main data past its end go)
    type Ends = (Vec<u8>, Vec<(usize, usize)>);
    let ends: Vec<Vec<Ends>> = work
        .into_par_iter()
        .map(|(lane, (rc, raw), mine)| -> Result<Vec<Ends>> {
            let mut c = UnpackLane::new(rc, raw);
            let mut m = Model::new();
            let mut ends = Vec::with_capacity(lane.len());
            for (p, place) in lane.iter().zip(mine) {
                ends.push(unpack_piece(&mut c, &mut m, p, place, run_at[p.run] + p.at)?);
            }
            Ok(ends)
        })
        .collect::<Result<_>>()?;
    // the main data a piece holds of the frames of the one before
    let ends: Vec<(&Piece, Ends)> = lanes.iter().flatten().zip(ends.into_iter().flatten()).collect();
    for w in ends.windows(2) {
        let ((p, (_, tail)), (q, (head, _))) = (&w[0], &w[1]);
        if p.run != q.run {
            ensure!(tail.is_empty() && head.is_empty(), "MP3 block corrupt");
            continue;
        }
        let mut from = 0;
        for &(at, n) in tail {
            ensure!(head.len() - from >= n, "MP3 block corrupt");
            out[at..at + n].copy_from_slice(&head[from..from + n]);
            from += n;
        }
        ensure!(from == head.len(), "MP3 block corrupt");
    }
    if let Some((p, (head, tail))) = ends.first().zip(ends.last()).map(|(f, l)| (f.0, (&f.1.0, &l.1.1))) {
        ensure!(head.is_empty() && tail.is_empty() && p.s == 0, "MP3 block corrupt");
    }
    Ok(out)
}

// ---------------------------------------------------------------- what it costs

/// A lane that counts what each part of the model costs, in bits, instead of coding.
struct Cost {
    bits: [f64; 8],
    calls: [u64; 8],
    what: usize,
    e: crate::rc::WideEncoder,
}

impl crate::rc::Coder for Cost {
    fn code(&mut self, b: &mut Bit, bit: u32) -> u32 {
        self.calls[self.what] += 1;
        let p0 = b.p0() as f64 / 65536.0;
        self.bits[self.what] -= if bit == 0 { p0 } else { 1.0 - p0 }.log2();
        self.e.code(b, bit)
    }
}

impl Lane for Cost {
    const PACKS: bool = true;
    fn raw(&mut self, v: u32, n: u32) -> u32 {
        self.bits[self.what] += n as f64;
        v & ((1 << n) - 1)
    }
    fn mark(&mut self, what: usize) {
        self.what = what;
    }
}

/// What the model makes of a block's MP3 frames, coded as one lane (for tests and
/// for tuning).
#[doc(hidden)]
#[derive(Debug)]
pub struct Stats {
    pub frames: usize,
    /// frames whose granules are modeled
    pub modeled: usize,
    /// bytes each part costs: headers and side information, scale factors, big values
    /// (zero or not), their size, their signs, count1 values, what is between
    /// granules, the rest
    pub bytes: [f64; 8],
    /// and how many decisions each takes
    pub decisions: [u64; 8],
}

#[doc(hidden)]
pub fn stats(data: &[u8]) -> Stats {
    let runs: Vec<Run> = find_runs(data).into_iter().map(|f| gather(data, f)).collect();
    let mut c = Cost { bits: [0.0; 8], calls: [0; 8], what: 0, e: crate::rc::WideEncoder::new() };
    let mut m = Model::new();
    let (mut frames, mut modeled) = (0, 0);
    for (ri, r) in runs.iter().enumerate() {
        let p = Piece { run: ri, a: 0, b: r.frames.len() - 1, s: 0, end: r.bits.len(), off: 0, off_end: r.bits.len(), at: 0, to: 0 };
        // (a run that does not code is no run: as encode would find)
        let _ = pack_piece_generic(&mut c, &mut m, data, r, &p, &mut modeled);
        frames += r.frames.len() - 1;
    }
    Stats { frames, modeled, bytes: c.bits.map(|b| b / 8.0), decisions: c.calls }
}

/// MP3 frames to test with: made up, but each one a decoder can read, with what real
/// streams have (the bit reservoir, short blocks, data between granules, CRCs).
#[doc(hidden)]
pub mod sample {
    use super::*;

    pub struct Rng(pub u64);
    impl Rng {
        pub fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 32) as u32
        }
        pub fn below(&mut self, n: u32) -> u32 {
            self.next() % n.max(1)
        }
    }

    /// What kind of stream to make.
    #[derive(Clone, Copy)]
    pub struct Kind {
        /// 0: MPEG-1, 1: MPEG-2, 2: MPEG-2.5
        pub version: u32,
        /// index of the sample rate (0..3)
        pub rate: u32,
        pub mono: bool,
        pub crc: bool,
        /// bitrate index (1..15), or `None` for one that changes from frame to frame
        pub bitrate: Option<u32>,
    }

    /// A granule's channel that fits in `budget` bits, as small as `scale` says.
    fn granule(h: Head, gr: usize, ch: usize, scfsi: u32, prev_sf: &[u8; MAX_SF], r: &mut Rng, scale: u32) -> (Gr, Data) {
        let mut g = Gr { gain: r.below(256), sf_scale: r.below(2) == 1, count1_b: r.below(2) == 1, ..Gr::default() };
        if r.below(6) == 0 {
            g.switched = true;
            g.block_type = 1 + r.below(3);
            g.mixed = g.block_type == 2 && r.below(4) == 0;
            for w in &mut g.subgain {
                *w = r.below(8);
            }
        } else {
            g.region0 = r.below(16);
            g.region1 = r.below(8);
        }
        g.sfc = if h.lsf() { r.below(512) } else { r.below(16) };
        if !h.lsf() {
            g.preflag = r.below(2) == 1;
        }
        let mut d = Data::default();
        if gr == 1 {
            d.sf = *prev_sf;
        }
        let mut layout = Vec::new();
        sf_layout(h, &g, gr, ch, scfsi, &mut layout);
        for &(w, k) in &layout {
            d.sf[k as usize] = r.below(1 << w) as u8;
        }
        // values that get smaller up the spectrum, now and then a big one
        let bv = if scale == 0 { 0 } else { r.below(288 * scale / 4 + 1) as usize };
        g.big_values = bv as u32;
        let (r1, r2) = regions(h, &g);
        for i in 0..2 * bv {
            let top = 1 + 24 * (576 - i as u32) / 576 * scale / 4;
            let mut a = r.below(top) * r.below(3) / 2;
            if r.below(200) == 0 {
                a = 15 + r.below(1000);
            }
            d.x[i] = if r.below(2) == 0 { -(a as i16) } else { a as i16 };
        }
        let end = 2 * bv;
        d.count1 = r.below(((576 - end) / 4) as u32 * scale / 4 + 1);
        for i in end..end + 4 * d.count1 as usize {
            d.x[i] = [0, 0, 1, -1][r.below(4) as usize];
        }
        // a table for each region that holds its values
        for (k, (lo, hi)) in [(0, r1.min(end)), (r1.min(end), r2.min(end)), (r2.min(end), end)].into_iter().enumerate() {
            let most_here = d.x[lo..hi.max(lo)].iter().map(|x| x.unsigned_abs() as u32).max().unwrap_or(0);
            let fit: Vec<u32> = (0..32u32).filter(|&t| t != 4 && t != 14 && (t != 0 || most_here == 0) && super::most(t as usize) >= most_here).collect();
            g.tables[k] = if hi <= lo { r.below(32) } else { fit[r.below(fit.len() as u32) as usize] };
            if g.switched && k == 2 {
                g.tables[2] = 0;
            }
        }
        if g.switched {
            // (region 2 is empty: tables of the first two hold up to big_values)
            let most_rest = d.x[r1.min(end)..end].iter().map(|x| x.unsigned_abs() as u32).max().unwrap_or(0);
            if super::most(g.tables[1] as usize) < most_rest || g.tables[1] == 0 && most_rest > 0 {
                g.tables[1] = 24 + 7;
            }
        }
        // filled to the end with ones (zero quadruples) when all 576 are taken
        if end + 4 * d.count1 as usize == 576 && r.below(3) == 0 {
            d.stuff_bits = r.below(40);
            d.stuffing = (0..d.stuff_bits.div_ceil(8)).map(|_| if r.below(2) == 0 { 0xFF } else { r.next() as u8 }).collect();
        }
        let mut w = BitWriter::new();
        g.part23 = write_data(h, &g, gr, ch, scfsi, &mut w, &mut layout, &d) as u32;
        (g, d)
    }

    #[cfg(test)]
    pub(super) fn granule_for_test(h: Head, r: &mut Rng) -> (Gr, Data) {
        granule(h, 0, 0, 0, &[0; MAX_SF], r, 4)
    }

    /// `frames` frames of the kind asked for.
    pub fn stream(k: Kind, frames: usize, seed: u64) -> Vec<u8> {
        let mut r = Rng(seed | 1);
        let ver = [3u32, 2, 0][k.version as usize];
        let mode = if k.mono { 3 } else { r.below(3) };
        let base = 0xFFE0_0000 | ver << 19 | 1 << 17 | (!k.crc as u32) << 16 | k.rate << 10 | mode << 6 | 1 << 2;
        let (mut out, mut bits) = (Vec::new(), Vec::new());
        let mut heads: Vec<(Head, Side)> = Vec::new();
        let mut prev_sf = [[0u8; MAX_SF]; 2];
        let mut cap = 0usize;
        for _ in 0..frames {
            let br = k.bitrate.unwrap_or_else(|| 1 + r.below(14));
            let ext = if mode == 1 { r.below(4) } else { 0 };
            let h = head_at(&(base | br << 12 | r.below(2) << 9 | ext << 4).to_be_bytes()).unwrap();
            let pay = h.payload();
            let max_begin = if h.lsf() { 255 } else { 511 };
            // where this frame's data starts: right after the last (and now and then
            // after some bytes of something else), as far back as the header can say
            let mut start = bits.len().max(cap.saturating_sub(max_begin));
            while bits.len() < start {
                bits.push(r.next() as u8);
            }
            if r.below(8) == 0 && start + 3 <= cap {
                for _ in 0..1 + r.below(3) {
                    bits.push(r.next() as u8);
                }
                start = bits.len();
            }
            let budget = (cap + pay - start) * 8;
            let mut side = Side { begin: (cap - start) as u32, private: r.below(if h.lsf() { 2 } else { 8 }) & if h.channels() == 1 { 1 } else { 3 }, ..Side::default() };
            if !h.lsf() {
                for ch in 0..h.channels() {
                    side.scfsi[ch] = r.below(16);
                }
            }
            let mut scale = 4;
            let data = loop {
                let mut w = BitWriter::new();
                let mut sf = prev_sf;
                let mut layout = Vec::new();
                for gr in 0..h.granules() {
                    for ch in 0..h.channels() {
                        let (g, d) = granule(h, gr, ch, side.scfsi[ch], &sf[ch], &mut r, scale);
                        write_data(h, &g, gr, ch, side.scfsi[ch], &mut w, &mut layout, &d);
                        side.gr[gr][ch] = g;
                        sf[ch] = d.sf;
                    }
                }
                let fits = side.gr.iter().flatten().all(|g| g.part23 < 1 << 12);
                if (w.len() <= budget && fits) || scale == 0 {
                    if w.len() <= budget && fits {
                        prev_sf = sf;
                        break Some(w);
                    }
                    break None;
                }
                scale -= 1;
            };
            match data {
                Some(w) => bits.extend_from_slice(&w.finish()),
                None => {
                    // (no room even for nothing: a frame of silence with no scale factors)
                    for g in side.gr.iter_mut().flatten() {
                        *g = Gr { part23: 0, big_values: 0, sfc: 0, ..*g };
                    }
                }
            }
            heads.push((h, side));
            cap += pay;
            while bits.len() > cap {
                // (only the silent fallback can get here: drop what does not fit)
                bits.pop();
            }
        }
        while bits.len() < cap {
            bits.push(r.next() as u8);
        }
        let mut at = 0;
        for (h, side) in heads {
            let s = write_side(h, &side);
            out.extend_from_slice(&h.0.to_be_bytes());
            if h.crc() {
                out.extend_from_slice(&crc16(h, &s).to_be_bytes());
            }
            out.extend_from_slice(&s);
            out.extend_from_slice(&bits[at..at + h.payload()]);
            at += h.payload();
        }
        out
    }

    /// An MP3 file: an ID3 tag, frames, and a tag at the end.
    pub fn file(k: Kind, frames: usize, seed: u64) -> Vec<u8> {
        let mut f = b"ID3\x04\0\0\0\0\x01\x00".to_vec();
        f.extend((0..128).map(|i| (i * 7) as u8));
        f.extend(stream(k, frames, seed));
        f.extend_from_slice(b"TAG");
        f.extend([b' '; 125]);
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn granules_read_as_written() {
        let h = head_at(&0xFFFB_9064u32.to_be_bytes()).unwrap();
        let mut r = sample::Rng(5);
        let mut layout = Vec::new();
        for n in 0..20000 {
            let (g, d) = sample_granule(h, &mut r);
            let mut w = BitWriter::new();
            let bits = write_data(h, &g, 0, 0, 0, &mut w, &mut layout, &d);
            let bytes = w.finish();
            let mut rd = BitReader::new(&bytes, 0);
            let mut back = Data::default();
            let res = read_data(h, &g, 0, 0, 0, &mut rd, bits, &mut layout, &mut back);
            if res.is_err() || back.x != d.x {
                let i = (0..576).find(|&i| back.x[i] != d.x[i]);
                panic!("granule {n}: {res:?} {g:?} first difference at {i:?}: {:?}", i.map(|i| (d.x[i], back.x[i], d.x[i & !1], d.x[i | 1])));
            }
        }
    }

    fn sample_granule(h: Head, r: &mut sample::Rng) -> (Gr, Data) {
        sample::granule_for_test(h, r)
    }
}
