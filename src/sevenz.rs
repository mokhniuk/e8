//! Our own 7z writer.
//!
//! The 7z container is written here so we control the compression: files are grouped
//! by content type, each group gets the coder chain that suits it, and the encoders
//! are the strongest ones standard 7-Zip can decode:
//!
//! - text: LZMA2 (lc=4); in ultra mode PPMd or LZMA2, whichever is smaller
//! - x86 / ARM64 programs: BCJ / ARM64 branch filter, then LZMA2
//! - PCM audio: Delta filter, then LZMA2
//! - already-compressed files: stored, unless they share content with each other or
//!   turn out to shrink (see `classify::worth_compressing`)
//! - LZMA2 comes from 7-Zip's own encoder (LZMA SDK): dictionary 32 MiB by default,
//!   up to 192 MiB in max mode, 128 MiB in ultra
//!
//! Every archive is plain 7z: 7-Zip, p7zip, Keka etc. read it without plugins.
//!
//! Folders are packed the way 7-Zip packs them: the data is cut into pieces of 128 or
//! 256 MiB, each piece is read from disk, filtered and encoded on its own threads, and
//! as many run at once as fit a memory budget. The pieces of a folder form one LZMA2
//! stream, which 7-Zip also unpacks on several threads. Only text in ultra mode is
//! loaded as whole blocks (PPMd needs the block at once).
//!
//! Layout notes: coders in a folder are listed in decoding order (packed stream ->
//! coder 0 -> coder 1 -> ... -> file data), bound by pairs (i+1, i). CRCs of files go
//! into SubStreamsInfo. With a password, AES-256 (key: SHA-256 x 2^19, as 7-Zip does)
//! is coder 0 of every folder and the header is encrypted too, hiding file names.

use crate::classify::{self, Class};
use crate::codec::{self, Mode};
use crate::pack::Item;
use crate::sdk;
use anyhow::{Context, Result, anyhow, ensure};
use rayon::prelude::*;
use crate::pack::{Bail, Gate};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;

const SIGNATURE: [u8; 6] = [b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C];
const K_END: u8 = 0x00;
const K_HEADER: u8 = 0x01;
const K_MAIN_STREAMS_INFO: u8 = 0x04;
const K_FILES_INFO: u8 = 0x05;
const K_PACK_INFO: u8 = 0x06;
const K_UNPACK_INFO: u8 = 0x07;
const K_SUBSTREAMS_INFO: u8 = 0x08;
const K_SIZE: u8 = 0x09;
const K_CRC: u8 = 0x0A;
const K_FOLDER: u8 = 0x0B;
const K_CODERS_UNPACK_SIZE: u8 = 0x0C;
const K_NUM_UNPACK_STREAM: u8 = 0x0D;
const K_EMPTY_STREAM: u8 = 0x0E;
const K_EMPTY_FILE: u8 = 0x0F;
const K_NAME: u8 = 0x11;
const K_MTIME: u8 = 0x14;
const K_WIN_ATTRIBUTES: u8 = 0x15;
const K_ENCODED_HEADER: u8 = 0x17;

const ID_COPY: &[u8] = &[0x00];
const ID_DELTA: &[u8] = &[0x03];
const ID_X86: &[u8] = &[0x03, 0x03, 0x01, 0x03];
const ID_ARM64: &[u8] = &[0x0A];
const ID_LZMA2: &[u8] = &[0x21];
const ID_PPMD: &[u8] = &[0x03, 0x04, 0x01];
const ID_AES: &[u8] = &[0x06, 0xF1, 0x07, 0x01];

/// 7z stores Unix mode in the high 16 bits of the attributes when this bit is set.
const UNIX_EXTENSION: u32 = 0x8000;
const NT_UNIX_DIFF: i64 = 11_644_473_600;

/// PPMd model order (7-Zip's own "ultra" value).
const PPMD_ORDER: u32 = 32;
/// 7-Zip needs this much memory to unpack a full-size text block, so stay well under
/// our own format's 1 GiB. Measured on 120 MB of HTML: 256 MiB 2.33 MB, 512 MiB 2.16 MB.
const PPMD_MEM_CAP: u64 = 512 << 20;

struct Coder {
    id: &'static [u8],
    props: Vec<u8>,
}

/// One solid block ("folder" in 7z terms), compressed.
struct Folder {
    /// decoding order
    coders: Vec<Coder>,
    /// output size of each coder, same order (last = total size of the files)
    sizes: Vec<u64>,
    packed: Vec<u8>,
    /// where the packed stream starts inside `packed` (skips property bytes)
    start: usize,
    entries: Vec<Entry>,
}

struct Entry {
    name: String,
    mtime: i64,
    attrs: u32,
    is_dir: bool,
    /// size and CRC-32 for entries with data
    stream: Option<(u64, u32)>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Text,
    Binary,
    X86,
    Arm64,
    Audio(u8),
    Image(u8),
    /// compressed by name, worth a big dictionary after all: 7-Zip's own settings
    Dense,
    /// compressed already: LZMA2 with light settings picks up what is left to gain
    Packed,
    /// the same in fast mode: copied
    Stored,
}

fn number(out: &mut Vec<u8>, mut v: u64) {
    let mut first = 0u64;
    let mut mask = 0x80u64;
    let mut i = 0;
    while i < 8 {
        if v < (1u64 << (7 * (i + 1))) {
            first |= v >> (8 * i);
            break;
        }
        first |= mask;
        mask >>= 1;
        i += 1;
    }
    out.push(first as u8);
    for _ in 0..i {
        out.push(v as u8);
        v >>= 8;
    }
}

fn bits(out: &mut Vec<u8>, bits: impl Iterator<Item = bool>) {
    let (mut cur, mut n) = (0u8, 0);
    for b in bits {
        cur = (cur << 1) | b as u8;
        n += 1;
        if n == 8 {
            out.push(cur);
            (cur, n) = (0, 0);
        }
    }
    if n > 0 {
        out.push(cur << (8 - n));
    }
}

fn entry_for(it: &Item, stream: Option<(u64, u32)>) -> Entry {
    let name = match std::str::from_utf8(&it.rel) {
        Ok(s) => s.to_owned(),
        Err(_) => {
            let s = String::from_utf8_lossy(&it.rel).into_owned();
            eprintln!("warning: {s}: name is not UTF-8, stored with replacement characters");
            s
        }
    };
    let mode = it.meta.mode();
    let dos = if it.meta.is_dir() { 0x10 } else { 0x20 };
    Entry {
        name,
        mtime: it.meta.mtime(),
        attrs: UNIX_EXTENSION | dos | ((mode & 0o177777) << 16),
        is_dir: it.meta.is_dir(),
        stream,
    }
}

// ---------------------------------------------------------------------------------------
// encryption (7zAES)

struct Aes {
    key: zeroize::Zeroizing<[u8; 32]>,
    salt: [u8; 16],
}

const AES_CYCLES_POWER: u8 = 19;

impl Aes {
    fn new(password: &[u8]) -> Result<Aes> {
        use sha2::Digest;
        let pw = std::str::from_utf8(password).context("7z passwords must be UTF-8")?;
        let pw16: zeroize::Zeroizing<Vec<u8>> = zeroize::Zeroizing::new(pw.encode_utf16().flat_map(|c| c.to_le_bytes()).collect());
        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt).map_err(|e| anyhow!("no secure random source: {e}"))?;
        let mut sha = sha2::Sha256::default();
        for i in 0..(1u64 << AES_CYCLES_POWER) {
            sha.update(salt);
            sha.update(&pw16[..]);
            sha.update(i.to_le_bytes());
        }
        let mut key = zeroize::Zeroizing::new([0u8; 32]);
        key.copy_from_slice(&sha.finalize());
        Ok(Aes { key, salt })
    }

    fn cipher(&self) -> Result<aes::Aes256> {
        use aes::cipher::KeyInit;
        aes::Aes256::new_from_slice(&self.key[..]).map_err(|_| anyhow!("bad key length"))
    }

    fn fresh_iv(&self) -> Result<([u8; 16], Coder)> {
        let mut iv = [0u8; 16];
        getrandom::fill(&mut iv).map_err(|e| anyhow!("no secure random source: {e}"))?;
        let mut props = vec![0xC0 | AES_CYCLES_POWER, 0xFF];
        props.extend_from_slice(&self.salt);
        props.extend_from_slice(&iv);
        Ok((iv, Coder { id: ID_AES, props }))
    }

    /// AES-256-CBC with a fresh IV; zero-pads to the block size. Returns the coder.
    fn seal(&self, buf: &mut Vec<u8>) -> Result<Coder> {
        let (mut prev, coder) = self.fresh_iv()?;
        buf.resize(buf.len().div_ceil(16) * 16, 0);
        cbc_blocks(&self.cipher()?, &mut prev, buf);
        Ok(coder)
    }

    /// The same, as a writer for data that is produced piece by piece.
    fn stream<W: Write>(&self, w: W) -> Result<(Cbc<W>, Coder)> {
        let (prev, coder) = self.fresh_iv()?;
        Ok((Cbc { w, cipher: self.cipher()?, prev, buf: Vec::new() }, coder))
    }
}

/// CBC-encrypt whole 16-byte blocks in place; `prev` carries the chain between calls.
fn cbc_blocks(cipher: &aes::Aes256, prev: &mut [u8; 16], buf: &mut [u8]) {
    use aes::cipher::BlockCipherEncrypt;
    for chunk in buf.chunks_exact_mut(16) {
        let mut b = aes::Block::default();
        for i in 0..16 {
            b[i] = chunk[i] ^ prev[i];
        }
        cipher.encrypt_block(&mut b);
        chunk.copy_from_slice(&b);
        prev.copy_from_slice(chunk);
    }
}

struct Cbc<W: Write> {
    w: W,
    cipher: aes::Aes256,
    prev: [u8; 16],
    /// bytes waiting for a full block
    buf: Vec<u8>,
}

impl<W: Write> Write for Cbc<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        let full = self.buf.len() / 16 * 16;
        cbc_blocks(&self.cipher, &mut self.prev, &mut self.buf[..full]);
        self.w.write_all(&self.buf[..full])?;
        self.buf.drain(..full);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

impl<W: Write> Cbc<W> {
    /// Zero-pad and write the last block.
    fn finish(mut self) -> std::io::Result<W> {
        if !self.buf.is_empty() {
            self.buf.resize(16, 0);
            cbc_blocks(&self.cipher, &mut self.prev, &mut self.buf);
            self.w.write_all(&self.buf)?;
        }
        Ok(self.w)
    }
}

/// A packed stream on its way out: as it is, or encrypted.
enum Layer<W: Write> {
    Plain(W),
    Aes(Cbc<W>),
}

