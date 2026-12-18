//! Block compression backends.

use crate::format::Codec;
use anyhow::{Context, Result, ensure};
use std::io::{Read, Write};
use zstd::zstd_safe::{CParameter, DParameter};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    /// zstd level 3: very fast, still beats zip/gzip.
    Fast,
    /// 7-Zip's LZMA2 engine tuned to beat 7-Zip's default on size, time and memory.
    Default,
    /// The same engine at high effort: beats 7-Zip's "ultra" on size, time and memory.
    Max,
    /// Smallest archives (PPMd for text). Slow to unpack and needs gigabytes of memory.
    Ultra,
}

impl Mode {
    /// Block size for data of this kind. Bigger blocks compress better but fewer run
    /// in parallel, and unpacking needs one block in memory. Default: text blocks hold
    /// what the long-range pass should see together; other data needs little more than
    /// its 32 MiB dictionary, so smaller blocks let two run within the memory budget.
    pub fn block_size(self, hint: Hint) -> usize {
        match (self, hint) {
            // little to find far back: small blocks, each on one thread, all at once
            // (see `light`; the smaller, the more evenly fast and slow cores share them)
            (Mode::Default, h) if h.is_light() => 4 << 20,
            (Mode::Max | Mode::Ultra, Hint::Packed) => 8 << 20,
            (Mode::Max | Mode::Ultra, h) if h.is_light() => 16 << 20,
            (Mode::Fast, _) => 32 << 20,
            (Mode::Default, Hint::Text) => 128 << 20,
            (Mode::Default, _) => 96 << 20,
            (Mode::Max | Mode::Ultra, _) => 256 << 20,
        }
    }

    /// Memory the blocks being compressed at one time may use together (estimated, see
    /// [`cost`]). Chosen to stay under what 7-Zip uses at the matching level.
    pub fn memory_budget(self) -> u64 {
        match self {
            Mode::Fast => 1 << 30,
            Mode::Default => 900 << 20,
            Mode::Max => 2200 << 20,
            Mode::Ultra => 3 << 30,
        }
    }
}

fn window_log(len: usize) -> u32 {
    let need = usize::BITS - len.max(1).saturating_sub(1).leading_zeros();
    need.clamp(10, 27)
}

fn zstd(data: &[u8], level: i32, workers: u32) -> Result<Vec<u8>> {
    let mut c = zstd::bulk::Compressor::new(level)?;
    c.set_parameter(CParameter::WindowLog(window_log(data.len())))?;
    c.set_parameter(CParameter::EnableLongDistanceMatching(true))?;
    if workers > 1 {
        c.set_parameter(CParameter::NbWorkers(workers))?;
    }
    Ok(c.compress(data)?)
}

/// What kind of data a block holds; picks codec candidates and tuning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint {
    Text,
    /// 4-byte aligned ARM64 instructions.
    Arm64,
    Other,
    /// Sound samples after the delta filter; bytes per frame.
    Sound(u8),
    /// Pixels after the delta filter.
    Pixels,
    /// Files with a compressed format's name that are worth a big dictionary after
    /// all: mostly dense bytes, short matches, repeats far apart.
    Dense,
    /// Files that are compressed already (jpg, mp3, zip). Fast mode stores them; the
    /// others pick up what is left to gain: headers, tags, padding, the same colour
    /// profile in every picture, what the format's own entropy coder left.
    Packed,
}

impl Hint {
    /// Data in which a match finder finds next to nothing far back (see [`light`]).
    pub fn is_light(self) -> bool {
        matches!(self, Hint::Sound(_) | Hint::Pixels | Hint::Packed)
    }
}

/// LZMA literal/position settings for a kind of data.
fn lclppb(hint: Hint) -> (i32, i32, i32) {
    match hint {
        // text is byte-oriented: no position bits, more literal context
        Hint::Text => (4, 0, 0),
        // ARM64 instructions are 4-byte words: condition on position in the word
        Hint::Arm64 => (2, 2, 2),
        // Differences of samples: the byte before says nothing about this one (the
        // low byte of one sample, the high byte of the next); its place in the frame
        // says nearly everything.
        Hint::Sound(4 | 8 | 12 | 16) => (0, 2, 2),
        Hint::Sound(2 | 6 | 10 | 14) => (0, 1, 1),
        Hint::Sound(_) => (0, 0, 0),
        // differences of pixels: small numbers around zero, no structure by position
        Hint::Pixels => (4, 0, 0),
        Hint::Packed => (3, 0, 0),
        Hint::Other | Hint::Dense => (3, 0, 2),
    }
}

