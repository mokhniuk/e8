//! On-disk archive format.
//!
//! ```text
//! [header: magic E8 "E8" 00 | version u8 | 3 reserved bytes]
//! [block 0 bytes][block 1 bytes]...
//! [index: zstd-compressed, varint-encoded]
//! [footer: index offset u64 LE | index length u64 LE | end magic E8 "E8END01"]
//! ```
//!
//! Files of one group are concatenated into a logical "group stream". The stream is
//! cut into blocks that are compressed independently (so they can run in parallel).
//! Each file entry points at a byte range of its group stream; duplicate files point
//! at the same range, which makes deduplication free.

use anyhow::{Context, Result, bail, ensure};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

/// File signature. The first byte is not ASCII, so a text file can never start with it
/// and a transfer that strips the high bit is noticed at once.
pub const MAGIC: &[u8; 4] = b"\xE8E8\0";
pub const END_MAGIC: &[u8; 8] = b"\xE8E8END01";
pub const VERSION: u8 = 1;
pub const HEADER_LEN: u64 = 8;
pub const FOOTER_LEN: u64 = 24;

/// Upper bound for the unpacked bytes of an index, whatever the machine.
const MAX_INDEX_BYTES: usize = 1 << 31;
/// Memory one entry takes while the index is decoded, besides the bytes of its path:
/// the entry itself, its place in the columns it is read from (path lengths, mode,
/// time, and for files group, offset and size) and the smallest block the allocator
/// hands out for a path.
const ENTRY_COST: usize = std::mem::size_of::<Entry>() + 88;
/// Smallest unpacked size of a group, a block and an entry (one byte per field).
const MIN_GROUP_BYTES: usize = 3;
const MIN_BLOCK_BYTES: usize = 6;
const MIN_ENTRY_BYTES: usize = 6;

/// Memory an index may take once decoded. An index packs extremely well (a thousand
/// directories named alike take a few bytes), and one path can repeat 4 KiB of the path
/// before it for three bytes, so the size of an archive says nothing about the memory
/// its index needs: 800 bytes can list four million entries. What a real archive needs
/// grows with the number of files it holds (about 200 bytes each), so the bound is the
/// machine: a quarter of its memory, and never less than 512 MiB.
pub fn index_budget() -> usize {
    static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        // SAFETY: sysconf only reads system configuration.
        let (pages, size) = unsafe { (libc::sysconf(libc::_SC_PHYS_PAGES), libc::sysconf(libc::_SC_PAGESIZE)) };
        let total = if pages > 0 && size > 0 { (pages as u64).saturating_mul(size as u64) } else { 4 << 30 };
        usize::try_from(total / 4).unwrap_or(usize::MAX).max(512 << 20)
    })
}

/// What is left of a memory budget while an index is decoded.
struct Budget(usize);