impl<W: Write> Write for Layer<W> {
    fn write(&mut self, d: &[u8]) -> std::io::Result<usize> {
        match self {
            Layer::Plain(w) => w.write(d),
            Layer::Aes(w) => w.write(d),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<W: Write> Layer<W> {
    fn new(w: W, aes: Option<&Aes>) -> Result<(Self, Option<Coder>)> {
        Ok(match aes {
            Some(a) => {
                let (w, coder) = a.stream(w)?;
                (Layer::Aes(w), Some(coder))
            }
            None => (Layer::Plain(w), None),
        })
    }

    fn finish(self) -> std::io::Result<W> {
        match self {
            Layer::Plain(w) => Ok(w),
            Layer::Aes(w) => w.finish(),
        }
    }
}

/// Counts and checksums what passes through to the inner writer.
struct Tally<W: Write> {
    w: W,
    n: u64,
    crc: crc32fast::Hasher,
}

impl<W: Write> Tally<W> {
    fn new(w: W) -> Self {
        Tally { w, n: 0, crc: crc32fast::Hasher::new() }
    }
}

impl<W: Write> Write for Tally<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.w.write_all(data)?;
        self.n += data.len() as u64;
        self.crc.update(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

/// Counts and checksums what is read from a file.
struct TallyRead {
    f: File,
    n: u64,
    crc: crc32fast::Hasher,
}

impl Read for TallyRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.f.read(buf)?;
        self.n += n as u64;
        self.crc.update(&buf[..n]);
        Ok(n)
    }
}

// ---------------------------------------------------------------------------------------
// compression

fn lzma2_params(mode: Mode, (lc, lp, pb): (i32, i32, i32), jobs: usize) -> sdk::Params {
    // text has no position structure (lc 4, pb 0): fb 32 keeps it as fast as 7-Zip
    let text = (lc, lp, pb) == (4, 0, 0);
    // the encoder's second thread finds matches; with one job there is no second thread
    let threads = if jobs > 1 { 2 } else { 1 };
    match mode {
        Mode::Ultra => sdk::Params { threads, ..sdk::Params::max(lc, lp, pb) },
        // 7-Zip "ultra" effort, hashing 5 bytes (faster) and matching longer (smaller)
        Mode::Max => sdk::Params { lc, lp, pb, fb: if text { 64 } else { 96 }, threads, level: 9, dict_max: 192 << 20, block_threads: 1, hash_bytes: 5, lean_hash: true, chain: false },
        // 7-Zip "normal" effort and dictionary, same two changes
        Mode::Default => sdk::Params { lc, lp, pb, fb: if text { 32 } else { 40 }, threads, level: 5, dict_max: 1 << 25, block_threads: 1, hash_bytes: 5, lean_hash: true, chain: false },
        Mode::Fast => sdk::Params { lc, lp, pb, fb: 0, threads: 1, level: 1, dict_max: 1 << 22, block_threads: 1, hash_bytes: 0, lean_hash: false, chain: false },
    }
}

/// LZMA2 settings for a kind of data. Sound, pixels and compressed files have their
/// own (see [`crate::codec::light`]): small pieces, one thread each.
fn params(mode: Mode, kind: Kind, jobs: usize) -> sdk::Params {
    use crate::codec::Hint;
    let light = match kind {
        Kind::Audio(d) => Some(Hint::Sound(d)),
        Kind::Image(_) => Some(Hint::Pixels),
        Kind::Packed => Some(Hint::Packed),
        _ => None,
    };
    match light {
        Some(hint) if mode != Mode::Fast => crate::codec::light(mode, hint),
        _ if kind == Kind::Dense && matches!(mode, Mode::Default | Mode::Max) => crate::codec::dense(mode, if jobs > 1 { 2 } else { 1 }),
        _ => lzma2_params(mode, lclppb(kind), jobs),
    }
}

/// The most a piece of this kind holds, whatever the mode's piece size. Nothing is
/// found far back in sound, pixels and compressed files: small pieces, so that every
/// core packs one, and later unpacks one. (Stored files gain nothing by size either:
/// small pieces keep the copies in memory small.)
fn small_piece(mode: Mode, kind: Kind) -> u64 {
    use crate::codec::Hint;
    match kind {
        Kind::Stored => 16 << 20,
        _ if mode == Mode::Fast => u64::MAX,
        Kind::Audio(d) => mode.block_size(Hint::Sound(d)) as u64,
        Kind::Image(_) => mode.block_size(Hint::Pixels) as u64,
        Kind::Packed => mode.block_size(Hint::Packed) as u64,
        _ => u64::MAX,
    }
}

/// LZMA2 literal/position settings by content: text has no position structure, ARM64
/// code is made of 4-byte words.
fn lclppb(kind: Kind) -> (i32, i32, i32) {
    match kind {
        Kind::Text => (4, 0, 0),
        Kind::Arm64 => (2, 2, 2),
        _ => (3, 0, 2),
    }
}

/// Compress one block of text held in memory (ultra mode): PPMd or LZMA2, whichever
/// comes out smaller. Returns (coders, sizes, packed bytes, start offset in packed).
fn compress_text(data: Vec<u8>, mode: Mode, jobs: usize) -> Result<(Vec<Coder>, Vec<u64>, Vec<u8>, usize)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    let raw = data.len() as u64;
    let ppmd_size = AtomicU64::new(0);
    // PPMd is quicker. Once its size is known, LZMA2 is dropped as soon as its size so
    // far, scaled to the whole block, is clearly behind.
    let stop = |inp: u64, out: u64| {
        let p = ppmd_size.load(Ordering::Relaxed);
        p != 0 && inp >= raw / 7 && out as u128 * raw as u128 * 100 > p as u128 * inp as u128 * 108
    };
    let (lz, pp) = rayon::join(
        || sdk::encode_until(&data, &lzma2_params(mode, lclppb(Kind::Text), jobs), &stop),
        || {
            let r = codec::ppmd_with(&data, PPMD_ORDER, PPMD_MEM_CAP, Vec::with_capacity(data.len() / 4 + 5));
            if let Ok(v) = &r {
                ppmd_size.store(v.len() as u64, Ordering::Relaxed);
            }
            r
        },
    );
    let pp = pp?;
    let (coders, packed, start) = match lz? {
        Some(lz) if lz.len() <= pp.len() + 4 => (vec![Coder { id: ID_LZMA2, props: vec![lz[0]] }], lz, 1),
        _ => (vec![Coder { id: ID_PPMD, props: pp[..5].to_vec() }], pp, 5),
    };
    if (packed.len() - start) as u64 >= raw {
        return Ok((vec![Coder { id: ID_COPY, props: vec![] }], vec![raw], data, 0));
    }
    Ok((coders, vec![raw], packed, start))
}

fn kind_of(it: &Item) -> Result<Kind> {
    if it.meta.file_type().is_symlink() {
        return Ok(Kind::Text);
    }
    Ok(match classify::classify(&it.abs).with_context(|| format!("reading {}", it.abs.display()))? {
        Class::Text => Kind::Text,
        Class::Binary => Kind::Binary,
        Class::ExeX86 => Kind::X86,
        Class::ExeArm64 => Kind::Arm64,
        Class::Audio(d) => Kind::Audio(d),
        Class::Pcm(l, _) => Kind::Audio(l.frame() as u8),
        Class::Image(d) => Kind::Image(d),
        Class::Pixels(l, _) => Kind::Image(l.channels),
        Class::Compressed | Class::Jpeg | Class::Mp3 | Class::Deflate(_) => Kind::Stored,
        Class::Dense => Kind::Dense,
    })
}

/// A block's files read into memory, before compression.
struct Loaded {
    data: Vec<u8>,
    /// in order; each entry's `stream` size gives its span in `data`
    entries: Vec<Entry>,
}

fn load(items: &[&Item]) -> Result<Loaded> {
    let total: u64 = items.iter().map(|it| it.meta.len()).sum();
    let mut data = Vec::with_capacity(total as usize + 64);
    let mut entries = Vec::with_capacity(items.len());
    for it in items {
        let at = data.len();
        if it.meta.file_type().is_symlink() {
            data.extend_from_slice(&std::fs::read_link(&it.abs)?.into_os_string().into_vec());
        } else {
            File::open(&it.abs)
                .and_then(|mut f| f.read_to_end(&mut data))
                .with_context(|| format!("reading {}", it.abs.display()))?;
        }
        let piece = &data[at..];
        entries.push(entry_for(it, Some((piece.len() as u64, crc32fast::hash(piece)))));
    }
    Ok(Loaded { data, entries })
}

/// Long repeats shorter than this are left to the compressors' own modelling.
const REDUNDANT_MIN_MATCH: usize = 192;

/// Split a text block in two: files that are mostly copies of other files in the block
/// (other versions of the same project, vendored copies) together with the files they
/// copy from, and everything else. LZMA2 is far better on the first kind (one long
/// match per repeat), PPMd on the second; one coder for the mix loses either way.
fn split_redundant(l: Loaded) -> Vec<Loaded> {
    let n = l.entries.len();
    if n < 2 || l.data.len() < 1 << 20 {
        return vec![l];
    }
    let lens: Vec<u64> = l.entries.iter().map(|e| e.stream.unwrap().0).collect();
    let mut starts = Vec::with_capacity(n + 1);
    let mut at = 0u64;
    for len in &lens {
        starts.push(at);
        at += len;
    }
    starts.push(at);
    // bytes of each file that repeat earlier data / that later data repeats
    let (mut copied, mut copied_from) = (vec![0u64; n], vec![0u64; n]);
    let tally = |acc: &mut [u64], mut a: u64, b: u64| {
        let mut i = starts.partition_point(|&s| s <= a) - 1;
        while a < b && i < n {
            let end = starts[i + 1].min(b);
            acc[i] += end - a;
            a = end;
            i += 1;
        }
    };
    let p = crate::lr::encode(&l.data, REDUNDANT_MIN_MATCH);
    let (mut cp, mut pos) = (0usize, 0u64);
    for _ in 0..p.matches {
        let (Ok(ll), Ok(dist), Ok(ml)) = (crate::lr::get_uv(&p.cmds, &mut cp), crate::lr::get_uv(&p.cmds, &mut cp), crate::lr::get_uv(&p.cmds, &mut cp)) else {
            return vec![l];
        };
        pos += ll;
        if dist == 0 || dist > pos {
            return vec![l];
        }
        tally(&mut copied, pos, pos + ml);
        tally(&mut copied_from, pos - dist, pos - dist + ml);
        pos += ml;
    }
    let redundant: Vec<bool> = (0..n).map(|i| lens[i] > 0 && (copied[i] * 2 >= lens[i] || copied_from[i] * 2 >= lens[i])).collect();
    let red_bytes: u64 = (0..n).filter(|&i| redundant[i]).map(|i| lens[i]).sum();
    let total = at;
    // not worth a second folder unless both sides are substantial: a small side would
    // lose more from its cold start than the better-suited coder wins back
    if red_bytes.min(total - red_bytes) * 5 < total || red_bytes.min(total - red_bytes) < (4 << 20) {
        return vec![l];
    }
    let mut parts = [Loaded { data: Vec::with_capacity(red_bytes as usize), entries: Vec::new() }, Loaded { data: Vec::with_capacity((total - red_bytes) as usize), entries: Vec::new() }];
    for (i, e) in l.entries.into_iter().enumerate() {
        let part = &mut parts[if redundant[i] { 0 } else { 1 }];
        part.data.extend_from_slice(&l.data[starts[i] as usize..starts[i + 1] as usize]);
        part.entries.push(e);
    }
    parts.into()
}

fn finish_folder(l: Loaded, mode: Mode, jobs: usize, aes: Option<&Aes>) -> Result<Folder> {
    let (mut coders, mut sizes, mut packed, mut start) = compress_text(l.data, mode, jobs)?;
    if let Some(a) = aes {
        packed.drain(..start);
        start = 0;
        sizes.insert(0, packed.len() as u64);
        coders.insert(0, a.seal(&mut packed)?);
    }
    Ok(Folder { coders, sizes, packed, start, entries: l.entries })
}

/// Read, split and compress one block of text: one or two folders.
fn build_folders(items: &[&Item], mode: Mode, jobs: usize, aes: Option<&Aes>) -> Result<Vec<Folder>> {
    split_redundant(load(items)?).into_par_iter().map(|l| finish_folder(l, mode, jobs, aes)).collect()
}

/// A text file is not loaded above this size in ultra mode: it goes through PPMd
/// straight from disk into a folder of its own.
const STREAM_ABOVE: u64 = 1 << 30;

/// Memory and threads a block of text takes while `build_folders` works on it: split
/// in two parts, each going through PPMd and LZMA2 at the same time.
fn block_cost(len: u64, mode: Mode, jobs: usize) -> (u64, u32) {
    let enc = sdk::encoder_mem(&lzma2_params(mode, lclppb(Kind::Text), jobs), len);
    (3 * len + enc + (len * 12).clamp(16 << 20, PPMD_MEM_CAP) + len / 3, 4)
}

/// Compress one big text file from disk straight into the archive, through PPMd.
fn ppmd_folder<W: Write>(it: &Item, aes: Option<&Aes>, out: &mut W) -> Result<(Folder, Packed)> {
    let ctx = || format!("reading {}", it.abs.display());
    let len = it.meta.len();
    let mut src = TallyRead { f: File::open(&it.abs).with_context(ctx)?, n: 0, crc: crc32fast::Hasher::new() };
    let (layer, aes_coder) = Layer::new(Tally::new(out), aes)?;
    // what the compressor emits, before encryption
    let mut comp = Tally::new(layer);
    let order = PPMD_ORDER;
    let mem = (len.saturating_mul(12)).clamp(16 << 20, PPMD_MEM_CAP) as u32;
    let mut props = vec![order as u8];
    props.extend_from_slice(&mem.to_le_bytes());
    let mut e = ppmd_rust::Ppmd7Encoder::new(&mut comp, order, mem).map_err(|e| anyhow!("ppmd: {e:?}"))?;
    std::io::copy(&mut src, &mut e).with_context(ctx)?;
    e.finish(false)?;
    let comp_size = comp.n;
    let packed = comp.w.finish()?;
    let (mut coders, mut sizes) = (vec![Coder { id: ID_PPMD, props }], vec![src.n]);
    if let Some(c) = aes_coder {
        coders.insert(0, c);
        sizes.insert(0, comp_size);
    }
    let entry = entry_for(it, Some((src.n, src.crc.finalize())));
    let folder = Folder { coders, sizes, packed: Vec::new(), start: 0, entries: vec![entry] };
    Ok((folder, Packed { size: packed.n, crc: packed.crc.finalize() }))
}

// ---------------------------------------------------------------------------------------
// folders packed piece by piece
//
// A folder is never loaded (text in ultra mode aside). Its data (the files end to end)
// is cut into equal pieces; each piece is read from disk, filtered and encoded on its
// own, and the outputs are written in order. A piece is a complete
// LZMA2 stream that begins with a dictionary reset, so the pieces put end to end,
// with one end mark after the last, are one LZMA2 stream again.

/// A range of one file.
struct Span<'a> {
    it: &'a Item,
    /// the file's number in its folder
    file: usize,
    /// the whole file's length
    size: u64,
    off: u64,
    len: u64,
}

