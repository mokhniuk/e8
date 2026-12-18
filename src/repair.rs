//! Repair records: Reed-Solomon parity appended after an archive.
//!
//! Layout of a protected file:
//!
//! ```text
//! [archive: L bytes][meta][parity: R shards x S bytes][meta copy][footer: meta_len u64, E8 "E8RCV01"]
//! ```
//!
//! The archive is split into N data shards of S bytes (the last one zero-padded).
//! R parity shards let us rebuild any R damaged shards (data or parity). The meta
//! block stores the geometry and a BLAKE3 fingerprint of every shard, so damaged
//! shards are *located* exactly; it is stored twice, each copy self-checked, and can
//! be found by scanning if the footer is gone. Readers that know nothing about
//! repair data just see a longer file: e8's own reader uses the archive length
//! from the meta block.
//!
//! Handles overwritten bytes (bit rot, bad sectors, a damaged download chunk) and a
//! cut-off end up to the parity budget. It cannot handle inserted or deleted bytes,
//! which shift everything after them.

use anyhow::{Context, Result, bail, ensure};
use memmap2::Mmap;
use rayon::prelude::*;
use reed_solomon_simd::{ReedSolomonDecoder, ReedSolomonEncoder};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

const META_MAGIC: &[u8; 8] = b"\xE8E8REC01";
const FOOT_MAGIC: &[u8; 8] = b"\xE8E8RCV01";
const FOOTER_LEN: u64 = 16;
const HASH_LEN: usize = 16;
const META_FIXED: usize = 8 + 8 + 4 + 4 + 4;
const META_CHECK: usize = 32;
const MAX_DATA_SHARDS: usize = 4096;
const ALIGN: usize = 64;
/// Smallest shard size: keeps the fingerprint table (2 copies x 16 bytes per shard)
/// under 1% of the archive.
const MIN_SHARD: u64 = 4096;
/// Memory per encoding/decoding thread: (N + R) shards x stripe width.
const STRIPE_BUDGET: usize = 2 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meta {
    pub archive_len: u64,
    pub shard_bytes: u64,
    pub data: usize,
    pub parity: usize,
    /// data shards first, then parity shards
    pub hashes: Vec<[u8; HASH_LEN]>,
}

impl Meta {
    fn meta_len(data: usize, parity: usize) -> usize {
        META_FIXED + (data + parity) * HASH_LEN + META_CHECK
    }
    fn len(&self) -> u64 {
        Self::meta_len(self.data, self.parity) as u64
    }
    fn parity_off(&self) -> u64 {
        self.archive_len + self.len()
    }
    fn meta2_off(&self) -> u64 {
        self.parity_off() + self.parity as u64 * self.shard_bytes
    }
    /// Size of the whole protected file.
    pub fn total_len(&self) -> u64 {
        self.meta2_off() + self.len() + FOOTER_LEN
    }
    pub fn repair_bytes(&self) -> u64 {
        self.total_len() - self.archive_len
    }

    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(self.len() as usize);
        b.extend_from_slice(META_MAGIC);
        b.extend_from_slice(&self.archive_len.to_le_bytes());
        b.extend_from_slice(&(self.shard_bytes as u32).to_le_bytes());
        b.extend_from_slice(&(self.data as u32).to_le_bytes());
        b.extend_from_slice(&(self.parity as u32).to_le_bytes());
        for h in &self.hashes {
            b.extend_from_slice(h);
        }
        let check = blake3::hash(&b);
        b.extend_from_slice(check.as_bytes());
        b
    }

    /// Parse a meta block starting at `buf[0]`; `buf` may be longer.
    fn decode(buf: &[u8]) -> Option<Meta> {
        if buf.len() < META_FIXED || &buf[..8] != META_MAGIC {
            return None;
        }
        let u32_at = |o: usize| u32::from_le_bytes(buf[o..o + 4].try_into().unwrap()) as usize;
        let archive_len = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let (shard_bytes, data, parity) = (u32_at(16) as u64, u32_at(20), u32_at(24));
        if !(1..=MAX_DATA_SHARDS).contains(&data) || !(1..=data.max(1)).contains(&parity) {
            return None;
        }
        if shard_bytes == 0 || shard_bytes % ALIGN as u64 != 0 {
            return None;
        }
        // geometry must cover the archive exactly: N shards, the last one non-empty
        let covered = shard_bytes.checked_mul(data as u64)?;
        if covered < archive_len || covered - archive_len >= shard_bytes {
            return None;
        }
        let len = Self::meta_len(data, parity);
        if buf.len() < len {
            return None;
        }
        let body = &buf[..len - META_CHECK];
        if blake3::hash(body).as_bytes() != &buf[len - META_CHECK..len] {
            return None;
        }
        let hashes = body[META_FIXED..].chunks_exact(HASH_LEN).map(|c| c.try_into().unwrap()).collect();
        Some(Meta { archive_len, shard_bytes, data, parity, hashes })
    }
}

