//! Progressive JPEG pictures.
//!
//! A progressive picture holds its coefficients in several scans: first the DC of
//! every block (often only its top bits), then bands of AC coefficients one component
//! at a time, then the lower bits of all of them, each scan with Huffman tables of its
//! own. No grid of the whole picture is kept: the scans are read side by side, a row
//! of MCUs at a time (each scan adding its bits to what the ones before it put in
//! that row), and written again the same way, as libjpeg (and libjpeg-turbo, mozjpeg)
//! writes them: only a picture that comes back byte for byte is repacked. Its blocks
//! are then coded like a sequential picture's, in rows of MCUs.
//!
//! When unpacking, as soon as a row of MCUs is decoded, the part of every scan that
//! holds that row is written, each scan into its own place in the output. What a
//! scan's writer carries from one row to the next (the bits of an unfinished byte, DC
//! predictions, a run of empty blocks still to be written and the correction bits held
//! back with it) is stored where a lane starts, so that lanes can start anywhere; when
//! packing, a lane starts each scan's reader where verifying left it.

use super::*;

/// A component of a progressive frame.
#[derive(Clone)]
pub(super) struct FComp {
    id: u8,
    /// blocks of it in one MCU (1 by 1 in a frame of one component)
    pub h: usize,
    pub v: usize,
    tq: usize,
    /// blocks across and down that a scan of this component alone covers
    pub bw: usize,
    pub bh: usize,
    /// blocks across and down in the frame's grid of MCUs
    pub gw: usize,
    pub gh: usize,
}

#[derive(Clone)]
pub(super) struct Frame {
    pub comps: Vec<FComp>,
    pub mcux: usize,
    pub mcuy: usize,
}

/// One scan: which components, which coefficients, which bits, which tables.
pub(super) struct ScanDef {
    /// frame components, in the scan's order
    pub comps: Vec<usize>,
    pub ss: usize,
    pub se: usize,
    pub ah: u32,
    pub al: u32,
    pub restart: usize,
    /// per component of the scan: the tables it uses (`None` where it needs none)
    dc: Vec<Option<Huff>>,
    ac: Vec<Option<Huff>>,
}

impl ScanDef {
    /// True for the first scan of DC values, the one kind that keeps predictions.
    pub fn predicts(&self) -> bool {
        self.ss == 0 && self.ah == 0
    }
}

/// What has been read of a picture's headers so far.
#[derive(Default)]
pub(super) struct Parser {
    frame: Option<Frame>,
    quant: [Option<[i64; 64]>; 4],
    dc: [Option<Huff>; 4],
    ac: [Option<Huff>; 4],
    restart: usize,
    /// quantizers of the frame's components, as the first scan found them
    pub q: Vec<[i64; 64]>,
}