/// LZMA2 settings for files of a compressed format that are worth a big dictionary
/// after all, in default and max mode: 7-Zip's own for its matching level. What our
/// general settings change pays on data that compresses and costs on data that mostly
/// does not: among bytes that look random the 4-byte match is much of what there is to
/// find, and the smaller hash table fills up. Measured against the general settings:
/// two video files that share a stream 0.06% smaller and 30% faster, video with
/// padding 0.4% smaller.
pub fn dense(mode: Mode, threads: i32) -> crate::sdk::Params {
    let max = mode != Mode::Default;
    crate::sdk::Params {
        lc: 3,
        lp: 0,
        pb: 2,
        fb: if max { 64 } else { 32 },
        threads,
        level: if max { 9 } else { 5 },
        dict_max: if max { 1 << 26 } else { 1 << 25 },
        block_threads: 1,
        hash_bytes: 4,
        lean_hash: false,
        chain: false,
    }
}

/// LZMA2 settings for sound, pixels and files that are compressed already, in default
/// and max mode. Such data has no long repeats to find: nearly all of the gain is in
/// how literals are coded. A small dictionary loses next to nothing, and a block then
/// needs one thread and little memory, so every core packs (and later unpacks) a block
/// of its own. Ten encoders with large tables would also wait on memory more than they
/// compute.
///
/// Measured on 10 cores against one stream with the general settings (32 MiB
/// dictionary), default mode: 16-bit stereo sound 4 times faster and 0.2% smaller;
/// pictures after the pixel delta twice as fast and 15% smaller than without the
/// delta. Compressed files (photos, music): 0.1-1.2% smaller than stored, at 50 MB/s.
pub fn light(mode: Mode, hint: Hint) -> crate::sdk::Params {
    let (lc, lp, pb) = lclppb(hint);
    let strong = mode != Mode::Default;
    let base = crate::sdk::Params { lc, lp, pb, fb: 32, threads: 1, level: 5, dict_max: 1 << 22, block_threads: 1, hash_bytes: 4, lean_hash: false, chain: false };
    match hint {
        // the row above and little else: 256 KiB reaches it in any picture
        Hint::Pixels if !strong => crate::sdk::Params { dict_max: 1 << 18, ..base },
        Hint::Pixels => base,
        // Hash chains: a fifth less time than the tree on bytes that look random, for
        // 0.003% of size. The 4 MiB dictionary stays: what repeats in such files is
        // what neighbours share (a colour profile, a tag block), one file back. With
        // 256 KiB ten encoders fit the processor's caches and take a third less
        // time, and a folder of photos comes out 0.04% bigger, behind 7-Zip.
        Hint::Packed if !strong => crate::sdk::Params { fb: 16, chain: true, ..base },
        Hint::Packed => base,
        _ if !strong => crate::sdk::Params { dict_max: 1 << 20, ..base },
        _ => crate::sdk::Params { fb: 64, ..base },
    }
}

/// LZMA2 settings (7-Zip's encoder) per mode. Measured against 7-Zip 25 on programs,
/// source code and HTML:
/// - default: 7-Zip's "normal" effort and 32 MiB dictionary, but hashing 5 bytes
///   instead of 4 (much faster), part of that time spent on longer matches (fb 40/48
///   instead of 32) and a smaller hash table. Text only gets what the long-range pass
///   left over, so a 16 MiB dictionary is enough for it.
/// - max: 7-Zip's "ultra" effort with the same changes (fb 96 instead of 64).
/// - ultra: slowest, smallest settings; no shortcuts.
fn lzma_params(mode: Mode, hint: Hint, threads: u32) -> crate::sdk::Params {
    if hint.is_light() {
        return light(mode, hint);
    }
    let (lc, lp, pb) = lclppb(hint);
    let threads = threads.clamp(1, 2) as i32;
    let text = hint == Hint::Text;
    if hint == Hint::Dense && matches!(mode, Mode::Default | Mode::Max) {
        return dense(mode, threads);
    }
    match mode {
        Mode::Ultra => crate::sdk::Params { threads, ..crate::sdk::Params::max(lc, lp, pb) },
        Mode::Max => crate::sdk::Params { lc, lp, pb, fb: 96, threads, level: 9, dict_max: 192 << 20, block_threads: 1, hash_bytes: 5, lean_hash: true, chain: false },
        _ => crate::sdk::Params {
            lc,
            lp,
            pb,
            fb: if text { 48 } else { 40 },
            threads,
            level: 5,
            dict_max: if text { 1 << 24 } else { 1 << 25 },
            block_threads: 1,
            hash_bytes: 5,
            lean_hash: true,
            chain: false,
        },
    }
}

/// Shortest repeat the long-range pass takes away from LZMA2 (default, max). LZMA2
/// codes a repeat inside its dictionary better than the pass does, so the stronger
/// mode leaves it more.
const LR_LZMA_MIN: (usize, usize) = (192, 320);

/// Plain PPMd: high order handles repetitive text (HTML, logs) on its own.
pub const PPMD_ORDER: u32 = 64;
/// PPMd after the long-range pass: long repeats are gone, so a lower order with the
/// same memory avoids model restarts. Tuned on a 76 MB source tree.
pub const LR_PPMD_ORDER: u32 = 12;
/// Minimum repeat length the long-range pass takes over from PPMd.
pub const LR_MIN_MATCH: usize = 192;