/// Pick shard count/size: at most 4096 data shards, size a multiple of 64.
fn geometry(archive_len: u64, percent: u32) -> (usize, u64, usize) {
    let a = ALIGN as u64;
    let n0 = archive_len.div_ceil(MIN_SHARD).clamp(1, MAX_DATA_SHARDS as u64);
    let s = archive_len.div_ceil(n0).div_ceil(a) * a;
    let n = archive_len.div_ceil(s).max(1) as usize;
    let r = (n * percent as usize).div_ceil(100).clamp(1, n);
    (n, s, r)
}

fn stripe_width(shards: usize, s: u64) -> usize {
    let w = (STRIPE_BUDGET / shards) / ALIGN * ALIGN;
    w.clamp(ALIGN, s as usize)
}

/// Bytes `[start, start+len)` of `src`, treating bytes at or after `limit` (or past the end
/// of `src`) as zeros. Borrows from `src` when possible.
fn padded<'a>(src: &'a [u8], limit: u64, start: u64, len: usize, tmp: &'a mut Vec<u8>) -> &'a [u8] {
    let end = start + len as u64;
    let avail = limit.min(src.len() as u64);
    if end <= avail {
        return &src[start as usize..end as usize];
    }
    tmp.clear();
    tmp.resize(len, 0);
    if start < avail {
        let n = (avail - start) as usize;
        tmp[..n].copy_from_slice(&src[start as usize..avail as usize]);
    }
    tmp
}

fn shard_hash(src: &[u8], limit: u64, start: u64, len: u64) -> [u8; HASH_LEN] {
    let mut h = blake3::Hasher::new();
    let avail = limit.min(src.len() as u64);
    let real_end = (start + len).min(avail);
    if start < real_end {
        h.update(&src[start as usize..real_end as usize]);
    }
    let pad = (start + len - real_end.max(start)) as usize;
    const ZEROS: [u8; 4096] = [0; 4096];
    let mut left = pad;
    while left > 0 {
        let n = left.min(ZEROS.len());
        h.update(&ZEROS[..n]);
        left -= n;
    }
    h.finalize().as_bytes()[..HASH_LEN].try_into().unwrap()
}

/// Find a valid meta block: via the footer (fast path), else by scanning for its magic.
fn locate(buf: &[u8]) -> Option<Meta> {
    let len = buf.len() as u64;
    if len >= FOOTER_LEN && &buf[buf.len() - 8..] == FOOT_MAGIC {
        let ml = u64::from_le_bytes(buf[buf.len() - 16..buf.len() - 8].try_into().unwrap());
        if let Some(off) = len.checked_sub(FOOTER_LEN).and_then(|x| x.checked_sub(ml)) {
            if let Some(m) = Meta::decode(&buf[off as usize..]).filter(|m| m.meta2_off() == off) {
                return Some(m);
            }
        }
    }
    memchr::memmem::find_iter(buf, META_MAGIC).find_map(|pos| {
        let m = Meta::decode(&buf[pos..])?;
        // the copy must sit where the geometry says it does
        let pos = pos as u64;
        (pos == m.archive_len || pos == m.meta2_off()).then_some(m)
    })
}