struct Piece<'a> {
    spans: Vec<Span<'a>>,
    /// where the piece starts in the folder's data
    start: u64,
    len: u64,
}

/// A folder that is packed piece by piece: its files with their lengths.
struct Chunked<'a> {
    kind: Kind,
    /// pieces no bigger than this, see [`small_piece`]
    small: u64,
    files: Vec<(&'a Item, u64)>,
    total: u64,
}

impl<'a> Chunked<'a> {
    /// How many pieces of at most `piece` bytes, and the size of each: equal, and a
    /// multiple of 4 bytes (the ARM64 filter works on 4-byte words counted from the
    /// start of the folder). The count is 7-Zip's for the same data: every cut costs
    /// size (measured 0.5% per cut on 80 MiB pieces of a program), so no more of them.
    fn split(&self, piece: u64) -> (u64, u64) {
        let piece = piece.min(self.small);
        let n = self.total.div_ceil(piece.max(4)).max(1);
        (n, self.total.div_ceil(n).next_multiple_of(4))
    }

    fn pieces(&self, piece: u64) -> Vec<Piece<'a>> {
        let (_, each) = self.split(piece);
        let mut out: Vec<Piece> = Vec::new();
        let mut pos = 0u64;
        for (file, &(it, size)) in self.files.iter().enumerate() {
            let mut off = 0;
            while off < size {
                if out.last().is_none_or(|p| p.len == each) {
                    out.push(Piece { spans: Vec::new(), start: pos, len: 0 });
                }
                let p = out.last_mut().unwrap();
                let len = (size - off).min(each - p.len);
                p.spans.push(Span { it, file, size, off, len });
                p.len += len;
                off += len;
                pos += len;
            }
        }
        out
    }

    /// Bytes `from..to` of the folder's data, read from the files.
    fn read_range(&self, from: u64, to: u64) -> std::io::Result<Vec<u8>> {
        let mut spans = Vec::new();
        let mut at = 0u64;
        for (file, &(it, size)) in self.files.iter().enumerate() {
            let (a, b) = (from.max(at), to.min(at + size));
            if a < b {
                spans.push(Span { it, file, size, off: a - at, len: b - a });
            }
            at += size;
            if at >= to {
                break;
            }
        }
        let mut out = Vec::with_capacity(to.saturating_sub(from) as usize);
        SpanRead::new(&spans).read_to_end(&mut out)?;
        Ok(out)
    }

    /// The filter for a piece, in the state it has where the piece begins, with the
    /// bytes around the piece that it needs: the ones before it are filtered first
    /// and thrown away, the ones after it let the filter finish the piece's last bytes.
    ///
    /// (Those bytes are read apart from the piece itself. A file rewritten in between
    /// would not unpack to what its checksum says, and 7-Zip would report it.)
    fn filter(&self, piece: &Piece) -> std::io::Result<(Filter, Vec<u8>, Vec<u8>)> {
        let (start, end) = (piece.start, piece.start + piece.len);
        Ok(match self.kind {
            // (positions count modulo 4 GiB, as 7-Zip's do)
            Kind::Arm64 => (Filter::Arm64 { pos: start as u32 }, Vec::new(), Vec::new()),
            Kind::X86 => {
                let before = self.x86_run_in(start)?;
                let from = start - before.len() as u64;
                let after = self.read_range(end, (end + X86_LOOK).min(self.total))?;
                (Filter::X86 { pos: from as u32, mask: 0 }, before, after)
            }
            Kind::Audio(d) | Kind::Image(d) => {
                let d = (d as u64).max(1);
                let before = self.read_range(start.saturating_sub(d), start)?;
                (Filter::Delta { d: d as usize, hist: [0; 256], k: 0 }, before, Vec::new())
            }
            _ => (Filter::None, Vec::new(), Vec::new()),
        })
    }

    /// The bytes before `start` from which a fresh x86 filter arrives at `start` in
    /// the state the filter of the whole folder has there. The filter's state is what
    /// it remembers of the E8/E9 bytes just behind it, three bytes back at most, and
    /// it skips the four bytes after one it converts: after a run of bytes without
    /// E8 or E9 it is back in its first state. So start right after the last such run.
    fn x86_run_in(&self, start: u64) -> std::io::Result<Vec<u8>> {
        const CLEAR: usize = 16;
        let mut back = 4096u64;
        loop {
            let from = start.saturating_sub(back);
            let w = self.read_range(from, start)?;
            let mut run = 0;
            for j in (0..w.len()).rev() {
                run = if w[j] & 0xFE == 0xE8 { 0 } else { run + 1 };
                if run == CLEAR {
                    return Ok(w[j + CLEAR..].to_vec());
                }
            }
            if from == 0 {
                // (no such run: from the very beginning, where the state is the first one)
                return Ok(w);
            }
            back *= 16;
        }
    }

    /// The finished folder, from what the writer recorded about its packed stream.
    fn folder(&self, piece: u64, stream: Stream) -> Result<Folder> {
        // a file's CRC from the CRCs of its ranges, which were taken in order
        let pieces = self.pieces(piece);
        let spans = pieces.iter().flat_map(|p| &p.spans);
        ensure!(spans.clone().count() == stream.crcs.len(), "internal: 7z pieces and checksums do not match");
        let mut sums = vec![crc32fast::Hasher::new(); self.files.len()];
        for (s, crc) in spans.zip(&stream.crcs) {
            sums[s.file].combine(&crc32fast::Hasher::new_with_initial_len(*crc, s.len));
        }
        let entries = self.files.iter().zip(sums).map(|(&(it, size), h)| entry_for(it, Some((size, h.finalize())))).collect();
        let lzma2 = Coder { id: ID_LZMA2, props: vec![stream.prop] };
        let mut coders = match self.kind {
            Kind::Stored => vec![Coder { id: ID_COPY, props: vec![] }],
            Kind::Arm64 => vec![lzma2, Coder { id: ID_ARM64, props: vec![] }],
            Kind::X86 => vec![lzma2, Coder { id: ID_X86, props: vec![] }],
            Kind::Audio(d) | Kind::Image(d) => vec![lzma2, Coder { id: ID_DELTA, props: vec![d.max(1) - 1] }],
            _ => vec![lzma2],
        };
        let mut sizes = vec![self.total; coders.len()];
        if let Some(c) = stream.aes {
            coders.insert(0, c);
            sizes.insert(0, stream.comp);
        }
        Ok(Folder { coders, sizes, packed: Vec::new(), start: 0, entries })
    }
}

/// Reads a run of file ranges as one stream and takes the CRC-32 of each range.
struct SpanRead<'a, 's> {
    spans: &'s [Span<'a>],
    next: usize,
    /// the open range and how much of it is left
    cur: Option<(Box<dyn Read + Send>, u64)>,
    crc: crc32fast::Hasher,
    crcs: Vec<u32>,
}

