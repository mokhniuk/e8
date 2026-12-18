//! Lossless repacking of JPEG pictures.
//!
//! A JPEG picture is a grid of 8x8 blocks of numbers (the quantized DCT coefficients),
//! written with Huffman codes. Huffman codes cannot use what neighbouring blocks say
//! about a block, so they leave a fifth or so of the file on the table. Here each
//! JPEG (sequential, or progressive: see [`progressive`]) is decoded to its
//! coefficients, the decoder is checked to give back the very same bytes when it
//! writes them again, and the coefficients are coded with a context model and an
//! arithmetic coder instead ([`crate::rc`]). Unpacking decodes the coefficients and
//! writes the Huffman codes again, byte for byte.
//!
//! A block of the archive holds whole files. Anything that is not a JPEG this coder
//! can redo exactly (arithmetic-coded or 12-bit pictures, other files, a file's
//! metadata, what follows a picture) is kept as it is in a side stream, which is
//! packed with LZMA.
//!
//! The coefficients are coded in the order the picture holds them, keeping only the
//! last row or two of blocks for context, so memory stays small however big the
//! picture is.

use crate::rc::{Bit, Coder, WideDecoder, WideEncoder};
use anyhow::{Result, bail, ensure};

mod progressive;

/// Natural (row by row) position of the k-th coefficient in zigzag order.
const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22,
    15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// The 49 coefficients off the first row and column, in zigzag order.
const INTERIOR: [u8; 49] = {
    let mut t = [0u8; 49];
    let (mut i, mut k) = (0, 0);
    while k < 64 {
        let n = ZIGZAG[k];
        if n >= 8 && n % 8 != 0 {
            t[i] = n;
            i += 1;
        }
        k += 1;
    }
    t
};

/// Longest magnitude coded, in bits (a DC value's distance from its prediction).
const MAX_LEN: usize = 13;

// ---------------------------------------------------------------- Huffman codes

const LUT_BITS: u32 = 9;

#[derive(Clone)]
struct Huff {
    /// for each 9-bit prefix: (length << 8) | symbol of the code it starts with, or 0
    lut: Vec<u16>,
    /// largest code of each length, -1 if there is none
    maxcode: [i32; 17],
    /// index in `vals` of a code of each length, less the code
    offset: [i32; 17],
    vals: Vec<u8>,
    /// for writing: code and length of each symbol (length 0: no code)
    code: [u16; 256],
    len: [u8; 256],
}

impl Huff {
    fn new(counts: &[u8], vals: &[u8]) -> Result<Huff> {
        let mut h = Huff { lut: vec![0; 1 << LUT_BITS], maxcode: [-1; 17], offset: [0; 17], vals: vals.to_vec(), code: [0; 256], len: [0; 256] };
        let (mut code, mut k) = (0u32, 0usize);
        for l in 1..=16u32 {
            let n = counts[l as usize - 1] as usize;
            h.offset[l as usize] = k as i32 - code as i32;
            for _ in 0..n {
                ensure!(code < 1 << l, "bad Huffman table");
                let sym = vals[k] as usize;
                // (a symbol listed twice: its first code is the one written)
                if h.len[sym] == 0 {
                    h.code[sym] = code as u16;
                    h.len[sym] = l as u8;
                }
                if l <= LUT_BITS {
                    let shift = LUT_BITS - l;
                    for j in 0..1u32 << shift {
                        h.lut[((code << shift) | j) as usize] = ((l as u16) << 8) | sym as u16;
                    }
                }
                code += 1;
                k += 1;
            }
            if n > 0 {
                h.maxcode[l as usize] = code as i32 - 1;
            }
            code <<= 1;
        }
        Ok(h)
    }
}

/// Reads the entropy-coded bytes of a scan: takes out the zero byte after each 0xFF,
/// and stops at a marker, after which it gives zero bits (counted as made up).
#[derive(Clone)]
struct BitReader<'a> {
    d: &'a [u8],
    pos: usize,
    /// bits not yet used, first at the top
    buf: u64,
    cnt: u32,
    /// bytes of zeros given after the end
    fake: u32,
}

impl<'a> BitReader<'a> {
    fn new(d: &'a [u8]) -> Self {
        Self { d, pos: 0, buf: 0, cnt: 0, fake: 0 }
    }

    #[inline(always)]
    fn fill(&mut self) {
        while self.cnt <= 56 {
            let b = match self.next_real() {
                Some(b) => b,
                None => {
                    self.fake += 1;
                    0
                }
            };
            self.buf |= (b as u64) << (56 - self.cnt);
            self.cnt += 8;
        }
    }

    #[inline(always)]
    fn next_real(&mut self) -> Option<u8> {
        if self.fake > 0 {
            return None;
        }
        let b = *self.d.get(self.pos)?;
        if b != 0xFF {
            self.pos += 1;
            return Some(b);
        }
        if self.d.get(self.pos + 1) == Some(&0) {
            self.pos += 2;
            return Some(0xFF);
        }
        None
    }

    #[inline(always)]
    fn bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        if self.cnt < n {
            self.fill();
        }
        let v = (self.buf >> (64 - n)) as u32;
        self.buf <<= n;
        self.cnt -= n;
        v
    }

    #[inline(always)]
    fn symbol(&mut self, h: &Huff) -> Result<u8> {
        if self.cnt < 16 {
            self.fill();
        }
        let e = h.lut[(self.buf >> (64 - LUT_BITS)) as usize];
        if e != 0 {
            let l = (e >> 8) as u32;
            self.buf <<= l;
            self.cnt -= l;
            return Ok(e as u8);
        }
        for l in LUT_BITS + 1..=16 {
            let c = (self.buf >> (64 - l)) as i32;
            if c <= h.maxcode[l as usize] {
                self.buf <<= l;
                self.cnt -= l;
                return Ok(h.vals[(h.offset[l as usize] + c) as usize]);
            }
        }
        bail!("no such Huffman code")
    }

    /// Drop the bits up to the next byte boundary; the position of the first byte not
    /// read.
    fn align(&mut self) -> Result<usize> {
        let drop = self.cnt % 8;
        self.buf <<= drop;
        self.cnt -= drop;
        let unread = (self.cnt / 8) as usize;
        ensure!(unread >= self.fake as usize, "scan cut short");
        // the real bytes in the buffer, ahead of the made-up ones: where they came from
        let mut back = 0;
        for j in 0..unread - self.fake as usize {
            back += if (self.buf >> (56 - 8 * j)) as u8 == 0xFF { 2 } else { 1 };
        }
        self.pos -= back;
        (self.buf, self.cnt, self.fake) = (0, 0, 0);
        Ok(self.pos)
    }

    fn restart(&mut self, n: u32) -> Result<()> {
        let at = self.align()?;
        ensure!(self.d.get(at..at + 2) == Some(&[0xFF, 0xD0 + (n % 8) as u8][..]), "restart marker missing");
        self.pos = at + 2;
        Ok(())
    }
}

/// Where a [`BitWriter`] puts its bytes.
trait Sink {
    fn byte(&mut self, b: u8);
    fn word(&mut self, w: [u8; 4]);
    fn len(&self) -> usize;
}

impl Sink for Vec<u8> {
    #[inline(always)]
    fn byte(&mut self, b: u8) {
        self.push(b);
    }
    #[inline(always)]
    fn word(&mut self, w: [u8; 4]) {
        self.extend_from_slice(&w);
    }
    fn len(&self) -> usize {
        Vec::len(self)
    }
}

/// The place in the block a piece of a scan goes: writing past its end only counts.
struct Place<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl Sink for Place<'_> {
    #[inline(always)]
    fn byte(&mut self, b: u8) {
        if let Some(x) = self.buf.get_mut(self.pos) {
            *x = b;
        }
        self.pos += 1;
    }
    #[inline(always)]
    fn word(&mut self, w: [u8; 4]) {
        match self.buf.get_mut(self.pos..self.pos + 4) {
            Some(x) => {
                x.copy_from_slice(&w);
                self.pos += 4;
            }
            None => w.iter().for_each(|&b| self.byte(b)),
        }
    }
    fn len(&self) -> usize {
        self.pos
    }
}

struct BitWriter<O: Sink = Vec<u8>> {
    out: O,
    acc: u64,
    n: u32,
}

impl<O: Sink> BitWriter<O> {
    /// Write `len` bits (at most 32), keeping fewer than 32 back.
    #[inline(always)]
    fn put(&mut self, bits: u32, len: u32) {
        self.acc = (self.acc << len) | bits as u64;
        self.n += len;
        if self.n >= 32 {
            self.n -= 32;
            let w = (self.acc >> self.n) as u32;
            // (a byte 0xFF in it, which is followed by a zero, is rare)
            let x = !w;
            if x.wrapping_sub(0x0101_0101) & !x & 0x8080_8080 == 0 {
                self.out.word(w.to_be_bytes());
            } else {
                for b in w.to_be_bytes() {
                    self.out.byte(b);
                    if b == 0xFF {
                        self.out.byte(0);
                    }
                }
            }
        }
    }

    /// Write the whole bytes kept back: fewer than 8 bits are left.
    fn flush(&mut self) {
        while self.n >= 8 {
            self.n -= 8;
            let b = (self.acc >> self.n) as u8;
            self.out.byte(b);
            if b == 0xFF {
                self.out.byte(0);
            }
        }
    }

    /// Fill the last byte with ones, as encoders do.
    fn pad(&mut self) {
        self.flush();
        if self.n > 0 {
            let k = 8 - self.n;
            self.put((1 << k) - 1, k);
            self.flush();
        }
    }

    fn restart(&mut self, n: u32) {
        self.pad();
        self.out.byte(0xFF);
        self.out.byte(0xD0 + (n % 8) as u8);
    }
}

#[inline(always)]
fn extend(v: u32, s: u32) -> i32 {
    if s == 0 {
        0
    } else if v < 1 << (s - 1) {
        v as i32 - (1 << s) + 1
    } else {
        v as i32
    }
}

#[inline(always)]
fn category(v: i32) -> u32 {
    32 - v.unsigned_abs().leading_zeros()
}

fn decode_block(r: &mut BitReader, dc: &Huff, ac: &Huff, pred: &mut i32, c: &mut [i16; 64]) -> Result<()> {
    let s = r.symbol(dc)? as u32;
    ensure!(s <= 11, "bad DC value");
    let v = *pred + extend(r.bits(s), s);
    ensure!(v.abs() <= 2047, "DC value out of range");
    *pred = v;
    c[0] = v as i16;
    let mut k = 1;
    while k < 64 {
        let sym = r.symbol(ac)? as u32;
        let (run, s) = (sym >> 4, sym & 15);
        if s == 0 {
            if run != 15 {
                break;
            }
            k += 16;
            continue;
        }
        k += run as usize;
        ensure!(k < 64 && s <= 10, "bad AC value");
        c[ZIGZAG[k] as usize] = extend(r.bits(s), s) as i16;
        k += 1;
    }
    ensure!(k <= 64, "bad AC run");
    ensure!(r.fake <= 8, "scan cut short");
    Ok(())
}

fn encode_block<O: Sink>(w: &mut BitWriter<O>, dc: &Huff, ac: &Huff, pred: &mut i32, c: &[i16; 64]) -> Result<()> {
    let diff = c[0] as i32 - *pred;
    *pred = c[0] as i32;
    let s = category(diff);
    ensure!(s <= 11 && dc.len[s as usize] != 0, "DC value has no code");
    let bits = (diff - (diff < 0) as i32) as u32 & ((1 << s) - 1);
    w.put((dc.code[s as usize] as u32) << s | bits, dc.len[s as usize] as u32 + s);
    // the coefficients that are not zero, in zigzag order, as bits of a mask
    let mut mask = 0u64;
    for k in 1..64 {
        mask |= ((c[ZIGZAG[k] as usize] != 0) as u64) << k;
    }
    let mut last = 0;
    while mask != 0 {
        let k = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        let mut run = k - last - 1;
        while run > 15 {
            ensure!(ac.len[0xF0] != 0, "no code for a run of zeros");
            w.put(ac.code[0xF0] as u32, ac.len[0xF0] as u32);
            run -= 16;
        }
        let v = c[ZIGZAG[k] as usize] as i32;
        let s = category(v);
        let sym = run << 4 | s as usize;
        ensure!(s <= 10 && ac.len[sym] != 0, "AC value has no code");
        let bits = (v - (v < 0) as i32) as u32 & ((1 << s) - 1);
        w.put((ac.code[sym] as u32) << s | bits, ac.len[sym] as u32 + s);
        last = k;
    }
    if last < 63 {
        ensure!(ac.len[0] != 0, "no code for the end of a block");
        w.put(ac.code[0] as u32, ac.len[0] as u32);
    }
    Ok(())
}

// ---------------------------------------------------------------- headers