fn map(file: &File) -> Result<Option<Mmap>> {
    if file.metadata()?.len() == 0 {
        return Ok(None);
    }
    // SAFETY: the file is opened by us and not expected to change while mapped; a
    // concurrent writer could only make us read wrong bytes, which the hashes catch.
    Ok(Some(unsafe { Mmap::map(file)? }))
}

/// Length of the archive inside `file` (smaller than the file if repair data follows).
pub fn logical_len(file: &File) -> Result<u64> {
    let len = file.metadata()?.len();
    if len >= 8 {
        let mut tail = [0u8; 8];
        file.read_exact_at(&mut tail, len - 8)?;
        if &tail == crate::format::END_MAGIC {
            return Ok(len); // plain archive, the common case: no scan
        }
    }
    Ok(match map(file)? {
        Some(m) => locate(&m).map(|meta| meta.archive_len).or_else(|| archive_end(&m)).unwrap_or(len),
        None => len,
    })
}

/// Where the archive ends in a file that holds more than the archive but no complete
/// repair data: `protect` was killed half way (the file is grown first and the table
/// that describes the repair data is written last), or something was appended. It is
/// the last archive footer whose index offset and length add up to its own position.
fn archive_end(buf: &[u8]) -> Option<u64> {
    memchr::memmem::rfind_iter(buf, crate::format::END_MAGIC).find_map(|p| {
        let end = p as u64 + 8;
        let f = buf.get(p.checked_sub(16)?..p)?;
        let off = u64::from_le_bytes(f[..8].try_into().unwrap());
        let ilen = u64::from_le_bytes(f[8..].try_into().unwrap());
        let fits = off >= crate::format::HEADER_LEN && off.checked_add(ilen)?.checked_add(crate::format::FOOTER_LEN)? == end;
        fits.then_some(end)
    })
}

/// Repair metadata of a file, if it has any.
pub fn read_meta(path: &Path) -> Result<Option<Meta>> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    Ok(map(&f)?.and_then(|m| locate(&m)))
}

/// Add repair data worth `percent`% of the archive. Replaces existing repair data.
/// If it fails or is interrupted the file is cut back to the archive alone (the old
/// repair data, checked just before, is gone by then); a file left half-grown by a
/// hard kill still opens, see [`archive_end`].
pub fn protect(path: &Path, percent: u32) -> Result<Meta> {
    ensure!((1..=50).contains(&percent), "repair percentage must be 1..=50");
    let file = OpenOptions::new().read(true).write(true).open(path).with_context(|| format!("opening {}", path.display()))?;
    let l = logical_len(&file)?;
    let mut tail = [0u8; 8];
    ensure!(l >= 32, "not an E8 archive");
    file.read_exact_at(&mut tail, l - 8)?;
    ensure!(&tail == crate::format::END_MAGIC, "archive looks damaged; run `e8 repair` first");
    // Existing repair data is the only thing that can fix a damaged archive: check the
    // archive against it before throwing it away. (Damage to the repair data alone is
    // fine: it is about to be replaced.)
    if let Some(src) = map(&file)? {
        if let Some(meta) = locate(&src) {
            let bad = scan(&src, meta).bad_data.len();
            ensure!(bad == 0, "archive is damaged ({bad} shards); run `e8 repair {}` first, then protect again", path.display());
        }
    }
    let unfinished = crate::cleanup::Pending::truncate(path, l);
    file.set_len(l)?; // drop old repair data
    let (n, s, r) = geometry(l, percent);
    // (outside `finish`, which an interrupt would wait for: until the data is complete
    // an interrupt cuts the file back)
    let meta = write_repair(&file, l, n, s, r)?;
    unfinished.keep();
    Ok(meta)
}