impl<'a, 's> SpanRead<'a, 's> {
    fn new(spans: &'s [Span<'a>]) -> Self {
        SpanRead { spans, next: 0, cur: None, crc: crc32fast::Hasher::new(), crcs: Vec::with_capacity(spans.len()) }
    }

    fn open(s: &Span) -> std::io::Result<Box<dyn Read + Send>> {
        if s.it.meta.file_type().is_symlink() {
            let target = std::fs::read_link(&s.it.abs)?.into_os_string().into_vec();
            if target.len() as u64 != s.size {
                return Err(std::io::Error::other("the link changed while archiving"));
            }
            return Ok(Box::new(std::io::Cursor::new(target[s.off as usize..(s.off + s.len) as usize].to_vec())));
        }
        let mut f = File::open(&s.it.abs)?;
        if s.off > 0 {
            f.seek(SeekFrom::Start(s.off))?;
        }
        Ok(Box::new(f))
    }

    /// The CRCs, one per range. Fails unless every range was read to its end.
    fn finish(mut self) -> Result<Vec<u32>> {
        if let Some((_, 0)) = self.cur {
            self.crcs.push(self.crc.finalize());
            self.next += 1;
        }
        ensure!(self.next == self.spans.len() && self.crcs.len() == self.spans.len(), "internal: a 7z piece was not read to its end");
        Ok(self.crcs)
    }
}

impl Read for SpanRead<'_, '_> {
    /// Fills `buf` across ranges: only the end of the piece returns less.
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let named = |s: &Span, e: std::io::Error| std::io::Error::new(e.kind(), format!("reading {}: {e}", s.it.abs.display()));
        let mut done = 0;
        while done < buf.len() {
            let Some(s) = self.spans.get(self.next) else { break };
            let Some((src, left)) = &mut self.cur else {
                self.cur = Some((Self::open(s).map_err(|e| named(s, e))?, s.len));
                continue;
            };
            if *left == 0 {
                self.crcs.push(std::mem::take(&mut self.crc).finalize());
                self.cur = None;
                self.next += 1;
                continue;
            }
            let want = (*left).min((buf.len() - done) as u64) as usize;
            let n = src.read(&mut buf[done..done + want]).map_err(|e| named(s, e))?;
            if n == 0 {
                return Err(std::io::Error::other(format!("{} changed while archiving", s.it.abs.display())));
            }
            self.crc.update(&buf[done..done + n]);
            *left -= n as u64;
            done += n;
        }
        Ok(done)
    }
}

/// 7-Zip's ARM64 branch filter, encoding direction: the targets of BL and ADRP become
/// absolute, so calls to one function look alike. `buf` sits at offset `pos` of the
/// filtered stream; whole 4-byte words are converted, a shorter tail is left alone.
fn arm64_encode(buf: &mut [u8], pos: u32) {
    for (i, w) in buf.chunks_exact_mut(4).enumerate() {
        let pc = pos.wrapping_add((i as u32).wrapping_mul(4));
        let mut instr = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        if instr >> 26 == 0x25 {
            // BL: 26-bit word offset
            instr = 0x9400_0000 | (instr.wrapping_add(pc >> 2) & 0x03FF_FFFF);
        } else if instr & 0x9F00_0000 == 0x9000_0000 {
            // ADRP: 21-bit page offset, converted only within +-512 MiB
            let src = ((instr >> 29) & 3) | ((instr >> 3) & 0x001F_FFFC);
            if src.wrapping_add(0x0002_0000) & 0x001C_0000 != 0 {
                continue;
            }
            let dest = src.wrapping_add(pc >> 12);
            instr &= 0x9000_001F;
            instr |= (dest & 3) << 29;
            instr |= (dest & 0x0003_FFFC) << 3;
            instr |= 0u32.wrapping_sub(dest & 0x0002_0000) & 0x00E0_0000;
        } else {
            continue;
        }
        w.copy_from_slice(&instr.to_le_bytes());
    }
}

/// The x86 filter looks this many bytes past an E8/E9 byte (a call's or jump's target).
const X86_LOOK: u64 = 4;

/// 7-Zip's x86 branch filter (BCJ), encoding direction: the relative targets of CALL
/// (E8) and JMP (E9) become absolute. `buf` sits at offset `pos` of the filtered
/// stream, `mask` is what the filter remembers between calls (0 at first). Returns how
/// many bytes are done; the last few (under 5) need the bytes that follow them.
fn x86_encode(buf: &mut [u8], pos: u32, mask: &mut u32) -> usize {
    const ALLOWED: [bool; 8] = [true, true, true, false, true, false, false, false];
    const BIT: [u32; 8] = [0, 1, 2, 2, 3, 3, 3, 3];
    let top = |b: u8| b == 0x00 || b == 0xFF;
    if buf.len() < 5 {
        return 0;
    }
    let end = buf.len() - 5;
    // distance to the last E8/E9 seen; one byte before the buffer at first
    let mut prev: isize = -1;
    let mut m = *mask;
    let mut i = 0usize;
    while i <= end {
        if buf[i] & 0xFE != 0xE8 {
            i += 1;
            continue;
        }
        let gap = i as isize - prev;
        prev = i as isize;
        if gap > 3 {
            m = 0;
        } else {
            m = (m << (gap - 1)) & 7;
            if m != 0 && (!ALLOWED[m as usize] || top(buf[i + 4 - BIT[m as usize] as usize])) {
                m = (m << 1) | 1;
                i += 1;
                continue;
            }
        }
        if top(buf[i + 4]) {
            let mut src = u32::from_le_bytes([buf[i + 1], buf[i + 2], buf[i + 3], buf[i + 4]]);
            let dest = loop {
                let dest = src.wrapping_add(pos.wrapping_add(i as u32).wrapping_add(5));
                if m == 0 {
                    break dest;
                }
                let index = BIT[m as usize] * 8;
                if !top((dest >> (24 - index)) as u8) {
                    break dest;
                }
                src = dest ^ ((1u32 << (32 - index)) - 1);
            };
            buf[i + 1] = dest as u8;
            buf[i + 2] = (dest >> 8) as u8;
            buf[i + 3] = (dest >> 16) as u8;
            buf[i + 4] = if dest >> 24 & 1 == 1 { 0xFF } else { 0 };
            i += 4;
        } else {
            m = (m << 1) | 1;
        }
        i += 1;
    }
    let gap = i as isize - prev;
    *mask = if gap > 3 { 0 } else { m << (gap - 1) };
    i
}

/// A 7-Zip filter in the encoding direction, run over a stream part by part.
enum Filter {
    None,
    /// `pos`: where the next byte sits in the folder's data
    Arm64 { pos: u32 },
    X86 { pos: u32, mask: u32 },
    /// each byte minus the one `d` bytes before it; `hist` holds the last `d` bytes
    Delta { d: usize, hist: [u8; 256], k: usize },
}

impl Filter {
    /// Convert the front of `buf` in place; returns how many bytes are done. The rest
    /// (a few bytes) must come again with more data behind it, unless this is the
    /// `last` part: then everything is done.
    fn run(&mut self, buf: &mut [u8], last: bool) -> usize {
        let done = match self {
            Filter::None => buf.len(),
            Filter::Arm64 { pos } => {
                let whole = buf.len() & !3;
                arm64_encode(&mut buf[..whole], *pos);
                *pos = pos.wrapping_add(whole as u32);
                whole
            }
            Filter::X86 { pos, mask } => {
                let n = x86_encode(buf, *pos, mask);
                *pos = pos.wrapping_add(n as u32);
                n
            }
            Filter::Delta { d, hist, k } => {
                for b in buf.iter_mut() {
                    let v = *b;
                    *b = v.wrapping_sub(hist[*k]);
                    hist[*k] = v;
                    *k = (*k + 1) % *d;
                }
                buf.len()
            }
        };
        if last { buf.len() } else { done }
    }
}

/// A filter over a reader: skips the first `skip` filtered bytes, then hands out `left`.
struct FilterRead<R: Read> {
    r: R,
    filter: Filter,
    skip: u64,
    left: u64,
    buf: Vec<u8>,
    /// next byte to hand out, end of the filtered bytes, end of all bytes in `buf`
    at: usize,
    ready: usize,
    end: usize,
    eof: bool,
}

impl<R: Read> FilterRead<R> {
    fn new(r: R, filter: Filter, skip: u64, left: u64) -> Self {
        FilterRead { r, filter, skip, left, buf: vec![0; 1 << 18], at: 0, ready: 0, end: 0, eof: false }
    }