impl Parser {
    /// Read the marker segments at the start of `d` up to the end of a scan's header
    /// (`first`: `d` is the start of the picture, with its SOI marker): the scan and
    /// the bytes read, or `None` at the end of the picture (EOI).
    pub fn next(&mut self, d: &[u8], first: bool) -> Result<Option<(ScanDef, usize)>> {
        let mut i = 0;
        if first {
            ensure!(d.starts_with(&[0xFF, 0xD8]), "not a JPEG file");
            i = 2;
        }
        loop {
            ensure!(d.get(i) == Some(&0xFF), "bad marker");
            let m = *d.get(i + 1).ok_or_else(|| anyhow::anyhow!("header cut short"))?;
            if m == 0xFF {
                i += 1;
                continue;
            }
            if m == 0xD9 && !first {
                return Ok(None);
            }
            ensure!(!matches!(m, 0x00 | 0x01 | 0xD0..=0xD9), "unexpected marker");
            let n = u16::from_be_bytes([*d.get(i + 2).unwrap_or(&0), *d.get(i + 3).unwrap_or(&0)]) as usize;
            ensure!(n >= 2 && i + 2 + n <= d.len(), "header cut short");
            let seg = &d[i + 4..i + 2 + n];
            match m {
                0xC2 => {
                    ensure!(first && self.frame.is_none() && seg.len() >= 6, "bad frame");
                    let (height, width, nc) = (u16::from_be_bytes([seg[1], seg[2]]) as usize, u16::from_be_bytes([seg[3], seg[4]]) as usize, seg[5] as usize);
                    ensure!(seg[0] == 8 && height > 0 && width > 0 && (1..=4).contains(&nc) && seg.len() >= 6 + 3 * nc, "unsupported frame");
                    let raw: Vec<(u8, usize, usize, usize)> = (0..nc).map(|k| (seg[6 + 3 * k], (seg[7 + 3 * k] >> 4) as usize, (seg[7 + 3 * k] & 15) as usize, seg[8 + 3 * k] as usize)).collect();
                    ensure!(raw.iter().all(|&(_, h, v, t)| (1..=4).contains(&h) && (1..=4).contains(&v) && t < 4), "bad sampling");
                    ensure!((0..nc).all(|k| !raw[..k].iter().any(|c| c.0 == raw[k].0)), "component listed twice");
                    let hmax = raw.iter().map(|c| c.1).max().unwrap();
                    let vmax = raw.iter().map(|c| c.2).max().unwrap();
                    let (mcux, mcuy) = (width.div_ceil(8 * hmax), height.div_ceil(8 * vmax));
                    let comps: Vec<FComp> = raw
                        .iter()
                        .map(|&(id, h, v, tq)| {
                            let (bw, bh) = ((width * h).div_ceil(hmax).div_ceil(8), (height * v).div_ceil(vmax).div_ceil(8));
                            if nc == 1 { FComp { id, h: 1, v: 1, tq, bw, bh, gw: bw, gh: bh } } else { FComp { id, h, v, tq, bw, bh, gw: mcux * h, gh: mcuy * v } }
                        })
                        .collect();
                    let (mcux, mcuy) = if nc == 1 { (comps[0].bw, comps[0].bh) } else { (mcux, mcuy) };
                    self.frame = Some(Frame { comps, mcux, mcuy });
                }
                0xC0 | 0xC1 | 0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => bail!("not a progressive JPEG"),
                0xC4 => read_dht(seg, &mut self.dc, &mut self.ac)?,
                0xDB => read_dqt(seg, &mut self.quant)?,
                0xDD => {
                    ensure!(seg.len() >= 2, "bad restart interval");
                    self.restart = u16::from_be_bytes([seg[0], seg[1]]) as usize;
                }
                0xDC => bail!("height given after the scan"),
                0xDA => {
                    let f = self.frame.as_ref().ok_or_else(|| anyhow::anyhow!("scan before frame"))?;
                    let ns = *seg.first().unwrap_or(&0) as usize;
                    ensure!((1..=4).contains(&ns) && seg.len() >= 1 + 2 * ns + 3, "bad scan");
                    let (ss, se, a) = (seg[1 + 2 * ns] as usize, seg[2 + 2 * ns] as usize, seg[3 + 2 * ns]);
                    let (ah, al) = ((a >> 4) as u32, (a & 15) as u32);
                    ensure!(ss <= se && se <= 63 && (ss == 0) == (se == 0) && (ss == 0 || ns == 1) && ah <= 13 && al <= 13, "unsupported scan");
                    let (mut comps, mut dc, mut ac) = (Vec::new(), Vec::new(), Vec::new());
                    for k in 0..ns {
                        let (id, tables) = (seg[1 + 2 * k], seg[2 + 2 * k]);
                        let ci = f.comps.iter().position(|c| c.id == id).ok_or_else(|| anyhow::anyhow!("unknown component"))?;
                        ensure!(!comps.contains(&ci), "component listed twice");
                        comps.push(ci);
                        let (td, ta) = ((tables >> 4) as usize, (tables & 15) as usize);
                        ensure!(td < 4 && ta < 4, "bad table");
                        dc.push(if ss == 0 && ah == 0 { Some(self.dc[td].clone().ok_or_else(|| anyhow::anyhow!("missing Huffman table"))?) } else { None });
                        ac.push(if ss > 0 { Some(self.ac[ta].clone().ok_or_else(|| anyhow::anyhow!("missing Huffman table"))?) } else { None });
                    }
                    if self.q.is_empty() {
                        for c in &f.comps {
                            self.q.push(self.quant[c.tq].ok_or_else(|| anyhow::anyhow!("missing quantization table"))?);
                        }
                    }
                    return Ok(Some((ScanDef { comps, ss, se, ah, al, restart: self.restart, dc, ac }, i + 2 + n)));
                }
                _ => {}
            }
            i += 2 + n;
        }
    }

    pub fn frame(&self) -> Result<&Frame> {
        self.frame.as_ref().ok_or_else(|| anyhow::anyhow!("no frame"))
    }
}

