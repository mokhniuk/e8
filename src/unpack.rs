//! Extraction, verification and listing.

use crate::codec;
use crate::filters;
use crate::format::{self, Entry, Kind};
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct ExtractStats {
    pub files: u64,
    pub bytes: u64,
    /// files and links left alone because something was already there (`Existing::Skip`)
    pub skipped: u64,
}

/// What to do with a file or link that is already where an extracted one goes.
/// (Directories are always merged.)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Existing {
    /// Replace it with the one from the archive
    #[default]
    Replace,
    /// Keep it, and give the one from the archive a new name ("notes 2.txt")
    KeepBoth,
    /// Keep it, and leave the one from the archive out
    Skip,
}

/// Which entries to extract (all, or those at or under the `only` paths), and what to
/// do about files already there.
#[derive(Debug, Default, Clone)]
pub struct Choice {
    pub only: Vec<Vec<u8>>,
    pub existing: Existing,
}

impl Choice {
    /// True if `rel` is to be extracted: it is one of the chosen paths or lies under one.
    pub fn wants(&self, rel: &[u8]) -> bool {
        self.only.is_empty() || self.only.iter().any(|o| Self::covers(o, rel))
    }

    /// True if the chosen path `o` is `rel` or a folder `rel` lies in.
    pub fn covers(o: &[u8], rel: &[u8]) -> bool {
        rel == o || (rel.starts_with(o) && rel.get(o.len()) == Some(&b'/'))
    }

    /// Where the file or link `rel` goes under `dest`: `rel` itself, another name next
    /// to it (keep both), or nowhere (skip). `in_archive` says which names the archive
    /// itself will write, so a new name never takes one of those.
    pub fn place<'a>(&self, dest: &Path, rel: &'a [u8], in_archive: &dyn Fn(&[u8]) -> bool) -> Option<std::borrow::Cow<'a, [u8]>> {
        use std::borrow::Cow;
        let there = |r: &[u8]| fs::symlink_metadata(dest.join(OsStr::from_bytes(r))).is_ok();
        if self.existing == Existing::Replace || !there(rel) {
            return Some(Cow::Borrowed(rel));
        }
        if self.existing == Existing::Skip {
            return None;
        }
        (2u64..).map(|n| other_name(rel, n)).find(|r| !there(r) && !in_archive(r)).map(Cow::Owned)
    }
}

/// "dir/notes.txt" as "dir/notes 2.txt" (n = 2); a name without an extension, or one
/// that starts with its only dot, gets the number at the end.
fn other_name(rel: &[u8], n: u64) -> Vec<u8> {
    let cut = rel.iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1);
    let name = &rel[cut..];
    let dot = name.iter().rposition(|&c| c == b'.').filter(|&i| i > 0).unwrap_or(name.len());
    let mut o = rel[..cut + dot].to_vec();
    o.extend_from_slice(format!(" {n}").as_bytes());
    o.extend_from_slice(&name[dot..]);
    o
}

pub fn open(path: &Path, password: Option<&[u8]>) -> Result<format::Archive> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    format::open_archive(f, password)
}

/// Join `rel` under `dest`, refusing to traverse any symlink that already exists
/// inside `dest` (protects against archives or pre-existing links redirecting writes).
pub(crate) fn safe_path(dest: &Path, rel: &[u8]) -> Result<PathBuf> {
    format::check_rel_path(rel)?;
    let comps: Vec<&[u8]> = rel.split(|&c| c == b'/').collect();
    let mut p = dest.to_path_buf();
    for (i, c) in comps.iter().enumerate() {
        p.push(OsStr::from_bytes(c));
        if i + 1 < comps.len() {
            if let Ok(m) = fs::symlink_metadata(&p) {
                ensure!(!m.file_type().is_symlink(), "refusing to write through symlink {}", p.display());
            }
        }
    }
    Ok(p)
}

pub(crate) fn clear_existing(p: &Path) -> Result<()> {
    if let Ok(m) = fs::symlink_metadata(p) {
        if !m.is_dir() {
            fs::remove_file(p)?;
        }
    }
    Ok(())
}

fn apply_meta(p: &Path, e: &Entry) -> Result<()> {
    // drop setuid/setgid
    fs::set_permissions(p, fs::Permissions::from_mode(e.mode & 0o1777))?;
    let t = filetime::FileTime::from_unix_time(e.mtime, e.mtime_ns);
    filetime::set_file_mtime(p, t)?;
    Ok(())
}