fn ppmd(data: &[u8]) -> Result<Vec<u8>> {
    ppmd_into(data, PPMD_ORDER, Vec::with_capacity(data.len() / 4 + 5))
}

/// PPMd var.H. Output starts with order (1 byte) + model memory (u32 LE) so the
/// decoder can rebuild the identical model. Memory: 12x input (more measured no
/// better), capped by the decoder limit.
fn ppmd_into(data: &[u8], order: u32, out: Vec<u8>) -> Result<Vec<u8>> {
    ppmd_with(data, order, DECODE_MEM_LIMIT, out)
}

/// PPMd with a cap on model memory. The output (5 property bytes + stream) is also
/// exactly what the 7z format's PPMd coder stores.
pub(crate) fn ppmd_with(data: &[u8], order: u32, mem_cap: u64, mut out: Vec<u8>) -> Result<Vec<u8>> {
    let mem = ppmd_mem(data.len() as u64).min(mem_cap.max(PPMD_MIN_MEM)) as u32;
    out.push(order as u8);
    out.extend_from_slice(&mem.to_le_bytes());
    let mut e = ppmd_rust::Ppmd7Encoder::new(out, order, mem).map_err(|e| anyhow::anyhow!("ppmd: {e:?}"))?;
    e.write_all(data)?;
    Ok(e.finish(false)?)
}

fn lr_header(p: &crate::lr::Parsed) -> Result<Vec<u8>> {
    let cmds = zstd::bulk::compress(&p.cmds, 19)?;
    let mut out = Vec::with_capacity(cmds.len() + 32);
    for v in [p.matches, p.lits.len() as u64, cmds.len() as u64] {
        let mut x = v;
        while x >= 0x80 {
            out.push((x as u8) | 0x80);
            x >>= 7;
        }
        out.push(x as u8);
    }
    out.extend_from_slice(&cmds);
    Ok(out)
}

/// Long-range pass, then LZMA2 on the literals. Layout: matches, literal count,
/// command length (varints), zstd-packed commands, LZMA2 payload.
/// The block itself is dropped once the pass is done (the literals replace it), so the
/// encoder's memory comes on top of the literals only.
fn lr_lzma(data: &mut Vec<u8>, min_match: usize, p: &crate::sdk::Params, direct: Option<&mut dyn Write>) -> Result<(Codec, Option<Vec<u8>>)> {
    let parsed = crate::lr::encode(data, min_match);
    let raw_len = data.len();
    *data = Vec::new();
    let mut out = lr_header(&parsed)?;
    match direct {
        Some(w) => {
            w.write_all(&out)?;
            crate::sdk::encode_to(&parsed.lits, p, w)?;
            Ok((Codec::LrLzma, None))
        }
        None => {
            out.extend_from_slice(&crate::sdk::encode(&parsed.lits, p)?);
            if out.len() >= raw_len {
                // nothing gained: rebuild the block and store it
                return Ok((Codec::Store, Some(crate::lr::decode(parsed.matches, &parsed.cmds, &parsed.lits, raw_len)?)));
            }
            Ok((Codec::LrLzma, Some(out)))
        }
    }
}

/// Long-range pass, then PPMd on what is left.
/// Layout: matches, literal count, command bytes length (varints), zstd(commands), ppmd(literals).
fn lr_ppmd(data: &[u8]) -> Result<Vec<u8>> {
    let p = crate::lr::encode(data, LR_MIN_MATCH);
    ppmd_into(&p.lits, LR_PPMD_ORDER, lr_header(&p)?)
}

const PPMD_MIN_MEM: u64 = 16 << 20;

/// The most model memory a PPMd block of `raw_len` bytes may use: 12x its size, at
/// least 16 MiB, at most the decoder limit. The writer never asks for more, and the
/// reader refuses more, so the memory a block needs is known from its size alone
/// (which is what lets extraction plan how many blocks to decode at once).
pub fn ppmd_mem(raw_len: u64) -> u64 {
    raw_len.saturating_mul(12).clamp(PPMD_MIN_MEM, DECODE_MEM_LIMIT)
}

/// The largest LZMA2 dictionary a block of `raw_len` bytes may declare: the block size
/// rounded up to a power of two (a bigger dictionary is never useful; the writer stops
/// at 128 MiB). Same idea as [`ppmd_mem`]: decoder memory follows from the block size.
pub fn lzma_dict_max(raw_len: u64) -> u64 {
    raw_len.clamp(1 << 16, DECODE_MEM_LIMIT).next_power_of_two()
}