struct ScanComp {
    /// blocks across and down the component's grid (whole MCUs in an interleaved scan)
    bw: usize,
    bh: usize,
    /// blocks of it in one MCU, across and down
    h: usize,
    v: usize,
    dc: usize,
    ac: usize,
    /// which set of statistics: brightness or colour
    model: usize,
    /// 1 / (BASIS[0][0] q), q the quantizer of each coefficient in natural order:: to turn an edge into the coefficient that makes it
    inv: [f64; 64],
    /// what one step of each coefficient puts at the block's edges
    at: Edges,
}

/// What one step of each coefficient (in natural order, quantizer applied) puts at
/// the first row, first column, last row and last column of its block.
struct Edges {
    top: [i64; 64],
    left: [i64; 64],
    bottom: [i64; 64],
    right: [i64; 64],
}

impl Edges {
    fn of(q: &[i64; 64]) -> Edges {
        let by = |f: fn(usize) -> i64| -> [i64; 64] { std::array::from_fn(|k| f(k) * q[k]) };
        Edges { top: by(|k| BASIS[k / 8][0]), left: by(|k| BASIS[k % 8][0]), bottom: by(|k| BASIS[k / 8][7]), right: by(|k| BASIS[k % 8][7]) }
    }
}

struct Header {
    /// bytes up to the end of the scan's header
    len: usize,
    mcux: usize,
    mcuy: usize,
    restart: usize,
    comps: Vec<ScanComp>,
    dc: [Option<Huff>; 4],
    ac: [Option<Huff>; 4],
}

/// Read a DHT segment's tables.
fn read_dht(seg: &[u8], dc: &mut [Option<Huff>; 4], ac: &mut [Option<Huff>; 4]) -> Result<()> {
    let mut t = seg;
    while !t.is_empty() {
        ensure!(t.len() >= 17, "bad Huffman table");
        let (class, id) = (t[0] >> 4, (t[0] & 15) as usize);
        let total: usize = t[1..17].iter().map(|&c| c as usize).sum();
        ensure!(class <= 1 && id < 4 && total <= 256 && t.len() >= 17 + total, "bad Huffman table");
        let h = Huff::new(&t[1..17], &t[17..17 + total])?;
        if class == 0 { dc[id] = Some(h) } else { ac[id] = Some(h) }
        t = &t[17 + total..];
    }
    Ok(())
}

/// Read a DQT segment's tables (in natural order).
fn read_dqt(seg: &[u8], quant: &mut [Option<[i64; 64]>; 4]) -> Result<()> {
    let mut t = seg;
    while !t.is_empty() {
        let (wide, id) = (t[0] >> 4, (t[0] & 15) as usize);
        let len = if wide == 0 { 65 } else { 129 };
        ensure!(wide <= 1 && id < 4 && t.len() >= len, "bad quantization table");
        let mut q = [0i64; 64];
        for k in 0..64 {
            let v = if wide == 0 { t[1 + k] as i64 } else { u16::from_be_bytes([t[1 + 2 * k], t[2 + 2 * k]]) as i64 };
            q[ZIGZAG[k] as usize] = v.max(1);
        }
        quant[id] = Some(q);
        t = &t[len..];
    }
    Ok(())
}

/// Length of the entropy-coded bytes at the start of `d`: up to the first marker that
/// is not a restart (or the end).
fn scan_end(d: &[u8]) -> usize {
    (0..d.len().saturating_sub(1)).find(|&i| d[i] == 0xFF && !matches!(d[i + 1], 0x00 | 0xD0..=0xD7)).unwrap_or(d.len())
}

/// Read a JPEG file's header up to its first scan. Only baseline and extended
/// sequential pictures of 8 bits with Huffman codes and one scan of all components
/// are taken; anything else is an error (and the file is kept as it is).
fn parse_header(d: &[u8]) -> Result<Header> {
    ensure!(d.starts_with(&[0xFF, 0xD8]), "not a JPEG file");
    let mut i = 2;
    let (mut frame, mut restart) = (None::<(usize, usize, Vec<(u8, usize, usize, usize)>)>, 0);
    let mut quant: [Option<[i64; 64]>; 4] = [None; 4];
    let (mut dc, mut ac): ([Option<Huff>; 4], [Option<Huff>; 4]) = Default::default();
    loop {
        ensure!(d.get(i) == Some(&0xFF), "bad marker");
        let m = *d.get(i + 1).ok_or_else(|| anyhow::anyhow!("header cut short"))?;
        if m == 0xFF {
            i += 1;
            continue;
        }
        ensure!(!matches!(m, 0x00 | 0x01 | 0xD0..=0xD9), "unexpected marker");
        let n = u16::from_be_bytes([*d.get(i + 2).unwrap_or(&0), *d.get(i + 3).unwrap_or(&0)]) as usize;
        ensure!(n >= 2 && i + 2 + n <= d.len(), "header cut short");
        let seg = &d[i + 4..i + 2 + n];
        match m {
            0xC0 | 0xC1 => {
                ensure!(frame.is_none() && seg.len() >= 6, "bad frame");
                let (height, width, nc) = (u16::from_be_bytes([seg[1], seg[2]]) as usize, u16::from_be_bytes([seg[3], seg[4]]) as usize, seg[5] as usize);
                // (a height of 0 is given later, in a DNL marker: not taken)
                ensure!(seg[0] == 8 && height > 0 && width > 0 && (1..=4).contains(&nc) && seg.len() >= 6 + 3 * nc, "unsupported frame");
                let comps: Vec<(u8, usize, usize, usize)> = (0..nc).map(|k| (seg[6 + 3 * k], (seg[7 + 3 * k] >> 4) as usize, (seg[7 + 3 * k] & 15) as usize, seg[8 + 3 * k] as usize)).collect();
                ensure!(comps.iter().all(|&(_, h, v, t)| (1..=4).contains(&h) && (1..=4).contains(&v) && t < 4), "bad sampling");
                ensure!((0..nc).all(|k| !comps[..k].iter().any(|c| c.0 == comps[k].0)), "component listed twice");
                frame = Some((width, height, comps));
            }
            0xC2..=0xCF if !matches!(m, 0xC4 | 0xC8 | 0xCC) => bail!("unsupported kind of JPEG"),
            0xC4 => read_dht(seg, &mut dc, &mut ac)?,
            0xDB => read_dqt(seg, &mut quant)?,
            0xDD => {
                ensure!(seg.len() >= 2, "bad restart interval");
                restart = u16::from_be_bytes([seg[0], seg[1]]) as usize;
            }
            0xDC => bail!("height given after the scan"),
            0xDA => {
                let (width, height, fc) = frame.ok_or_else(|| anyhow::anyhow!("scan before frame"))?;
                let ns = *seg.first().unwrap_or(&0) as usize;
                ensure!(ns == fc.len() && seg.len() >= 1 + 2 * ns + 3, "not one scan of all components");
                let (ss, se, a) = (seg[1 + 2 * ns], seg[2 + 2 * ns], seg[3 + 2 * ns]);
                ensure!(ss == 0 && se == 63 && a == 0, "not a sequential scan");
                let hmax = fc.iter().map(|c| c.1).max().unwrap();
                let vmax = fc.iter().map(|c| c.2).max().unwrap();
                let mut comps = Vec::new();
                let mut used = [false; 4];
                for k in 0..ns {
                    let (id, tables) = (seg[1 + 2 * k], seg[2 + 2 * k]);
                    let ci = fc.iter().position(|c| c.0 == id).ok_or_else(|| anyhow::anyhow!("unknown component"))?;
                    ensure!(!used[ci], "component listed twice");
                    used[ci] = true;
                    let (td, ta) = ((tables >> 4) as usize, (tables & 15) as usize);
                    ensure!(td < 4 && ta < 4 && dc[td].is_some() && ac[ta].is_some(), "missing Huffman table");
                    let (_, h, v, tq) = fc[ci];
                    let q = quant[tq].ok_or_else(|| anyhow::anyhow!("missing quantization table"))?;
                    let model = (ci > 0) as usize;
                    if ns == 1 {
                        // one component: its own blocks in rows, one block an MCU
                        let (cw, ch) = ((width * h).div_ceil(hmax), (height * v).div_ceil(vmax));
                        comps.push(ScanComp { bw: cw.div_ceil(8), bh: ch.div_ceil(8), h: 1, v: 1, dc: td, ac: ta, model, inv: q.map(|q| 1.0 / (BASIS[0][0] * q) as f64), at: Edges::of(&q) });
                    } else {
                        let (mx, my) = (width.div_ceil(8 * hmax), height.div_ceil(8 * vmax));
                        comps.push(ScanComp { bw: mx * h, bh: my * v, h, v, dc: td, ac: ta, model, inv: q.map(|q| 1.0 / (BASIS[0][0] * q) as f64), at: Edges::of(&q) });
                    }
                }
                let (mcux, mcuy) = if ns == 1 { (comps[0].bw, comps[0].bh) } else { (width.div_ceil(8 * hmax), height.div_ceil(8 * vmax)) };
                return Ok(Header { len: i + 2 + n, mcux, mcuy, restart, comps, dc, ac });
            }
            _ => {}
        }
        i += 2 + n;
    }
}

// ---------------------------------------------------------------- lanes' coders

/// A coder of a lane: adaptive bits through the range coder, and plain bits (those
/// that are as good as random) kept apart, where they cost nearly nothing to read.
pub(crate) trait Lane: Coder {
    /// True for the encoder, which knows the block it codes.
    const PACKS: bool;
    /// Code the low `n` bits of `v` (at most 24) as they are; the decoder returns them.
    fn raw(&mut self, v: u32, n: u32) -> u32;
    /// Say what the bits that follow are for (to count what each costs).
    #[inline(always)]
    fn mark(&mut self, _what: usize) {}
}

pub(crate) struct PackLane {
    rc: WideEncoder,
    raw: Vec<u8>,
    acc: u64,
    n: u32,
}

impl PackLane {
    pub(crate) fn new() -> Self {
        PackLane { rc: WideEncoder::new(), raw: Vec::new(), acc: 0, n: 0 }
    }
    pub(crate) fn finish(mut self) -> (Vec<u8>, Vec<u8>) {
        while self.n >= 8 {
            self.n -= 8;
            self.raw.push((self.acc >> self.n) as u8);
        }
        if self.n > 0 {
            self.raw.push((self.acc << (8 - self.n)) as u8);
        }
        (self.rc.finish(), self.raw)
    }
}

impl Coder for PackLane {
    #[inline(always)]
    fn code(&mut self, b: &mut Bit, bit: u32) -> u32 {
        self.rc.code(b, bit)
    }
}

impl Lane for PackLane {
    const PACKS: bool = true;
    #[inline(always)]
    fn raw(&mut self, v: u32, n: u32) -> u32 {
        self.acc = (self.acc << n) | (v & ((1 << n) - 1)) as u64;
        self.n += n;
        if self.n >= 32 {
            self.n -= 32;
            self.raw.extend_from_slice(&((self.acc >> self.n) as u32).to_be_bytes());
        }
        v & ((1 << n) - 1)
    }
}

pub(crate) struct UnpackLane<'a> {
    rc: WideDecoder<'a>,
    raw: &'a [u8],
    pos: usize,
    /// bits not yet used, first at the top
    buf: u64,
    cnt: u32,
}

impl<'a> UnpackLane<'a> {
    pub(crate) fn new(rc: &'a [u8], raw: &'a [u8]) -> Self {
        UnpackLane { rc: WideDecoder::new(rc), raw, pos: 0, buf: 0, cnt: 0 }
    }
    pub(crate) fn overran(&self) -> bool {
        self.rc.overran() || self.pos > self.raw.len() + 8
    }
}

impl Coder for UnpackLane<'_> {
    #[inline(always)]
    fn code(&mut self, b: &mut Bit, bit: u32) -> u32 {
        self.rc.code(b, bit)
    }
}

impl Lane for UnpackLane<'_> {
    const PACKS: bool = false;
    #[inline(always)]
    fn raw(&mut self, _: u32, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        if self.cnt < n {
            while self.cnt <= 56 {
                let b = self.raw.get(self.pos).copied().unwrap_or(0);
                self.pos += 1;
                self.buf |= (b as u64) << (56 - self.cnt);
                self.cnt += 8;
            }
        }
        let v = (self.buf >> (64 - n)) as u32;
        self.buf <<= n;
        self.cnt -= n;
        v
    }
}

// ---------------------------------------------------------------- the model

/// What is kept of a coded block for its neighbours.
#[derive(Clone, Copy)]
struct Info {
    c: [i16; 64],
    /// nonzero coefficients off the first row and column, on the first row, on the
    /// first column
    nz: u8,
    row: u8,
    col: u8,
}

const NONE: Info = Info { c: [0; 64], nz: 0, row: 0, col: 0 };

/// `BASIS[k][x]`: weight of frequency k at pixel x of 8 in the inverse DCT, times
/// 4096 (with the 1/sqrt 2 of frequency 0).
const BASIS: [[i64; 8]; 8] = {
    const COS: [i64; 9] = [4096, 4017, 3784, 3406, 2896, 2276, 1567, 799, 0];
    let mut t = [[0i64; 8]; 8];
    let mut k = 0;
    while k < 8 {
        let mut x = 0;
        while x < 8 {
            // cos((2x+1) k pi / 16)
            let mut j = ((2 * x + 1) * k) % 32;
            let mut sign = 1;
            if j > 16 {
                j = 32 - j;
            }
            if j > 8 {
                j = 16 - j;
                sign = -1;
            }
            t[k][x] = if k == 0 { 2896 } else { sign * COS[j] };
            x += 1;
        }
        k += 1;
    }
    t
};