/// The model's view of a progressive picture: one scan of all components in MCUs.
pub(super) fn model_header(f: &Frame, q: &[[i64; 64]], len: usize) -> Header {
    let comps = f
        .comps
        .iter()
        .zip(q)
        .enumerate()
        .map(|(i, (c, q))| ScanComp { bw: c.gw, bh: c.gh, h: c.h, v: c.v, dc: 0, ac: 0, model: (i > 0) as usize, inv: q.map(|q| 1.0 / (BASIS[0][0] * q) as f64), at: Edges::of(q) })
        .collect();
    Header { len, mcux: f.mcux, mcuy: f.mcuy, restart: 0, comps, dc: Default::default(), ac: Default::default() }
}

/// A progressive picture found in a block, as packing sees it.
pub(super) struct Prog {
    pub frame: Frame,
    pub scans: Vec<ScanDef>,
    /// where each scan's entropy-coded bytes start, from the picture's start, and how
    /// many there are
    pub at: Vec<(usize, usize)>,
    /// bytes of the header, up to the end of the first scan's header
    pub head: usize,
    /// where the last scan ends
    pub end: usize,
}

/// Most scans a picture may have (libjpeg's own scripts use 10 or so).
const MAX_SCANS: usize = 256;

/// Whether a picture's scans are worth the work for their `bytes` of entropy-coded
/// data: the blocks they visit, and those the model walks (every component's, scan
/// or not), and the rows of MCUs times the scans, within what pictures take. (A few
/// bytes can say "nothing here" for any number of blocks.)
pub(super) fn bounded(f: &Frame, scans: &[ScanDef], bytes: usize) -> Result<()> {
    let visits: usize = scans.iter().map(|s| s.comps.iter().map(|&c| if s.comps.len() == 1 { f.comps[c].bw * f.comps[c].bh } else { f.comps[c].gw * f.comps[c].gh }).sum::<usize>()).sum();
    let walked: usize = f.comps.iter().map(|c| c.gw * c.gh).sum();
    ensure!(visits + walked <= (1 << 24) + 64 * bytes && scans.len() * f.mcuy <= (1 << 17) + bytes / 64, "picture too big for its scans");
    Ok(())
}

/// A picture's frame, scans and quantizers again, from its header (up to the end of
/// the first scan's header) and what comes between one scan and the next, each of
/// which must read exactly.
pub(super) fn headers<'d>(head: &'d [u8], between: impl IntoIterator<Item = &'d [u8]>) -> Result<(Frame, Vec<ScanDef>, Vec<[i64; 64]>)> {
    let mut p = Parser::default();
    let (s0, n) = p.next(head, true)?.ok_or_else(|| anyhow::anyhow!("no scan"))?;
    ensure!(n == head.len(), "header does not end at its scan");
    let mut scans = vec![s0];
    for b in between {
        let (s, n) = p.next(b, false)?.ok_or_else(|| anyhow::anyhow!("no scan"))?;
        ensure!(n == b.len(), "header does not end at its scan");
        scans.push(s);
    }
    Ok((p.frame()?.clone(), scans, p.q))
}

/// Find the scans of the progressive picture at the start of `d`. The picture ends
/// with its last scan that reads: what follows (EOI) is not part of it. (Whether it is
/// worth the work is for [`bounded`] to say.)
pub(super) fn parse(d: &[u8]) -> Result<Prog> {
    let mut p = Parser::default();
    let (s0, head) = p.next(d, true)?.ok_or_else(|| anyhow::anyhow!("no scan"))?;
    let mut scans = vec![s0];
    let mut at = Vec::new();
    let mut pos = head;
    loop {
        let len = scan_end(&d[pos..]);
        at.push((pos, len));
        pos += len;
        if scans.len() == MAX_SCANS {
            break;
        }
        match p.next(&d[pos..], false) {
            Ok(Some((s, n))) => {
                scans.push(s);
                pos += n;
            }
            _ => break,
        }
    }
    let frame = p.frame()?.clone();
    Ok(Prog { frame, scans, at, head, end: pos })
}

/// Visit the blocks of row `r` of MCUs that scan `s` holds, in its order: (number of
/// the MCU in the scan, first block of its MCU, component of the scan, block across,
/// block down).
fn each_block(f: &Frame, s: &ScanDef, r: usize, mut visit: impl FnMut(usize, bool, usize, usize, usize) -> Result<()>) -> Result<()> {
    if s.comps.len() == 1 {
        // one component: its own blocks in rows, one block an MCU
        let c = &f.comps[s.comps[0]];
        for by in r * c.v..((r + 1) * c.v).min(c.bh) {
            for bx in 0..c.bw {
                visit(by * c.bw + bx, true, 0, bx, by)?;
            }
        }
    } else {
        for mx in 0..f.mcux {
            let mut first = true;
            for (si, &ci) in s.comps.iter().enumerate() {
                let c = &f.comps[ci];
                for yy in 0..c.v {
                    for xx in 0..c.h {
                        visit(r * f.mcux + mx, first, si, mx * c.h + xx, r * c.v + yy)?;
                        first = false;
                    }
                }
            }
        }
    }
    Ok(())
}