fn ppmd_decode(data: &[u8], raw_len: usize) -> Result<Vec<u8>> {
    ensure!(data.len() >= 5, "ppmd block corrupt");
    let order = data[0] as u32;
    let mem = u32::from_le_bytes(data[1..5].try_into().unwrap());
    ensure!(mem as u64 <= ppmd_mem(raw_len as u64), "ppmd block asks for too much memory");
    let mut d = ppmd_rust::Ppmd7Decoder::new(&data[5..], order, mem)
        .map_err(|e| anyhow::anyhow!("ppmd block corrupt: {e:?}"))?;
    let mut out = vec![0u8; raw_len];
    d.read_exact(&mut out).context("ppmd block corrupt")?;
    Ok(out)
}

fn smallest(cands: Vec<Result<(Codec, Vec<u8>)>>) -> Result<(Codec, Vec<u8>)> {
    let mut best: Option<(Codec, Vec<u8>)> = None;
    for c in cands {
        let c = c?;
        if best.as_ref().is_none_or(|b| c.1.len() < b.1.len()) {
            best = Some(c);
        }
    }
    Ok(best.unwrap())
}

/// What compressing a block of `len` bytes costs: (peak memory in bytes including the
/// block itself and its output, threads). An estimate, used to decide how many blocks
/// may run at once.
pub fn cost(mode: Mode, hint: Hint, len: usize) -> (u64, u32) {
    let len = len as u64;
    if hint == Hint::Packed && mode == Mode::Fast {
        return (len, 1);
    }
    if hint.is_light() && mode != Mode::Fast {
        // (the block, and either the encoder and its output, or a predicting coder's
        // working copies; a picture's with a row above them, of up to 4 MiB)
        let rows = if hint == Hint::Pixels { 2 * crate::pix::MAX_STRIDE as u64 } else { 0 };
        return (len + (crate::sdk::encoder_mem(&light(mode, hint), len) + len / 3).max(3 * len + rows), 1);
    }
    match mode {
        Mode::Fast => (len + len / 2 + (8 << 20), 1),
        Mode::Ultra if hint == Hint::Text => (3 * len + 2 * ppmd_mem(len), 2),
        _ => {
            let enc = crate::sdk::encoder_mem(&lzma_params(mode, hint, 2), len);
            if hint == Hint::Text && mode != Mode::Ultra {
                // block + literals + match table during the pass; then literals +
                // encoder + output
                (len + (len + len / 8).max(enc + len / 4), 2)
            } else {
                (len + enc + len / 3, 2)
            }
        }
    }
}

/// Compress a (already filtered) block.
///
/// `data` may be emptied on the way (its memory is handed on or freed early); take the
/// block's length before calling. With `direct`, codecs that can stream write the
/// packed bytes straight to it and `None` is returned instead of a buffer. A buffered
/// block falls back to Store if nothing is gained; a streamed one cannot (LZMA2 grows
/// incompressible data by well under 0.1%).
pub fn compress(data: &mut Vec<u8>, mode: Mode, hint: Hint, threads: u32, direct: Option<&mut dyn Write>) -> Result<(Codec, Option<Vec<u8>>)> {
    if hint == Hint::Packed && mode == Mode::Fast {
        return Ok((Codec::Store, Some(std::mem::take(data))));
    }
    let (codec, out) = match mode {
        Mode::Fast => (Codec::Zstd, zstd(data, 3, threads)?),
        // Text: long-range pass, then LZMA2. Everything else: LZMA2.
        Mode::Default | Mode::Max => {
            let p = lzma_params(mode, hint, threads);
            if hint == Hint::Text {
                let min = if mode == Mode::Max { LR_LZMA_MIN.1 } else { LR_LZMA_MIN.0 };
                return lr_lzma(data, min, &p, direct);
            }
            match direct {
                // (not for compressed files: a block of them that gains nothing is
                // stored as it was, which is known only at the end)
                Some(w) if hint != Hint::Packed => {
                    crate::sdk::encode_to(data, &p, w)?;
                    return Ok((Codec::LzmaSdk, None));
                }
                _ => (Codec::LzmaSdk, crate::sdk::encode(data, &p)?),
            }
        }
        // Text: long-range + PPMd vs plain PPMd, in parallel (PPMd beats LZMA2 on text
        // by 5-20%). Everything else: LZMA2 at its strongest.
        Mode::Ultra => match hint {
            Hint::Text => {
                let (a, b) = rayon::join(
                    || lr_ppmd(data).map(|o| (Codec::LrPpmd, o)),
                    || ppmd(data).map(|o| (Codec::Ppmd, o)),
                );
                smallest(vec![a, b])?
            }
            _ => (Codec::LzmaSdk, crate::sdk::encode(data, &lzma_params(mode, hint, threads))?),
        },
    };
    if out.len() >= data.len() {
        Ok((Codec::Store, Some(std::mem::take(data))))
    } else {
        Ok((codec, Some(out)))
    }
}