/// A file being extracted, and the promise to remove it unless it is completed (on an
/// error, a panic or Ctrl-C alike): see [`crate::cleanup`].
type Made = (File, crate::cleanup::Pending);

struct Open {
    entry: usize,
    file: Option<Made>,
    hasher: blake3::Hasher,
    /// not extracted: its bytes are passed over, neither written nor checked
    skip: bool,
}

/// Where extracted files go (`root` = None: verify only). Remembers which directories
/// were already checked and created, so each file costs one `open` instead of a walk
/// over all its parent directories. Shared by the threads that write files.
struct Out<'a> {
    root: Option<&'a Path>,
    dirs: std::sync::RwLock<std::collections::HashSet<Vec<u8>>>,
}

impl Out<'_> {
    /// Make sure directory `rel` exists under the root and that no part of it is a
    /// symlink (same rule as [`safe_path`], applied once per directory). Symlinks from
    /// the archive are only created after every file is written, so a directory that
    /// passed this check stays a real directory for the rest of the extraction.
    fn dir(&self, root: &Path, rel: &[u8]) -> Result<PathBuf> {
        if rel.is_empty() {
            return Ok(root.to_path_buf());
        }
        if self.dirs.read().unwrap().contains(rel) {
            return Ok(root.join(OsStr::from_bytes(rel)));
        }
        format::check_rel_path(rel)?;
        // the parent first (checked the same way, usually already known), then this name
        let cut = rel.iter().rposition(|&c| c == b'/');
        let (parent, name) = match cut {
            Some(i) => (&rel[..i], &rel[i + 1..]),
            None => (&rel[..0], rel),
        };
        let p = self.dir(root, parent)?.join(OsStr::from_bytes(name));
        match fs::create_dir(&p) {
            Ok(()) => {} // brand new, so a real directory
            // already there (or another thread just made it): must be a real directory
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(&p)?;
                ensure!(!meta.file_type().is_symlink(), "refusing to write through symlink {}", p.display());
                ensure!(meta.is_dir(), "{} exists and is not a directory", p.display());
            }
            Err(e) => return Err(e).with_context(|| format!("creating {}", p.display())),
        }
        self.dirs.write().unwrap().insert(rel.to_vec());
        Ok(p)
    }

    /// Create the file at `rel`, replacing whatever is there. None when verifying.
    /// The file is removed again unless [`finish`] completes it.
    fn create(&self, rel: &[u8]) -> Result<Option<Made>> {
        let Some(root) = self.root else { return Ok(None) };
        format::check_rel_path(rel)?;
        let cut = rel.iter().rposition(|&c| c == b'/');
        let (dir, name) = match cut {
            Some(i) => (&rel[..i], &rel[i + 1..]),
            None => (&rel[..0], rel),
        };
        let p = self.dir(root, dir)?.join(OsStr::from_bytes(name));
        // create_new never follows a symlink at the final name and never reuses a file;
        // private until the final permissions are set
        let open = || {
            use std::os::unix::fs::OpenOptionsExt;
            crate::cleanup::create(&p, || OpenOptions::new().write(true).create_new(true).mode(0o600).open(&p))
        };
        let file = match open() {
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                clear_existing(&p)?;
                open()
            }
            r => r,
        };
        Ok(Some(file.with_context(|| format!("creating {}", p.display()))?))
    }
}

/// Check the finished file against its checksum, then set permissions and time through
/// the open handle (no second walk over the path). A file with the wrong content is
/// removed (dropping it does): nothing that looks whole and is not stays behind.
fn finish(file: Option<Made>, e: &Entry, sum: blake3::Hash) -> Result<()> {
    let Kind::File { hash, .. } = &e.kind else { unreachable!() };
    if format::file_hash(sum.as_bytes()) != *hash {
        bail!("checksum mismatch: {}", format::shown(&e.path));
    }
    if let Some((f, unfinished)) = file {
        // drop setuid/setgid
        f.set_permissions(fs::Permissions::from_mode(e.mode & 0o1777))?;
        let t = filetime::FileTime::from_unix_time(e.mtime, e.mtime_ns);
        filetime::set_file_handle_times(&f, None, Some(t))?;
        unfinished.keep();
    }
    Ok(())
}