/// The picture along a block's bottom edge, as its frequencies across, scaled by
/// 8192: what the block below should carry on from.
#[inline(always)]
fn bottom_of(n: &Info, q: &Edges) -> [i64; 8] {
    let mut out = [0i64; 8];
    for v in 0..8 {
        for u in 0..8 {
            out[u] += q.bottom[8 * v + u] * n.c[8 * v + u] as i64;
        }
    }
    out
}

/// The picture along a block's right edge, as its frequencies down, scaled by 8192.
#[inline(always)]
fn right_of(n: &Info, q: &Edges) -> [i64; 8] {
    let mut out = [0i64; 8];
    for v in 0..8 {
        for u in 0..8 {
            out[v] += q.right[8 * v + u] * n.c[8 * v + u] as i64;
        }
    }
    out
}

/// What this block's other coefficients of one column (row) of frequencies put at
/// its first row (column).
#[inline(always)]
fn near_edge(cur: &[i16; 64], at: &[i64; 64], first: usize, step: usize) -> i64 {
    (1..8).map(|v| at[first + step * v] * cur[first + step * v] as i64).sum()
}

/// The value coefficient `k` would need for the picture to carry on smoothly from
/// the neighbour's edge, `edge` (its picture there at this frequency), given `rest`,
/// what the block's other coefficients put at its own edge.
#[inline(always)]
fn carry_on(edge: i64, rest: i64, inv: f64) -> i32 {
    // (exact arithmetic of IEEE doubles: the same everywhere)
    ((edge - rest) as f64 * inv).round().clamp(-2047.0, 2047.0) as i32
}

/// Buckets of a predicted value, by sign and size.
#[inline(always)]
fn guess_bucket(p: i32) -> usize {
    let s = size_bucket(p.unsigned_abs()).min(6);
    if p < 0 { 7 + s } else { s }
}
const GUESSES: usize = 14;

/// Buckets of a count of nonzero coefficients (0 to 63).
const COUNT_BUCKET: [u8; 64] = {
    let mut t = [0u8; 64];
    let mut n = 0;
    while n < 64 {
        t[n] = match n {
            0..=4 => n as u8,
            5..=6 => 5,
            7..=9 => 6,
            10..=14 => 7,
            15..=20 => 8,
            21..=29 => 9,
            _ => 10,
        };
        n += 1;
    }
    t
};
const COUNTS: usize = 12;

/// Buckets of how many nonzero coefficients are still to come (1 and up).
#[inline(always)]
fn left_bucket(n: u32) -> usize {
    const T: [u8; 64] = {
        let mut t = [7u8; 64];
        let mut n = 0;
        while n < 64 {
            t[n] = match n {
                0..=4 => n.saturating_sub(1) as u8,
                5..=6 => 4,
                7..=9 => 5,
                10..=14 => 6,
                _ => 7,
            };
            n += 1;
        }
        t
    };
    T[(n as usize).min(63)] as usize
}

/// Buckets of a size: 0, 1, 2-3, 4-7... up to 7.
#[inline(always)]
fn size_bucket(m: u32) -> usize {
    ((32 - m.leading_zeros()) as usize).min(7)
}

struct Stats {
    nz_zero: [Bit; COUNTS],
    nz: [[Bit; 64]; COUNTS],
    zero: [[[[Bit; 4]; 8]; 8]; 49],
    exp: [[[[Bit; MAX_LEN]; 5]; 8]; 17],
    edge_none: [[Bit; 9]; 2 * COUNTS],
    edge_n: [[[Bit; 8]; 9]; 2 * COUNTS],
    edge_zero: [[[[Bit; GUESSES + 1]; 8]; 8]; 14],
    edge_exp: [[[[Bit; MAX_LEN]; GUESSES + 1]; 8]; 14],
    edge_sign: [[[Bit; GUESSES + 1]; 9]; 14],
    dc_zero: [Bit; 16],
    dc_exp: [[Bit; MAX_LEN]; 16],
    dc_sign: [Bit; 16],
    /// bits below the leading one: [interior, edge, DC][length][bit]
    mant: [[[Bit; MAX_LEN]; MAX_LEN + 1]; 3],
}

impl Stats {
    fn new() -> Box<Self> {
        Box::new(Stats {
            nz_zero: [Bit::NEW; COUNTS],
            nz: [[Bit::NEW; 64]; COUNTS],
            zero: [[[[Bit::NEW; 4]; 8]; 8]; 49],
            exp: [[[[Bit::NEW; MAX_LEN]; 5]; 8]; 17],
            edge_none: [[Bit::NEW; 9]; 2 * COUNTS],
            edge_n: [[[Bit::NEW; 8]; 9]; 2 * COUNTS],
            edge_zero: [[[[Bit::NEW; GUESSES + 1]; 8]; 8]; 14],
            edge_exp: [[[[Bit::NEW; MAX_LEN]; GUESSES + 1]; 8]; 14],
            edge_sign: [[[Bit::NEW; GUESSES + 1]; 9]; 14],
            dc_zero: [Bit::NEW; 16],
            dc_exp: [[Bit::NEW; MAX_LEN]; 16],
            dc_sign: [Bit::NEW; 16],
            mant: [[[Bit::NEW; MAX_LEN]; MAX_LEN + 1]; 3],
        })
    }
}

/// Statistics for brightness and for colour, kept from one picture to the next in a
/// block of the archive.
pub struct Model {
    stats: [Box<Stats>; 2],
}

impl Model {
    pub fn new() -> Self {
        Model { stats: [Stats::new(), Stats::new()] }
    }
}

impl Default for Model {
    fn default() -> Self {
        Self::new()
    }
}

/// A magnitude of 1 or more: its bit length, as "longer than l?" decisions, then the
/// bits below the leading one.
#[inline(always)]
fn code_mag<C: Lane>(c: &mut C, mag: u32, exp: &mut [Bit; MAX_LEN], mant: &mut [[Bit; MAX_LEN]; MAX_LEN + 1]) -> u32 {
    let len = (32 - mag.leading_zeros()) as usize;
    let mut l = 1;
    while l < MAX_LEN && c.code(&mut exp[l], (len > l) as u32) != 0 {
        l += 1;
    }
    // the two bits below the leading one through the model; the rest are as good
    // as random
    let mut v = 1u32;
    let plain = l.saturating_sub(3) as u32;
    for i in (plain as usize..l - 1).rev() {
        v = (v << 1) | c.code(&mut mant[l][i], (mag >> i) & 1);
    }
    (v << plain) | c.raw(mag, plain)
}

#[inline(always)]
fn sign_ctx(a: i16, b: i16) -> usize {
    (a.signum() + 1) as usize * 3 + (b.signum() + 1) as usize
}

/// Code one block, with what its neighbours above, to the left and above left said.
/// The encoder gives the block in `src` (the decoder gives zeros); either way `cur.c`
/// starts at zero and is filled in as values are coded, so that what the model looks
/// at is the same on both sides.
#[inline(always)]
fn code_block<C: Lane>(c: &mut C, s: &mut Stats, q: &Edges, inv: &[f64; 64], src: &[i16; 64], cur: &mut Info, a: Option<&Info>, l: Option<&Info>, al: Option<&Info>) {
    let (src_nz, src_row, src_col) = if C::PACKS { counts(src) } else { (0, 0, 0) };
    *cur = NONE;
    let (an, ln) = (a.unwrap_or(&NONE), l.unwrap_or(&NONE));
    // the pictures along the edges this block carries on from
    let (from_a, from_l) = (a.map(|n| bottom_of(n, q)), l.map(|n| right_of(n, q)));
    let both = a.is_some() as u32 + l.is_some() as u32;
    // size of a coefficient as the neighbours have it: their sum, or twice the one there is
    let near = |k: usize| -> u32 {
        let m = an.c[k].unsigned_abs() as u32 + ln.c[k].unsigned_abs() as u32;
        if both == 1 { 2 * m } else { m }
    };

    // ---- off the first row and column: how many are not zero, then which and what
    let predicted = match (a, l) {
        (Some(a), Some(l)) => COUNT_BUCKET[((a.nz as usize + l.nz as usize + 1) / 2).min(63)] as usize,
        (Some(x), None) | (None, Some(x)) => COUNT_BUCKET[x.nz as usize] as usize,
        (None, None) => COUNTS - 1,
    };
    // (most blocks have none: that first, then how many less one)
    let nz = if c.code(&mut s.nz_zero[predicted], (src_nz != 0) as u32) == 0 {
        0
    } else {
        let tree = &mut s.nz[predicted];
        let mut node = 1usize;
        for b in (0..6).rev() {
            node = (node << 1) | c.code(&mut tree[node], ((src_nz as u32).wrapping_sub(1) >> b) & 1) as usize;
        }
        (node - 64 + 1).min(49) as u32
    };
    cur.nz = nz as u8;
    let mut left = nz;
    for (i, &k) in INTERIOR.iter().enumerate() {
        if left == 0 {
            break;
        }
        let k = k as usize;
        let m = size_bucket(near(k));
        // the coefficients just before it in this block, a step lower across and down
        // (those on the first row and column are not known yet: they come later)
        let inside = if k % 8 > 1 { cur.c[k - 1].unsigned_abs() as u32 } else { 0 } + if k >= 16 { cur.c[k - 8].unsigned_abs() as u32 } else { 0 };
        let w = size_bucket(inside).min(4);
        let v = src[k] as i32;
        // (as many still to come as places left: none of them is zero)
        let nonzero = left as usize == 49 - i || c.code(&mut s.zero[i][left_bucket(left)][m][w.min(3)], (v != 0) as u32) != 0;
        if !nonzero {
            cur.c[k] = 0;
            continue;
        }
        let mag = code_mag(c, v.unsigned_abs(), &mut s.exp[i / 3][m][w], &mut s.mant[0]);
        let neg = c.raw((v < 0) as u32, 1);
        cur.c[k] = if neg != 0 { -(mag as i32) } else { mag as i32 } as i16;
        left -= 1;
    }

    // ---- the first row (patterns across, which the block above tends to repeat) and
    // the first column (patterns down, which the block to the left tends to repeat)
    let own = COUNT_BUCKET[nz.min(63) as usize] as usize;
    for (e, edge) in [(0usize, 1usize), (1, 8)] {
        let (main, other) = if e == 0 { (a, l) } else { (l, a) };
        let theirs = main.or(other).map_or(8, |n| if e == 0 { n.row } else { n.col } as usize);
        let count = if e == 0 { src_row } else { src_col } as u32;
        let count = if c.code(&mut s.edge_none[e * COUNTS + own][theirs], (count != 0) as u32) == 0 {
            0
        } else {
            let tree = &mut s.edge_n[e * COUNTS + own][theirs];
            let mut node = 1usize;
            for b in (0..3).rev() {
                node = (node << 1) | c.code(&mut tree[node], (count.wrapping_sub(1) >> b) & 1) as usize;
            }
            (node - 8 + 1).min(7) as u32
        };
        let mut left = count;
        let (mn, on) = (main.unwrap_or(&NONE), other.unwrap_or(&NONE));
        for j in 0..7 {
            if left == 0 {
                break;
            }
            let k = edge * (j + 1);
            let p = e * 7 + j;
            let m = 3 * mn.c[k].unsigned_abs() as u32 + on.c[k].unsigned_abs() as u32;
            let m = size_bucket(if main.is_some() { m / 2 } else { m * 2 });
            // what the neighbour's edge asks for, the rest of this column (row) known
            let g = match if e == 0 { &from_a } else { &from_l } {
                None => GUESSES,
                Some(n) => {
                    let rest = if e == 0 { near_edge(&cur.c, &q.top, j + 1, 8) } else { near_edge(&cur.c, &q.left, 8 * (j + 1), 1) };
                    guess_bucket(carry_on(n[j + 1], rest, inv[k]))
                }
            };
            let v = src[k] as i32;
            let nonzero = left as usize == 7 - j || c.code(&mut s.edge_zero[p][left_bucket(left).min(7)][m][g], (v != 0) as u32) != 0;
            if !nonzero {
                cur.c[k] = 0;
                continue;
            }
            let mag = code_mag(c, v.unsigned_abs(), &mut s.edge_exp[p][m][g], &mut s.mant[1]);
            let neg = c.code(&mut s.edge_sign[p][sign_ctx(mn.c[k], on.c[k])][g], (v < 0) as u32);
            cur.c[k] = if neg != 0 { -(mag as i32) } else { mag as i32 } as i16;
            left -= 1;
        }
        if e == 0 { cur.row = count as u8 } else { cur.col = count as u8 }
    }

    // ---- DC: what carries the picture on smoothly from the block above and the one
    // to the left (their disagreement says how sure that is)
    let _ = al;
    let from_above = from_a.map(|n| carry_on(n[0], near_edge(&cur.c, &q.top, 0, 8), inv[0]));
    let from_left = from_l.map(|n| carry_on(n[0], near_edge(&cur.c, &q.left, 0, 1), inv[0]));
    let (pred, act) = match (from_above, from_left) {
        (Some(x), Some(y)) => ((x + y).div_euclid(2), (x - y).unsigned_abs()),
        (Some(x), None) | (None, Some(x)) => (x, 1 << 10),
        (None, None) => (0, 1 << 14),
    };
    let act = ((32 - act.leading_zeros()) as usize).min(15);
    let r = src[0] as i32 - pred;
    let r = if c.code(&mut s.dc_zero[act], (r != 0) as u32) == 0 {
        0
    } else {
        let mag = code_mag(c, r.unsigned_abs(), &mut s.dc_exp[act], &mut s.mant[2]) as i32;
        if c.code(&mut s.dc_sign[act], (r < 0) as u32) != 0 { -mag } else { mag }
    };
    cur.c[0] = (pred + r).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
}