impl Budget {
    /// Take `n` items of `each` bytes out of the budget, or refuse the index.
    fn take(&mut self, n: usize, each: usize, what: &str) -> Result<()> {
        match n.checked_mul(each).and_then(|need| self.0.checked_sub(need)) {
            Some(left) => {
                self.0 = left;
                Ok(())
            }
            None => bail!(
                "the archive's index is too big for this machine: {n} {what} need more memory than the {} MiB left for it",
                self.0 >> 20
            ),
        }
    }
}
pub const MAX_PATH_BYTES: usize = 4096;
/// Largest raw block the reader accepts (and the writer may produce).
pub const MAX_BLOCK_BYTES: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Filter {
    None,
    /// x86 CALL/JMP relative -> absolute address conversion.
    X86,
    /// ARM64 BL relative -> absolute address conversion.
    Arm64,
    /// Byte delta with the given distance (raw audio etc).
    Delta(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Store,
    Zstd,
    Xz,
    Ppmd,
    /// Long-range match pass, literals coded with PPMd.
    LrPpmd,
    /// Long-range pass, then LZMA2 on what is left.
    LrLzma,
    /// Single LZMA2 stream from 7-Zip's encoder (LZMA SDK).
    LzmaSdk,
    /// Sound samples packed by prediction ([`crate::pcm`]). Such a block holds the
    /// bytes of the files themselves: the group's filter is not applied to it.
    Pcm,
    /// Pixel rows packed by prediction ([`crate::pix`]); not filtered either.
    Pix,
    /// JPEG pictures repacked by their coefficients ([`crate::jpeg`]); not filtered.
    Jpeg,
    /// Deflate streams inflated and packed again ([`crate::deflate`]); not filtered.
    Deflate,
    /// MP3 frames repacked by what their granules hold ([`crate::mp3`]); not filtered.
    Mp3,
}

impl Codec {
    /// True for the codecs that take the files' own bytes, whatever the group's filter.
    pub fn unfiltered(self) -> bool {
        matches!(self, Codec::Pcm | Codec::Pix | Codec::Jpeg | Codec::Deflate | Codec::Mp3)
    }

    /// The codec's number in archives.
    pub fn id(self) -> u8 {
        match self {
            Codec::Store => 0,
            Codec::Zstd => 1,
            Codec::Xz => 2,
            Codec::Ppmd => 3,
            Codec::LrPpmd => 4,
            Codec::LrLzma => 6,
            Codec::LzmaSdk => 5,
            Codec::Pcm => 7,
            Codec::Pix => 8,
            Codec::Jpeg => 9,
            Codec::Deflate => 10,
            Codec::Mp3 => 11,
        }
    }

    pub fn from_id(id: u8) -> Option<Codec> {
        Some(match id {
            0 => Codec::Store,
            1 => Codec::Zstd,
            2 => Codec::Xz,
            3 => Codec::Ppmd,
            4 => Codec::LrPpmd,
            6 => Codec::LrLzma,
            5 => Codec::LzmaSdk,
            7 => Codec::Pcm,
            8 => Codec::Pix,
            9 => Codec::Jpeg,
            10 => Codec::Deflate,
            11 => Codec::Mp3,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupInfo {
    pub filter: Filter,
    /// Total length of the group stream (including alignment padding).
    pub len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockInfo {
    pub group: u32,
    pub codec: Codec,
    /// Absolute file offset of the compressed bytes.
    pub offset: u64,
    pub clen: u64,
    /// Start of this block inside its group stream.
    pub raw_start: u64,
    pub raw_len: u64,
    /// What a block of Deflate streams expands to ([`crate::deflate`]); 0 for other
    /// codecs. (Only Deflate blocks have it in the index.)
    pub expanded: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    File {
        group: u32,
        offset: u64,
        size: u64,
        hash: FileHash,
    },
    Dir,
    Symlink(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Relative path, components separated by '/'.
    pub path: Vec<u8>,
    pub mode: u32,
    pub mtime: i64,
    pub mtime_ns: u32,
    pub kind: Kind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Index {
    pub groups: Vec<GroupInfo>,
    pub blocks: Vec<BlockInfo>,
    pub entries: Vec<Entry>,
}

/// Bytes of each file's BLAKE3 checksum kept in the index. 64 bits catch any accidental
/// damage (7-Zip and zip keep a 32-bit CRC); they are no defence against deliberate
/// tampering, and neither would 256 be, since whoever rewrites the data can rewrite the
/// checksum too. That is what encryption (AES-GCM tags) is for. The full 32 bytes cost
/// 2% of the archive on folders of many small files.
pub const HASH_LEN: usize = 8;
pub type FileHash = [u8; HASH_LEN];

/// The stored part of a BLAKE3 checksum.
pub fn file_hash(full: &[u8; 32]) -> FileHash {
    full[..HASH_LEN].try_into().unwrap()
}

/// Group id used by empty files (no data in any stream).
pub const NO_GROUP: u32 = u32::MAX;

// ---------- varint helpers ----------

fn put_uv(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_iv(out: &mut Vec<u8>, v: i64) {
    put_uv(out, ((v << 1) ^ (v >> 63)) as u64);
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_uv(out, b.len() as u64);
    out.extend_from_slice(b);
}

struct Cur<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cur<'a> {
    fn u8(&mut self) -> Result<u8> {
        let b = *self.buf.get(self.pos).context("index truncated")?;
        self.pos += 1;
        Ok(b)
    }
    fn uv(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.u8()?;
            v |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        bail!("bad varint in index")
    }
    fn iv(&mut self) -> Result<i64> {
        let u = self.uv()?;
        Ok(((u >> 1) as i64) ^ -((u & 1) as i64))
    }
    fn u32(&mut self) -> Result<u32> {
        u32::try_from(self.uv()?).context("value out of range")
    }
    fn bytes(&mut self, max: usize) -> Result<&'a [u8]> {
        let n = self.uv()? as usize;
        ensure!(n <= max, "field too long in index");
        let end = self.pos.checked_add(n).context("index truncated")?;
        let s = self.buf.get(self.pos..end).context("index truncated")?;
        self.pos = end;
        Ok(s)
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).context("index truncated")?;
        let s = self.buf.get(self.pos..end).context("index truncated")?;
        self.pos = end;
        Ok(s)
    }
    fn left(&self) -> usize {
        self.buf.len() - self.pos
    }
}

fn filter_code(f: Filter) -> (u8, u8) {
    match f {
        Filter::None => (0, 0),
        Filter::X86 => (1, 0),
        Filter::Arm64 => (2, 0),
        Filter::Delta(d) => (3, d),
    }
}

impl Index {
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        put_uv(&mut o, self.groups.len() as u64);
        for g in &self.groups {
            let (c, p) = filter_code(g.filter);
            o.push(c);
            o.push(p);
            put_uv(&mut o, g.len);
        }
        put_uv(&mut o, self.blocks.len() as u64);
        for b in &self.blocks {
            put_uv(&mut o, b.group as u64);
            o.push(b.codec.id());
            put_uv(&mut o, b.offset);
            put_uv(&mut o, b.clen);
            put_uv(&mut o, b.raw_start);
            put_uv(&mut o, b.raw_len);
            if b.codec == Codec::Deflate {
                put_uv(&mut o, b.expanded);
            }
        }
        // Entries are stored column by column (all paths, then all modes, ...): values of
        // one kind sit together, which compresses far better than record after record.
        let es = &self.entries;
        put_uv(&mut o, es.len() as u64);
        // paths: shared prefix with the previous path, then the rest
        let (mut lens, mut tails) = (Vec::new(), Vec::new());
        let mut prev: &[u8] = &[];
        for e in es {
            let p = prev.iter().zip(&e.path).take_while(|(a, b)| a == b).count();
            put_uv(&mut o, p as u64);
            put_uv(&mut lens, (e.path.len() - p) as u64);
            tails.extend_from_slice(&e.path[p..]);
            prev = &e.path;
        }
        o.extend_from_slice(&lens);
        o.extend_from_slice(&tails);
        o.extend(es.iter().map(|e| match e.kind {
            Kind::File { .. } => 0u8,
            Kind::Dir => 1,
            Kind::Symlink(_) => 2,
        }));
        for e in es {
            put_uv(&mut o, e.mode as u64);
        }
        let mut last = 0i64;
        for e in es {
            put_iv(&mut o, e.mtime.wrapping_sub(last));
            last = e.mtime;
        }
        for e in es {
            put_uv(&mut o, e.mtime_ns as u64);
        }
        // files: group (0 = no data), offset relative to the end of the previous file of
        // that group (0 when files are stored in listing order), size, checksum
        let files = || es.iter().filter_map(|e| match &e.kind {
            Kind::File { group, offset, size, hash } => Some((*group, *offset, *size, hash)),
            _ => None,
        });
        for (group, ..) in files() {
            put_uv(&mut o, group.wrapping_add(1) as u64);
        }
        let mut ends: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
        for (group, offset, size, _) in files() {
            let end = ends.entry(group).or_insert(0);
            put_iv(&mut o, offset.wrapping_sub(*end) as i64);
            *end = offset.wrapping_add(size);
        }
        for (_, _, size, _) in files() {
            put_uv(&mut o, size);
        }
        for (.., hash) in files() {
            o.extend_from_slice(hash);
        }
        for e in es {
            if let Kind::Symlink(t) = &e.kind {
                put_bytes(&mut o, t);
            }
        }
        o
    }

    pub fn decode(buf: &[u8]) -> Result<Index> {
        Self::decode_within(buf, index_budget())
    }

    /// Decode an index that may take `budget` bytes of memory. Every count is checked
    /// twice before anything is allocated for it: against the bytes the index still
    /// holds (a count cannot promise more items than there are bytes for), and against
    /// the budget (the items of a small index can still be big in memory).
    pub fn decode_within(buf: &[u8], budget: usize) -> Result<Index> {
        let mut c = Cur { buf, pos: 0 };
        let mut idx = Index::default();
        let mut mem = Budget(budget);
        let ng = c.uv()? as usize;
        ensure!(ng <= c.left() / MIN_GROUP_BYTES, "index truncated");
        mem.take(ng, std::mem::size_of::<GroupInfo>(), "groups")?;
        idx.groups.reserve(ng);
        for _ in 0..ng {
            let code = c.u8()?;
            let p = c.u8()?;
            let filter = match code {
                0 => Filter::None,
                1 => Filter::X86,
                2 => Filter::Arm64,
                3 if p > 0 => Filter::Delta(p),
                _ => bail!("unknown filter {code}"),
            };
            idx.groups.push(GroupInfo {
                filter,
                len: c.uv()?,
            });
        }
        let nb = c.uv()? as usize;
        ensure!(nb <= c.left() / MIN_BLOCK_BYTES, "index truncated");
        mem.take(nb, std::mem::size_of::<BlockInfo>(), "blocks")?;
        idx.blocks.reserve(nb);
        for _ in 0..nb {
            let group = c.u32()?;
            let id = c.u8()?;
            let Some(codec) = Codec::from_id(id) else { bail!("unknown codec {id}") };
            let (offset, clen, raw_start, raw_len) = (c.uv()?, c.uv()?, c.uv()?, c.uv()?);
            // (what unpacking may take follows from it: never "not known" here)
            let expanded = if codec == Codec::Deflate { c.uv()? } else { 0 };
            ensure!(codec != Codec::Deflate || expanded > 0, "Deflate block without its expanded size");
            idx.blocks.push(BlockInfo { group, codec, offset, clen, raw_start, raw_len, expanded });
        }
        let ne = c.uv()? as usize;
        // every entry takes at least one byte in each column
        ensure!(ne <= c.left() / MIN_ENTRY_BYTES, "index truncated");
        mem.take(ne, ENTRY_COST, "entries")?;
        // lengths of the part shared with the path before, and of the rest
        let mut short = || -> Result<u16> {
            let v = c.uv()?;
            ensure!(v <= MAX_PATH_BYTES as u64, "field too long in index");
            Ok(v as u16)
        };
        let prefixes = (0..ne).map(|_| short()).collect::<Result<Vec<_>>>()?;
        let tails = (0..ne).map(|_| short()).collect::<Result<Vec<_>>>()?;
        // the shared part is written out again in every path: three bytes of index can
        // stand for 4 KiB of memory
        let path_bytes: usize = prefixes.iter().zip(&tails).map(|(&p, &t)| p as usize + t as usize).sum();
        mem.take(path_bytes, 1, "bytes of file names")?;
        let mut paths: Vec<Vec<u8>> = Vec::with_capacity(ne);
        for (&p, &t) in prefixes.iter().zip(&tails) {
            let (p, t) = (p as usize, t as usize);
            let prev: &[u8] = paths.last().map_or(&[], |v| v);
            ensure!(p <= prev.len() && p + t <= MAX_PATH_BYTES, "field too long in index");
            let mut path = Vec::with_capacity(p + t);
            path.extend_from_slice(&prev[..p]);
            path.extend_from_slice(c.take(t)?);
            paths.push(path);
        }
        let kinds = c.take(ne)?;
        let modes = (0..ne).map(|_| c.u32()).collect::<Result<Vec<_>>>()?;
        let mut last = 0i64;
        let mtimes = (0..ne)
            .map(|_| {
                last = last.wrapping_add(c.iv()?);
                Ok(last)
            })
            .collect::<Result<Vec<_>>>()?;
        let nanos = (0..ne).map(|_| c.u32()).collect::<Result<Vec<_>>>()?;
        let nf = kinds.iter().filter(|&&k| k == 0).count();
        let groups = (0..nf).map(|_| Ok(c.u32()?.wrapping_sub(1))).collect::<Result<Vec<_>>>()?;
        let mut offsets = Vec::with_capacity(nf);
        let mut deltas = Vec::with_capacity(nf);
        for _ in 0..nf {
            deltas.push(c.iv()?);
        }
        let sizes = (0..nf).map(|_| c.uv()).collect::<Result<Vec<_>>>()?;
        let mut ends: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
        for ((g, d), size) in groups.iter().zip(&deltas).zip(&sizes) {
            let end = ends.entry(*g).or_insert(0);
            let offset = end.wrapping_add(*d as u64);
            offsets.push(offset);
            *end = offset.wrapping_add(*size);
        }
        let mut file = 0;
        idx.entries.reserve(ne);
        let hashes = c.take(nf.checked_mul(HASH_LEN).context("index truncated")?)?;
        for (i, path) in paths.into_iter().enumerate() {
            let kind = match kinds[i] {
                0 => {
                    file += 1;
                    Kind::File {
                        group: groups[file - 1],
                        offset: offsets[file - 1],
                        size: sizes[file - 1],
                        hash: hashes[(file - 1) * HASH_LEN..file * HASH_LEN].try_into().unwrap(),
                    }
                }
                1 => Kind::Dir,
                2 => Kind::Symlink(c.bytes(MAX_PATH_BYTES)?.to_vec()),
                x => bail!("unknown entry kind {x}"),
            };
            idx.entries.push(Entry { path, mode: modes[i], mtime: mtimes[i], mtime_ns: nanos[i], kind });
        }
        ensure!(c.pos == buf.len(), "trailing bytes in index");
        Ok(idx)
    }

    /// Structural checks so extraction can trust offsets/lengths.
    pub fn validate(&self, archive_len: u64, data_start: u64, index_offset: u64) -> Result<()> {
        let mut next_raw = vec![0u64; self.groups.len()];
        for b in &self.blocks {
            let g = b.group as usize;
            ensure!(g < self.groups.len(), "block references unknown group");
            ensure!(b.raw_start == next_raw[g], "blocks out of order in group {g}");
            ensure!(b.raw_len > 0 && b.raw_len <= MAX_BLOCK_BYTES, "bad block length");
            next_raw[g] = b.raw_start + b.raw_len;
            let end = b.offset.checked_add(b.clen).context("bad block offset")?;
            ensure!(
                b.offset >= data_start && end <= index_offset && end <= archive_len,
                "block outside archive data area"
            );
        }
        for (g, info) in self.groups.iter().enumerate() {
            ensure!(next_raw[g] == info.len, "group {g} not fully covered by blocks");
        }
        for e in &self.entries {
            check_rel_path(&e.path)?;
            if let Kind::File {
                group,
                offset,
                size,
                ..
            } = e.kind
            {
                if size == 0 {
                    continue;
                }
                let g = self.groups.get(group as usize).context("entry references unknown group")?;
                let end = offset.checked_add(size).context("bad entry range")?;
                ensure!(end <= g.len, "entry range outside group stream");
            }
        }
        Ok(())
    }
}

/// A name from an archive as it may be shown in a listing or a message. Bytes that are
/// not UTF-8 become U+FFFD. Control characters and the characters that reorder text are
/// written out (`\u{1b}`): a crafted name cannot send escape sequences to the terminal,
/// start a line of its own in a listing, or show its letters in another order
/// (`gpj.exe` read as `exe.jpg`).
pub fn shown(name: &[u8]) -> String {
    let unsafe_char = |c: char| c.is_control() || matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
    let s = String::from_utf8_lossy(name);
    if !s.contains(unsafe_char) {
        return s.into_owned();
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            c if c.is_control() => out.extend(c.escape_default()),
            c if unsafe_char(c) => out.extend(c.escape_unicode()),
            c => out.push(c),
        }
    }
    out
}

/// A path is safe if it is relative and contains no `.`/`..`/empty components.
pub fn check_rel_path(p: &[u8]) -> Result<()> {
    ensure!(!p.is_empty(), "empty path in archive");
    ensure!(!p.contains(&0), "NUL byte in archive path");
    ensure!(p[0] != b'/', "absolute path in archive: {}", shown(p));
    for comp in p.split(|&c| c == b'/') {
        ensure!(
            !comp.is_empty() && comp != b"." && comp != b"..",
            "unsafe path in archive: {}",
            shown(p)
        );
    }
    Ok(())
}

/// Header byte 5: feature flags.
pub const FLAG_ENCRYPTED: u8 = 1;

/// Fixed 8-byte header, followed by the key-derivation block when encrypted.
/// The whole header is authenticated by every encrypted piece.
pub fn header(kdf: Option<&crate::crypt::Kdf>) -> Vec<u8> {
    let flags = if kdf.is_some() { FLAG_ENCRYPTED } else { 0 };
    let mut h = vec![MAGIC[0], MAGIC[1], MAGIC[2], MAGIC[3], VERSION, flags, 0, 0];
    if let Some(k) = kdf {
        h.extend_from_slice(&k.encode());
    }
    h
}

pub fn footer(index_offset: u64, index_len: u64) -> [u8; 24] {
    let mut f = [0u8; 24];
    f[..8].copy_from_slice(&index_offset.to_le_bytes());
    f[8..16].copy_from_slice(&index_len.to_le_bytes());
    f[16..].copy_from_slice(END_MAGIC);
    f
}

/// zstd-compress the index, then seal it if a key is given.
pub fn seal_index(idx: &Index, key: Option<&crate::crypt::Key>, header: &[u8]) -> Result<Vec<u8>> {
    let mut b = zstd::bulk::compress(&idx.encode(), 22)?;
    if let Some(k) = key {
        k.seal(crate::crypt::DOMAIN_INDEX, 0, header, &mut b)?;
    }
    Ok(b)
}

/// Unpack and decode an index (already unsealed) within `budget` bytes of memory.
fn unpack_index(comp: &[u8], budget: usize) -> Result<Index> {
    // The unpacked bytes stay in memory while they are decoded, in a buffer that grows
    // by doubling: they may take half the budget, and count twice against it.
    let most = (budget / 2).min(MAX_INDEX_BYTES);
    let mut raw = Vec::new();
    zstd::stream::Decoder::new(comp)?.take(most as u64 + 1).read_to_end(&mut raw).context("corrupt index")?;
    ensure!(
        raw.len() <= most,
        "the archive's index is too big for this machine: it unpacks to more than {} MiB",
        most >> 20
    );
    Index::decode_within(&raw, budget - raw.len().saturating_mul(2).min(budget))
}

/// An opened archive: validated index, the header bytes, and the key if encrypted.
pub struct Archive {
    pub file: File,
    pub index: Index,
    pub header: Vec<u8>,
    pub key: Option<crate::crypt::Key>,
}

fn read_header(file: &mut File) -> Result<(Vec<u8>, Option<crate::crypt::Kdf>)> {
    let mut h = [0u8; 8];
    file.seek(SeekFrom::Start(0))?;
    if file.read_exact(&mut h).is_err() || &h[..4] != MAGIC {
        return Err(crate::events::NotArchive("not an archive E8 can read".into()).into());
    }
    ensure!(h[4] == VERSION, "unsupported archive version {}", h[4]);
    ensure!(h[5] & !FLAG_ENCRYPTED == 0 && h[6] == 0 && h[7] == 0, "unsupported archive features");
    let mut header = h.to_vec();
    let kdf = if h[5] & FLAG_ENCRYPTED != 0 {
        let mut k = [0u8; crate::crypt::KDF_HEADER_LEN];
        file.read_exact(&mut k).context("archive truncated")?;
        header.extend_from_slice(&k);
        Some(crate::crypt::Kdf::decode(&k)?)
    } else {
        None
    };
    Ok((header, kdf))
}

/// True if the archive needs a password.
pub fn is_encrypted(path: &std::path::Path) -> Result<bool> {
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    Ok(read_header(&mut f)?.1.is_some())
}

/// Open an archive, derive the key if it is encrypted, and validate the index.
pub fn open_archive(mut file: File, password: Option<&[u8]>) -> Result<Archive> {
    // archive length, excluding any repair data appended after it
    let len = crate::repair::logical_len(&file)?;
    let (header, kdf) = read_header(&mut file)?;
    let data_start = header.len() as u64;
    ensure!(len >= data_start + FOOTER_LEN, "not an E8 archive (too short)");
    let key = match (&kdf, password) {
        (Some(k), Some(pw)) => Some(k.derive(pw)?),
        (Some(_), None) => return Err(crate::events::NeedPassword.into()),
        (None, _) => None,
    };
    let mut f = [0u8; 24];
    file.seek(SeekFrom::Start(len - FOOTER_LEN))?;
    file.read_exact(&mut f)?;
    ensure!(&f[16..] == END_MAGIC, "archive truncated (bad footer)");
    let off = u64::from_le_bytes(f[..8].try_into().unwrap());
    let ilen = u64::from_le_bytes(f[8..16].try_into().unwrap());
    ensure!(off >= data_start && off.checked_add(ilen) == Some(len - FOOTER_LEN), "corrupt footer");
    let mut comp = vec![0u8; ilen as usize];
    file.seek(SeekFrom::Start(off))?;
    file.read_exact(&mut comp)?;
    if let Some(k) = &key {
        // (the index is the first thing the key opens: failing here is the password)
        k.open(crate::crypt::DOMAIN_INDEX, 0, &header, &mut comp).map_err(|_| crate::events::WrongPassword)?;
    }
    let index = unpack_index(&comp, index_budget())?;
    index.validate(len, data_start, off)?;
    Ok(Archive { file, index, header, key })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A raw index of `n` directories that cost six bytes each: every one is named by
    /// the first `keep` bytes of the one before (`a/a/a...`).
    fn flood(n: usize, keep: usize) -> Vec<u8> {
        let mut o = vec![0, 0]; // no groups, no blocks
        put_uv(&mut o, n as u64 + 1);
        put_uv(&mut o, 0);
        for _ in 0..n {
            put_uv(&mut o, keep as u64);
        }
        let first: Vec<u8> = (0..keep.max(1)).map(|i| if i % 2 == 0 { b'a' } else { b'/' }).collect();
        put_uv(&mut o, first.len() as u64);
        o.extend(std::iter::repeat_n(0u8, n)); // tails: nothing new
        o.extend_from_slice(&first);
        o.extend(std::iter::repeat_n(1u8, n + 1)); // kind: directory
        o.extend(std::iter::repeat_n(0u8, 3 * (n + 1))); // mode, time, nanoseconds
        o
    }

    #[test]
    fn a_small_index_cannot_claim_more_memory_than_the_budget() {
        // 800 bytes of archive that list four million directories
        let n = 4_000_000;
        let raw = flood(n, 1);
        let comp = zstd::bulk::compress(&raw, 19).unwrap();
        assert!(comp.len() < 4096, "{}", comp.len());
        let need = (n + 1) * ENTRY_COST + n + 1 + 2 * raw.len();
        let err = unpack_index(&comp, need - 1).unwrap_err();
        assert!(format!("{err:#}").contains("too big for this machine"), "{err:#}");
        assert_eq!(unpack_index(&comp, need).unwrap().entries.len(), n + 1);
        // a count that the bytes of the index cannot back is refused before the budget
        let mut lying = vec![0, 0];
        put_uv(&mut lying, 1 << 40);
        lying.extend_from_slice(&[0; 64]);
        assert!(format!("{:#}", Index::decode(&lying).unwrap_err()).contains("truncated"));
    }

    #[test]
    fn repeated_long_paths_count_against_the_budget() {
        // each entry repeats 4,000 bytes of the one before: 2 bytes of index, 4 KiB of memory
        let (n, keep) = (10_000, 4_000);
        let raw = flood(n, keep);
        assert!(raw.len() < 8 * n);
        let need = (n + 1) * ENTRY_COST + (n + 1) * keep;
        let err = Index::decode_within(&raw, need - 1).unwrap_err();
        assert!(format!("{err:#}").contains("bytes of file names"), "{err:#}");
        let idx = Index::decode_within(&raw, need).unwrap();
        assert!(idx.entries.iter().all(|e| e.path.len() == keep));
    }

    #[test]
    fn a_deflate_block_must_say_what_it_expands_to() {
        // unpacking counts that against its memory: "not known" would let it take any
        let with = |expanded| {
            let mut idx = Index::default();
            idx.blocks.push(BlockInfo { group: 0, codec: Codec::Deflate, offset: 0, clen: 1, raw_start: 0, raw_len: 1, expanded });
            Index::decode(&idx.encode()).map(|_| ()).map_err(|e| format!("{e:#}"))
        };
        assert!(with(0).unwrap_err().contains("expanded size"));
        assert!(with(5).err().is_none_or(|e| !e.contains("expanded size")));
    }

    #[test]
    fn an_index_that_unpacks_too_big_is_refused() {
        let comp = zstd::bulk::compress(&vec![0u8; 8 << 20], 3).unwrap();
        let err = unpack_index(&comp, 4 << 20).unwrap_err();
        assert!(format!("{err:#}").contains("unpacks to more than 2 MiB"), "{err:#}");
    }

    #[test]
    fn the_budget_follows_the_machine() {
        assert!(index_budget() >= 512 << 20);
    }

    #[test]
    fn names_are_shown_without_control_characters() {
        assert_eq!(shown("docs/r\u{e9}sum\u{e9} \u{1f389}.txt".as_bytes()), "docs/r\u{e9}sum\u{e9} \u{1f389}.txt");
        // clear the screen, start a line of its own, ring the bell
        assert_eq!(shown(b"a\x1b[2Jb\nfake line\x07"), "a\\u{1b}[2Jb\\nfake line\\u{7}");
        // right-to-left override: "gpj.exe" would read "exe.jpg"
        assert_eq!(shown("photo\u{202e}gpj.exe".as_bytes()), "photo\\u{202e}gpj.exe");
        assert_eq!(shown(b"bad \xff utf8"), "bad \u{fffd} utf8");
    }
}