/// What a class of files can be predicted as: its layout, and where in the group's
/// stream frames (of sound) or rows (of a picture) begin.
#[derive(Clone, Copy, Debug)]
pub enum Predictor {
    Sound(crate::pcm::Layout, u64),
    Picture(crate::pix::Layout, u64),
    /// JPEG pictures, whole files to a block ([`crate::jpeg`])
    Jpeg,
    /// files of Deflate streams, whole files to a block ([`crate::deflate`])
    Deflate,
    /// MP3 files, whole files to a block ([`crate::mp3`])
    Mp3,
}

/// Most a block of files of Deflate streams holds, default mode and the stronger ones;
/// a block holds a sixth of its group, at least 1 MiB. Long blocks find more of what
/// files share (two versions of one file side by side), and since each block is
/// packed and unpacked on every core (see [`deflate`]) there is no need for many of
/// them. But unpacking holds what a block expands to, two to four times the block,
/// where 7-Zip holds its dictionary, no longer than the files: 16 MiB in its default
/// mode, 64 MiB in its strongest.
pub const DEFLATE_BLOCK: [usize; 2] = [4 << 20, 16 << 20];

/// What a part of a block of Deflate streams holds (after the long-range pass), at
/// least: the parts are packed and unpacked side by side, so that a block takes every
/// core; the longer they are, the more each finds back.
const DEFLATE_PART: usize = 1 << 20;

/// LZMA2 settings for the parts of what a block of Deflate streams expands to: a
/// dictionary that holds a stream or two, one thread a part.
///
/// The data is two to four times the files, and 7-Zip packs the files as they are,
/// quickly (they look random to it), so default and max mode take LZMA's fast parser,
/// with long matches. Measured on PDF documents and Java archives (27 and 133 MB)
/// against the normal parser: 2.7% and 5% bigger in 68% and 74% of the time, and still
/// 18% and 24% smaller than 7-Zip, in 78% and 44% of its time. A 1 MiB dictionary
/// rather than 2 MiB: 0.4% bigger, and ten encoders take 50 MiB less.
fn deflate_params(mode: Mode) -> crate::sdk::Params {
    let base = crate::sdk::Params { lc: 3, lp: 0, pb: 2, fb: 64, threads: 1, level: 4, dict_max: 1 << 20, block_threads: 1, hash_bytes: 4, lean_hash: false, chain: true };
    match mode {
        Mode::Fast | Mode::Default | Mode::Max => base,
        Mode::Ultra => crate::sdk::Params { level: 5, dict_max: 1 << 24, chain: false, hash_bytes: 5, lean_hash: true, ..base },
    }
}

/// Memory and threads to pack a block of Deflate streams of `len` bytes: the block,
/// what it expands to and what the long-range pass leaves of that, the encoders of the
/// parts packed at one time. The parts run on the threads shared by all blocks (see
/// [`deflate`]); a block counts three of them at most, so that a few blocks are packed
/// at one time and keep the cores busy (finding the streams' settings and the
/// long-range pass leave cores idle) without holding many blocks. (PDF documents,
/// 12.6 MB, on 10 cores: 0.31 s and 136 MiB, one thread a block 0.25 s and 160 MiB,
/// against 0.33 s and 152 MiB for 7-Zip.)
///
/// (What a block expands to is known only once it has: taken here as the most it may,
/// eight times the block, where PDF documents and Java archives come to about four.
/// The threads a block counts, not its memory, decide how many are packed at one
/// time, so that costs no speed.)
pub fn deflate_cost(mode: Mode, len: usize, jobs: u32) -> (u64, u32) {
    let exp = crate::deflate::expanded_limit(len) as u64;
    let parts = (exp / DEFLATE_PART as u64).clamp(1, jobs.max(1) as u64);
    let enc = crate::sdk::encoder_mem(&deflate_params(mode), DEFLATE_PART as u64 * 2);
    (len as u64 + 2 * exp + parts * enc, parts.min(3) as u32)
}

/// Pack a block of Deflate streams: what [`crate::deflate::expand`] makes of it, then
/// the long-range pass, then LZMA2 on what that leaves, in parts packed side by side.
/// Laid out as a version byte, the expanded length, the inner codec (LrLzma), the
/// long-range header (see [`lr_lzma`]; matches found by [`crate::lr::encode_marked`], as
/// the data is two to four times the block), how many parts, each part's literals and
/// packed length, the parts.
fn deflate(data: &[u8], mode: Mode) -> Result<Option<Vec<u8>>> {
    use rayon::prelude::*;
    let Some(exp) = crate::deflate::expand(data, mode == Mode::Ultra) else { return Ok(None) };
    let n = exp.len();
    // (repeats this long in every mode: the stronger ones gain nothing from leaving
    // LZMA2 the shorter ones, with a dictionary of 1 MiB)
    let parsed = crate::lr::encode_marked(&exp, LR_LZMA_MIN.0);
    drop(exp);
    let lits = &parsed.lits;
    let count = (lits.len() / DEFLATE_PART).clamp(1, 64);
    let size = lits.len().div_ceil(count).max(1);
    let p = deflate_params(mode);
    let parts: Vec<(usize, Vec<u8>)> = lits.par_chunks(size).map(|c| Ok((c.len(), crate::sdk::encode(c, &p)?))).collect::<Result<_>>()?;
    let mut out = vec![0u8];
    crate::lr::put_uv(&mut out, n as u64);
    out.push(Codec::LrLzma.id());
    out.extend_from_slice(&lr_header(&parsed)?);
    crate::lr::put_uv(&mut out, parts.len() as u64);
    for (l, c) in &parts {
        crate::lr::put_uv(&mut out, *l as u64);
        crate::lr::put_uv(&mut out, c.len() as u64);
    }
    for (_, c) in parts {
        out.extend_from_slice(&c);
    }
    Ok(Some(out))
}