/// Count what `code_block` codes first, from a block's coefficients.
fn counts(c: &[i16; 64]) -> (u8, u8, u8) {
    let nz = INTERIOR.iter().filter(|&&k| c[k as usize] != 0).count() as u8;
    let row = (1..8).filter(|&k| c[k] != 0).count() as u8;
    let col = (1..8).filter(|&k| c[8 * k] != 0).count() as u8;
    (nz, row, col)
}

/// Where the blocks of a scan come from or go to.
trait Blocks {
    fn restart(&mut self, n: u32) -> Result<()>;
    /// encoder: read the next block of scan component `s`, at `at` (across, down) in
    /// its grid, into `c`
    fn take(&mut self, s: usize, at: (usize, usize), c: &mut [i16; 64]) -> Result<()>;
    /// decoder: write the block out
    fn put(&mut self, s: usize, at: (usize, usize), c: &[i16; 64]) -> Result<()>;
    /// a row of MCUs starts
    fn row_begin(&mut self, _my: usize) -> Result<()> {
        Ok(())
    }
    /// a row of MCUs is done
    fn row_end(&mut self, _my: usize) -> Result<()> {
        Ok(())
    }
}

/// Go through MCU rows `rows` of a scan in its own order, coding each block with the
/// model. The first of those rows is coded as if it were the picture's first: the
/// rows above it may belong to another lane (see [`encode`]).
fn walk<C: Lane, B: Blocks>(c: &mut C, m: &mut Model, h: &Header, io: &mut B, rows: std::ops::Range<usize>) -> Result<()> {
    // per component, the rows of blocks still needed for context: those of the
    // current row of MCUs and the one above them
    let mut grid: Vec<Vec<Info>> = h.comps.iter().map(|sc| vec![NONE; (sc.v + 1) * sc.bw]).collect();
    let mut cur = NONE;
    // (the encoder's blocks; the decoder leaves it at zero)
    let mut src = [0i16; 64];
    let top = rows.start;
    for my in rows {
        io.row_begin(my)?;
        for mx in 0..h.mcux {
            let mcu = my * h.mcux + mx;
            if h.restart > 0 && mcu > 0 && mcu % h.restart == 0 {
                io.restart((mcu / h.restart - 1) as u32)?;
            }
            for (si, sc) in h.comps.iter().enumerate() {
                let keep = sc.v + 1;
                let first = top * sc.v;
                for yy in 0..sc.v {
                    for xx in 0..sc.h {
                        let (bx, by) = (mx * sc.h + xx, my * sc.v + yy);
                        let at = |x: usize, y: usize| (y % keep) * sc.bw + x;
                        let buf = &grid[si];
                        let a = (by > first).then(|| &buf[at(bx, by - 1)]);
                        let l = (bx > 0).then(|| &buf[at(bx - 1, by)]);
                        let al = (bx > 0 && by > first).then(|| &buf[at(bx - 1, by - 1)]);
                        io.take(si, (bx, by), &mut src)?;
                        code_block(c, &mut m.stats[sc.model], &sc.at, &sc.inv, &src, &mut cur, a, l, al);
                        io.put(si, (bx, by), &cur.c)?;
                        grid[si][at(bx, by)] = cur;
                    }
                }
            }
        }
        io.row_end(my)?;
    }
    Ok(())
}

struct FromHuffman<'a, 'b> {
    r: BitReader<'a>,
    h: &'b Header,
    pred: [i32; 4],
}

impl Blocks for FromHuffman<'_, '_> {
    fn restart(&mut self, n: u32) -> Result<()> {
        self.pred = [0; 4];
        self.r.restart(n)
    }
    #[inline(always)]
    fn take(&mut self, s: usize, _: (usize, usize), c: &mut [i16; 64]) -> Result<()> {
        let sc = &self.h.comps[s];
        c.fill(0);
        decode_block(&mut self.r, self.h.dc[sc.dc].as_ref().unwrap(), self.h.ac[sc.ac].as_ref().unwrap(), &mut self.pred[s], c)
    }
    #[inline(always)]
    fn put(&mut self, _: usize, _: (usize, usize), _: &[i16; 64]) -> Result<()> {
        Ok(())
    }
}

struct ToHuffman<'b, O: Sink> {
    w: BitWriter<O>,
    h: &'b Header,
    pred: [i32; 4],
    /// the scan's length: writing more means the stream is damaged
    most: usize,
}

impl<O: Sink> Blocks for ToHuffman<'_, O> {
    fn restart(&mut self, n: u32) -> Result<()> {
        self.pred = [0; 4];
        self.w.restart(n);
        Ok(())
    }
    #[inline(always)]
    fn take(&mut self, _: usize, _: (usize, usize), _: &mut [i16; 64]) -> Result<()> {
        Ok(())
    }
    #[inline(always)]
    fn put(&mut self, s: usize, _: (usize, usize), c: &[i16; 64]) -> Result<()> {
        let sc = &self.h.comps[s];
        encode_block(&mut self.w, self.h.dc[sc.dc].as_ref().unwrap(), self.h.ac[sc.ac].as_ref().unwrap(), &mut self.pred[s], c)?;
        ensure!(self.w.out.len() <= self.most, "picture longer than it was");
        Ok(())
    }
}

/// Where a row of MCUs starts in a scan, and what a coder needs to pick up there: the
/// bytes before it, the bits of the next byte already written, the DC predictions.
#[derive(Clone, Copy)]
struct Mark {
    at: usize,
    bits: u8,
    pred: [i32; 4],
}

/// Decode a scan and write it again: its length if that gives the same bytes, and
/// where each row of MCUs starts in it (`every_row`), or the first row only.
fn verify(d: &[u8], h: &Header, every_row: bool) -> Result<(usize, Vec<Mark>)> {
    let scan = &d[h.len..];
    let mut r = BitReader::new(scan);
    let mut w = BitWriter { out: Vec::with_capacity(scan.len()), acc: 0, n: 0 };
    // (reader and writer each keep their own DC prediction)
    let (mut rp, mut wp) = ([0i32; 4], [0i32; 4]);
    let mut c = [0i16; 64];
    let mut marks = Vec::with_capacity(if every_row { h.mcuy } else { 1 });
    for my in 0..h.mcuy {
        for mx in 0..h.mcux {
            let mcu = my * h.mcux + mx;
            let restart = h.restart > 0 && mcu > 0 && mcu % h.restart == 0;
            let n = if restart { (mcu / h.restart - 1) as u32 } else { 0 };
            if restart {
                r.restart(n)?;
                w.pad();
                (rp, wp) = ([0; 4], [0; 4]);
            }
            // (at a restart, the mark is just before the marker)
            if mx == 0 && (every_row || my == 0) {
                w.flush();
                marks.push(Mark { at: w.out.len(), bits: w.n as u8, pred: wp });
            }
            if restart {
                w.out.extend_from_slice(&[0xFF, 0xD0 + (n % 8) as u8]);
            }
            for (si, sc) in h.comps.iter().enumerate() {
                let (dc, ac) = (h.dc[sc.dc].as_ref().unwrap(), h.ac[sc.ac].as_ref().unwrap());
                for _ in 0..sc.v * sc.h {
                    c.fill(0);
                    decode_block(&mut r, dc, ac, &mut rp[si], &mut c)?;
                    encode_block(&mut w, dc, ac, &mut wp[si], &c)?;
                }
            }
        }
        ensure!(w.out.len() <= scan.len(), "picture longer than it was");
    }
    let len = r.align()?;
    w.pad();
    ensure!(w.out[..] == scan[..len], "written again, the picture differs");
    Ok((len, marks))
}

// ---------------------------------------------------------------- blocks of files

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
        let b = *d.get(*pos).ok_or_else(|| anyhow::anyhow!("JPEG block corrupt"))?;
        *pos += 1;
        v |= ((b & 0x7F) as u64) << shift;
        if b < 0x80 {
            return Ok(v);
        }
    }
    bail!("JPEG block corrupt")
}

fn side_params() -> crate::sdk::Params {
    crate::sdk::Params { lc: 3, lp: 0, pb: 2, fb: 64, threads: 1, level: 5, dict_max: 1 << 22, block_threads: 1, hash_bytes: 4, lean_hash: false, chain: false }
}

/// Where the next JPEG file may start.
fn next_start(d: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 3 <= d.len() {
        let j = i + d[i..d.len() - 2].iter().position(|&b| b == 0xFF)?;
        if d[j + 1] == 0xD8 && d[j + 2] == 0xFF {
            return Some(j);
        }
        i = j + 1;
    }
    None
}

/// How far the marker segments at the start of a would-be JPEG file go (to the end of
/// the first scan's header, or to where they stop making sense): where the search for
/// pictures goes on when this one is not taken, so that no segment is read twice.
fn header_end(d: &[u8]) -> usize {
    let mut i = 2;
    while i + 4 <= d.len() && d[i] == 0xFF {
        let m = d[i + 1];
        if m == 0xFF {
            i += 1;
            continue;
        }
        let n = u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
        if matches!(m, 0x00 | 0x01 | 0xD0..=0xD9) || n < 2 || i + 2 + n > d.len() {
            break;
        }
        i += 2 + n;
        if m == 0xDA {
            break;
        }
    }
    i
}

/// Fewest bytes a picture's headers take (a quantizer, a frame, Huffman tables and a
/// scan header come to more): pictures with fewer are not taken, so a block has few
/// pictures for the bytes of its side stream.
const MIN_HEADER: usize = 100;

/// Scan bytes a picture needs before a lane may start inside it (see [`plan_cuts`]):
/// where each row starts is kept only for pictures this big.
const CUT_PICTURE: usize = LANE_BYTES / 4;

/// Coded scan bytes a lane gets before a new one starts. Lanes are coded and decoded
/// at the same time, each with a model of its own (a model learns from what a lane
/// has seen, so shorter lanes cost a little size).
const LANE_BYTES: usize = 1 << 20;

/// A picture of a block, as the side stream describes it.
/// (A parsed header is far bigger than its bytes: each lane reads it again, from
/// `head`, where its bytes are in the block's copy of the pictures' headers.)
enum Pic {
    /// sequential: its header, its MCUs, where its scan starts in the block and how
    /// long it is, and the rows of MCUs where a lane starts, with what the coder picks
    /// up there
    Base { head: std::ops::Range<usize>, mcux: usize, mcuy: usize, restart: usize, at: usize, scan_len: usize, cuts: Vec<(usize, Mark)> },
    /// progressive: its header and what comes between its scans (one after the other
    /// in `head`, the first `first` bytes of it the header), its rows of MCUs, where
    /// each scan starts in the block and how long it is, and the rows where a lane
    /// starts, with the state of every scan's writer there
    Prog { head: std::ops::Range<usize>, first: usize, between: Vec<usize>, mcuy: usize, at: Vec<usize>, lens: Vec<usize>, cuts: Vec<(usize, Vec<progressive::ScanCut>)> },
}

/// A progressive picture's frame, scans and quantizers, from its header and what
/// comes between its scans, one after the other in `d`.
fn prog_headers(d: &[u8], first: usize, between: &[usize]) -> Result<(progressive::Frame, Vec<progressive::ScanDef>, Vec<[i64; 64]>)> {
    let mut from = first;
    progressive::headers(
        &d[..first],
        between.iter().map(|&b| {
            from += b;
            &d[from - b..from]
        }),
    )
}

impl Pic {
    fn rows(&self) -> usize {
        match self {
            Pic::Base { mcuy, .. } | Pic::Prog { mcuy, .. } => *mcuy,
        }
    }
    fn cut_rows(&self) -> Vec<usize> {
        match self {
            Pic::Base { cuts, .. } => cuts.iter().map(|c| c.0).collect(),
            Pic::Prog { cuts, .. } => cuts.iter().map(|c| c.0).collect(),
        }
    }
}