/// True if MCU `mcu` of scan `s` starts with a restart marker.
#[inline(always)]
fn restarts(s: &ScanDef, mcu: usize, first: bool) -> bool {
    s.restart > 0 && first && mcu > 0 && mcu % s.restart == 0
}

/// The blocks of one row of MCUs: per frame component, its rows of blocks in it, and
/// for each block which of its coefficients are not zero (a bit for each, in zigzag
/// order), so that scans can go from one to the next.
pub(super) struct Band(Vec<Vec<([i16; 64], u64)>>);

/// The bits of positions `from..=to` (in zigzag order).
#[inline(always)]
fn span(from: usize, to: usize) -> u64 {
    (u64::MAX >> (63 - to)) & (u64::MAX << from)
}

/// Which coefficients of a block are not zero, a bit for each in zigzag order.
#[inline(always)]
pub(super) fn nonzero(c: &[i16; 64]) -> u64 {
    let mut m = 0u64;
    for (k, &z) in ZIGZAG.iter().enumerate() {
        m |= ((c[z as usize] != 0) as u64) << k;
    }
    m
}

impl Band {
    pub fn new(f: &Frame) -> Band {
        Band(f.comps.iter().map(|c| vec![([0i16; 64], 0); c.v * c.gw]).collect())
    }
    #[inline(always)]
    pub fn at(&self, f: &Frame, ci: usize, bx: usize, by: usize) -> &([i16; 64], u64) {
        let c = &f.comps[ci];
        &self.0[ci][(by % c.v) * c.gw + bx]
    }
    #[inline(always)]
    fn at_mut(&mut self, f: &Frame, ci: usize, bx: usize, by: usize) -> &mut ([i16; 64], u64) {
        let c = &f.comps[ci];
        &mut self.0[ci][(by % c.v) * c.gw + bx]
    }
    fn clear(&mut self) {
        self.0.iter_mut().for_each(|b| b.fill(([0; 64], 0)));
    }
}

/// Reads one scan, a row of MCUs at a time: the rows of all scans are read in step,
/// each scan adding to what the ones before it put in the band.
#[derive(Clone)]
pub(super) struct ScanReader<'a> {
    r: BitReader<'a>,
    pred: [i32; 4],
    eobrun: u32,
}

impl<'a> ScanReader<'a> {
    pub fn new(d: &'a [u8]) -> Self {
        ScanReader { r: BitReader::new(d), pred: [0; 4], eobrun: 0 }
    }

    /// Where the scan's entropy-coded bytes end.
    pub fn end(mut self) -> Result<usize> {
        self.r.align()
    }