/// Compute and append parity + meta for `file[..l]` with the given geometry.
fn write_repair(file: &File, l: u64, n: usize, s: u64, r: usize) -> Result<Meta> {
    let mut meta = Meta { archive_len: l, shard_bytes: s, data: n, parity: r, hashes: Vec::new() };
    file.set_len(meta.total_len())?;
    let src = map(file)?.context("empty file")?;
    let parity_off = meta.parity_off();

    let w = stripe_width(n + r, s);
    let stripes: Vec<u64> = (0..s).step_by(w).collect();
    stripes.par_iter().try_for_each(|&off| -> Result<()> {
        let width = w.min((s - off) as usize);
        let mut enc = ReedSolomonEncoder::new(n, r, width)?;
        let mut tmp = Vec::new();
        for i in 0..n {
            enc.add_original_shard(padded(&src, l, i as u64 * s + off, width, &mut tmp))?;
        }
        let res = enc.encode()?;
        // (an interrupt cuts the file back: never in the middle of a write)
        for (j, p) in res.recovery_iter().enumerate() {
            crate::cleanup::guarded(|| file.write_all_at(p, parity_off + j as u64 * s + off))?;
        }
        Ok(())
    })?;
    drop(src);

    // (all of it guarded: the map reads past the archive, where a cut would leave
    // nothing to read)
    crate::cleanup::guarded(|| -> Result<()> {
        let src = map(file)?.context("empty file")?;
        let mut hashes: Vec<[u8; HASH_LEN]> = (0..n).into_par_iter().map(|i| shard_hash(&src, l, i as u64 * s, s)).collect();
        hashes.par_extend((0..r).into_par_iter().map(|j| shard_hash(&src, u64::MAX, parity_off + j as u64 * s, s)));
        drop(src);
        meta.hashes = hashes;
        let mb = meta.encode();
        file.write_all_at(&mb, l)?;
        file.write_all_at(&mb, meta.meta2_off())?;
        let mut foot = [0u8; FOOTER_LEN as usize];
        foot[..8].copy_from_slice(&(mb.len() as u64).to_le_bytes());
        foot[8..].copy_from_slice(FOOT_MAGIC);
        file.write_all_at(&foot, meta.meta2_off() + mb.len() as u64)?;
        Ok(file.sync_all()?)
    })?;
    Ok(meta)
}

#[derive(Debug)]
pub struct Report {
    pub meta: Meta,
    pub bad_data: Vec<usize>,
    pub bad_parity: Vec<usize>,
    /// The repair section itself (meta copies, footer, size) is not intact.
    pub repair_section_damaged: bool,
}

impl Report {
    pub fn is_clean(&self) -> bool {
        self.bad_data.is_empty() && self.bad_parity.is_empty() && !self.repair_section_damaged
    }
    pub fn repairable(&self) -> bool {
        self.bad_data.len() + self.bad_parity.len() <= self.meta.parity
    }
}

fn scan(src: &[u8], meta: Meta) -> Report {
    let (l, s) = (meta.archive_len, meta.shard_bytes);
    let po = meta.parity_off();
    let bad_data = (0..meta.data)
        .into_par_iter()
        .filter(|&i| shard_hash(src, l, i as u64 * s, s) != meta.hashes[i])
        .collect();
    let bad_parity = (0..meta.parity)
        .into_par_iter()
        .filter(|&j| shard_hash(src, u64::MAX, po + j as u64 * s, s) != meta.hashes[meta.data + j])
        .collect();
    let mb = meta.encode();
    let at = |off: u64| src.get(off as usize..off as usize + mb.len()) == Some(&mb[..]);
    let repair_section_damaged =
        src.len() as u64 != meta.total_len() || !at(l) || !at(meta.meta2_off()) || !locate_footer_ok(src, &mb);
    Report { meta, bad_data, bad_parity, repair_section_damaged }
}

fn locate_footer_ok(src: &[u8], mb: &[u8]) -> bool {
    src.len() >= 16
        && &src[src.len() - 8..] == FOOT_MAGIC
        && src[src.len() - 16..src.len() - 8] == (mb.len() as u64).to_le_bytes()
}

/// Check which shards are damaged, without changing anything.
pub fn check(path: &Path) -> Result<Report> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let src = map(&f)?.context("empty file")?;
    let meta = locate(&src).context("no repair data in this file (create with -r, or add with `e8 protect`)")?;
    Ok(scan(&src, meta))
}