/// A lane's share of the block: a picture (by index) and rows of MCUs of it.
type Share = (usize, std::ops::Range<usize>);

/// The lanes of a block, from each picture's rows of MCUs and the rows where a lane
/// starts: for each lane, the shares it codes, in order. Lane 0 starts with the first
/// picture; each cut starts another.
fn lanes(pics: &[(usize, Vec<usize>)]) -> Result<Vec<Vec<Share>>> {
    let mut lanes: Vec<Vec<Share>> = Vec::new();
    for (pi, (rows, cuts)) in pics.iter().enumerate() {
        if lanes.is_empty() {
            lanes.push(Vec::new());
        }
        let mut from = 0;
        for &row in cuts {
            ensure!(row < *rows && (row > from || row == 0 && pi > 0 && from == 0), "JPEG block corrupt");
            if row > from {
                lanes.last_mut().unwrap().push((pi, from..row));
            }
            lanes.push(Vec::new());
            from = row;
        }
        lanes.last_mut().unwrap().push((pi, from..*rows));
    }
    ensure!(lanes.iter().all(|l| !l.is_empty()), "JPEG block corrupt");
    Ok(lanes)
}

/// True if the row of MCUs starts with a restart marker.
fn restarts_at(mcux: usize, restart: usize, row: usize) -> bool {
    let mcu = row * mcux;
    restart > 0 && mcu > 0 && mcu % restart == 0
}

/// Where the lanes of a block are cut, from each picture's length in coded bytes and
/// where each of its rows of MCUs starts in them (`None` where no lane may start): in
/// a picture, at the start of a row once the lane has its share (and the picture has
/// enough left to be worth a lane).
fn plan_cuts(pics: &[(usize, Vec<Option<usize>>)]) -> Vec<Vec<usize>> {
    let mut lane = 0usize;
    let mut all = Vec::with_capacity(pics.len());
    for (pi, (len, rows)) in pics.iter().enumerate() {
        let mut cuts = Vec::new();
        let mut last = 0usize;
        for (row, at) in rows.iter().enumerate() {
            let Some(at) = *at else { continue };
            if lane + (at - last) >= LANE_BYTES && (row == 0 && pi > 0 || row > 0 && len - at >= CUT_PICTURE) {
                cuts.push(row);
                lane = 0;
                last = at;
            }
        }
        lane += len - last;
        all.push(cuts);
    }
    all
}

/// Split `out` into the pieces `ranges` give (from, to), which must not overlap; the
/// pieces in the order of `ranges`.
pub(crate) fn carve<'a>(out: &'a mut [u8], ranges: &[(usize, usize)]) -> Result<Vec<&'a mut [u8]>> {
    let mut order: Vec<usize> = (0..ranges.len()).collect();
    order.sort_by_key(|&i| ranges[i]);
    let mut slots: Vec<Option<&'a mut [u8]>> = (0..ranges.len()).map(|_| None).collect();
    let (mut rest, mut done) = (out, 0usize);
    for i in order {
        let (from, to) = ranges[i];
        ensure!(from >= done && to >= from && to - done <= rest.len(), "JPEG block corrupt");
        let (_, tail) = std::mem::take(&mut rest).split_at_mut(from - done);
        let (piece, tail) = tail.split_at_mut(to - from);
        slots[i] = Some(piece);
        rest = tail;
        done = to;
    }
    Ok(slots.into_iter().map(|s| s.unwrap()).collect())
}