    /// Keep the bytes the filter has not done, read more, filter.
    fn refill(&mut self) -> std::io::Result<()> {
        self.buf.copy_within(self.ready..self.end, 0);
        self.end -= self.ready;
        while !self.eof && self.end < self.buf.len() {
            match self.r.read(&mut self.buf[self.end..]) {
                Ok(0) => self.eof = true,
                Ok(n) => self.end += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        self.ready = self.filter.run(&mut self.buf[..self.end], self.eof);
        self.at = 0;
        Ok(())
    }
}

impl<R: Read> Read for FilterRead<R> {
    /// Fills `out`: only the end of the data returns less.
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let mut done = 0;
        while done < out.len() && self.left > 0 {
            if self.at == self.ready {
                self.refill()?;
                if self.ready == 0 {
                    break;
                }
            }
            let have = self.ready - self.at;
            if self.skip > 0 {
                let n = self.skip.min(have as u64) as usize;
                self.at += n;
                self.skip -= n as u64;
                continue;
            }
            let n = have.min(out.len() - done).min(self.left.min(usize::MAX as u64) as usize);
            out[done..done + n].copy_from_slice(&self.buf[self.at..self.at + n]);
            self.at += n;
            self.left -= n as u64;
            done += n;
        }
        Ok(done)
    }
}

/// A packed piece: `body[skip..]` goes into the folder's stream.
struct PieceOut {
    body: Vec<u8>,
    skip: usize,
    /// LZMA2 dictionary property
    prop: u8,
    /// of each range of the piece
    crcs: Vec<u32>,
}

/// Memory and threads one piece takes while it is packed, its output included.
fn piece_cost(kind: Kind, len: u64, mode: Mode, jobs: usize) -> (u64, u32) {
    if kind == Kind::Stored {
        return (len, 1);
    }
    let p = params(mode, kind, jobs);
    (len.min(window(&p, len)) + sdk::encoder_mem(&p, len) + len / 4, p.threads as u32)
}

/// What the encoder allocates to read a piece of `len` bytes as a stream.
fn window(p: &sdk::Params, len: u64) -> u64 {
    let dict = sdk::dict_size(len, p.dict_max) as u64;
    dict + dict / 2 + (1 << 20)
}

fn pack_piece(c: &Chunked, piece: &Piece, mode: Mode, jobs: usize) -> Result<PieceOut> {
    let mut src = SpanRead::new(&piece.spans);
    if c.kind == Kind::Stored {
        let mut body = Vec::with_capacity(piece.len as usize);
        src.read_to_end(&mut body)?;
        return Ok(PieceOut { body, skip: 0, prop: 0, crcs: src.finish()? });
    }
    let p = &params(mode, c.kind, jobs);
    let (mut filter, before, after) = c.filter(piece)?;
    let (mut body, skip, prop) = if piece.len <= window(p, piece.len) {
        // smaller than the encoder's own window would be: let it work on our copy
        let mut data = Vec::with_capacity(before.len() + piece.len as usize + after.len());
        data.extend_from_slice(&before);
        src.read_to_end(&mut data)?;
        data.extend_from_slice(&after);
        filter.run(&mut data, true);
        let out = sdk::encode(&data[before.len()..data.len() - after.len()], p)?;
        let prop = out[0];
        (out, 1, prop)
    } else {
        let mut out = Vec::new();
        let prop = if matches!(filter, Filter::None) {
            sdk::encode_stream(&mut src, &mut out, p, piece.len)?
        } else {
            let skip = before.len() as u64;
            let all = std::io::Cursor::new(before).chain(&mut src).chain(std::io::Cursor::new(after));
            sdk::encode_stream(&mut FilterRead::new(all, filter, skip, piece.len), &mut out, p, piece.len)?
        };
        (out, 0, prop)
    };
    // the folder gets one end mark, after its last piece
    ensure!(body.len() > skip && body.last() == Some(&0), "lzma2 stream without an end mark");
    body.pop();
    Ok(PieceOut { body, skip, prop, crcs: src.finish()? })
}

/// What a worker hands to the writer.
enum Part {
    /// folders built in memory
    Folders(Vec<Folder>),
    Piece { out: PieceOut, lzma: bool, first: bool, last: bool },
}

impl Part {
    fn len(&self) -> u64 {
        match self {
            Part::Folders(f) => f.iter().map(|f| f.packed.len() as u64).sum(),
            Part::Piece { out, .. } => out.body.len() as u64,
        }
    }
}

/// The packed stream of a folder made of pieces, as it was written.
struct Stream {
    aes: Option<Coder>,
    prop: u8,
    /// size before encryption
    comp: u64,
    packed: Packed,
    /// of every range of every piece, in order
    crcs: Vec<u32>,
}

/// What the writer has finished, in archive order.
enum Done {
    Folder(Folder, Packed),
    Stream(Stream),
}

type Out = BufWriter<File>;

/// A folder whose pieces are being written.
struct Open {
    w: Layer<Tally<Out>>,
    aes: Option<Coder>,
    prop: u8,
    comp: u64,
    crcs: Vec<u32>,
}

struct SinkState {
    /// number of the part to write next
    next: u64,
    /// parts that came early, with the memory they hold
    ready: BTreeMap<u64, (Part, u64)>,
    /// the archive; inside `open` while a folder is being written
    out: Option<Out>,
    open: Option<Open>,
    done: Vec<Done>,
}

impl SinkState {
    fn write(&mut self, part: Part, aes: Option<&Aes>) -> Result<()> {
        match part {
            Part::Folders(folders) => {
                let out = self.out.as_mut().expect("a folder is open");
                for mut f in folders {
                    let stream = &f.packed[f.start..];
                    out.write_all(stream)?;
                    let packed = Packed { size: stream.len() as u64, crc: crc32fast::hash(stream) };
                    f.packed = Vec::new();
                    self.done.push(Done::Folder(f, packed));
                }
            }
            Part::Piece { out, lzma, first, last } => {
                if first {
                    let (w, aes) = Layer::new(Tally::new(self.out.take().expect("a folder is open")), aes)?;
                    self.open = Some(Open { w, aes, prop: 0, comp: 0, crcs: Vec::new() });
                }
                let o = self.open.as_mut().expect("no folder is open");
                let body = &out.body[out.skip..];
                o.w.write_all(body)?;
                o.comp += body.len() as u64;
                o.prop = o.prop.max(out.prop);
                o.crcs.extend(out.crcs);
                if last {
                    let mut o = self.open.take().unwrap();
                    if lzma {
                        o.w.write_all(&[0])?;
                        o.comp += 1;
                    }
                    let t = o.w.finish()?;
                    let packed = Packed { size: t.n, crc: t.crc.finalize() };
                    self.out = Some(t.w);
                    self.done.push(Done::Stream(Stream { aes: o.aes, prop: o.prop, comp: o.comp, packed, crcs: o.crcs }));
                }
            }
        }
        Ok(())
    }
}

/// Writes parts in order, whatever order they are finished in.
struct Sink<'a> {
    st: Mutex<SinkState>,
    cv: Condvar,
    gate: &'a Gate,
    aes: Option<&'a Aes>,
    failure: Mutex<Option<anyhow::Error>>,
}

impl Sink<'_> {
    fn fail(&self, e: anyhow::Error) {
        self.failure.lock().unwrap().get_or_insert(e);
        self.gate.fail();
    }

    /// Take a part; it and all that follow it without a gap are written.
    fn deposit(&self, seq: u64, part: Part, held: u64) -> Result<()> {
        let mut st = self.st.lock().unwrap();
        st.ready.insert(seq, (part, held));
        loop {
            let next = st.next;
            let Some((part, held)) = st.ready.remove(&next) else { break };
            let r = st.write(part, self.aes);
            self.gate.leave(held, 0);
            r?;
            st.next += 1;
        }
        self.cv.notify_all();
        Ok(())
    }

    /// Wait until every part before `seq` is written. None if the pipeline failed.
    fn wait(&self, seq: u64) -> Option<MutexGuard<'_, SinkState>> {
        let mut st = self.st.lock().unwrap();
        while st.next != seq {
            if self.gate.failed() {
                return None;
            }
            st = self.cv.wait_timeout(st, std::time::Duration::from_millis(20)).unwrap().0;
        }
        Some(st)
    }
}

/// Run `work` on its own thread once it fits the budget, and hand its part to the
/// writer. False if the pipeline has failed and nothing more should start.
fn spawn<'s>(
    scope: &'s std::thread::Scope<'s, '_>,
    sink: &'s Sink<'_>,
    seq: u64,
    (mem, threads): (u64, u32),
    work: impl FnOnce() -> Result<Part> + Send + 's,
) -> bool {
    if !sink.gate.enter(mem, threads) {
        return false;
    }
    scope.spawn(move || {
        // on any way out other than success (error or panic) stop the pipeline
        let mut guard = Bail(Some(sink.gate));
        let mut held = mem;
        let r = (|| -> Result<()> {
            let part = work()?;
            // only the output is still held; it is given back when it is written
            let keep = part.len().min(mem);
            sink.gate.leave(mem - keep, 0);
            held = 0;
            sink.deposit(seq, part, keep)
        })();
        sink.gate.leave(held, threads);
        match r {
            Ok(()) => guard.0 = None,
            Err(e) => sink.fail(e),
        }
    });
    true
}

/// Memory for everything that is being packed at one time: what 7-Zip would take
/// for the same files, by our cost of a piece (which is lower than 7-Zip's).
///
/// 7-Zip makes one folder of all x86 programs, one of all ARM64 programs and one of
/// everything else, and packs them one after another, the pieces of a folder side by
/// side on half the cores. We have more folders (text, binary data and stored files
/// apart), often of one piece each: counted one by one they would be packed one by
/// one. So the pieces are counted the way 7-Zip would cut its three folders, and the
/// budget is filled with pieces of any of ours.
fn memory_budget(plan: &[Job], piece: u64, mode: Mode, jobs: usize) -> u64 {
    // pieces at one time, and what one costs (the largest of ours)
    let (mut at_once, mut cost) = (0u64, 0u64);
    let mut count = |kind: Kind, total: u64| {
        let (n, each) = Chunked { kind, small: small_piece(mode, kind), files: Vec::new(), total }.split(piece);
        let (mem, threads) = piece_cost(kind, each, mode, jobs);
        at_once = at_once.max(n.min((jobs as u64 / threads as u64).max(1)));
        cost = cost.max(mem);
    };
    let mut theirs = [(Kind::X86, 0u64), (Kind::Arm64, 0), (Kind::Binary, 0)];
    for c in plan.iter().filter_map(|j| if let Job::Chunked(c) = j { Some(c) } else { None }) {
        count(c.kind, c.total);
        // (sound, pixels and compressed files go in small pieces of their own)
        if c.small == u64::MAX || c.kind == Kind::Stored {
            let k = theirs.iter().position(|t| t.0 == c.kind).unwrap_or(2);
            theirs[k].1 += c.total;
        }
    }
    for (kind, total) in theirs.into_iter().filter(|t| t.1 > 0) {
        count(kind, total);
    }
    // (no 7-Zip setting to stay under here: many small pieces in fast mode; in ultra
    // the blocks of text, which exist only there, with two PPMd models each)
    let floor = match mode {
        Mode::Fast => 1 << 30,
        Mode::Ultra => 3 << 30,
        Mode::Default | Mode::Max => 0,
    };
    (at_once * cost).max(floor)
}