/// Threads that create and write files at the same time (measured on APFS: 1 thread
/// 0.51 s, 4 threads 0.26 s, 10 threads 0.45 s for 7,500 small files).
const WRITE_THREADS: usize = 4;

/// Memory the blocks of one parallel batch may use together. Extraction holds every
/// block of a batch until its files are written, so this (or the biggest single block,
/// if that needs more) is what unpacking costs.
const DECODE_BATCH_MEM: u64 = 320 << 20;

/// File pieces from this size on are hashed and written at the same time.
const BIG_PIECE: usize = 8 << 20;

/// One block's packed bytes, read straight from the archive file.
struct Span<'a> {
    f: &'a File,
    pos: u64,
    end: u64,
}

impl Read for Span<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min((self.end - self.pos) as usize);
        let n = self.f.read_at(&mut buf[..n], self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

/// Extract (dest = Some) or just verify checksums (dest = None).
pub fn extract(archive: &Path, dest: Option<&Path>, jobs: usize, password: Option<&[u8]>) -> Result<ExtractStats> {
    extract_with(archive, dest, jobs, password, &Choice::default())
}

/// Extract the entries `choice` picks (dest = Some), or verify every checksum (dest =
/// None, where `choice` is not used). Blocks that hold none of the chosen files are not
/// even decoded.
pub fn extract_with(archive: &Path, dest: Option<&Path>, jobs: usize, password: Option<&[u8]>, choice: &Choice) -> Result<ExtractStats> {
    let format::Archive { file: f, index: idx, header, key } = open(archive, password)?;
    if dest.is_some() {
        if let Some(o) = choice.only.iter().find(|o| !idx.entries.iter().any(|e| Choice::covers(o, &e.path))) {
            return Err(crate::events::NotInArchive(o.clone()).into());
        }
    }
    // (absolute: what Ctrl-C removes then does not depend on the working directory, and
    // no file costs a lookup of it)
    let dest = dest.map(std::path::absolute).transpose()?;
    let dest = dest.as_deref();
    let mut st = ExtractStats::default();

    // Where every entry goes, decided before anything is written: None = not written
    // (not chosen, or something already there is kept). Verifying checks everything.
    let names: std::collections::HashSet<&[u8]> =
        if choice.existing == Existing::KeepBoth { idx.entries.iter().map(|e| &e.path[..]).collect() } else { Default::default() };
    let place: Vec<Option<std::borrow::Cow<[u8]>>> = idx
        .entries
        .iter()
        .map(|e| match dest {
            None => Some(std::borrow::Cow::Borrowed(&e.path[..])),
            Some(_) if !choice.wants(&e.path) => None,
            Some(_) if e.kind == Kind::Dir => Some(std::borrow::Cow::Borrowed(&e.path[..])),
            Some(d) => {
                let p = choice.place(d, &e.path, &|r| names.contains(r));
                if p.is_none() {
                    st.skipped += 1;
                }
                p
            }
        })
        .collect();
    let wanted = |i: usize| place[i].is_some();
    let out = |i: usize| -> Result<Option<PathBuf>> {
        match (dest, &place[i]) {
            (Some(d), Some(rel)) => safe_path(d, rel).map(Some),
            _ => Ok(None),
        }
    };
    let sink = Out { root: dest, dirs: Default::default() };
    // Creating files does not speed up beyond a few threads (the file system serialises
    // it; on APFS ten threads are as slow as one), so file writing gets a small pool of
    // its own. Verifying only hashes, which scales with every core.
    let writers = rayon::ThreadPoolBuilder::new().num_threads(if dest.is_some() { jobs.clamp(1, WRITE_THREADS) } else { jobs.max(1) }).build()?;

    if let Some(d) = dest {
        fs::create_dir_all(d)?;
        let mut dirs: Vec<&Entry> = idx.entries.iter().enumerate().filter(|&(i, e)| e.kind == Kind::Dir && wanted(i)).map(|(_, e)| e).collect();
        dirs.sort_by(|a, b| a.path.cmp(&b.path));
        for e in dirs {
            sink.dir(d, &e.path)?;
        }
    }

    // One entry for every distinct stream range writes the data (one that is extracted,
    // if any is); the duplicates copy it.
    type Range = (u32, u64, u64);
    let mut first: HashMap<Range, usize> = HashMap::new();
    let mut twins: Vec<(usize, Range)> = Vec::new();
    for (i, e) in idx.entries.iter().enumerate() {
        if let Kind::File { group, offset, size, .. } = &e.kind {
            if *size == 0 {
                if let Some(rel) = &place[i] {
                    finish(sink.create(rel)?, e, blake3::hash(b""))?;
                }
                continue;
            }
            let k = (*group, *offset, *size);
            match first.get_mut(&k) {
                Some(f0) if !place[*f0].is_some() && wanted(i) => twins.push((std::mem::replace(f0, i), k)),
                Some(_) => twins.push((i, k)),
                None => {
                    first.insert(k, i);
                }
            }
        }
    }
    let mut per_group: Vec<Vec<usize>> = vec![Vec::new(); idx.groups.len()];
    for (&(g, _, _), &i) in &first {
        ensure!((g as usize) < per_group.len(), "file in a group that does not exist (corrupt archive)");
        per_group[g as usize].push(i);
    }
    let mut dups: Vec<(usize, usize)> = twins.into_iter().map(|(i, k)| (i, first[&k])).collect();
    let range = |i: usize| match idx.entries[i].kind {
        Kind::File { offset, size, .. } => (offset, offset + size),
        _ => unreachable!(),
    };
    for list in &mut per_group {
        list.sort_by_key(|&i| range(i).0);
        for w in list.windows(2) {
            ensure!(range(w[0]).1 <= range(w[1]).0, "overlapping file ranges (corrupt archive)");
        }
    }
    // A block is decoded only if it holds part of a file that is extracted. (Prefix
    // counts of such files along each group, which is sorted by position.)
    let chosen: Vec<Vec<u32>> = per_group
        .iter()
        .map(|list| std::iter::once(0).chain(list.iter().scan(0u32, |n, &i| { *n += wanted(i) as u32; Some(*n) })).collect())
        .collect();
    let needed: Vec<bool> = idx
        .blocks
        .iter()
        .map(|b| {
            let (list, n) = (&per_group[b.group as usize], &chosen[b.group as usize]);
            let (bs, be) = (b.raw_start, b.raw_start + b.raw_len);
            let from = list.partition_point(|&i| range(i).1 <= bs);
            let to = list.partition_point(|&i| range(i).0 < be);
            from < to && n[to] > n[from]
        })
        .collect();
    // (and the copies of duplicates, made after the blocks)
    let copied = |&(i, _): &(usize, usize)| match (&idx.entries[i].kind, dest.is_some() && wanted(i)) {
        (Kind::File { size, .. }, true) => *size,
        _ => 0,
    };
    crate::events::start(idx.blocks.iter().zip(&needed).filter(|x| *x.1).map(|x| x.0.raw_len).sum::<u64>() + dups.iter().map(copied).sum::<u64>());

    // Decompress blocks in parallel, write them in order.
    let mut cursor = vec![0usize; idx.groups.len()];
    let mut open_file: Option<Open> = None;
    // What decoding a block costs, for the memory budget. LZMA2 blocks decode from the
    // file straight into their output, so they cost their unpacked size and nothing
    // else; PPMd needs its whole model again (up to 1 GiB); predicted pictures a second
    // copy of the block (the errors made so far) and a row above it; JPEG blocks their
    // side stream (at most twice the block, which the decoder enforces); Deflate blocks
    // what they expand to (the index says, and the decoder holds the block to it); the
    // rest their
    // packed bytes. Every figure follows from sizes in the index that the decoders
    // enforce, so a hostile archive cannot get more than the budget (or one block's
    // worth) by lying in a block.
    let need = |b: &crate::format::BlockInfo| -> u64 {
        use crate::format::Codec;
        let extra = match b.codec {
            Codec::Ppmd | Codec::LrPpmd => codec::ppmd_mem(b.raw_len) + b.clen,
            Codec::LzmaSdk | Codec::LrLzma if key.is_none() => 0,
            // old archives only; its dictionary is not tied to the block size
            Codec::Xz => codec::DECODE_MEM_LIMIT + b.clen,
            Codec::Pix => b.raw_len + 2 * crate::pix::MAX_STRIDE as u64 + b.clen,
            Codec::Jpeg | Codec::Mp3 => 2 * b.raw_len + 64 + b.clen,
            Codec::Deflate => b.expanded.min(crate::deflate::expanded_limit(b.raw_len as usize) as u64) + b.clen,
            _ => b.clen,
        };
        b.raw_len + extra
    };
    // Write the files of one decoded block. Blocks arrive here in archive order.
    // (`d` is None for a block that was not decoded, which holds no file that is extracted)
    let mut write_block = |b: &crate::format::BlockInfo, d: Option<Vec<u8>>| -> Result<()> {
        let g = b.group as usize;
        let (bs, be) = (b.raw_start, b.raw_start + b.raw_len);
        let list = &per_group[g];
        let part = |s: u64, t: u64| -> Result<&[u8]> {
            let d = d.as_ref().context("block not decoded")?;
            Ok(&d[(s - bs) as usize..(t - bs) as usize])
        };
        // hash and write a piece of a file: at the same time when it is big
        let put = |file: &mut Option<Made>, hasher: &mut blake3::Hasher, chunk: &[u8]| -> std::io::Result<()> {
            if chunk.len() < BIG_PIECE {
                hasher.update(chunk);
                return file.as_mut().map_or(Ok(()), |(f, _)| f.write_all(chunk));
            }
            rayon::join(|| { hasher.update_rayon(chunk); }, || file.as_mut().map_or(Ok(()), |(f, _)| f.write_all(chunk))).1
        };

        // a file that began in an earlier block continues (and maybe ends) here
        if let Some(o) = &mut open_file {
            let ei = o.entry;
            // The file goes on in the next block of its own group. The index is only
            // checked for the order of blocks inside each group, so in a crafted one a
            // block of another group can stand in between: its bytes are not this file's.
            ensure!(list.get(cursor[g]) == Some(&ei), "file data out of order (corrupt archive)");
            let (es, ee) = range(ei);
            if !o.skip {
                put(&mut o.file, &mut o.hasher, part(es.max(bs), ee.min(be))?)?;
            }
            if ee > be {
                return Ok(()); // fills this whole block and goes on
            }
            let o = open_file.take().unwrap();
            if !o.skip {
                finish(o.file, &idx.entries[ei], o.hasher.finalize())?;
            }
            cursor[g] += 1;
        }

        // files that lie completely inside this block: independent, written in parallel
        let from = cursor[g];
        let mut to = from;
        while to < list.len() && range(list[to]).1 <= be {
            to += 1;
        }
        // (blocks of a group arrive in stream order, so nothing may start before this one)
        ensure!(list[from..to].first().is_none_or(|&ei| range(ei).0 >= bs), "file data out of order (corrupt archive)");
        writers.install(|| list[from..to].par_iter().filter(|&&ei| wanted(ei)).try_for_each(|&ei| -> Result<()> {
            let e = &idx.entries[ei];
            let (es, ee) = range(ei);
            let mut file = sink.create(place[ei].as_deref().unwrap())?;
            let mut hasher = blake3::Hasher::new();
            // (on an error the file is dropped, which removes it)
            put(&mut file, &mut hasher, part(es, ee)?).with_context(|| format!("writing {}", format::shown(&e.path)))?;
            finish(file, e, hasher.finalize())
        }))?;
        cursor[g] = to;

        // a file that starts here and continues in the next block
        if let Some(&ei) = list.get(to) {
            let (es, _) = range(ei);
            if es < be {
                ensure!(es >= bs, "file data out of order (corrupt archive)");
                // (kept before the first write, so that a failed one is cleaned up too)
                let o = match &place[ei] {
                    Some(rel) => open_file.insert(Open { entry: ei, file: sink.create(rel)?, hasher: blake3::Hasher::new(), skip: false }),
                    None => open_file.insert(Open { entry: ei, file: None, hasher: blake3::Hasher::new(), skip: true }),
                };
                if !o.skip {
                    put(&mut o.file, &mut o.hasher, part(es, be)?)?;
                }
            }
        }
        Ok(())
    };

    let mut decode_all = || -> Result<()> {
        let decode = |i: usize, b: &crate::format::BlockInfo| -> Result<Option<Vec<u8>>> {
            if !needed[i] {
                return Ok(None);
            }
            let mut src = Span { f: &f, pos: b.offset, end: b.offset + b.clen };
            let mut d = match &key {
                // sealed blocks are checked as a whole before any byte is used
                Some(k) => {
                    let mut c = vec![0u8; b.clen as usize];
                    src.read_exact(&mut c)?;
                    k.open(crate::crypt::DOMAIN_BLOCK, i as u64, &header, &mut c)?;
                    codec::decompress_from(b.codec, &mut &c[..], c.len(), b.raw_len as usize, b.expanded)?
                }
                None => codec::decompress_from(b.codec, &mut src, b.clen as usize, b.raw_len as usize, b.expanded)?,
            };
            // (blocks packed by prediction hold the files' own bytes)
            if !b.codec.unfiltered() {
                filters::decode(idx.groups[b.group as usize].filter, &mut d);
            }
            Ok(Some(d))
        };
        // Up to `jobs` blocks decode at a time, each on a thread of its own, while
        // together they and the decoded blocks not yet written need no more than the
        // budget (or one block's worth). Blocks start in archive order, as soon as there
        // is room, and are written in that order as soon as they and all before them are
        // done. (Starting in order is what keeps this from waiting forever: the next
        // block to write has always started.)
        struct Room {
            next: usize,
            mem: u64,
            /// of `mem`, what blocks of Deflate streams take
            deflate: u64,
            stop: bool,
        }
        let room = (std::sync::Mutex::new(Room { next: 0, mem: 0, deflate: 0, stop: false }), std::sync::Condvar::new());
        // (a thread that panicked while holding the lock leaves the counts intact)
        fn lock(room: &(std::sync::Mutex<Room>, std::sync::Condvar)) -> std::sync::MutexGuard<'_, Room> {
            room.0.lock().unwrap_or_else(|e| e.into_inner())
        }
        // Whichever way the writing ends (done, an error, a panic), no block starts after
        // it and every waiting thread wakes up to see that.
        struct Stop<'a>(&'a (std::sync::Mutex<Room>, std::sync::Condvar));
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                lock(self.0).stop = true;
                self.0 .1.notify_all();
            }
        }
        let blocks = &idx.blocks;
        // (a block that is not decoded costs nothing)
        let cost = |i: usize| if needed[i] { need(&blocks[i]) } else { 0 };
        // Blocks of Deflate streams are each unpacked on every core (see
        // `crate::codec`), and take two to four times their size: one at a time.
        // (Measured on PDF documents, 22 MB: 0.12 s and 45 MiB, against 0.17 s and
        // 49 MiB for 7-Zip; two at a time, 0.07 s and 59 MiB.) So are MP3 blocks, in
        // lanes side by side.
        let wide = |i: usize| needed[i] && matches!(blocks[i].codec, crate::format::Codec::Deflate | crate::format::Codec::Mp3);
        let deflate_mem = (0..blocks.len()).filter(|&i| wide(i)).map(cost).max().unwrap_or(0).min(DECODE_BATCH_MEM);
        let r = std::thread::scope(|s| -> Result<()> {
            let (tx, rx) = std::sync::mpsc::channel();
            for _ in 0..jobs.clamp(1, blocks.len().max(1)) {
                let (tx, decode, room) = (tx.clone(), &decode, &room);
                s.spawn(move || loop {
                    let i = {
                        let mut r = lock(room);
                        loop {
                            if r.stop || r.next >= blocks.len() {
                                return;
                            }
                            let n = cost(r.next);
                            let deflate = wide(r.next);
                            if r.mem == 0 || (r.mem + n <= DECODE_BATCH_MEM && (!deflate || r.deflate == 0 || r.deflate + n <= deflate_mem)) {
                                r.mem += n;
                                if deflate {
                                    r.deflate += n;
                                }
                                r.next += 1;
                                break r.next - 1;
                            }
                            r = room.1.wait(r).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    // (a decoder that panics on a damaged block fails that block, rather
                    // than leaving the writer waiting for it)
                    let d = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decode(i, &blocks[i])))
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("block {i} could not be decoded (corrupt archive)")));
                    if tx.send((i, d)).is_err() {
                        return; // receiver gone: an earlier block failed
                    }
                });
            }
            drop(tx);
            let _stop = Stop(&room);
            let mut done: BTreeMap<usize, Option<Vec<u8>>> = BTreeMap::new();
            let mut next = 0;
            let written = (|| -> Result<()> {
                for (i, r) in rx.iter() {
                    done.insert(i, r?);
                    while let Some(d) = done.remove(&next) {
                        write_block(&blocks[next], d)?;
                        if needed[next] {
                            crate::events::add(blocks[next].raw_len);
                        }
                        let mut r = lock(&room);
                        r.mem -= cost(next);
                        if wide(next) {
                            r.deflate -= cost(next);
                        }
                        room.1.notify_all();
                        drop(r);
                        next += 1;
                    }
                }
                ensure!(next == blocks.len(), "a block decoder stopped early");
                Ok(())
            })();
            // (on an error the rest drain: blocks being decoded finish, none start)
            drop(_stop);
            drop(rx);
            written
        });
        r
    };
    let decoded = decode_all();
    // a file whose data runs over several blocks and never got to its end: removed
    drop(open_file.take());
    decoded?;
    for (g, list) in per_group.iter().enumerate() {
        if cursor[g] != list.len() {
            bail!("archive truncated: missing data for {}", format::shown(&idx.entries[list[cursor[g]]].path));
        }
    }

    // Duplicates: copy the already-extracted twin. Copies of one file run in order (they
    // may have to make the twin readable for a moment); different files run in parallel.
    dups.sort_by_key(|&(_, f0)| f0);
    let copies: Vec<&[(usize, usize)]> = dups.chunk_by(|a, b| a.1 == b.1).collect();
    writers.install(|| {
        copies.par_iter().try_for_each(|group| -> Result<()> {
            for &(i, f0) in *group {
                let (e, e0) = (&idx.entries[i], &idx.entries[f0]);
                let (Kind::File { hash, .. }, Kind::File { hash: h0, .. }) = (&e.kind, &e0.kind) else { unreachable!() };
                ensure!(hash == h0, "checksum mismatch: {}", format::shown(&e.path));
                // (a copy that is extracted has a twin that is: see above)
                if let (Some(p), Some(p0)) = (out(i)?, out(f0)?) {
                    if let Some(parent) = p.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    clear_existing(&p)?;
                    // copy from the twin; make it readable for the copy if it is not
                    let m0 = fs::metadata(&p0)?.permissions();
                    let readable = m0.mode() & 0o400 != 0;
                    if !readable {
                        fs::set_permissions(&p0, fs::Permissions::from_mode(m0.mode() | 0o400))?;
                    }
                    // (Ctrl-C waits for the copy, which is a clone where the file system can)
                    let copied = crate::cleanup::create(&p, || fs::copy(&p0, &p));
                    if !readable {
                        fs::set_permissions(&p0, m0)?;
                    }
                    let (n, unfinished) = copied?;
                    apply_meta(&p, e)?;
                    unfinished.keep();
                    crate::events::add(n);
                }
            }
            Ok(())
        })
    })?;
    for (i, e) in idx.entries.iter().enumerate() {
        if let (Kind::File { size, .. }, true) = (&e.kind, wanted(i)) {
            st.files += 1;
            st.bytes += size;
        }
    }

    if let Some(d) = dest {
        // symlinks last, so no file write can ever pass through one we created
        for (i, e) in idx.entries.iter().enumerate() {
            if let (Kind::Symlink(target), Some(rel)) = (&e.kind, &place[i]) {
                let p = safe_path(d, rel)?;
                clear_existing(&p)?;
                std::os::unix::fs::symlink(OsStr::from_bytes(target), &p)?;
                let t = filetime::FileTime::from_unix_time(e.mtime, e.mtime_ns);
                filetime::set_symlink_file_times(&p, t, t).ok();
            }
        }
        // directory metadata deepest-first (so read-only dirs don't block children)
        let mut dirs: Vec<&Entry> = idx.entries.iter().enumerate().filter(|&(i, e)| e.kind == Kind::Dir && wanted(i)).map(|(_, e)| e).collect();
        dirs.sort_by(|a, b| b.path.cmp(&a.path));
        for e in dirs {
            apply_meta(&sink.dir(d, &e.path)?, e)?;
        }
    }
    Ok(st)
}

pub fn list(archive: &Path, password: Option<&[u8]>) -> Result<()> {
    let format::Archive { file: f, index: idx, .. } = open(archive, password)?;
    let total = f.metadata()?.len();
    let mut raw = 0u64;
    let mut out = std::io::stdout().lock();
    for e in &idx.entries {
        let (t, size, link) = match &e.kind {
            Kind::File { size, .. } => ('-', *size, None),
            Kind::Dir => ('d', 0, None),
            Kind::Symlink(tg) => ('l', 0, Some(&tg[..])),
        };
        raw += size;
        crate::events::list_entry(&mut out, t, e.mode, size, Some(e.mtime), &e.path, link)?;
    }
    crate::events::list_end(&mut out, idx.entries.len() as u64, raw, total)?;
    Ok(())
}