    /// Read row `row` of MCUs of scan `s` into the band.
    pub fn row(&mut self, f: &Frame, s: &ScanDef, row: usize, band: &mut Band) -> Result<()> {
        let (p1, m1) = (1i32 << s.al, -1i32 << s.al);
        let ScanReader { r, pred, eobrun } = self;
        each_block(f, s, row, |mcu, first, si, bx, by| {
            if restarts(s, mcu, first) {
                r.restart((mcu / s.restart - 1) as u32)?;
                (*pred, *eobrun) = ([0; 4], 0);
            }
            let (c, nz) = band.at_mut(f, s.comps[si], bx, by);
            if s.ss == 0 {
                if s.ah == 0 {
                    let t = r.symbol(s.dc[si].as_ref().unwrap())? as u32;
                    ensure!(t <= 11, "bad DC value");
                    let v = pred[si] + extend(r.bits(t), t);
                    ensure!((v << s.al).abs() <= 2047, "DC value out of range");
                    pred[si] = v;
                    c[0] = (v << s.al) as i16;
                } else if r.bits(1) == 1 {
                    c[0] |= p1 as i16;
                }
            } else if s.ah == 0 {
                if *eobrun > 0 {
                    *eobrun -= 1;
                } else {
                    let ac = s.ac[0].as_ref().unwrap();
                    let mut k = s.ss;
                    while k <= s.se {
                        let sym = r.symbol(ac)? as u32;
                        let (run, t) = (sym >> 4, sym & 15);
                        if t > 0 {
                            k += run as usize;
                            ensure!(k <= s.se && t <= 10, "bad AC value");
                            let v = extend(r.bits(t), t) << s.al;
                            ensure!(v.abs() <= 1023, "AC value out of range");
                            c[ZIGZAG[k] as usize] = v as i16;
                            *nz |= 1 << k;
                            k += 1;
                        } else if run == 15 {
                            k += 16;
                        } else {
                            *eobrun = (1 << run) + r.bits(run) - 1;
                            break;
                        }
                    }
                }
            } else {
                // a bit more of each coefficient that is not zero, and the ones that
                // become so (which are 1 at this bit), as libjpeg reads them
                let ac = s.ac[0].as_ref().unwrap();
                let mut k = s.ss;
                let refine = |r: &mut BitReader, x: &mut i16| {
                    if *x != 0 && r.bits(1) == 1 && (*x as i32 & p1) == 0 {
                        *x = (*x as i32 + if *x >= 0 { p1 } else { m1 }) as i16;
                    }
                };
                if *eobrun == 0 {
                    while k <= s.se {
                        let sym = r.symbol(ac)? as u32;
                        let (mut run, t) = ((sym >> 4) as i32, sym & 15);
                        let mut val = 0;
                        if t != 0 {
                            ensure!(t == 1, "bad refinement");
                            val = if r.bits(1) == 1 { p1 } else { m1 };
                        } else if run != 15 {
                            *eobrun = (1 << run) + r.bits(run as u32);
                            break;
                        }
                        while k <= s.se {
                            let x = &mut c[ZIGZAG[k] as usize];
                            if *x != 0 {
                                refine(r, x);
                            } else {
                                run -= 1;
                                if run < 0 {
                                    break;
                                }
                            }
                            k += 1;
                        }
                        if t != 0 {
                            ensure!(k <= s.se, "bad refinement");
                            c[ZIGZAG[k] as usize] = val as i16;
                            *nz |= 1 << k;
                        }
                        k += 1;
                    }
                }
                if *eobrun > 0 {
                    // (only the ones not zero take a bit)
                    let mut left = if k <= s.se { *nz & span(k, s.se) } else { 0 };
                    while left != 0 {
                        refine(r, &mut c[ZIGZAG[left.trailing_zeros() as usize] as usize]);
                        left &= left - 1;
                    }
                    *eobrun -= 1;
                }
            }
            ensure!(r.fake <= 8, "scan cut short");
            Ok(())
        })
    }
}

/// Where a scan's writer is at the start of a row of MCUs.
#[derive(Clone, Default, PartialEq)]
pub(super) struct ScanCut {
    /// bytes written so far
    pub at: usize,
    /// bits of the next byte, and their value
    pub bits: u8,
    pub tail: u8,
    pub pred: [i32; 4],
    /// blocks with nothing more to say, not yet written, and the correction bits
    /// held back with them
    pub eobrun: u32,
    pub pending: Vec<u8>,
}

/// Correction bits libjpeg holds back before it writes a run of ends of blocks.
const MAX_PENDING: usize = 1000 - 64 + 1;

/// Writes the scans of a progressive picture, row by row, as libjpeg does.
pub(super) struct ScanWriter<O: Sink> {
    pub w: BitWriter<O>,
    pred: [i32; 4],
    eobrun: u32,
    pending: Vec<u8>,
}

impl<O: Sink> ScanWriter<O> {
    pub fn new(out: O, cut: &ScanCut) -> Self {
        ScanWriter { w: BitWriter { out, acc: cut.tail as u64, n: cut.bits as u32 }, pred: cut.pred, eobrun: cut.eobrun, pending: cut.pending.clone() }
    }

    /// The writer's state, all whole bytes written.
    pub fn cut(&mut self) -> ScanCut {
        self.w.flush();
        ScanCut { at: self.w.out.len(), bits: self.w.n as u8, tail: (self.w.acc & ((1 << self.w.n) - 1)) as u8, pred: self.pred, eobrun: self.eobrun, pending: self.pending.clone() }
    }

    /// Write the run of ends of blocks, and the correction bits held back with it.
    fn eob(&mut self, ac: &Huff) -> Result<()> {
        if self.eobrun > 0 {
            let n = 31 - self.eobrun.leading_zeros();
            let sym = (n << 4) as usize;
            ensure!(n <= 14 && ac.len[sym] != 0, "no code for a run of ends");
            self.w.put(ac.code[sym] as u32, ac.len[sym] as u32);
            if n > 0 {
                self.w.put(self.eobrun & ((1 << n) - 1), n);
            }
            self.eobrun = 0;
            for &b in &self.pending {
                self.w.put(b as u32, 1);
            }
            self.pending.clear();
        }
        Ok(())
    }