/// What a packed block of Deflate streams expands to (its header says).
pub fn expanded_len(packed: &[u8]) -> u64 {
    let mut rest = packed.get(1..).unwrap_or_default();
    crate::lr::read_uv(&mut rest).unwrap_or(0)
}

/// A block of Deflate streams, `raw_len` bytes, which the index says expands to
/// `expanded` (0: not known).
fn undeflate(data: &[u8], raw_len: usize, expanded: u64) -> Result<Vec<u8>> {
    use rayon::prelude::*;
    let corrupt = || anyhow::anyhow!("Deflate block corrupt");
    let mut rest = data;
    let (&version, r) = rest.split_first().ok_or_else(corrupt)?;
    rest = r;
    ensure!(version == 0, "Deflate block corrupt");
    let n = crate::lr::read_uv(&mut rest)? as usize;
    ensure!(n <= crate::deflate::expanded_limit(raw_len) && (expanded == 0 || n as u64 == expanded), "Deflate block corrupt");
    let (&inner, r) = rest.split_first().ok_or_else(corrupt)?;
    rest = r;
    ensure!(inner == Codec::LrLzma.id(), "Deflate block corrupt");
    let matches = crate::lr::read_uv(&mut rest)?;
    let nlits = crate::lr::read_uv(&mut rest)? as usize;
    let clen = crate::lr::read_uv(&mut rest)? as usize;
    ensure!(nlits <= n && clen <= rest.len(), "Deflate block corrupt");
    // each match covers >= 64 output bytes and costs <= 30 command bytes
    let cmds = zstd::bulk::decompress(&rest[..clen], n / 2 + (1 << 16)).context("Deflate block corrupt")?;
    rest = &rest[clen..];
    let count = crate::lr::read_uv(&mut rest)? as usize;
    ensure!(count >= 1 && count <= rest.len() / 2, "Deflate block corrupt");
    let mut sizes = Vec::with_capacity(count);
    for _ in 0..count {
        sizes.push((crate::lr::read_uv(&mut rest)? as usize, crate::lr::read_uv(&mut rest)? as usize));
    }
    ensure!(sizes.iter().try_fold(0usize, |a, s| a.checked_add(s.0)) == Some(nlits), "Deflate block corrupt");
    ensure!(sizes.iter().try_fold(0usize, |a, s| a.checked_add(s.1)) == Some(rest.len()), "Deflate block corrupt");
    // the literals at the end of the block, each part's in its place, side by side;
    // then the long-range pass undone in place
    let mut exp = vec![0u8; n];
    let mut lits = &mut exp[n - nlits..];
    let mut packed = rest;
    let mut jobs = Vec::with_capacity(count);
    for &(l, c) in &sizes {
        let (a, b) = std::mem::take(&mut lits).split_at_mut(l);
        jobs.push((a, &packed[..c]));
        lits = b;
        packed = &packed[c..];
    }
    jobs.into_par_iter().try_for_each(|(out, mut src)| crate::sdk::decode_into(&mut src, out, lzma_dict_max(out.len() as u64)))?;
    crate::lr::decode_in_place(matches, &cmds, &mut exp, nlits)?;
    crate::deflate::contract(exp, raw_len)
}

/// Pack a block of sound samples or pixel rows by prediction, if that pays: `None`
/// when the result is no smaller than the block (a stretch that is something else
/// after all), and the block then goes the usual way, through its filter. `raw_start`
/// is the block's place in its group's stream.
pub fn predict(data: &[u8], how: Predictor, raw_start: u64, mode: Mode) -> Result<Option<(Codec, Vec<u8>)>> {
    let (codec, out) = match how {
        Predictor::Deflate => match deflate(data, mode)? {
            Some(out) => (Codec::Deflate, out),
            None => return Ok(None),
        },
        Predictor::Sound(layout, phase) => (Codec::Pcm, crate::pcm::encode(data, layout, crate::pcm::lead(layout, phase, raw_start, data.len()))?),
        Predictor::Picture(layout, phase) => (Codec::Pix, crate::pix::encode(data, layout, crate::pix::row_start(layout, phase, raw_start))?),
        Predictor::Jpeg => (Codec::Jpeg, crate::jpeg::encode(data)?),
        Predictor::Mp3 => (Codec::Mp3, crate::mp3::encode(data)?),
    };
    Ok((out.len() < data.len() - data.len() / 64).then_some((codec, out)))
}