/// Rebuild damaged shards and rewrite the repair data. The fixed file is assembled in
/// a temporary file next to the original, verified shard by shard against the stored
/// fingerprints, and only then renamed over the original.
pub fn repair(path: &Path) -> Result<Report> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let src = map(&f)?.context("empty file")?;
    let meta = locate(&src).context("no repair data in this file")?;
    let report = scan(&src, meta.clone());
    if report.is_clean() {
        return Ok(report);
    }
    if !report.repairable() {
        bail!(
            "too damaged to repair: {} of {} shards are bad, the repair data can rebuild at most {}",
            report.bad_data.len() + report.bad_parity.len(),
            meta.data + meta.parity,
            meta.parity
        );
    }
    let (n, s, r, l) = (meta.data, meta.shard_bytes, meta.parity, meta.archive_len);
    let po = meta.parity_off();

    let tmp_path = temp_path(path);
    // left over from an interrupted repair; the original is only replaced at the very end
    let _ = fs::remove_file(&tmp_path);
    let out = OpenOptions::new().read(true).write(true).create_new(true).open(&tmp_path)
        .with_context(|| format!("creating {}", tmp_path.display()))?;
    let result = (|| -> Result<()> {
        // copy the (possibly damaged) archive part; bad shards get overwritten below
        out.set_len(l)?;
        let avail = l.min(src.len() as u64) as usize;
        out.write_all_at(&src[..avail], 0)?;

        if !report.bad_data.is_empty() {
            let bad_data: std::collections::HashSet<usize> = report.bad_data.iter().copied().collect();
            let bad_parity: std::collections::HashSet<usize> = report.bad_parity.iter().copied().collect();
            let w = stripe_width(n + r, s);
            let stripes: Vec<u64> = (0..s).step_by(w).collect();
            stripes.par_iter().try_for_each(|&off| -> Result<()> {
                let width = w.min((s - off) as usize);
                let mut dec = ReedSolomonDecoder::new(n, r, width)?;
                let mut tmp = Vec::new();
                for i in (0..n).filter(|i| !bad_data.contains(i)) {
                    dec.add_original_shard(i, padded(&src, l, i as u64 * s + off, width, &mut tmp))?;
                }
                for j in (0..r).filter(|j| !bad_parity.contains(j)) {
                    dec.add_recovery_shard(j, padded(&src, u64::MAX, po + j as u64 * s + off, width, &mut tmp))?;
                }
                let res = dec.decode()?;
                for (i, data) in res.restored_original_iter() {
                    let start = i as u64 * s + off;
                    if start < l {
                        let n = data.len().min((l - start) as usize);
                        out.write_all_at(&data[..n], start)?;
                    }
                }
                Ok(())
            })?;
        }

        // every data shard must now match its fingerprint exactly
        let fixed = map(&out)?.context("empty file")?;
        let wrong = (0..n).into_par_iter().filter(|&i| shard_hash(&fixed, l, i as u64 * s, s) != meta.hashes[i]).count();
        ensure!(wrong == 0, "repair failed verification ({wrong} shards still wrong); original left untouched");
        drop(fixed);
        // fresh parity + meta with the same geometry
        write_repair(&out, l, n, s, r)?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    let perms = f.metadata()?.permissions();
    fs::set_permissions(&tmp_path, perms)?;
    drop(src);
    fs::rename(&tmp_path, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(report)
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".repairing");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_covers_archive() {
        for l in [32u64, 63, 64, 65, 1000, 262_144, 262_145, 10 << 20, (5 << 30) + 7] {
            for pct in [1, 5, 50] {
                let (n, s, r) = geometry(l, pct);
                assert!(n <= MAX_DATA_SHARDS && r >= 1 && r <= n, "{l} {pct}");
                assert_eq!(s % ALIGN as u64, 0);
                assert!(n as u64 * s >= l && (n as u64 - 1) * s < l, "{l}");
                assert!(ReedSolomonEncoder::supports(n, r));
            }
        }
    }

    #[test]
    fn meta_roundtrip_and_rejects_damage() {
        let m = Meta { archive_len: 1000, shard_bytes: 64, data: 16, parity: 2, hashes: vec![[7; 16]; 18] };
        let b = m.encode();
        assert_eq!(Meta::decode(&b), Some(m));
        for i in 0..b.len() {
            let mut x = b.clone();
            x[i] ^= 1;
            assert_eq!(Meta::decode(&x), None, "byte {i}");
        }
    }
}