    /// Write row `r` of MCUs of scan `s`, the blocks given by `get(component, across,
    /// down)`.
    pub fn row<'g>(&mut self, f: &Frame, s: &ScanDef, r: usize, get: &dyn Fn(usize, usize, usize) -> &'g ([i16; 64], u64)) -> Result<()> {
        each_block(f, s, r, |mcu, first, si, bx, by| {
            if restarts(s, mcu, first) {
                if s.ss > 0 {
                    self.eob(s.ac[0].as_ref().unwrap())?;
                }
                self.w.restart((mcu / s.restart - 1) as u32);
                (self.pred, self.eobrun) = ([0; 4], 0);
                self.pending.clear();
            }
            let (c, nz) = get(s.comps[si], bx, by);
            self.block(s, si, c, *nz)
        })
    }

    /// End the scan.
    pub fn finish(&mut self, s: &ScanDef) -> Result<()> {
        if s.ss > 0 {
            self.eob(s.ac[0].as_ref().unwrap())?;
        }
        self.w.pad();
        Ok(())
    }

    /// Write a block, `nz` saying which of its coefficients are not zero.
    #[inline(always)]
    fn block(&mut self, s: &ScanDef, si: usize, c: &[i16; 64], nz: u64) -> Result<()> {
        if s.ss == 0 {
            if s.ah == 0 {
                let dc = s.dc[si].as_ref().unwrap();
                let v = c[0] as i32 >> s.al;
                let diff = v - self.pred[si];
                self.pred[si] = v;
                let t = category(diff);
                ensure!(t <= 11 && dc.len[t as usize] != 0, "DC value has no code");
                let bits = (diff - (diff < 0) as i32) as u32 & ((1 << t) - 1);
                self.w.put((dc.code[t as usize] as u32) << t | bits, dc.len[t as usize] as u32 + t);
            } else {
                self.w.put((c[0] as i32 >> s.al) as u32 & 1, 1);
            }
            return Ok(());
        }
        let ac = s.ac[0].as_ref().unwrap();
        // (the coefficients of the scan's band that are not zero, one after another;
        // the ones between are)
        let mut left = nz & span(s.ss, s.se);
        if s.ah == 0 {
            let mut next = s.ss;
            while left != 0 {
                let k = left.trailing_zeros() as usize;
                left &= left - 1;
                let v = c[ZIGZAG[k] as usize] as i32;
                let m = v.unsigned_abs() >> s.al;
                if m == 0 {
                    continue;
                }
                self.eob(ac)?;
                let mut run = (k - next) as u32;
                while run > 15 {
                    ensure!(ac.len[0xF0] != 0, "no code for a run of zeros");
                    self.w.put(ac.code[0xF0] as u32, ac.len[0xF0] as u32);
                    run -= 16;
                }
                let n = 32 - m.leading_zeros();
                let sym = (run << 4 | n) as usize;
                ensure!(n <= 10 && ac.len[sym] != 0, "AC value has no code");
                let bits = if v < 0 { !m } else { m } & ((1 << n) - 1);
                self.w.put((ac.code[sym] as u32) << n | bits, ac.len[sym] as u32 + n);
                next = k + 1;
            }
            if next <= s.se {
                self.eobrun += 1;
                if self.eobrun == 0x7FFF {
                    self.eob(ac)?;
                }
            }
        } else {
            let mut last_new = 0;
            let mut more = left;
            while more != 0 {
                let k = more.trailing_zeros() as usize;
                more &= more - 1;
                if (c[ZIGZAG[k] as usize] as i32).unsigned_abs() >> s.al == 1 {
                    last_new = k;
                }
            }
            let (mut run, mut held, mut nh) = (0u32, [0u8; 64], 0usize);
            let mut next = s.ss;
            while left != 0 {
                let k = left.trailing_zeros() as usize;
                left &= left - 1;
                let a = (c[ZIGZAG[k] as usize] as i32).unsigned_abs() >> s.al;
                if a == 0 {
                    continue;
                }
                run += (k - next) as u32;
                next = k + 1;
                while run > 15 && k <= last_new {
                    self.eob(ac)?;
                    ensure!(ac.len[0xF0] != 0, "no code for a run of zeros");
                    self.w.put(ac.code[0xF0] as u32, ac.len[0xF0] as u32);
                    run -= 16;
                    for &b in &held[..nh] {
                        self.w.put(b as u32, 1);
                    }
                    nh = 0;
                }
                if a > 1 {
                    held[nh] = (a & 1) as u8;
                    nh += 1;
                    continue;
                }
                self.eob(ac)?;
                let sym = (run << 4 | 1) as usize;
                ensure!(ac.len[sym] != 0, "AC value has no code");
                self.w.put((ac.code[sym] as u32) << 1 | (c[ZIGZAG[k] as usize] >= 0) as u32, ac.len[sym] as u32 + 1);
                for &b in &held[..nh] {
                    self.w.put(b as u32, 1);
                }
                nh = 0;
                run = 0;
            }
            run += (s.se + 1 - next) as u32;
            if run > 0 || nh > 0 {
                self.eobrun += 1;
                self.pending.extend_from_slice(&held[..nh]);
                if self.eobrun == 0x7FFF || self.pending.len() > MAX_PENDING {
                    self.eob(ac)?;
                }
            }
        }
        Ok(())
    }
}