/// Upper bound on memory a single block decoder may use.
pub const DECODE_MEM_LIMIT: u64 = 1 << 30;

pub fn decompress(codec: Codec, mut data: &[u8], raw_len: usize) -> Result<Vec<u8>> {
    let len = data.len();
    decompress_from(codec, &mut data, len, raw_len, 0)
}

/// Decompress a block of `clen` packed bytes read from `src`. The LZMA2 codecs never
/// hold the packed bytes: they decode from the reader straight into the output buffer,
/// so they need the block's unpacked size and nothing more. The others read the packed
/// bytes in first. `expanded`: what the index says a Deflate block expands to (0: not
/// known; see [`crate::deflate`]), which its own header must then say too.
pub fn decompress_from(codec: Codec, src: &mut dyn Read, clen: usize, raw_len: usize, expanded: u64) -> Result<Vec<u8>> {
    let lr_head = |src: &mut dyn Read| -> Result<(u64, usize, Vec<u8>)> {
        let matches = crate::lr::read_uv(src)?;
        let nlits = crate::lr::read_uv(src)? as usize;
        let n = crate::lr::read_uv(src)? as usize;
        ensure!(nlits <= raw_len && n <= clen, "long-range block corrupt");
        let mut packed = vec![0u8; n];
        src.read_exact(&mut packed).context("long-range block corrupt")?;
        // each match covers >= 64 output bytes and costs <= 30 command bytes
        let cmds = zstd::bulk::decompress(&packed, raw_len / 2 + (1 << 16)).context("long-range block corrupt")?;
        Ok((matches, nlits, cmds))
    };
    let out = match codec {
        Codec::LzmaSdk => {
            let mut out = vec![0u8; raw_len];
            crate::sdk::decode_into(src, &mut out, lzma_dict_max(raw_len as u64))?;
            out
        }
        Codec::LrLzma => {
            let mut src = std::io::BufReader::with_capacity(1 << 16, src);
            let (matches, nlits, cmds) = lr_head(&mut src)?;
            // literals are decoded into the end of the block, then spread out in place
            let mut out = vec![0u8; raw_len];
            crate::sdk::decode_into(&mut src, &mut out[raw_len - nlits..], lzma_dict_max(raw_len as u64))?;
            crate::lr::decode_in_place(matches, &cmds, &mut out, nlits)?;
            out
        }
        _ => {
            let mut data = vec![0u8; clen];
            src.read_exact(&mut data).context("block cut short (corrupt archive)")?;
            match codec {
                Codec::Store => data,
                Codec::Zstd => {
                    let mut d = zstd::bulk::Decompressor::new()?;
                    // we never write windows above 2^27; refuse archives asking for more memory
                    d.set_parameter(DParameter::WindowLogMax(28))?;
                    d.decompress(&data, raw_len).context("zstd block corrupt")?
                }
                Codec::Ppmd => ppmd_decode(&data, raw_len)?,
                Codec::Pcm => crate::pcm::decode(&data, raw_len)?,
                Codec::Pix => crate::pix::decode(&data, raw_len)?,
                Codec::Jpeg => crate::jpeg::decode(&data, raw_len)?,
                Codec::Mp3 => crate::mp3::decode(&data, raw_len)?,
                Codec::LrPpmd => {
                    let mut rest = &data[..];
                    let (matches, nlits, cmds) = lr_head(&mut rest)?;
                    let lits = ppmd_decode(rest, nlits)?;
                    crate::lr::decode(matches, &cmds, &lits, raw_len)?
                }
                Codec::Xz => {
                    let mut out = Vec::with_capacity(raw_len);
                    // limit decoder memory so a hostile header can't demand gigabytes
                    let stream = xz2::stream::Stream::new_stream_decoder(DECODE_MEM_LIMIT, 0)?;
                    xz2::read::XzDecoder::new_stream(&data[..], stream)
                        .take(raw_len as u64 + 1)
                        .read_to_end(&mut out)
                        .context("xz block corrupt")?;
                    out
                }
                Codec::Deflate => undeflate(&data, raw_len, expanded)?,
                Codec::LzmaSdk | Codec::LrLzma => unreachable!(),
            }
        }
    };
    ensure!(out.len() == raw_len, "block size mismatch (corrupt archive)");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block may not ask for more decoder memory than its size justifies.
    #[test]
    fn oversized_memory_requests_are_refused() {
        let text: Vec<u8> = (0..2000u32).flat_map(|i| format!("line {i}\n").into_bytes()).collect();
        let mut p = ppmd(&text).unwrap();
        assert_eq!(decompress(Codec::Ppmd, &p, text.len()).unwrap(), text);
        p[1..5].copy_from_slice(&(1u32 << 30).to_le_bytes());
        let e = decompress(Codec::Ppmd, &p, text.len()).unwrap_err();
        assert!(format!("{e:#}").contains("too much memory"), "{e:#}");
        let lzma_sdk = |d: &[u8], hint| crate::sdk::encode(d, &lzma_params(Mode::Ultra, hint, 2));
        let mut l = lzma_sdk(&text, Hint::Text).unwrap();
        assert_eq!(decompress(Codec::LzmaSdk, &l, text.len()).unwrap(), text);
        l[0] = 38; // 1 GiB dictionary
        let e = decompress(Codec::LzmaSdk, &l, text.len()).unwrap_err();
        assert!(format!("{e:#}").contains("too much memory"), "{e:#}");
    }

    #[test]
    fn every_codec_roundtrips() {
        let text: Vec<u8> = (0..200_000u32).flat_map(|i| format!("line {} of {}\n", i % 977, i % 13).into_bytes()).collect();
        let lzma = |mode, hint| crate::sdk::encode(&text, &lzma_params(mode, hint, 2)).unwrap();
        let lr = |min| lr_lzma(&mut text.clone(), min, &lzma_params(Mode::Default, Hint::Text, 2), None).unwrap().1.unwrap();
        let enc: Vec<(Codec, Vec<u8>)> = vec![
            (Codec::Ppmd, ppmd(&text).unwrap()),
            (Codec::LrPpmd, lr_ppmd(&text).unwrap()),
            (Codec::LrLzma, lr(64)),
            (Codec::LrLzma, lr(1 << 30)), // no repeat that long: literals only
            (Codec::LzmaSdk, lzma(Mode::Ultra, Hint::Text)),
            (Codec::LzmaSdk, lzma(Mode::Max, Hint::Arm64)),
            (Codec::LzmaSdk, lzma(Mode::Default, Hint::Other)),
            (Codec::Zstd, zstd(&text, 19, 1).unwrap()),
            (Codec::Zstd, zstd(&text, 19, 4).unwrap()),
        ];
        for (c, out) in enc {
            assert!(out.len() < text.len() / 5, "{c:?} did not compress");
            assert_eq!(decompress(c, &out, text.len()).unwrap(), text, "{c:?}");
            assert!(decompress(c, &out[..out.len() / 2], text.len()).is_err(), "{c:?} truncated accepted");
            let mut longer = out.clone();
            longer.push(0);
            if matches!(c, Codec::LzmaSdk | Codec::LrLzma) {
                assert!(decompress(c, &longer, text.len()).is_err(), "{c:?} trailing byte accepted");
            }
        }
        // every mode: buffered and streamed output decode to the input, inside the
        // memory bounds the reader enforces
        for mode in [Mode::Fast, Mode::Default, Mode::Max, Mode::Ultra] {
            for hint in [Hint::Text, Hint::Arm64, Hint::Other, Hint::Dense, Hint::Sound(4), Hint::Sound(3), Hint::Pixels, Hint::Packed] {
                let (c, out) = compress(&mut text.clone(), mode, hint, 2, None).unwrap();
                let out = out.unwrap();
                assert_eq!(decompress(c, &out, text.len()).unwrap(), text, "{mode:?} {hint:?}");
                let mut sink = Vec::new();
                let (c2, buf) = compress(&mut text.clone(), mode, hint, 2, Some(&mut sink)).unwrap();
                let streamed = buf.unwrap_or(sink);
                assert_eq!((c2, &streamed), (c, &out), "{mode:?} {hint:?}: streamed output differs");
                let expect = match (mode, hint) {
                    (Mode::Fast, Hint::Packed) => Codec::Store,
                    (Mode::Fast, _) => Codec::Zstd,
                    (Mode::Default | Mode::Max, Hint::Text) => Codec::LrLzma,
                    (Mode::Ultra, Hint::Text) => c, // whichever of the two PPMd variants won
                    _ => Codec::LzmaSdk,
                };
                assert_eq!(c, expect, "{mode:?} {hint:?}");
                assert!(mode != Mode::Ultra || hint != Hint::Text || matches!(c, Codec::Ppmd | Codec::LrPpmd));
            }
        }
        // data that does not compress is stored, and comes back
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        let noise: Vec<u8> = (0..300_000).map(|_| { s ^= s << 13; s ^= s >> 7; s ^= s << 17; (s >> 24) as u8 }).collect();
        for mode in [Mode::Fast, Mode::Default, Mode::Max, Mode::Ultra] {
            for hint in [Hint::Text, Hint::Other] {
                let (c, out) = compress(&mut noise.clone(), mode, hint, 1, None).unwrap();
                assert_eq!(c, Codec::Store, "{mode:?} {hint:?}");
                assert_eq!(decompress(c, &out.unwrap(), noise.len()).unwrap(), noise);
            }
        }
    }
}