/// How a run of files becomes folders.
enum Job<'a> {
    /// text in ultra mode, loaded and compressed in memory: one folder, or two when
    /// it is split
    Block(Vec<&'a Item>, u64),
    /// one text file too big to load
    Solo(&'a Item),
    Chunked(Chunked<'a>),
}

// ---------------------------------------------------------------------------------------
// header

fn write_folder(h: &mut Vec<u8>, coders: &[Coder]) {
    number(h, coders.len() as u64);
    for c in coders {
        h.push(c.id.len() as u8 | if c.props.is_empty() { 0 } else { 0x20 });
        h.extend_from_slice(c.id);
        if !c.props.is_empty() {
            number(h, c.props.len() as u64);
            h.extend_from_slice(&c.props);
        }
    }
    for i in 0..coders.len() as u64 - 1 {
        number(h, i + 1);
        number(h, i);
    }
}

struct Packed {
    size: u64,
    crc: u32,
}

/// PackInfo + UnpackInfo for a list of folders (one packed stream each).
fn write_streams(h: &mut Vec<u8>, pack_pos: u64, packed: &[Packed], folders: &[(&[Coder], &[u64])]) {
    h.push(K_PACK_INFO);
    number(h, pack_pos);
    number(h, packed.len() as u64);
    h.push(K_SIZE);
    for p in packed {
        number(h, p.size);
    }
    h.push(K_CRC);
    h.push(1);
    for p in packed {
        h.extend_from_slice(&p.crc.to_le_bytes());
    }
    h.push(K_END);

    h.push(K_UNPACK_INFO);
    h.push(K_FOLDER);
    number(h, folders.len() as u64);
    h.push(0);
    for (coders, _) in folders {
        write_folder(h, coders);
    }
    h.push(K_CODERS_UNPACK_SIZE);
    for (_, sizes) in folders {
        for &s in *sizes {
            number(h, s);
        }
    }
    h.push(K_END);
}

fn property(h: &mut Vec<u8>, id: u8, body: &[u8]) {
    h.push(id);
    number(h, body.len() as u64);
    h.extend_from_slice(body);
}

fn build_header(folders: &[Folder], packed: &[Packed], empties: &[Entry]) -> Vec<u8> {
    let mut h = vec![K_HEADER];
    if !folders.is_empty() {
        h.push(K_MAIN_STREAMS_INFO);
        let list: Vec<(&[Coder], &[u64])> = folders.iter().map(|f| (&f.coders[..], &f.sizes[..])).collect();
        write_streams(&mut h, 0, packed, &list);
        h.push(K_SUBSTREAMS_INFO);
        h.push(K_NUM_UNPACK_STREAM);
        for f in folders {
            number(&mut h, f.entries.len() as u64);
        }
        h.push(K_SIZE);
        for f in folders {
            for e in &f.entries[..f.entries.len() - 1] {
                number(&mut h, e.stream.unwrap().0);
            }
        }
        h.push(K_CRC);
        h.push(1);
        for e in folders.iter().flat_map(|f| &f.entries) {
            h.extend_from_slice(&e.stream.unwrap().1.to_le_bytes());
        }
        h.push(K_END);
        h.push(K_END);
    }

    let files: Vec<&Entry> = folders.iter().flat_map(|f| &f.entries).chain(empties).collect();
    h.push(K_FILES_INFO);
    number(&mut h, files.len() as u64);
    if !empties.is_empty() {
        let mut b = Vec::new();
        bits(&mut b, files.iter().map(|e| e.stream.is_none()));
        property(&mut h, K_EMPTY_STREAM, &b);
        if empties.iter().any(|e| !e.is_dir) {
            let mut b = Vec::new();
            bits(&mut b, empties.iter().map(|e| !e.is_dir));
            property(&mut h, K_EMPTY_FILE, &b);
        }
    }
    let mut b = vec![0u8]; // not external
    for e in &files {
        for c in e.name.encode_utf16() {
            b.extend_from_slice(&c.to_le_bytes());
        }
        b.extend_from_slice(&[0, 0]);
    }
    property(&mut h, K_NAME, &b);
    let mut b = vec![1u8, 0]; // all defined, not external
    for e in &files {
        let nt = ((e.mtime + NT_UNIX_DIFF).max(0) as u64) * 10_000_000;
        b.extend_from_slice(&nt.to_le_bytes());
    }
    property(&mut h, K_MTIME, &b);
    let mut b = vec![1u8, 0];
    for e in &files {
        b.extend_from_slice(&e.attrs.to_le_bytes());
    }
    property(&mut h, K_WIN_ATTRIBUTES, &b);
    h.push(K_END); // files info
    h.push(K_END); // header
    h
}

// ---------------------------------------------------------------------------------------

/// Write a 7z archive from scanned items.
pub(crate) fn write(file: File, items: &[Item], mode: Mode, jobs: usize, password: Option<&[u8]>) -> Result<()> {
    let piece = match mode {
        Mode::Fast => 16 << 20,
        // 7-Zip's own piece sizes at these dictionary sizes. For text, less is costly:
        // 96 MiB split two versions of one big crate apart, 9% on source code.
        Mode::Default => 128 << 20,
        Mode::Max | Mode::Ultra => 256 << 20,
    };
    write_with(file, items, mode, jobs, password, STREAM_ABOVE, piece)
}

/// `stream_above`: see STREAM_ABOVE. `piece`: the size of a piece of a folder, and of
/// a block of text that is loaded.
fn write_with(file: File, items: &[Item], mode: Mode, jobs: usize, password: Option<&[u8]>, stream_above: u64, piece: u64) -> Result<()> {
    let aes = password.map(Aes::new).transpose()?;
    let mut empties = Vec::new();
    let mut streams: Vec<(Kind, &Item, u64)> = Vec::new();
    // (every file is opened for this: on all cores)
    let kinds: Vec<Option<Kind>> = items
        .par_iter()
        .map(|it| if it.meta.file_type().is_file() && it.meta.len() > 0 { kind_of(it).map(Some) } else { Ok(None) })
        .collect::<Result<_>>()?;
    for (it, kind) in items.iter().zip(kinds) {
        let ft = it.meta.file_type();
        if ft.is_dir() || (ft.is_file() && it.meta.len() == 0) {
            empties.push(entry_for(it, None));
        } else if ft.is_symlink() {
            // (the size in the metadata is not the target's length on every file system)
            let target = std::fs::read_link(&it.abs).with_context(|| format!("reading {}", it.abs.display()))?;
            streams.push((Kind::Text, it, target.into_os_string().into_vec().len() as u64));
        } else if let Some(kind) = kind {
            streams.push((kind, it, it.meta.len()));
        }
    }
    // Already-compressed files get light settings (fast mode: stored), except those
    // that turn out to shrink or to share content with each other (7-Zip's dictionary
    // would find that): a folder of their own with 7-Zip's settings.
    if mode != Mode::Fast {
        let stored: Vec<usize> = (0..streams.len()).filter(|&k| streams[k].0 == Kind::Stored).collect();
        let files: Vec<(&std::path::Path, u64)> = stored.iter().map(|&k| (streams[k].1.abs.as_path(), streams[k].2)).collect();
        for (&k, worth) in stored.iter().zip(classify::worth_compressing(&files)?) {
            streams[k].0 = if worth == classify::Worth::No { Kind::Packed } else { Kind::Dense };
        }
    }
    // Similar files next to each other: by type, then extension. Inside an extension,
    // text by path: a project's files, and versions of one project, stay together
    // (measured 1% smaller than by file name). Programs and binary data by file name
    // first: the same library built for two processors, or shipped in two places, ends
    // up side by side whatever folders the copies are in (measured 6% smaller on an
    // app with x64 and ARM64 builds of its libraries, 0.03% on one without).
    let ext = |it: &Item| {
        let name = it.rel.rsplit(|&c| c == b'/').next().unwrap_or(&[]);
        match name.iter().rposition(|&c| c == b'.') {
            Some(i) if i > 0 => name[i + 1..].to_ascii_lowercase(),
            _ => Vec::new(),
        }
    };
    let name = |k: Kind, it: &Item| if k == Kind::Text { Vec::new() } else { it.rel.rsplit(|&c| c == b'/').next().unwrap_or(&[]).to_vec() };
    streams.sort_by_cached_key(|(k, it, _)| (*k, ext(it), name(*k, it), it.rel.clone()));

    // Runs of one kind become folders. A folder packed piece by piece holds up to
    // eight pieces: more would only make single files slower to get at.
    let mut plan: Vec<Job> = Vec::new();
    for (k, it, len) in streams {
        // text in ultra mode goes through PPMd, which needs a block at once
        if k == Kind::Text && mode == Mode::Ultra {
            match plan.last_mut() {
                _ if len > stream_above => plan.push(Job::Solo(it)),
                Some(Job::Block(b, acc)) if *acc + len <= piece => {
                    b.push(it);
                    *acc += len;
                }
                _ => plan.push(Job::Block(vec![it], len)),
            }
            continue;
        }
        match plan.last_mut() {
            Some(Job::Chunked(c)) if c.kind == k && c.total + len <= piece.saturating_mul(8) => {
                c.files.push((it, len));
                c.total += len;
            }
            _ => plan.push(Job::Chunked(Chunked { kind: k, small: small_piece(mode, k), files: vec![(it, len)], total: len })),
        }
    }

    let mut out = BufWriter::with_capacity(1 << 20, file);
    out.write_all(&[0u8; 32])?; // signature header, filled in at the end

    let gate = Gate::new(memory_budget(&plan, piece, mode, jobs.max(1)), jobs.max(1) as u32);
    let sink = Sink {
        st: Mutex::new(SinkState { next: 0, ready: BTreeMap::new(), out: Some(out), open: None, done: Vec::new() }),
        cv: Condvar::new(),
        gate: &gate,
        aes: aes.as_ref(),
        failure: Mutex::new(None),
    };
    std::thread::scope(|scope| {
        let (sink, aes) = (&sink, aes.as_ref());
        let mut seq = 0u64;
        'plan: for job in &plan {
            match job {
                Job::Block(items, len) => {
                    let work = move || Ok(Part::Folders(build_folders(items, mode, jobs, aes)?));
                    if !spawn(scope, sink, seq, block_cost(*len, mode, jobs), work) {
                        break 'plan;
                    }
                    seq += 1;
                }
                Job::Solo(it) => {
                    // straight into the archive, once everything before it is written
                    let Some(mut st) = sink.wait(seq) else { break 'plan };
                    match ppmd_folder(it, aes, st.out.as_mut().expect("a folder is open")) {
                        Ok((f, p)) => st.done.push(Done::Folder(f, p)),
                        Err(e) => {
                            drop(st);
                            sink.fail(e);
                            break 'plan;
                        }
                    }
                    st.next += 1;
                    seq += 1;
                }
                Job::Chunked(c) => {
                    let pieces = c.pieces(piece);
                    let count = pieces.len();
                    for (i, p) in pieces.into_iter().enumerate() {
                        let cost = piece_cost(c.kind, p.len, mode, jobs);
                        let work = move || {
                            let out = pack_piece(c, &p, mode, jobs)?;
                            Ok(Part::Piece { out, lzma: c.kind != Kind::Stored, first: i == 0, last: i + 1 == count })
                        };
                        if !spawn(scope, sink, seq, cost, work) {
                            break 'plan;
                        }
                        seq += 1;
                    }
                }
            }
        }
    });
    if let Some(e) = sink.failure.into_inner().unwrap() {
        return Err(e);
    }
    let SinkState { out, done, .. } = sink.st.into_inner().unwrap();
    let mut out = out.expect("the last folder was closed");

    let mut folders: Vec<Folder> = Vec::new();
    let mut packed: Vec<Packed> = Vec::new();
    let mut chunked = plan.iter().filter_map(|j| match j {
        Job::Chunked(c) => Some(c),
        _ => None,
    });
    for d in done {
        let (f, p) = match d {
            Done::Folder(f, p) => (f, p),
            Done::Stream(mut s) => {
                let p = std::mem::replace(&mut s.packed, Packed { size: 0, crc: 0 });
                (chunked.next().expect("a stream without a folder").folder(piece, s)?, p)
            }
        };
        folders.push(f);
        packed.push(p);
    }
    let mut pos: u64 = packed.iter().map(|p| p.size).sum();

    let mut header = build_header(&folders, &packed, &empties);
    // pack the header (file names etc.); always when encrypting, so names are hidden
    let raw_crc = crc32fast::hash(&header);
    let raw_len = header.len() as u64;
    let lz = sdk::encode(&header, &sdk::Params { dict_max: 1 << 24, ..sdk::Params::max(3, 0, 2) })?;
    if aes.is_some() || lz.len() + 40 < header.len() {
        let mut coders = vec![Coder { id: ID_LZMA2, props: vec![lz[0]] }];
        let mut sizes = vec![raw_len];
        let mut stream = lz[1..].to_vec();
        if let Some(a) = &aes {
            sizes.insert(0, stream.len() as u64);
            coders.insert(0, a.seal(&mut stream)?);
        }
        out.write_all(&stream)?;
        let mut h = vec![K_ENCODED_HEADER];
        let p = [Packed { size: stream.len() as u64, crc: crc32fast::hash(&stream) }];
        write_streams(&mut h, pos, &p, &[(&coders[..], &sizes[..])]);
        h.push(K_SUBSTREAMS_INFO);
        h.push(K_CRC);
        h.push(1);
        h.extend_from_slice(&raw_crc.to_le_bytes());
        h.push(K_END);
        h.push(K_END);
        pos += stream.len() as u64;
        header = h;
    }
    out.write_all(&header)?;

    let mut start = [0u8; 20];
    start[..8].copy_from_slice(&pos.to_le_bytes());
    start[8..16].copy_from_slice(&(header.len() as u64).to_le_bytes());
    start[16..].copy_from_slice(&crc32fast::hash(&header).to_le_bytes());
    let mut sig = [0u8; 32];
    sig[..6].copy_from_slice(&SIGNATURE);
    sig[6] = 0;
    sig[7] = 4;
    sig[8..12].copy_from_slice(&crc32fast::hash(&start).to_le_bytes());
    sig[12..].copy_from_slice(&start);
    let mut file = out.into_inner().map_err(|e| e.into_error())?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&sig)?;
    file.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_encoding() {
        let enc = |v| {
            let mut o = Vec::new();
            number(&mut o, v);
            o
        };
        assert_eq!(enc(0), [0]);
        assert_eq!(enc(127), [127]);
        assert_eq!(enc(128), [0x80, 128]);
        assert_eq!(enc(0x3FFF), [0xBF, 0xFF]);
        assert_eq!(enc(0x4000), [0xC0, 0x00, 0x40]);
        assert_eq!(enc(u64::MAX), [0xFF, 255, 255, 255, 255, 255, 255, 255, 255]);
        let mut b = Vec::new();
        bits(&mut b, [true, false, false, false, false, false, false, false, true].into_iter());
        assert_eq!(b, [0x80, 0x80]);
    }

    fn noise(n: usize, mut x: u64) -> Vec<u8> {
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    fn read_back(arc: &std::path::Path, password: Option<&[u8]>) -> (usize, Vec<(String, Vec<u8>)>) {
        let pw = password.map_or(sevenz_rust2::Password::empty(), |p| sevenz_rust2::Password::new(std::str::from_utf8(p).unwrap()));
        let mut r = sevenz_rust2::ArchiveReader::new(std::io::BufReader::new(File::open(arc).unwrap()), pw).unwrap();
        let folders = r.archive().blocks.len();
        let mut files = Vec::new();
        r.for_each_entries(|e, data| {
            if !e.is_directory {
                let mut got = Vec::new();
                data.read_to_end(&mut got)?;
                files.push((e.name.rsplit('/').next().unwrap().to_owned(), got));
            }
            Ok(true)
        })
        .unwrap();
        (folders, files)
    }

    /// 7-Zip itself, when installed, must accept the archive.
    fn seven_zip_accepts(arc: &std::path::Path, password: Option<&[u8]>, what: &str) {
        let pw = format!("-p{}", password.map_or("", |p| std::str::from_utf8(p).unwrap()));
        if let Ok(o) = std::process::Command::new("7zz").args(["t", &pw]).arg(arc).output() {
            assert!(o.status.success(), "{what}: 7zz rejects the archive: {}", String::from_utf8_lossy(&o.stdout));
        }
    }

    /// Text over the loading threshold goes through PPMd from disk in ultra mode;
    /// everything else that is big is packed piece by piece. The result must read back.
    #[test]
    fn big_files_are_streamed() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        let text: Vec<u8> = (0..40_000).flat_map(|i| format!("row {} of the log, value {}\n", i, i * 7919 % 1013).into_bytes()).collect();
        let mut bin = noise(300_000, 7);
        bin.extend(std::iter::repeat_n(0u8, 200_000));
        let jpg = [&b"\xFF\xD8\xFF"[..], &noise(150_001, 9)].concat();
        let files: [(&str, &[u8]); 5] = [("big.txt", &text), ("big.bin", &bin), ("big.jpg", &jpg), ("small.txt", b"hello\n"), ("empty", b"")];
        for (name, data) in files {
            std::fs::write(dir.join(name), data).unwrap();
        }
        let items = crate::pack::scan(&[dir.clone()], &[]).unwrap();
        for (mode, password) in [(Mode::Fast, None), (Mode::Default, None), (Mode::Max, None), (Mode::Ultra, None), (Mode::Ultra, Some(&b"pw"[..]))] {
            let arc = t.path().join("a.7z");
            write_with(File::create(&arc).unwrap(), &items, mode, 2, password, 100_000, 1 << 30).unwrap();
            let (folders, got) = read_back(&arc, password);
            // text, binary and stored; in ultra the big text file has a folder to itself
            assert_eq!(folders, if mode == Mode::Ultra { 4 } else { 3 }, "{mode:?}");
            assert_eq!(got.len(), 5, "{mode:?}");
            for (name, data) in &got {
                let want = files.iter().find(|(n, _)| n == name).unwrap().1;
                assert!(data == want, "{mode:?} {name}: content differs");
            }
            seven_zip_accepts(&arc, password, &format!("{mode:?}"));
            let on_disk = std::fs::metadata(&arc).unwrap().len();
            // 450 KB of the input is noise; the other 1.4 MB must shrink a lot
            assert!(on_disk < 700_000, "{mode:?}: {on_disk} bytes, big files were not compressed");
        }
    }

    /// Our ARM64 filter is 7-Zip's: the same bytes as the reference filter, also when
    /// the data is filtered in parts or through the reader.
    #[test]
    fn arm64_filter_matches_reference() {
        use lzma_rust2::filter::bcj::BcjWriter;
        // noise has plenty of BL (1 word in 64) and ADRP (1 in 32) look-alikes
        let mut data = noise(1_000_003, 3);
        for w in data[100_000..200_000].chunks_exact_mut(4) {
            w[3] = 0x94; // a run of real BL instructions
        }
        let mut w = BcjWriter::new_arm64(Vec::new(), 0);
        w.write_all(&data).unwrap();
        let want = w.finish().unwrap();
        assert_eq!(want.len(), data.len());
        assert!(want != data);

        let mut whole = data.clone();
        arm64_encode(&mut whole, 0);
        assert!(whole == want, "whole buffer");

        let mut parts = data.clone();
        let cut = 400_000;
        let (a, b) = parts.split_at_mut(cut);
        arm64_encode(a, 0);
        arm64_encode(b, cut as u32);
        assert!(parts == want, "two parts");

        let mut streamed = Vec::new();
        FilterRead::new(Drip(&data[..cut]), Filter::Arm64 { pos: 0 }, 0, u64::MAX).read_to_end(&mut streamed).unwrap();
        FilterRead::new(&data[cut..], Filter::Arm64 { pos: cut as u32 }, 0, u64::MAX).read_to_end(&mut streamed).unwrap();
        assert!(streamed == want, "through the reader");
    }

    /// Noise with what the x86 filter reacts to: calls and jumps whose target's top
    /// byte is 00 or FF, alone and crowded together.
    fn x86_like(n: usize, seed: u64) -> Vec<u8> {
        let mut d = noise(n, seed);
        let (mut i, mut x) = (0, seed | 1);
        while i + 8 < n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            match x % 6 {
                0 => (d[i], d[i + 4]) = (0xE8, 0x00),
                1 => (d[i], d[i + 4]) = (0xE9, 0xFF),
                2 => d[i..i + 7].copy_from_slice(&[0xE8, 0xE8, 0xE9, 0x11, 0x22, 0x00, 0xFF]),
                3 => d[i..i + 6].copy_from_slice(&[0xE8, 0xE8, 0x00, 0x33, 0xFF, 0x00]),
                4 => d[i..i + 8].copy_from_slice(&[0xE9, 0x00, 0xE8, 0xFF, 0xE8, 0x00, 0xFF, 0x00]),
                _ => {}
            }
            i += 3 + (x >> 8) as usize % 60;
        }
        d
    }

    /// Hands out a few bytes at a time.
    struct Drip<'a>(&'a [u8]);
    impl Read for Drip<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.0.len()).min(7);
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    /// Our x86 filter is 7-Zip's: the same bytes as the reference filter, also
    /// through the reader, which runs it over the data part by part.
    #[test]
    fn x86_filter_matches_reference() {
        use lzma_rust2::filter::bcj::BcjWriter;
        let mut data = x86_like(700_003, 21);
        data[300_000..310_000].fill(0xE8);
        let mut w = BcjWriter::new_x86(Vec::new(), 0);
        w.write_all(&data).unwrap();
        let want = w.finish().unwrap();
        assert_eq!(want.len(), data.len());
        let changed = want.iter().zip(&data).filter(|(a, b)| a != b).count();
        assert!(changed > 20_000, "only {changed} bytes converted: the test data is too tame");

        let mut whole = data.clone();
        Filter::X86 { pos: 0, mask: 0 }.run(&mut whole, true);
        assert!(whole == want, "whole buffer");

        let mut streamed = Vec::new();
        FilterRead::new(Drip(&data), Filter::X86 { pos: 0, mask: 0 }, 0, u64::MAX).read_to_end(&mut streamed).unwrap();
        assert!(streamed == want, "through the reader");
    }

    /// A folder's pieces are filtered apart from each other, on any thread, in any
    /// order. Put end to end they must be what one filter makes of the whole folder:
    /// that is what 7-Zip undoes. Checked for both ways a piece is packed (in memory,
    /// as a stream), with cuts inside files, inside runs of E8 bytes, and at the ends.
    #[test]
    fn pieces_are_filtered_like_the_whole_folder() {
        use lzma_rust2::filter::bcj::BcjWriter;
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        // (file names in the order the scan lists them)
        let parts: [(&str, Vec<u8>); 5] = [
            ("a", vec![0xE8; 9_001]), // no quiet run to start a filter after
            ("b", x86_like(150_003, 5)),
            ("c", vec![0xE9; 30_000]), // further back than the first look
            ("d", x86_like(70_001, 6)),
            ("e", b"\xE8\x01\x02".to_vec()), // ends inside an instruction
        ];
        for (name, data) in &parts {
            std::fs::write(dir.join(name), data).unwrap();
        }
        let items = crate::pack::scan(&[dir.clone()], &[]).unwrap();
        let files: Vec<(&Item, u64)> = items.iter().filter(|it| it.meta.is_file()).map(|it| (it, it.meta.len())).collect();
        assert_eq!(files.len(), parts.len());
        let whole: Vec<u8> = files.iter().flat_map(|(it, _)| std::fs::read(&it.abs).unwrap()).collect();
        let total = whole.len() as u64;

        let x86 = {
            let mut w = BcjWriter::new_x86(Vec::new(), 0);
            w.write_all(&whole).unwrap();
            w.finish().unwrap()
        };
        let arm64 = {
            let mut w = BcjWriter::new_arm64(Vec::new(), 0);
            w.write_all(&whole).unwrap();
            w.finish().unwrap()
        };
        let delta = |d: usize| -> Vec<u8> { (0..whole.len()).map(|i| whole[i].wrapping_sub(if i >= d { whole[i - d] } else { 0 })).collect() };
        let cases = [(Kind::X86, x86), (Kind::Arm64, arm64), (Kind::Audio(1), delta(1)), (Kind::Audio(4), delta(4)), (Kind::Audio(6), delta(6)), (Kind::Binary, whole.clone())];
        for (kind, want) in &cases {
            let c = Chunked { kind: *kind, small: u64::MAX, files: files.clone(), total };
            for piece in [4_000u64, 65_536, 100_000, 1 << 30] {
                let (mut in_memory, mut streamed) = (Vec::new(), Vec::new());
                for p in c.pieces(piece) {
                    let (mut filter, before, after) = c.filter(&p).unwrap();
                    let own = c.read_range(p.start, p.start + p.len).unwrap();
                    let mut data = [&before[..], &own, &after].concat();
                    filter.run(&mut data, true);
                    in_memory.extend_from_slice(&data[before.len()..before.len() + own.len()]);

                    let (filter, before, after) = c.filter(&p).unwrap();
                    let skip = before.len() as u64;
                    let all = [&before[..], &own, &after].concat();
                    FilterRead::new(Drip(&all), filter, skip, p.len).read_to_end(&mut streamed).unwrap();
                }
                let name = match kind {
                    Kind::X86 => "x86".to_owned(),
                    Kind::Arm64 => "arm64".to_owned(),
                    Kind::Audio(d) => format!("delta {d}"),
                    _ => "none".to_owned(),
                };
                assert!(in_memory == *want, "{name}, pieces of {piece}: in memory");
                assert!(streamed == *want, "{name}, pieces of {piece}: as a stream");
            }
        }
    }

    /// x86 programs and audio are packed in pieces like everything else, so they get
    /// a memory budget that lets pieces run side by side.
    #[test]
    fn every_kind_gets_a_budget() {
        for kind in [Kind::X86, Kind::Audio(4), Kind::Arm64, Kind::Binary, Kind::Text] {
            for mode in [Mode::Default, Mode::Max] {
                let piece = 128 << 20;
                let small = small_piece(mode, kind);
                let plan = [Job::Chunked(Chunked { kind, small, files: Vec::new(), total: 4 * piece })];
                // four pieces on two threads each; sound in small pieces, one thread each
                let (one, threads) = piece_cost(kind, piece.min(small), mode, 8);
                assert_eq!(threads, if kind == Kind::Audio(4) { 1 } else { 2 }, "{mode:?}");
                assert_eq!(memory_budget(&plan, piece, mode, 8), (8 / threads as u64) * one);
                assert_eq!(memory_budget(&plan, piece, mode, 1), piece_cost(kind, piece.min(small), mode, 1).0);
            }
        }
        // Folders of one piece each are not packed one by one: text, binary data and
        // stored files count as the one folder 7-Zip would make of them.
        let folder = |kind, total| Job::Chunked(Chunked { kind, small: small_piece(Mode::Default, kind), files: Vec::new(), total });
        let plan = [folder(Kind::Text, 100 << 20), folder(Kind::Binary, 120 << 20), folder(Kind::Stored, 60 << 20), folder(Kind::X86, 90 << 20)];
        let budget = memory_budget(&plan, 128 << 20, Mode::Default, 8);
        let two = piece_cost(Kind::Binary, 120 << 20, Mode::Default, 8).0 + piece_cost(Kind::X86, 90 << 20, Mode::Default, 8).0;
        assert!(budget >= two, "{budget} is less than two pieces need ({two})");
        assert_eq!(lzma2_params(Mode::Default, lclppb(Kind::Binary), 1).threads, 1);
        assert_eq!(lzma2_params(Mode::Max, lclppb(Kind::Binary), 2).threads, 2);
    }

    /// Folders cut into many small pieces, with files that span pieces, in every mode,
    /// with and without a password: our reader and 7-Zip must both get the files back.
    #[test]
    fn folders_in_pieces() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        let prose = |seed: usize, n: usize| -> Vec<u8> {
            (0..n).flat_map(|i| format!("line {} of file {seed}: value {}\n", i, (i * 7919 + seed) % 1013).into_bytes()).collect()
        };
        // a Mach-O ARM64 header, then words that look like code
        let mut exe = vec![0xCF, 0xFA, 0xED, 0xFE, 0x0C, 0x00, 0x00, 0x01];
        for i in 0..90_000u32 {
            let word = if i % 3 == 0 { 0x9400_0000 | (i.wrapping_mul(2654435761) >> 8 & 0xFFFF) } else { 0xD100_83FF ^ (i % 17) };
            exe.extend_from_slice(&word.to_le_bytes());
        }
        exe.extend_from_slice(b"end"); // not a multiple of 4
        let mut bin = noise(150_000, 11);
        bin.extend((0..250_001u32).map(|i| (i / 300) as u8));
        let jpg = [&b"\xFF\xD8\xFF"[..], &noise(200_002, 5)].concat();
        let mut files: Vec<(String, Vec<u8>)> = (0..40).map(|i| (format!("t{i:02}.txt"), prose(i, 300 + i * 211))).collect();
        files.push(("tool".into(), exe));
        files.push(("tool2".into(), files[40].1[..120_001].to_vec()));
        files.push(("data.bin".into(), bin));
        files.push(("photo.jpg".into(), jpg));
        // x86 programs (ELF, PE) and PCM audio: each kind a folder with its filter
        let mut elf = b"\x7FELF".to_vec();
        elf.resize(18, 0);
        elf.extend_from_slice(&[0x3E, 0]);
        elf.extend(x86_like(180_001, 31));
        files.push(("prog.elf".into(), elf));
        files.push(("prog.exe".into(), [&b"MZ"[..], &x86_like(90_003, 32)].concat()));
        let wav = |n: usize, k: u32| -> Vec<u8> {
            let mut w = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
            w.resize(32, 0);
            w.extend_from_slice(&[4, 0]);
            w.extend((0..n as u32).map(|i| (((i * k) as f32 / 900.0).sin() * 12_000.0) as i16).flat_map(|v| v.to_le_bytes()));
            w.push(7); // not a whole sample
            w
        };
        files.push(("one.wav".into(), wav(60_000, 3)));
        files.push(("two.wav".into(), wav(45_000, 5)));
        for (name, data) in &files {
            std::fs::write(dir.join(name), data).unwrap();
        }
        std::os::unix::fs::symlink("t00.txt", dir.join("link")).unwrap();
        let items = crate::pack::scan(&[dir.clone()], &[]).unwrap();
        for mode in [Mode::Fast, Mode::Default, Mode::Max, Mode::Ultra] {
            for password in [None, Some(&b"pw"[..])] {
                for (jobs, piece) in [(4, 50_000), (1, 65_536), (4, 1 << 30)] {
                    let what = format!("{mode:?} pw {} piece {piece}", password.is_some());
                    let arc = t.path().join("a.7z");
                    write_with(File::create(&arc).unwrap(), &items, mode, jobs, password, 1 << 30, piece).unwrap();
                    let (_, got) = read_back(&arc, password);
                    assert_eq!(got.len(), files.len() + 1, "{what}");
                    for (name, data) in &got {
                        match files.iter().find(|(n, _)| n == name) {
                            Some((_, want)) => assert!(data == want, "{what}: {name} differs"),
                            None => assert!(name == "link" && data == b"t00.txt", "{what}: unexpected {name}"),
                        }
                    }
                    seven_zip_accepts(&arc, password, &what);
                }
            }
        }
    }

    /// Already-compressed files that share content are compressed together (not in
    /// fast mode); the ones that share nothing stay stored. All of them read back.
    #[test]
    fn stored_files_that_share_content_are_compressed() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        let shared = noise(400_000, 41);
        let files: [(&str, Vec<u8>); 3] = [
            ("a.zip", [&b"PK\x03\x04"[..], &noise(50_000, 42), &shared].concat()),
            ("b.zip", [&b"PK\x03\x04"[..], &shared, &noise(70_000, 43)].concat()),
            ("c.jpg", [&b"\xFF\xD8\xFF"[..], &noise(300_000, 44)].concat()),
        ];
        for (name, data) in &files {
            std::fs::write(dir.join(name), data).unwrap();
        }
        let raw: u64 = files.iter().map(|(_, d)| d.len() as u64).sum();
        let items = crate::pack::scan(&[dir.clone()], &[]).unwrap();
        for (mode, password) in [(Mode::Fast, None), (Mode::Default, None), (Mode::Max, Some(&b"pw"[..])), (Mode::Ultra, None)] {
            let arc = t.path().join("a.7z");
            write_with(File::create(&arc).unwrap(), &items, mode, 4, password, 1 << 30, 1 << 30).unwrap();
            let (folders, got) = read_back(&arc, password);
            assert_eq!(got.len(), files.len(), "{mode:?}");
            for (name, data) in &got {
                assert!(data == &files.iter().find(|(n, _)| n == name).unwrap().1, "{mode:?} {name}: content differs");
            }
            seven_zip_accepts(&arc, password, &format!("{mode:?}"));
            let on_disk = std::fs::metadata(&arc).unwrap().len();
            if mode == Mode::Fast {
                assert_eq!(folders, 1, "fast: everything stored");
                assert!(on_disk >= raw, "fast: {on_disk} of {raw}");
            } else {
                // the two zips in a compressed folder, the jpg in a stored one
                assert_eq!(folders, 2, "{mode:?}");
                assert!(on_disk < raw - 380_000, "{mode:?}: {on_disk} of {raw}, the shared part was not found");
            }
        }
    }

    /// A file that shrinks between the scan and the read fails the archive, it does
    /// not go in with the wrong length.
    #[test]
    fn changed_file_is_an_error() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("a.bin"), noise(50_000, 1)).unwrap();
        std::fs::write(dir.join("b.bin"), noise(50_000, 2)).unwrap();
        let items = crate::pack::scan(&[dir.clone()], &[]).unwrap();
        std::fs::write(dir.join("b.bin"), b"short").unwrap();
        let e = write_with(File::create(t.path().join("a.7z")).unwrap(), &items, Mode::Default, 2, None, 1 << 30, 30_000).unwrap_err();
        assert!(format!("{e:#}").contains("changed while archiving"), "{e:#}");
    }
}