/// A progressive picture that comes back exactly: where each scan's reader and writer
/// are at the start of each row of MCUs (`readers[row][scan]`, `cuts[row][scan]`), or
/// of its first row only where no lane may start in it.
pub(super) struct Checked<'a> {
    pub readers: Vec<Vec<ScanReader<'a>>>,
    pub cuts: Vec<Vec<ScanCut>>,
}

/// Read every scan of a progressive picture and write them again, a row of MCUs at a
/// time, checking what is written as it comes. In a big picture, rows are read on a
/// thread of their own while the ones before are written. `every_row`: keep where the
/// scans are at every row (where lanes may start), not just the first; the states
/// kept are held to what the picture's bytes can pay for.
pub(super) fn verify<'a>(d: &'a [u8], p: &Prog, every_row: bool) -> Result<Checked<'a>> {
    let f = &p.frame;
    let bytes: usize = p.at.iter().map(|a| a.1).sum();
    ensure!(!every_row || p.scans.len() * f.mcuy <= 4096 + bytes / 64, "too many rows to keep");
    let keep = |r: usize| every_row || r == 0;
    let mut held = 0usize;
    let mut readers: Vec<ScanReader> = p.at.iter().map(|&(at, len)| ScanReader::new(&d[at..at + len])).collect();
    let mut writers: Vec<ScanWriter<Vec<u8>>> = p.at.iter().map(|a| ScanWriter::new(Vec::with_capacity(a.1), &ScanCut::default())).collect();
    let mut cuts = Vec::with_capacity(f.mcuy);
    let read = |readers: &mut Vec<ScanReader<'a>>, band: &mut Band, r: usize| -> Result<()> {
        band.clear();
        for (rd, s) in readers.iter_mut().zip(&p.scans) {
            rd.row(f, s, r, band)?;
        }
        // (what the model can code)
        ensure!(band.0.iter().flatten().all(|(b, _)| b[0].abs() <= 2047 && b[1..].iter().all(|v| v.abs() <= 1023)), "coefficient out of range");
        Ok(())
    };
    let mut write = |band: &Band, r: usize| -> Result<()> {
        if keep(r) {
            let row: Vec<ScanCut> = writers.iter_mut().map(|w| w.cut()).collect();
            held += row.iter().map(|c| c.pending.len()).sum::<usize>();
            ensure!(held <= (1 << 16) + bytes, "too many bits held back to keep");
            cuts.push(row);
        }
        for ((w, s), &(at, len)) in writers.iter_mut().zip(&p.scans).zip(&p.at) {
            let from = w.w.out.len();
            w.row(f, s, r, &|ci, bx, by| band.at(f, ci, bx, by))?;
            let out = &w.w.out[from..];
            ensure!(from + out.len() <= len && out == &d[at + from..at + from + out.len()], "written again, the picture differs");
        }
        Ok(())
    };
    let mut at_rows = Vec::with_capacity(f.mcuy);
    if p.end < 1 << 18 {
        let mut band = Band::new(f);
        for r in 0..f.mcuy {
            if keep(r) {
                at_rows.push(readers.clone());
            }
            read(&mut readers, &mut band, r)?;
            write(&band, r)?;
        }
    } else {
        use std::sync::mpsc::sync_channel;
        let (full_tx, full_rx) = sync_channel::<Band>(2);
        let (free_tx, free_rx) = sync_channel::<Band>(2);
        free_tx.send(Band::new(f)).unwrap();
        free_tx.send(Band::new(f)).unwrap();
        let (got, wrote) = std::thread::scope(|scope| {
            let read = &read;
            let reader = scope.spawn(move || -> Result<(Vec<ScanReader<'a>>, Vec<Vec<ScanReader<'a>>>)> {
                let mut at_rows = Vec::with_capacity(f.mcuy);
                for r in 0..f.mcuy {
                    // (the writer has stopped: no band comes back)
                    let Ok(mut band) = free_rx.recv() else { break };
                    if keep(r) {
                        at_rows.push(readers.clone());
                    }
                    read(&mut readers, &mut band, r)?;
                    if full_tx.send(band).is_err() {
                        break;
                    }
                }
                Ok((readers, at_rows))
            });
            let wrote = (|| -> Result<()> {
                for r in 0..f.mcuy {
                    // (the reader has stopped: it says why)
                    let Ok(band) = full_rx.recv() else { return Ok(()) };
                    write(&band, r)?;
                    let _ = free_tx.send(band);
                }
                Ok(())
            })();
            drop((full_rx, free_tx));
            (reader.join().expect("reader thread"), wrote)
        });
        wrote?;
        let (back, rows) = got?;
        ensure!(rows.len() == if every_row { f.mcuy } else { 1 }, "scan cut short");
        (readers, at_rows) = (back, rows);
    }
    for ((rd, mut w), (s, &(at, len))) in readers.into_iter().zip(writers).zip(p.scans.iter().zip(&p.at)) {
        ensure!(rd.end()? == len, "bytes after a scan");
        w.finish(s)?;
        ensure!(w.w.out[..] == d[at..at + len], "written again, the picture differs");
    }
    Ok(Checked { readers: at_rows, cuts })
}