/// Pack a block of the archive: the JPEG pictures in it by their coefficients, the
/// rest as it is in the side stream.
pub fn encode(data: &[u8]) -> Result<Vec<u8>> {
    use rayon::prelude::*;
    // (only where things are: parsed headers are far bigger than their bytes, so each
    // is read again where it is needed)
    enum Cand {
        Base { scan: usize },
        Prog { at: Vec<(usize, usize)>, end: usize },
    }
    enum Found<'a> {
        Base { head: usize, len: usize, nc: usize, mcuy: usize, marks: Vec<Mark> },
        Prog { head: usize, at: Vec<(usize, usize)>, end: usize, nc: usize, mcuy: usize, np: Vec<usize>, c: progressive::Checked<'a> },
    }
    // ---- find the pictures that can be redone exactly
    // Where pictures are: a header that reads, and the marker that ends its scan
    // (entropy-coded bytes hold none but restarts). What is read and not taken is
    // passed over, so nothing is read twice. Then each is checked, side by side.
    let mut candidates: Vec<(usize, Cand)> = Vec::new();
    let mut pos = 0usize;
    while let Some(at) = next_start(data, pos) {
        let d = &data[at..];
        if let Ok(h) = parse_header(d) {
            let scan = scan_end(&d[h.len..]);
            pos = at + h.len + scan;
            if h.len >= MIN_HEADER {
                candidates.push((at, Cand::Base { scan }));
            }
        } else if let Ok(p) = progressive::parse(d) {
            pos = at + p.end;
            if p.head >= MIN_HEADER && progressive::bounded(&p.frame, &p.scans, p.at.iter().map(|a| a.1).sum()).is_ok() {
                candidates.push((at, Cand::Prog { at: p.at, end: p.end }));
            }
        } else {
            pos = at + header_end(d).max(1);
        }
    }
    let checked: Vec<(usize, Option<Found<'_>>)> = candidates
        .into_par_iter()
        .map(|(at, c)| {
            let d = &data[at..];
            let found = match c {
                Cand::Base { scan } => (|| -> Result<Found<'_>> {
                    let h = parse_header(d)?;
                    let (len, marks) = verify(d, &h, scan >= CUT_PICTURE)?;
                    Ok(Found::Base { head: h.len, len, nc: h.comps.len(), mcuy: h.mcuy, marks })
                })(),
                Cand::Prog { at, end } => (|| -> Result<Found<'_>> {
                    let (frame, scans, _) = progressive::headers(&d[..at[0].0], at.windows(2).map(|w| &d[w[0].0 + w[0].1..w[1].0]))?;
                    let p = progressive::Prog { frame, scans, head: at[0].0, at, end };
                    let c = progressive::verify(d, &p, p.at.iter().map(|a| a.1).sum::<usize>() >= CUT_PICTURE)?;
                    let np = p.scans.iter().map(|s| if s.predicts() { s.comps.len() } else { 0 }).collect();
                    Ok(Found::Prog { head: p.head, nc: p.frame.comps.len(), mcuy: p.frame.mcuy, np, at: p.at, end: p.end, c })
                })(),
            };
            (at, found.ok())
        })
        .collect();

    let mut table = Vec::new();
    let mut bytes = Vec::new();
    let mut segments = 0u64;
    let raw = |table: &mut Vec<u8>, bytes: &mut Vec<u8>, segments: &mut u64, d: &[u8]| {
        if !d.is_empty() {
            put_uv(table, (d.len() as u64) << 1);
            bytes.extend_from_slice(d);
            *segments += 1;
        }
    };
    let mut raw_from = 0usize;
    let mut at_pic = Vec::new();
    let mut found: Vec<(usize, Found<'_>)> = Vec::new();
    for (at, f) in checked {
        let Some(f) = f else { continue };
        let d = &data[at..];
        raw(&mut table, &mut bytes, &mut segments, &data[raw_from..at]);
        segments += 1;
        match &f {
            Found::Base { head, len, .. } => {
                bytes.extend_from_slice(&d[..*head]);
                raw_from = at + head + len;
            }
            Found::Prog { head, at: scans, end, .. } => {
                // the header, and what comes between one scan and the next
                bytes.extend_from_slice(&d[..*head]);
                for w in scans.windows(2) {
                    bytes.extend_from_slice(&d[w[0].0 + w[0].1..w[1].0]);
                }
                raw_from = at + end;
            }
        }
        at_pic.push(table.len());
        // (the picture's entry in the table is written below, once its cuts are known)
        table.push(0);
        found.push((at, f));
    }
    raw(&mut table, &mut bytes, &mut segments, &data[raw_from..]);

    // ---- cut them into lanes, and code the lanes side by side
    let plan: Vec<(usize, Vec<Option<usize>>)> = found
        .iter()
        .map(|(at, f)| match f {
            Found::Base { head, len, marks, .. } => {
                // (not where the byte both lanes write is 0xFF: the zero after it would
                // be neither's)
                let scan = &data[at + head..];
                (*len, marks.iter().map(|m| (m.bits == 0 || scan[m.at] != 0xFF).then_some(m.at)).collect())
            }
            Found::Prog { at: scans, c, .. } => (scans.iter().map(|a| a.1).sum(), c.cuts.iter().map(|row| Some(row.iter().map(|x| x.at).sum())).collect()),
        })
        .collect();
    let cuts = plan_cuts(&plan);
    let mut entries = Vec::with_capacity(found.len());
    for ((_, f), cuts) in found.iter().zip(&cuts) {
        let mut e = Vec::new();
        match f {
            Found::Base { head, len, nc, marks, .. } => {
                put_uv(&mut e, (*head as u64) << 1 | 1);
                put_uv(&mut e, *len as u64);
                e.push(*nc as u8);
                put_uv(&mut e, cuts.len() as u64);
                let mut prev = 0;
                for &row in cuts {
                    let m = &marks[row];
                    put_uv(&mut e, row as u64);
                    put_uv(&mut e, (m.at - prev) as u64);
                    prev = m.at;
                    e.push(m.bits);
                    for p in &m.pred[..*nc] {
                        put_uv(&mut e, ((p << 1) ^ (p >> 31)) as u32 as u64);
                    }
                }
            }
            Found::Prog { head, at: scans, nc, np, c, .. } => {
                let between: Vec<usize> = scans.windows(2).map(|w| w[1].0 - w[0].0 - w[0].1).collect();
                put_uv(&mut e, ((head + between.iter().sum::<usize>()) as u64) << 1 | 1);
                put_uv(&mut e, scans.iter().map(|a| a.1).sum::<usize>() as u64);
                e.push(0x80 | *nc as u8);
                put_uv(&mut e, scans.len() as u64);
                for a in scans {
                    put_uv(&mut e, a.1 as u64);
                }
                for b in &between {
                    put_uv(&mut e, *b as u64);
                }
                put_uv(&mut e, cuts.len() as u64);
                let mut prev = vec![0usize; scans.len()];
                for &row in cuts {
                    put_uv(&mut e, row as u64);
                    for (s, x) in c.cuts[row].iter().enumerate() {
                        put_uv(&mut e, (x.at - prev[s]) as u64);
                        prev[s] = x.at;
                        put_uv(&mut e, (x.tail as u64) << 3 | x.bits as u64);
                        let np = np[s];
                        put_uv(&mut e, np as u64);
                        for p in &x.pred[..np] {
                            put_uv(&mut e, ((p << 1) ^ (p >> 31)) as u32 as u64);
                        }
                        put_uv(&mut e, x.eobrun as u64);
                        put_uv(&mut e, x.pending.len() as u64);
                        for b in x.pending.chunks(8) {
                            e.push(b.iter().enumerate().fold(0u8, |a, (i, &v)| a | v << (7 - i)));
                        }
                    }
                }
            }
        }
        entries.push(e);
    }
    let mut full = Vec::with_capacity(table.len() + entries.iter().map(|e| e.len()).sum::<usize>());
    let mut from = 0;
    for (at, e) in at_pic.iter().zip(&entries) {
        full.extend_from_slice(&table[from..*at]);
        full.extend_from_slice(e);
        from = at + 1;
    }
    full.extend_from_slice(&table[from..]);
    let shape: Vec<(usize, Vec<usize>)> = found
        .iter()
        .zip(&cuts)
        .map(|((_, f), cuts)| {
            let rows = match f {
                Found::Base { mcuy, .. } | Found::Prog { mcuy, .. } => *mcuy,
            };
            (rows, cuts.clone())
        })
        .collect();
    let streams: Vec<(Vec<u8>, Vec<u8>)> = lanes(&shape)?
        .par_iter()
        .map(|lane| -> Result<(Vec<u8>, Vec<u8>)> {
            let mut rc = PackLane::new();
            let mut model = Model::new();
            for (pi, rows) in lane {
                let (at, f) = &found[*pi];
                let d = &data[*at..];
                match f {
                    Found::Base { head, len, marks, .. } => {
                        let h = parse_header(d)?;
                        let m = marks[rows.start];
                        let mut r = BitReader::new(&d[*head..head + len][m.at..]);
                        r.bits(m.bits as u32);
                        let mut io = FromHuffman { r, h: &h, pred: m.pred };
                        walk(&mut rc, &mut model, &h, &mut io, rows.clone())?;
                    }
                    Found::Prog { at: scans, c, .. } => {
                        let (frame, defs, q) = progressive::headers(&d[..scans[0].0], scans.windows(2).map(|w| &d[w[0].0 + w[0].1..w[1].0]))?;
                        let mh = progressive::model_header(&frame, &q, 0);
                        let mut io = progressive::FromScans::new(&frame, &defs, c.readers[rows.start].clone());
                        walk(&mut rc, &mut model, &mh, &mut io, rows.clone())?;
                    }
                }
            }
            Ok(rc.finish())
        })
        .collect::<Result<_>>()?;
    drop(found);

    let mut side = Vec::with_capacity(full.len() + bytes.len() + 10);
    put_uv(&mut side, segments);
    side.extend_from_slice(&full);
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

/// Unpack a block made by [`encode`] into exactly `raw_len` bytes.
pub fn decode(packed: &[u8], raw_len: usize) -> Result<Vec<u8>> {
    use progressive::{ScanCut, ScanWriter};
    use rayon::prelude::*;
    let bad = || anyhow::anyhow!("JPEG block corrupt");
    ensure!(packed.first() == Some(&0), "JPEG block corrupt");
    let mut pos = 1;
    let side_len = get_uv(packed, &mut pos)? as usize;
    let stored = get_uv(packed, &mut pos)? as usize;
    // (the side stream holds part of the block's bytes and a few per segment)
    ensure!(side_len <= 2 * raw_len + 64, "JPEG block corrupt");
    let side = if stored == 0 {
        ensure!(packed.len() - pos >= side_len, "JPEG block cut short");
        pos += side_len;
        packed[pos - side_len..pos].to_vec()
    } else {
        ensure!(packed.len() - pos >= stored, "JPEG block cut short");
        pos += stored;
        crate::sdk::decode(&packed[pos - stored..pos], side_len, crate::codec::lzma_dict_max(side_len as u64))?
    };

    // ---- the segments: raw bytes, or a picture's headers and how its scans are cut
    enum Entry {
        Raw,
        Base { scan_len: usize, cuts: Vec<(usize, Mark)> },
        Prog { nc: usize, lens: Vec<usize>, between: Vec<usize>, cuts: Vec<(usize, Vec<(ScanCut, usize)>)> },
    }
    let zigzag = |z: u64| -> Result<i32> {
        ensure!(z < 1 << 13, "JPEG block corrupt");
        Ok((z >> 1) as i32 ^ -((z & 1) as i32))
    };
    // What the side stream says is held to what it holds: segments of raw bytes are
    // never empty and never two in a row, a picture has at least MIN_HEADER bytes of
    // it, and the block has at most one cut for each LANE_BYTES of it (see plan_cuts).
    let mut sp = 0;
    let segments = get_uv(&side, &mut sp)?;
    ensure!(segments <= side.len() as u64, "JPEG block corrupt");
    // (length of what the side stream holds of it, what it is)
    let mut list: Vec<(usize, Entry)> = Vec::new();
    let (mut held, mut cuts_left) = (0usize, raw_len / LANE_BYTES);
    let mut take_cuts = |sp: &mut usize| -> Result<usize> {
        let n = get_uv(&side, sp)?;
        ensure!(n <= cuts_left as u64, "JPEG block corrupt");
        cuts_left -= n as usize;
        Ok(n as usize)
    };
    for _ in 0..segments {
        let v = get_uv(&side, &mut sp)?;
        let len = (v >> 1) as usize;
        held = held.checked_add(len).filter(|&h| h <= side.len()).ok_or_else(bad)?;
        if v & 1 == 0 {
            ensure!(len > 0 && !matches!(list.last(), Some((_, Entry::Raw))), "JPEG block corrupt");
            list.push((len, Entry::Raw));
            continue;
        }
        ensure!(len >= MIN_HEADER, "JPEG block corrupt");
        let scan_len = get_uv(&side, &mut sp)? as usize;
        ensure!(scan_len <= raw_len, "JPEG block corrupt");
        let ns = *side.get(sp).ok_or_else(bad)? as usize;
        sp += 1;
        if ns & 0x80 == 0 {
            ensure!((1..=4).contains(&ns), "JPEG block corrupt");
            let n = take_cuts(&mut sp)?;
            let mut cuts = Vec::with_capacity(n);
            let mut at = 0usize;
            for _ in 0..n {
                let row = get_uv(&side, &mut sp)? as usize;
                at = at.checked_add(get_uv(&side, &mut sp)? as usize).ok_or_else(bad)?;
                ensure!(at <= scan_len, "JPEG block corrupt");
                let bits = *side.get(sp).ok_or_else(bad)?;
                sp += 1;
                ensure!(bits < 8, "JPEG block corrupt");
                let mut pred = [0i32; 4];
                for p in &mut pred[..ns] {
                    *p = zigzag(get_uv(&side, &mut sp)?)?;
                }
                cuts.push((row, Mark { at, bits, pred }));
            }
            list.push((len, Entry::Base { scan_len, cuts }));
            continue;
        }
        let nc = ns & 0x7F;
        let count = get_uv(&side, &mut sp)? as usize;
        ensure!((1..=4).contains(&nc) && (1..=256).contains(&count), "JPEG block corrupt");
        let lens = (0..count).map(|_| get_uv(&side, &mut sp).map(|v| v as usize)).collect::<Result<Vec<_>>>()?;
        let between = (1..count).map(|_| get_uv(&side, &mut sp).map(|v| v as usize)).collect::<Result<Vec<_>>>()?;
        ensure!(lens.iter().try_fold(0usize, |a, &l| a.checked_add(l)) == Some(scan_len), "JPEG block corrupt");
        ensure!(between.iter().try_fold(0usize, |a, &l| a.checked_add(l)).is_some_and(|b| b <= len), "JPEG block corrupt");
        let n = take_cuts(&mut sp)?;
        let mut cuts = Vec::with_capacity(n);
        let mut at = vec![0usize; count];
        for _ in 0..n {
            let row = get_uv(&side, &mut sp)? as usize;
            let mut states = Vec::with_capacity(count);
            for (s, at) in at.iter_mut().enumerate() {
                *at = at.checked_add(get_uv(&side, &mut sp)? as usize).ok_or_else(bad)?;
                ensure!(*at <= lens[s], "JPEG block corrupt");
                let tb = get_uv(&side, &mut sp)?;
                let (bits, tail) = ((tb & 7) as u8, tb >> 3);
                ensure!(tail < 1 << bits, "JPEG block corrupt");
                let np = get_uv(&side, &mut sp)? as usize;
                ensure!(np <= 4, "JPEG block corrupt");
                let mut pred = [0i32; 4];
                for p in &mut pred[..np] {
                    *p = zigzag(get_uv(&side, &mut sp)?)?;
                }
                let eobrun = get_uv(&side, &mut sp)?;
                let held = get_uv(&side, &mut sp)? as usize;
                ensure!(eobrun < 0x7FFF && held <= 1024 && side.len() - sp >= held.div_ceil(8), "JPEG block corrupt");
                let pending = (0..held).map(|i| (side[sp + i / 8] >> (7 - i % 8)) & 1).collect();
                sp += held.div_ceil(8);
                states.push((ScanCut { at: *at, bits, tail: tail as u8, pred, eobrun: eobrun as u32, pending }, np));
            }
            cuts.push((row, states));
        }
        list.push((len, Entry::Prog { nc, lens, between, cuts }));
    }

    // ---- where each segment goes in the block, and the pictures (their headers kept
    // in `heads` for the lanes)
    let mut pics: Vec<Pic> = Vec::new();
    let mut heads: Vec<u8> = Vec::new();
    let mut places = Vec::with_capacity(list.len());
    let mut total = 0usize;
    let mut place = |sp: &mut usize, total: &mut usize, len: usize| -> Result<()> {
        ensure!(side.len() - *sp >= len && raw_len - *total >= len, "JPEG block corrupt");
        places.push((*sp..*sp + len, *total));
        *sp += len;
        *total += len;
        Ok(())
    };
    for (len, e) in list {
        match e {
            Entry::Raw => place(&mut sp, &mut total, len)?,
            Entry::Base { scan_len, cuts } => {
                place(&mut sp, &mut total, len)?;
                let h = parse_header(&side[sp - len..sp])?;
                ensure!(h.len == len && raw_len - total >= scan_len, "JPEG block corrupt");
                ensure!(cuts.iter().all(|(row, m)| row < &h.mcuy && (!restarts_at(h.mcux, h.restart, *row) || m.bits == 0) && m.pred[h.comps.len()..].iter().all(|&p| p == 0)), "JPEG block corrupt");
                ensure!(cuts.windows(2).all(|w| w[0].1.at <= w[1].1.at), "JPEG block corrupt");
                heads.extend_from_slice(&side[sp - len..sp]);
                pics.push(Pic::Base { head: heads.len() - len..heads.len(), mcux: h.mcux, mcuy: h.mcuy, restart: h.restart, at: total, scan_len, cuts });
                total += scan_len;
            }
            Entry::Prog { nc, lens, between, cuts } => {
                let head = len - between.iter().sum::<usize>();
                let mut parser = progressive::Parser::default();
                place(&mut sp, &mut total, head)?;
                let (s0, n) = parser.next(&side[sp - head..sp], true)?.ok_or_else(bad)?;
                ensure!(n == head, "JPEG block corrupt");
                let mut scans = vec![s0];
                let mut at = Vec::with_capacity(lens.len());
                for (k, &l) in lens.iter().enumerate() {
                    if k > 0 {
                        let b = between[k - 1];
                        place(&mut sp, &mut total, b)?;
                        let (s, n) = parser.next(&side[sp - b..sp], false)?.ok_or_else(bad)?;
                        ensure!(n == b, "JPEG block corrupt");
                        scans.push(s);
                    }
                    ensure!(raw_len - total >= l, "JPEG block corrupt");
                    at.push(total);
                    total += l;
                }
                let f = parser.frame()?;
                ensure!(f.comps.len() == nc, "JPEG block corrupt");
                progressive::bounded(f, &scans, lens.iter().sum())?;
                let mut checked = Vec::with_capacity(cuts.len());
                for (row, states) in cuts {
                    ensure!(row < f.mcuy, "JPEG block corrupt");
                    let mut list = Vec::with_capacity(states.len());
                    for ((c, np), s) in states.into_iter().zip(&scans) {
                        ensure!(np == if s.predicts() { s.comps.len() } else { 0 }, "JPEG block corrupt");
                        ensure!(s.ss > 0 || c.eobrun == 0 && c.pending.is_empty(), "JPEG block corrupt");
                        list.push(c);
                    }
                    checked.push((row, list));
                }
                heads.extend_from_slice(&side[sp - len..sp]);
                pics.push(Pic::Prog { head: heads.len() - len..heads.len(), first: head, between, mcuy: f.mcuy, at, lens, cuts: checked });
            }
        }
    }
    ensure!(sp == side.len() && total == raw_len, "JPEG block corrupt");
    let mut out = vec![0u8; raw_len];
    for (from, to) in places {
        out[to..to + from.len()].copy_from_slice(&side[from]);
    }
    drop(side);

    // ---- the lanes, decoded side by side, each straight into its pieces of the block
    let shape: Vec<(usize, Vec<usize>)> = pics.iter().map(|p| (p.rows(), p.cut_rows())).collect();
    let lanes = lanes(&shape)?;
    let count = get_uv(packed, &mut pos)? as usize;
    ensure!(count == lanes.len(), "JPEG block corrupt");
    let mut lens = Vec::with_capacity(count);
    for _ in 0..count {
        let rc = get_uv(packed, &mut pos)? as usize;
        let raw = get_uv(packed, &mut pos)? as usize;
        ensure!(rc <= packed.len() && raw <= packed.len(), "JPEG block cut short");
        lens.push((rc, raw));
    }
    let mut streams = Vec::with_capacity(count);
    for (rc, raw) in lens {
        ensure!(packed.len() - pos >= rc + raw, "JPEG block cut short");
        streams.push((&packed[pos..pos + rc], &packed[pos + rc..pos + rc + raw]));
        pos += rc + raw;
    }
    // The pieces of the block each share writes: a sequential picture's run from
    // where its first row starts to where the next share starts (the byte at a cut
    // that is not on a byte boundary is shared, and put together after); a
    // progressive picture's, one in each scan (the byte at a cut is the next share's,
    // which starts with the bits left of it).
    let mut ranges = Vec::new();
    for lane in &lanes {
        for (pi, rows) in lane {
            match &pics[*pi] {
                Pic::Base { mcuy, at, scan_len, cuts, .. } => {
                    let pos = |row: usize| if row == 0 { 0 } else { cuts.iter().find(|c| c.0 == row).map_or(*scan_len, |c| c.1.at) };
                    ranges.push((at + pos(rows.start), if rows.end == *mcuy { at + scan_len } else { at + pos(rows.end) }));
                }
                Pic::Prog { mcuy, at, lens, cuts, .. } => {
                    let state = |row: usize| cuts.iter().find(|c| c.0 == row).map(|c| &c.1);
                    for s in 0..lens.len() {
                        let from = if rows.start == 0 { 0 } else { state(rows.start).ok_or_else(bad)?[s].at };
                        let to = if rows.end == *mcuy { lens[s] } else { state(rows.end).ok_or_else(bad)?[s].at };
                        ranges.push((at[s] + from, at[s] + to));
                    }
                }
            }
        }
    }
    let mut pieces = carve(&mut out, &ranges)?.into_iter();
    let mut work = Vec::with_capacity(lanes.len());
    for (lane, stream) in lanes.iter().zip(streams) {
        let mut shares = Vec::with_capacity(lane.len());
        for (pi, _) in lane {
            let n = match &pics[*pi] {
                Pic::Base { .. } => 1,
                Pic::Prog { lens, .. } => lens.len(),
            };
            shares.push(pieces.by_ref().take(n).collect::<Vec<_>>());
        }
        work.push((lane, stream, shares));
    }
    let start = ScanCut::default();
    let heads = &heads;
    let tails: Vec<Vec<(u32, u8)>> = work
        .into_par_iter()
        .map(|(lane, stream, shares)| -> Result<Vec<(u32, u8)>> {
            let mut rc = UnpackLane::new(stream.0, stream.1);
            let mut model = Model::new();
            let mut tails = Vec::with_capacity(lane.len());
            for ((pi, rows), mut slices) in lane.iter().zip(shares) {
                match &pics[*pi] {
                    Pic::Base { head, mcux, mcuy, restart, cuts, .. } => {
                        let h = &parse_header(&heads[head.clone()])?;
                        let slice = slices.pop().ok_or_else(bad)?;
                        let begin = if rows.start == 0 { Mark { at: 0, bits: 0, pred: [0; 4] } } else { cuts.iter().find(|c| c.0 == rows.start).ok_or_else(bad)?.1 };
                        let len = slice.len();
                        let w = BitWriter { out: Place { buf: slice, pos: 0 }, acc: 0, n: begin.bits as u32 };
                        let mut io = ToHuffman { w, h, pred: begin.pred, most: len + 8 };
                        walk(&mut rc, &mut model, h, &mut io, rows.clone())?;
                        // a picture's end, and a restart, finish the last byte; elsewhere the
                        // next piece does
                        let mut w = io.w;
                        let tail = if rows.end == *mcuy || restarts_at(*mcux, *restart, rows.end) {
                            w.pad();
                            (0, 0)
                        } else {
                            w.flush();
                            (w.n, (w.acc & ((1 << w.n) - 1)) as u8)
                        };
                        ensure!(w.out.pos == len, "JPEG block corrupt");
                        tails.push(tail);
                    }
                    Pic::Prog { head, first, between, mcuy, cuts, .. } => {
                        let (f, scans, q) = prog_headers(&heads[head.clone()], *first, between)?;
                        let (f, scans) = (&f, &scans[..]);
                        let h = &progressive::model_header(f, &q, 0);
                        let state = |row: usize| cuts.iter().find(|c| c.0 == row).map(|c| &c.1);
                        let begin = if rows.start == 0 { None } else { Some(state(rows.start).ok_or_else(bad)?) };
                        let writers = slices.into_iter().enumerate().map(|(s, buf)| ScanWriter::new(Place { buf, pos: 0 }, begin.map_or(&start, |b| &b[s]))).collect();
                        let mut io = progressive::ToScans::new(f, scans, writers);
                        walk(&mut rc, &mut model, h, &mut io, rows.clone())?;
                        let end = if rows.end == *mcuy { None } else { Some(state(rows.end).ok_or_else(bad)?) };
                        for (s, w) in io.w.iter_mut().enumerate() {
                            match end {
                                None => w.finish(&scans[s])?,
                                Some(end) => {
                                    let (got, want) = (w.cut(), &end[s]);
                                    ensure!(got.bits == want.bits && got.tail == want.tail && got.pred == want.pred && got.eobrun == want.eobrun && got.pending == want.pending, "JPEG block corrupt");
                                }
                            }
                            ensure!(w.w.out.pos == w.w.out.buf.len(), "JPEG block corrupt");
                        }
                        tails.push((0, 0));
                    }
                }
            }
            ensure!(!rc.overran(), "JPEG block cut short");
            Ok(tails)
        })
        .collect::<Result<_>>()?;

    // ---- the shared bytes of sequential pictures: the bits the piece before left, at
    // the top
    let mut tails = tails.into_iter().flatten();
    for lane in &lanes {
        for (pi, rows) in lane {
            let tail = tails.next().ok_or_else(bad)?;
            let Pic::Base { mcuy, at, cuts, .. } = &pics[*pi] else { continue };
            if rows.end == *mcuy {
                continue;
            }
            let m = cuts.iter().find(|c| c.0 == rows.end).ok_or_else(bad)?.1;
            ensure!(tail.0 == m.bits as u32, "JPEG block corrupt");
            if tail.0 > 0 {
                let at = at + m.at;
                ensure!(at < raw_len, "JPEG block corrupt");
                out[at] |= tail.1 << (8 - tail.0);
            }
        }
    }
    Ok(out)
}

/// Whether the JPEG file starting `head` is of a kind [`encode`] repacks (sequential
/// or progressive, Huffman coded): `None` if `head` ends before the frame header says.
pub fn repackable(head: &[u8]) -> Option<bool> {
    let mut i = 2;
    loop {
        if head.get(i)? != &0xFF {
            return Some(false);
        }
        let m = *head.get(i + 1)?;
        match m {
            0xFF => i += 1,
            0xC0..=0xC2 => return Some(true),
            0xC3..=0xCF if !matches!(m, 0xC4 | 0xC8 | 0xCC) => return Some(false),
            0xDA | 0xD9 | 0x00 | 0x01 | 0xD0..=0xD8 => return Some(false),
            _ => i += 2 + u16::from_be_bytes([*head.get(i + 2)?, *head.get(i + 3)?]) as usize,
        }
    }
}

/// Baseline JPEG pictures made from coefficients, for tests.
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
            self.next() % n
        }
    }

    /// Huffman tables with every symbol a baseline scan may need, of lengths from 2
    /// to 12 (so that both the quick and the slow way of reading codes are used).
    fn tables() -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut dc_counts = vec![0u8; 16];
        for (len, n) in [(2, 3), (4, 3), (6, 3), (9, 3)] {
            dc_counts[len - 1] = n;
        }
        let dc_vals: Vec<u8> = (0..12).collect();
        let mut ac_vals = vec![0x01, 0x00, 0x02, 0x11, 0x03, 0x21];
        for run in 0..16u8 {
            for size in 1..=10u8 {
                let s = run << 4 | size;
                if !ac_vals.contains(&s) {
                    ac_vals.push(s);
                }
            }
        }
        ac_vals.push(0xF0);
        let mut ac_counts = vec![0u8; 16];
        for (len, n) in [(2, 2), (4, 4), (6, 8), (8, 16), (10, 32), (12, 100)] {
            ac_counts[len - 1] = n;
        }
        assert_eq!(ac_vals.len(), 162);
        (dc_counts, dc_vals, ac_counts, ac_vals)
    }

    fn segment(out: &mut Vec<u8>, marker: u8, body: &[u8]) {
        out.extend_from_slice(&[0xFF, marker]);
        out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(body);
    }

    /// A baseline JPEG picture of `w` x `h` pixels with components sampled `sampling`,
    /// restart markers every `restart` MCUs, made of coefficients that are not zero
    /// about once in `sparse` places.
    pub fn picture(w: u16, h: u16, sampling: &[(u8, u8)], restart: u16, sparse: u32, seed: u64) -> Vec<u8> {
        let mut rng = Rng(seed | 1);
        let mut out = vec![0xFF, 0xD8];
        segment(&mut out, 0xE0, b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0");
        for t in 0..2u8 {
            let mut body = vec![t];
            body.extend((0..64u8).map(|k| 1 + (k * (t + 1)) % 40));
            segment(&mut out, 0xDB, &body);
        }
        let mut sof = vec![8];
        sof.extend_from_slice(&h.to_be_bytes());
        sof.extend_from_slice(&w.to_be_bytes());
        sof.push(sampling.len() as u8);
        for (k, &(sh, sv)) in sampling.iter().enumerate() {
            sof.extend_from_slice(&[k as u8 + 1, sh << 4 | sv, (k > 0) as u8]);
        }
        segment(&mut out, 0xC0, &sof);
        let (dcc, dcv, acc, acv) = tables();
        for (class, counts, vals) in [(0u8, &dcc, &dcv), (1, &acc, &acv)] {
            for id in 0..2u8 {
                let mut body = vec![class << 4 | id];
                body.extend_from_slice(counts);
                body.extend_from_slice(vals);
                segment(&mut out, 0xC4, &body);
            }
        }
        if restart > 0 {
            segment(&mut out, 0xDD, &restart.to_be_bytes());
        }
        let mut sos = vec![sampling.len() as u8];
        for k in 0..sampling.len() {
            let t = (k > 0) as u8;
            sos.extend_from_slice(&[k as u8 + 1, t << 4 | t]);
        }
        sos.extend_from_slice(&[0, 63, 0]);
        segment(&mut out, 0xDA, &sos);
        let head = parse_header(&out).expect("the made header reads");
        assert_eq!(head.len, out.len());
        let mut wr = BitWriter { out: Vec::new(), acc: 0, n: 0 };
        let mut pred = [0i32; 4];
        let mut dc = [0i32; 4];
        for mcu in 0..head.mcux * head.mcuy {
            if head.restart > 0 && mcu > 0 && mcu % head.restart == 0 {
                wr.restart((mcu / head.restart - 1) as u32);
                pred = [0; 4];
            }
            for (si, sc) in head.comps.iter().enumerate() {
                for _ in 0..sc.h * sc.v {
                    let mut c = [0i16; 64];
                    dc[si] = (dc[si] + rng.below(61) as i32 - 30).clamp(-1000, 1000);
                    c[0] = dc[si] as i16;
                    for k in 1..64 {
                        if rng.below(sparse + k as u32 / 4) == 0 {
                            let big = if rng.below(50) == 0 { 1023 } else { 1 + 12 / (1 + k as u32 / 8) };
                            let m = 1 + rng.below(big) as i16;
                            c[ZIGZAG[k] as usize] = if rng.below(2) == 0 { m } else { -m };
                        }
                    }
                    let (d, a) = (head.dc[sc.dc].as_ref().unwrap(), head.ac[sc.ac].as_ref().unwrap());
                    encode_block(&mut wr, d, a, &mut pred[si], &c).unwrap();
                }
            }
        }
        wr.pad();
        out.extend_from_slice(&wr.out);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    /// An AC table for progressive scans: also runs of ends of blocks.
    fn progressive_ac() -> (Vec<u8>, Vec<u8>) {
        let mut vals: Vec<u8> = vec![0x01, 0x00, 0x02, 0x11, 0x10, 0x03];
        for s in (0..15u8).map(|r| r << 4).chain([0xF0]).chain((0..16u8).flat_map(|r| (1..=10u8).map(move |z| r << 4 | z))) {
            if !vals.contains(&s) {
                vals.push(s);
            }
        }
        let mut counts = vec![0u8; 16];
        for (len, n) in [(2, 2), (4, 4), (6, 8), (8, 16), (10, 32), (12, 114)] {
            counts[len - 1] = n;
        }
        assert_eq!(vals.len(), 176);
        (counts, vals)
    }

    /// A progressive JPEG picture, laid out like [`picture`], in libjpeg's usual
    /// scans (DC in one scan of all components, or `dc_apart` in one scan each), with
    /// optimised tables before every scan, as libjpeg writes them.
    pub fn progressive(w: u16, h: u16, sampling: &[(u8, u8)], restart: u16, sparse: u32, seed: u64, dc_apart: bool) -> Vec<u8> {
        use progressive::{Parser, ScanCut, ScanWriter};
        let mut rng = Rng(seed | 1);
        let mut out = vec![0xFF, 0xD8];
        segment(&mut out, 0xE0, b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0");
        for t in 0..2u8 {
            let mut body = vec![t];
            body.extend((0..64u8).map(|k| 1 + (k * (t + 1)) % 40));
            segment(&mut out, 0xDB, &body);
        }
        let mut sof = vec![8];
        sof.extend_from_slice(&h.to_be_bytes());
        sof.extend_from_slice(&w.to_be_bytes());
        sof.push(sampling.len() as u8);
        for (k, &(sh, sv)) in sampling.iter().enumerate() {
            sof.extend_from_slice(&[k as u8 + 1, sh << 4 | sv, (k > 0) as u8]);
        }
        segment(&mut out, 0xC2, &sof);
        if restart > 0 {
            segment(&mut out, 0xDD, &restart.to_be_bytes());
        }
        let nc = sampling.len();
        let all: Vec<usize> = (0..nc).collect();
        let mut script: Vec<(Vec<usize>, u8, u8, u8, u8)> = Vec::new();
        if dc_apart {
            script.extend((0..nc).map(|c| (vec![c], 0, 0, 0, 1)));
        } else {
            script.push((all.clone(), 0, 0, 0, 1));
        }
        script.push((vec![0], 1, 5, 0, 2));
        script.extend((1..nc).map(|c| (vec![c], 1, 63, 0, 1)));
        script.push((vec![0], 6, 63, 0, 2));
        script.push((vec![0], 1, 63, 2, 1));
        script.push((all, 0, 0, 1, 0));
        script.extend((1..nc).map(|c| (vec![c], 1, 63, 1, 0)));
        script.push((vec![0], 1, 63, 1, 0));
        let (dcc, dcv, _, _) = tables();
        let (acc, acv) = progressive_ac();
        let mut parser = Parser::default();
        let mut grid: Option<Vec<Vec<([i16; 64], u64)>>> = None;
        for (k, (comps, ss, se, ah, al)) in script.into_iter().enumerate() {
            let start = if k == 0 { 0 } else { out.len() };
            for (class, counts, vals) in [(0u8, &dcc, &dcv), (1, &acc, &acv)] {
                for id in 0..2u8 {
                    let mut body = vec![class << 4 | id];
                    body.extend_from_slice(counts);
                    body.extend_from_slice(vals);
                    segment(&mut out, 0xC4, &body);
                }
            }
            let mut sos = vec![comps.len() as u8];
            for &c in &comps {
                let t = (c > 0) as u8;
                sos.extend_from_slice(&[c as u8 + 1, t << 4 | t]);
            }
            sos.extend_from_slice(&[ss, se, ah << 4 | al]);
            segment(&mut out, 0xDA, &sos);
            let (def, n) = parser.next(&out[start..], k == 0).unwrap().unwrap();
            assert_eq!(start + n, out.len());
            let f = parser.frame().unwrap().clone();
            let grid = grid.get_or_insert_with(|| {
                f.comps
                    .iter()
                    .map(|c| {
                        let mut dc = 0i32;
                        (0..c.gw * c.gh)
                            .map(|_| {
                                let mut b = [0i16; 64];
                                dc = (dc + rng.below(61) as i32 - 30).clamp(-1000, 1000);
                                b[0] = dc as i16;
                                for k in 1..64 {
                                    if rng.below(sparse + k as u32 / 4) == 0 {
                                        let big = if rng.below(50) == 0 { 1023 } else { 1 + 12 / (1 + k as u32 / 8) };
                                        let m = 1 + rng.below(big) as i16;
                                        b[ZIGZAG[k] as usize] = if rng.below(2) == 0 { m } else { -m };
                                    }
                                }
                                (b, progressive::nonzero(&b))
                            })
                            .collect()
                    })
                    .collect()
            });
            let mut sw = ScanWriter::new(Vec::new(), &ScanCut::default());
            let get = |ci: usize, bx: usize, by: usize| &grid[ci][by * f.comps[ci].gw + bx];
            for r in 0..f.mcuy {
                sw.row(&f, &def, r, &get).unwrap();
            }
            sw.finish(&def).unwrap();
            out.extend_from_slice(&sw.w.out);
        }
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::sample::*;
    use super::*;

    fn round_trip(data: &[u8]) -> Vec<u8> {
        let packed = encode(data).unwrap();
        assert_eq!(decode(&packed, data.len()).unwrap(), data, "round trip");
        packed
    }

    /// How many lanes a packed block has.
    fn lane_count(packed: &[u8]) -> usize {
        let mut pos = 1;
        let _ = get_uv(packed, &mut pos).unwrap();
        let stored = get_uv(packed, &mut pos).unwrap() as usize;
        let side = if stored == 0 { get_uv(&packed[1..], &mut 0).unwrap() as usize } else { stored };
        pos += side;
        get_uv(packed, &mut pos).unwrap() as usize
    }

    #[test]
    fn pictures_of_every_layout_come_back() {
        let layouts: [&[(u8, u8)]; 7] = [&[(1, 1)], &[(2, 2)], &[(2, 2), (1, 1), (1, 1)], &[(2, 1), (1, 1), (1, 1)], &[(1, 2), (1, 1), (1, 1)], &[(1, 1), (1, 1), (1, 1)], &[(1, 1), (2, 1), (1, 1), (1, 2)]];
        let mut seed = 1;
        for layout in layouts {
            for (w, h) in [(1, 1), (8, 8), (37, 29), (300, 17), (16, 130)] {
                for restart in [0, 1, 7] {
                    seed += 1;
                    let p = picture(w, h, layout, restart, 6, seed);
                    let head = parse_header(&p).unwrap();
                    let (len, _) = verify(&p, &head, true).unwrap();
                    assert_eq!(head.len + len + 2, p.len(), "{layout:?} {w}x{h} restart {restart}");
                    let packed = round_trip(&p);
                    if p.len() > 4000 {
                        assert!(packed.len() < p.len(), "{layout:?} {w}x{h}: {} -> {}", p.len(), packed.len());
                    }
                }
            }
        }
    }

    #[test]
    fn progressive_pictures_of_every_layout_come_back() {
        let layouts: [&[(u8, u8)]; 6] = [&[(1, 1)], &[(2, 2)], &[(2, 2), (1, 1), (1, 1)], &[(2, 1), (1, 1), (1, 1)], &[(1, 2), (1, 1), (1, 1)], &[(1, 1), (2, 1), (1, 1), (1, 2)]];
        let mut seed = 100;
        for layout in layouts {
            for (w, h) in [(1, 1), (8, 8), (37, 29), (300, 17), (16, 130)] {
                for restart in [0, 1, 7] {
                    for dc_apart in [false, true] {
                        seed += 1;
                        let p = progressive(w, h, layout, restart, 6, seed, dc_apart);
                        let prog = progressive::parse(&p).unwrap();
                        progressive::verify(&p, &prog, true).unwrap();
                        assert_eq!(prog.end + 2, p.len(), "{layout:?} {w}x{h} restart {restart}");
                        let packed = round_trip(&p);
                        if p.len() > 4000 {
                            assert!(packed.len() < p.len(), "{layout:?} {w}x{h}: {} -> {}", p.len(), packed.len());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn big_progressive_pictures_are_cut_into_lanes() {
        // alone, with and without restarts, and among sequential pictures, which lanes
        // run into and out of
        for restart in [0, 5] {
            let p = progressive(1400, 1400, &[(1, 1), (1, 1), (1, 1)], restart, 1, 177 + restart as u64, false);
            assert!(p.len() > LANE_BYTES * 3 / 2, "{}", p.len());
            let packed = round_trip(&p);
            assert!(lane_count(&packed) >= 2, "{} lanes", lane_count(&packed));
        }
        let mut mixed = Vec::new();
        for k in 0..14 {
            let (w, h) = (600 + 8 * k, 500);
            mixed.extend_from_slice(&if k % 2 == 0 { progressive(w, h, &[(2, 2), (1, 1), (1, 1)], 0, 1, 50 + k as u64, k % 4 == 0) } else { picture(w, h, &[(2, 2), (1, 1), (1, 1)], 0, 1, 50 + k as u64) });
            mixed.extend_from_slice(b"between pictures");
        }
        assert!(mixed.len() > LANE_BYTES * 3 / 2, "{}", mixed.len());
        let packed = round_trip(&mixed);
        assert!(lane_count(&packed) >= 2);
        assert!(packed.len() < mixed.len() * 9 / 10);
    }

    #[test]
    fn progressive_pictures_that_cannot_be_redone_stay_as_they_are() {
        let good = progressive(64, 48, &[(2, 2), (1, 1), (1, 1)], 0, 4, 9, false);
        let scans: Vec<usize> = good.windows(2).enumerate().filter(|(_, w)| w == &[0xFF, 0xDA]).map(|(i, _)| i).collect();
        let mut parts: Vec<Vec<u8>> = Vec::new();
        parts.push(good.clone());
        // cut short in its third scan: the first two are a picture of their own
        parts.push(good[..scans[2] + 30].to_vec());
        // a scan's bytes changed: decodes to something else, or not at all
        let mut changed = good.clone();
        changed[scans[4] + 20] ^= 0x10;
        parts.push(changed);
        parts.push(good.clone());
        let data = parts.concat();
        round_trip(&data);
        for cut in [scans[1], scans[1] + 1, scans[3] - 1, good.len() - 2] {
            round_trip(&good[..cut]);
        }
        // a frame far bigger than its few bytes of scans could ever fill
        let sof = good.windows(2).position(|w| w == [0xFF, 0xC2]).unwrap();
        let mut huge = good.clone();
        huge[sof + 5..sof + 9].copy_from_slice(&[0xEA, 0x60, 0xEA, 0x60]);
        let p = progressive::parse(&huge).unwrap();
        let err = progressive::bounded(&p.frame, &p.scans, p.at.iter().map(|a| a.1).sum()).err().unwrap();
        assert!(err.to_string().contains("too big"), "{err}");
        assert_eq!(lane_count(&round_trip(&huge)), 0);
    }

    #[test]
    fn headers_that_lead_nowhere_are_read_once() {
        // each start of a file is a segment of the one before: read from each start,
        // the search would take as long as the square of their number
        let mut data = vec![0xFF, 0xD8];
        for _ in 0..200_000 {
            data.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x04, 0xFF, 0xD8]);
        }
        let started = std::time::Instant::now();
        assert_eq!(lane_count(&round_trip(&data)), 0);
        assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
    }

    #[test]
    fn big_pictures_are_cut_into_lanes() {
        // one picture of a few lanes, with and without restarts, and a run of smaller
        // ones that lanes start between
        for restart in [0, 5] {
            let p = picture(1400, 1400, &[(1, 1), (1, 1), (1, 1)], restart, 1, 77 + restart as u64);
            assert!(p.len() > LANE_BYTES * 3 / 2, "{}", p.len());
            let packed = round_trip(&p);
            assert!(lane_count(&packed) >= 2, "{} lanes", lane_count(&packed));
        }
        let mut many = Vec::new();
        for k in 0..12 {
            many.extend_from_slice(&picture(600 + 8 * k, 500, &[(2, 2), (1, 1), (1, 1)], 0, 1, 5 + k as u64));
        }
        assert!(many.len() > LANE_BYTES * 3 / 2, "{}", many.len());
        let packed = round_trip(&many);
        assert!(lane_count(&packed) >= 2);
    }

    #[test]
    fn what_cannot_be_redone_stays_as_it_is() {
        let good = picture(64, 48, &[(2, 2), (1, 1), (1, 1)], 0, 4, 9);
        let mut parts: Vec<Vec<u8>> = Vec::new();
        parts.push(b"some bytes before\xFF\xD8\xFF and a false start".to_vec());
        parts.push(good.clone());
        // cut short in its scan
        parts.push(good[..good.len() - 40].to_vec());
        parts.push(b"between".to_vec());
        // padded with zeros instead of ones: decodes, but writes back differently
        let mut zeros = good.clone();
        let end = zeros.len() - 3;
        zeros[end] &= 0xF0;
        parts.push(zeros);
        // progressive
        let mut prog = good.clone();
        let at = prog.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        prog[at + 1] = 0xC2;
        parts.push(prog);
        parts.push(good.clone());
        parts.push(b"\xFF\xD8".to_vec());
        let data = parts.concat();
        round_trip(&data);
        for d in [&b""[..], b"\xFF", b"\xFF\xD8\xFF", &good[..good.len() / 2]] {
            round_trip(d);
        }
        let mut noise = vec![0u8; 100_000];
        let mut rng = Rng(3);
        noise.iter_mut().for_each(|b| *b = rng.next() as u8);
        round_trip(&noise);
    }

    #[test]
    fn damaged_blocks_fail_without_harm() {
        let mut data = picture(120, 90, &[(2, 1), (1, 1), (1, 1)], 3, 4, 21);
        data.extend_from_slice(&picture(700, 600, &[(1, 1)], 0, 2, 22));
        data.extend_from_slice(&progressive(900, 700, &[(2, 2), (1, 1), (1, 1)], 4, 2, 23, false));
        let packed = encode(&data).unwrap();
        let mut rng = Rng(99);
        for round in 0..300 {
            let mut bad = packed.clone();
            match round % 3 {
                0 => {
                    let i = rng.below(bad.len() as u32) as usize;
                    bad[i] ^= 1 << rng.below(8);
                }
                1 => bad.truncate(rng.below(bad.len() as u32) as usize),
                _ => {
                    // the side stream's start, where the tables are
                    let i = 1 + rng.below(40.min(bad.len() as u32 - 1)) as usize;
                    bad[i] = rng.next() as u8;
                }
            }
            if let Ok(out) = decode(&bad, data.len()) {
                assert_eq!(out.len(), data.len());
            }
        }
        assert!(decode(&packed, data.len() + 1).is_err());
        assert!(decode(&packed, data.len() - 1).is_err());
    }

    #[test]
    fn the_kind_of_picture_is_read_from_its_start() {
        let p = picture(16, 16, &[(1, 1)], 0, 4, 1);
        assert_eq!(repackable(&p), Some(true));
        assert_eq!(repackable(&p[..20]), None);
        let mut prog = p.clone();
        let at = prog.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        prog[at + 1] = 0xC2;
        assert_eq!(repackable(&prog), Some(true));
        let mut arith = p.clone();
        arith[at + 1] = 0xC9;
        assert_eq!(repackable(&arith), Some(false));
        assert_eq!(repackable(b"\xFF\xD8\x00"), Some(false));
    }
}