/// Where a lane's blocks come from when packing: every scan, read a row at a time.
pub(super) struct FromScans<'a, 'b> {
    f: &'b Frame,
    scans: &'b [ScanDef],
    readers: Vec<ScanReader<'a>>,
    band: Band,
}

impl<'a, 'b> FromScans<'a, 'b> {
    pub fn new(f: &'b Frame, scans: &'b [ScanDef], readers: Vec<ScanReader<'a>>) -> Self {
        FromScans { f, scans, readers, band: Band::new(f) }
    }
}

impl Blocks for FromScans<'_, '_> {
    fn restart(&mut self, _: u32) -> Result<()> {
        Ok(())
    }
    fn row_begin(&mut self, my: usize) -> Result<()> {
        self.band.clear();
        for (rd, s) in self.readers.iter_mut().zip(self.scans) {
            rd.row(self.f, s, my, &mut self.band)?;
        }
        Ok(())
    }
    #[inline(always)]
    fn take(&mut self, s: usize, (bx, by): (usize, usize), c: &mut [i16; 64]) -> Result<()> {
        *c = self.band.at(self.f, s, bx, by).0;
        Ok(())
    }
    #[inline(always)]
    fn put(&mut self, _: usize, _: (usize, usize), _: &[i16; 64]) -> Result<()> {
        Ok(())
    }
}

/// Where a lane's blocks go when unpacking: a row of MCUs at a time, into every scan.
pub(super) struct ToScans<'a, O: Sink> {
    f: &'a Frame,
    scans: &'a [ScanDef],
    pub w: Vec<ScanWriter<O>>,
    band: Band,
}

impl<'a, O: Sink> ToScans<'a, O> {
    pub fn new(f: &'a Frame, scans: &'a [ScanDef], w: Vec<ScanWriter<O>>) -> Self {
        ToScans { f, scans, w, band: Band::new(f) }
    }
}

impl<O: Sink> Blocks for ToScans<'_, O> {
    fn restart(&mut self, _: u32) -> Result<()> {
        Ok(())
    }
    #[inline(always)]
    fn take(&mut self, _: usize, _: (usize, usize), _: &mut [i16; 64]) -> Result<()> {
        Ok(())
    }
    #[inline(always)]
    fn put(&mut self, s: usize, (bx, by): (usize, usize), c: &[i16; 64]) -> Result<()> {
        *self.band.at_mut(self.f, s, bx, by) = (*c, nonzero(c));
        Ok(())
    }
    fn row_end(&mut self, my: usize) -> Result<()> {
        let (f, band) = (self.f, &self.band);
        let get = |ci: usize, bx: usize, by: usize| band.at(f, ci, bx, by);
        for (w, s) in self.w.iter_mut().zip(self.scans) {
            w.row(f, s, my, &get)?;
        }
        Ok(())
    }
}
