//! Archive creation: scan -> dedup -> classify -> group/sort -> filter -> compress.

use crate::classify::{Class, classify_for};
use crate::codec::{self, Mode};
use crate::filters;
use crate::format::{self, BlockInfo, Entry, GroupInfo, Index, Kind, NO_GROUP};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

pub struct PackOptions {
    pub mode: Mode,
    pub jobs: usize,
    pub block_size: Option<usize>,
    pub verbose: bool,
    /// Encrypt with this password (AES-256-GCM, Argon2id key).
    pub password: Option<zeroize::Zeroizing<Vec<u8>>>,
}

#[derive(Debug, Default)]
pub struct PackStats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub dup_files: u64,
    pub input_bytes: u64,
    pub dup_bytes: u64,
    pub output_bytes: u64,
}

pub(crate) struct Item {
    pub(crate) rel: Vec<u8>,
    pub(crate) abs: PathBuf,
    pub(crate) meta: fs::Metadata,
}

fn rel_path(prefix: &[u8], sub: &Path) -> Vec<u8> {
    let mut r = prefix.to_vec();
    for c in sub.components() {
        if !r.is_empty() {
            r.push(b'/');
        }
        r.extend_from_slice(c.as_os_str().as_bytes());
    }
    r
}

/// Create the archive `out` through a temporary file next to it: `write` gets the open
/// file, its path, and the files a scan must leave out (the temporary file and any
/// archive already at `out`). Only a finished archive is renamed into place, so a
/// failed run neither leaves a broken file behind nor destroys the previous archive.
/// The temporary file is removed on an error, on a panic (a worker's included) and on
/// Ctrl-C, see [`crate::cleanup`]. It is a new file of this run's own (`<out>.<process
/// id>-<n>.partial`), never one that was there already or a link to elsewhere, so runs
/// side by side cannot write into each other's.
pub(crate) fn write_output<T>(out: &Path, write: impl FnOnce(File, &Path, &[(u64, u64)]) -> Result<T>) -> Result<T> {
    let base = out.file_name().with_context(|| format!("{}: not a file name", out.display()))?.to_os_string();
    let mut skip = Vec::new();
    if let Ok(m) = fs::metadata(out) {
        anyhow::ensure!(!m.is_dir(), "{} is a directory", out.display());
        skip.push((m.dev(), m.ino()));
    }
    let (tmp, file, unfinished) = {
        let mut n = 0u32;
        loop {
            let mut name = base.clone();
            name.push(format!(".{}-{n}.partial", std::process::id()));
            let tmp = out.with_file_name(name);
            // (on the list before it exists, so that no interrupt can leave it behind;
            // taken off again, untouched, if the name is someone else's)
            let unfinished = crate::cleanup::Pending::remove(&tmp);
            match fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
                Ok(file) => break (tmp, file, unfinished),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => {
                    unfinished.keep();
                    n += 1;
                }
                Err(e) => {
                    unfinished.keep();
                    return Err(e).with_context(|| format!("creating {}", tmp.display()));
                }
            }
        }
    };
    let m = file.metadata()?;
    skip.push((m.dev(), m.ino()));
    let v = write(file, &tmp, &skip)?;
    unfinished.finish(|| fs::rename(&tmp, out).with_context(|| format!("creating {}", out.display())))?;
    Ok(v)
}

/// Everything under `inputs`, sorted by archive path. `skip` lists files (device, inode)
/// that must not be archived: the output itself.
pub(crate) fn scan(inputs: &[PathBuf], skip: &[(u64, u64)]) -> Result<Vec<Item>> {
    let mut items = Vec::new();
    for input in inputs {
        let meta = fs::symlink_metadata(input).with_context(|| format!("cannot read {}", input.display()))?;
        let name = match input.file_name() {
            Some(n) => n.to_os_string(),
            None => fs::canonicalize(input)?
                .file_name()
                .context("cannot archive filesystem root")?
                .to_os_string(),
        };
        let prefix = name.as_bytes().to_vec();
        if !meta.is_dir() {
            items.push(Item { rel: prefix, abs: input.clone(), meta });
            continue;
        }
        for ent in walkdir::WalkDir::new(input).follow_links(false).sort_by_file_name() {
            let ent = ent.with_context(|| format!("walking {}", input.display()))?;
            let meta = ent.path().symlink_metadata()?;
            if skip.contains(&(meta.dev(), meta.ino())) {
                continue; // never archive the output file into itself
            }
            let sub = ent.path().strip_prefix(input).unwrap();
            items.push(Item { rel: rel_path(&prefix, sub), abs: ent.path().to_path_buf(), meta });
        }
    }
    items.sort_by(|a, b| a.rel.cmp(&b.rel));
    // The same file named twice is stored once. Two different files that would get the
    // same path in the archive are an error: silently keeping one loses the other.
    for w in items.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        if a.rel == b.rel && (a.meta.dev(), a.meta.ino()) != (b.meta.dev(), b.meta.ino()) {
            bail!(
                "{} and {} would both be stored as \"{}\"; archive their common parent folder, or rename one",
                a.abs.display(),
                b.abs.display(),
                crate::format::shown(&a.rel)
            );
        }
    }
    items.dedup_by(|a, b| a.rel == b.rel);
    Ok(items)
}

fn hash_file(p: &Path) -> Result<[u8; 32]> {
    let mut h = blake3::Hasher::new();
    h.update_mmap(p).with_context(|| format!("reading {}", p.display()))?;
    Ok(*h.finalize().as_bytes())
}

/// One file inside a group stream.
struct Slot {
    item: usize,
    offset: u64,
    size: u64,
}

struct GroupPlan {
    class: Class,
    slots: Vec<Slot>,
    len: u64,
}

/// Reads the concatenated group stream (files + zero padding) sequentially.
struct StreamReader<'a> {
    items: &'a [Item],
    slots: &'a [Slot],
    next: usize,
    pos: u64,
    cur: Option<(File, blake3::Hasher, u64 /* end */, usize /* item */)>,
    hashes: Vec<(usize, [u8; 32])>,
}

impl StreamReader<'_> {
    fn read(&mut self, len: usize, out: &mut Vec<u8>) -> Result<()> {
        out.clear();
        out.reserve(len);
        let target = self.pos + len as u64;
        while self.pos < target {
            if let Some((f, h, end, item)) = &mut self.cur {
                let want = (*end).min(target) - self.pos;
                let start = out.len();
                out.resize(start + want as usize, 0);
                f.read_exact(&mut out[start..]).with_context(|| {
                    format!("{} changed while archiving", self.items[*item].abs.display())
                })?;
                h.update(&out[start..]);
                self.pos += want;
                if self.pos == *end {
                    let (_, h, _, item) = self.cur.take().unwrap();
                    self.hashes.push((item, *h.finalize().as_bytes()));
                }
                continue;
            }
            match self.slots.get(self.next) {
                Some(s) if s.offset <= self.pos => {
                    let it = &self.items[s.item];
                    let f = File::open(&it.abs).with_context(|| format!("opening {}", it.abs.display()))?;
                    self.cur = Some((f, blake3::Hasher::new(), s.offset + s.size, s.item));
                    self.next += 1;
                }
                next => {
                    // zero padding up to the next slot (or the end of the request)
                    let until = next.map_or(target, |s| s.offset.min(target));
                    out.resize(out.len() + (until - self.pos) as usize, 0);
                    self.pos = until;
                }
            }
        }
        Ok(())
    }
}

/// Limits what is compressed at one time: threads, and (estimated) memory.
/// Lets jobs run while their memory and threads fit a budget.
pub(crate) struct Gate {
    st: Mutex<GateState>,
    cv: Condvar,
    mem: u64,
    threads: u32,
}

#[derive(Default)]
struct GateState {
    mem: u64,
    threads: u32,
    failed: bool,
}

impl Gate {
    pub(crate) fn new(mem: u64, threads: u32) -> Self {
        Gate { st: Mutex::default(), cv: Condvar::new(), mem, threads }
    }

    /// Wait until a job of this size fits; a job always fits when nothing else runs.
    /// False if the pipeline has failed and no more work should start.
    pub(crate) fn enter(&self, mem: u64, threads: u32) -> bool {
        let mut s = self.st.lock().unwrap();
        loop {
            if s.failed {
                return false;
            }
            if s.threads == 0 || (s.mem + mem <= self.mem && s.threads + threads <= self.threads) {
                s.mem += mem;
                s.threads += threads;
                return true;
            }
            s = self.cv.wait(s).unwrap();
        }
    }

    pub(crate) fn leave(&self, mem: u64, threads: u32) {
        let mut s = self.st.lock().unwrap();
        s.mem -= mem;
        s.threads -= threads;
        self.cv.notify_all();
    }

    pub(crate) fn fail(&self) {
        self.st.lock().unwrap().failed = true;
        self.cv.notify_all();
    }

    pub(crate) fn failed(&self) -> bool {
        self.st.lock().unwrap().failed
    }
}

/// Marks the pipeline failed unless disarmed: covers a worker that panics.
pub(crate) struct Bail<'a>(pub(crate) Option<&'a Gate>);

impl Drop for Bail<'_> {
    fn drop(&mut self) {
        if let Some(g) = self.0 {
            g.fail();
        }
    }
}

struct Counting<'a, W: Write> {
    w: &'a mut W,
    n: u64,
}

impl<W: Write> Write for Counting<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.w.write(buf)?;
        self.n += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

/// Puts finished blocks into the archive in the order they were read, whatever order
/// they finish in.
struct Sink<'a, W: Write> {
    st: Mutex<SinkState>,
    /// Only touched by whoever set `busy`.
    file: Mutex<&'a mut W>,
    gate: &'a Gate,
}

struct SinkState {
    /// Sequence number of the block to be written next.
    next: usize,
    /// Somebody is writing (a streaming block, or a buffer being flushed).
    busy: bool,
    /// Finished blocks waiting for their turn: info, packed bytes, memory to give back.
    ready: BTreeMap<usize, (BlockInfo, Vec<u8>, u64)>,
    written: u64,
    blocks: Vec<BlockInfo>,
}

impl SinkState {
    fn record(&mut self, mut b: BlockInfo) {
        b.offset = self.written;
        self.written += b.clen;
        self.blocks.push(b);
        self.next += 1;
    }
}

impl<W: Write> Sink<'_, W> {
    /// True if block `seq` is next and nobody is writing: the caller then owns the file
    /// and must finish with [`Sink::done_direct`].
    fn claim(&self, seq: usize) -> bool {
        let mut st = self.st.lock().unwrap();
        let mine = !st.busy && st.next == seq;
        st.busy |= mine;
        mine
    }

    fn done_direct(&self, b: BlockInfo) -> Result<()> {
        let mut st = self.st.lock().unwrap();
        st.record(b);
        st.busy = false;
        self.pump(st)
    }

    fn deposit(&self, seq: usize, b: BlockInfo, comp: Vec<u8>, held: u64) -> Result<()> {
        let mut st = self.st.lock().unwrap();
        st.ready.insert(seq, (b, comp, held));
        self.pump(st)
    }

    /// Write every waiting block whose turn has come. If somebody else is writing they
    /// will do this when they finish.
    fn pump<'s>(&'s self, mut st: std::sync::MutexGuard<'s, SinkState>) -> Result<()> {
        while !st.busy {
            let next = st.next;
            let Some((b, comp, held)) = st.ready.remove(&next) else { break };
            st.busy = true;
            drop(st);
            let r = self.file.lock().unwrap().write_all(&comp);
            drop(comp);
            self.gate.leave(held, 0);
            st = self.st.lock().unwrap();
            st.busy = false;
            r?;
            st.record(b);
        }
        Ok(())
    }
}

/// A block of `plan` from `start` of about `want` bytes that ends where a file does:
/// the files that fit, or the one file it starts with if that alone is longer.
fn whole_files(plan: &GroupPlan, start: u64, want: u64) -> u64 {
    let end = |s: &Slot| s.offset + s.size;
    let first = plan.slots.partition_point(|s| end(s) <= start);
    let fits = plan.slots.partition_point(|s| end(s) <= start + want);
    let to = if fits > first { end(&plan.slots[fits - 1]) } else { plan.slots.get(first).map_or(plan.len, end) };
    (to - start).clamp(1, format::MAX_BLOCK_BYTES).min(plan.len - start)
}

/// The settings, memory and threads of the block of `plan` from `start`, `len` bytes.
/// A block of Deflate streams counts what packing them again takes, and in case they
/// stay as they are, what packing the files does: with a big dictionary if one of them
/// is in `dense`, worth one.
fn block_cost(plan: &GroupPlan, start: u64, len: usize, dense: &HashSet<usize>, mode: Mode, jobs: u32) -> (codec::Hint, u64, u32) {
    let Class::Deflate(_) = plan.class else {
        let hint = plan.class.hint();
        let (mem, threads) = codec::cost(mode, hint, len);
        return (hint, mem, threads);
    };
    let end = start + len as u64;
    let first = plan.slots.partition_point(|s| s.offset + s.size <= start);
    let worth = plan.slots[first..].iter().take_while(|s| s.offset < end).any(|s| dense.contains(&s.item));
    let (mem, threads) = codec::deflate_cost(mode, len, jobs);
    if !worth {
        return (plan.class.hint(), mem, threads);
    }
    let (m, t) = codec::cost(mode, codec::Hint::Dense, len);
    (codec::Hint::Dense, mem.max(m), threads.max(t))
}

pub fn pack(out_path: &Path, inputs: &[PathBuf], opts: &PackOptions) -> Result<PackStats> {
    write_output(out_path, |file, _, skip| pack_into(file, inputs, opts, skip))
}

fn pack_into(mut out_file: File, inputs: &[PathBuf], opts: &PackOptions, skip: &[(u64, u64)]) -> Result<PackStats> {
    let items = scan(inputs, skip)?;
    let mut st = PackStats::default();

    // ---- dedup: only files sharing a size need hashing ----
    let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, it) in items.iter().enumerate() {
        if it.meta.is_file() && it.meta.len() > 0 {
            by_size.entry(it.meta.len()).or_default().push(i);
        }
    }
    let candidates: Vec<usize> = by_size.values().filter(|v| v.len() > 1).flatten().copied().collect();
    let cand_hashes: Vec<(usize, [u8; 32])> = candidates
        .par_iter()
        .map(|&i| Ok((i, hash_file(&items[i].abs)?)))
        .collect::<Result<_>>()?;
    let mut first_by_hash: HashMap<[u8; 32], usize> = HashMap::new();
    let mut dup_of: HashMap<usize, usize> = HashMap::new();
    let mut sorted_hashes = cand_hashes;
    sorted_hashes.sort_by_key(|x| x.0);
    for (i, h) in &sorted_hashes {
        match first_by_hash.get(h) {
            Some(&f) => {
                dup_of.insert(*i, f);
            }
            None => {
                first_by_hash.insert(*h, *i);
            }
        }
    }

    // ---- classify unique non-empty files ----
    let uniques: Vec<usize> = (0..items.len())
        .filter(|i| items[*i].meta.is_file() && items[*i].meta.len() > 0 && !dup_of.contains_key(i))
        .collect();
    let mut classes: Vec<(usize, Class)> = uniques
        .par_iter()
        .map(|&i| Ok((i, classify_for(&items[i].abs, (opts.mode != Mode::Fast).then_some(opts.mode == Mode::Ultra)).with_context(|| format!("reading {}", items[i].abs.display()))?)))
        .collect::<Result<_>>()?;
    // Already-compressed files get light settings, except those that turn out to
    // shrink or to share content with each other: a group of their own, with a big
    // dictionary. Not in fast mode: it stores them, and its compressor looks back
    // 2 MiB, too little to use what the test finds. (Zip and gzip files too, which
    // stay with the others of their kind: a block of them whose streams stay as they
    // are, where writing them again would take too long, is then packed as such
    // files are.)
    let mut dense: HashSet<usize> = HashSet::new();
    if opts.mode != Mode::Fast {
        use crate::classify::Holds;
        let stored: Vec<usize> = (0..classes.len()).filter(|&k| matches!(classes[k].1, Class::Compressed | Class::Deflate(Holds::Archive))).collect();
        let files: Vec<(&Path, u64)> = stored.iter().map(|&k| (items[classes[k].0].abs.as_path(), items[classes[k].0].meta.len())).collect();
        for (&k, worth) in stored.iter().zip(crate::classify::worth_compressing(&files)?) {
            if worth != crate::classify::Worth::No {
                if classes[k].1 == Class::Compressed {
                    classes[k].1 = Class::Dense;
                } else {
                    dense.insert(classes[k].0);
                }
            }
        }
    }

    // ---- group by class, sort by extension for locality ----
    // Inside an extension, text by path: a project's files, and versions of a project,
    // stay together (measured 0.3-8% smaller than by file name). Programs and binary
    // data by file name first: the same library built for two processors, or shipped
    // in two places, ends up side by side whatever folders the copies are in.
    let mut by_class: BTreeMap<Class, Vec<usize>> = BTreeMap::new();
    for (i, mut c) in classes {
        // fast mode stores JPEG pictures and MP3 files, like the other compressed files
        if matches!(c, Class::Jpeg | Class::Mp3) && opts.mode == Mode::Fast {
            c = Class::Compressed;
        }
        by_class.entry(c).or_default().push(i);
    }
    let sort_key = |class: Class, i: usize| {
        let ext = items[i].abs.extension().map(|e| e.as_bytes().to_ascii_lowercase()).unwrap_or_default();
        let rel = &items[i].rel;
        let name = if class == Class::Text { Vec::new() } else { rel.rsplit(|&c| c == b'/').next().unwrap_or(&[]).to_vec() };
        (ext, name, rel.clone())
    };
    let mut plans: Vec<GroupPlan> = Vec::new();
    for (class, mut members) in by_class {
        members.sort_by_cached_key(|&i| sort_key(class, i));
        let align = class.align();
        let mut off = 0u64;
        let slots = members
            .into_iter()
            .map(|i| {
                off = off.div_ceil(align) * align;
                let s = Slot { item: i, offset: off, size: items[i].meta.len() };
                off += s.size;
                s
            })
            .collect();
        plans.push(GroupPlan { class, slots, len: off });
    }

    // ---- compress blocks in parallel, as many as threads and memory allow ----
    let block_size = |plan: &GroupPlan| {
        // Deflate streams: what they expand to is what is packed, several times the
        // block; blocks small enough that every core has some (of whole files when
        // they fit, below)
        if let Class::Deflate(_) = plan.class {
            let want = (plan.len as usize / 6).clamp(1 << 20, codec::DEFLATE_BLOCK[(opts.mode != Mode::Default) as usize]);
            return opts.block_size.unwrap_or(want).clamp(1 << 16, format::MAX_BLOCK_BYTES as usize);
        }
        // (what is packed by prediction gains next to nothing from longer blocks,
        // and unpacking holds one block a thread: the default size in every mode)
        let mode = if plan.class.predictor().is_some() && opts.mode != Mode::Fast { Mode::Default } else { opts.mode };
        let want = opts.block_size.unwrap_or(mode.block_size(plan.class.hint()));
        let most = (want.min(format::MAX_BLOCK_BYTES as usize) / 16 * 16).max(1 << 16);
        if !plan.class.hint().is_light() {
            return most;
        }
        // Sound, pixels, compressed files: as many blocks as that size asks for, all of
        // one size, so that each core has as much to do as the next. (Not for the
        // rest: there a block is several dictionaries long, and what its end can
        // refer back to matters more. The Figma app came out 0.5% bigger in thirds
        // than as two full blocks and a remainder.)
        let count = (plan.len as usize).div_ceil(most).max(1);
        (plan.len as usize).div_ceil(count).next_multiple_of(16).min(most)
    };
    let jobs = opts.jobs.max(1) as u32;
    // work done = bytes of the groups packed (files and the padding between them)
    crate::events::start(plans.iter().map(|p| p.len).sum());
    let (kdf, key) = match &opts.password {
        Some(pw) => {
            let kdf = crate::crypt::Kdf::new_random()?;
            let key = kdf.derive(pw)?;
            (Some(kdf), Some(key))
        }
        None => (None, None),
    };
    let header = format::header(kdf.as_ref());
    let mut w = BufWriter::with_capacity(1 << 20, &mut out_file);
    w.write_all(&header)?;
    let gate = Gate::new(opts.mode.memory_budget(), jobs);
    let sink = Sink {
        st: Mutex::new(SinkState { next: 0, busy: false, ready: BTreeMap::new(), written: header.len() as u64, blocks: Vec::new() }),
        file: Mutex::new(&mut w),
        gate: &gate,
    };
    let mut hashes: HashMap<usize, [u8; 32]> = HashMap::new();
    let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let fail = |e: anyhow::Error| {
        failure.lock().unwrap().get_or_insert(e);
        gate.fail();
    };

    std::thread::scope(|scope| {
        let mut seq = 0usize;
        'groups: for (gi, plan) in plans.iter().enumerate() {
            let mut reader = StreamReader { items: &items, slots: &plan.slots, next: 0, pos: 0, cur: None, hashes: Vec::new() };
            let mut start = 0u64;
            while start < plan.len {
                let mut len = (plan.len - start).min(block_size(plan) as u64) as usize;
                if matches!(plan.class, Class::Jpeg | Class::Mp3) {
                    len = whole_files(plan, start, len as u64) as usize;
                }
                // (a file longer than a block is cut, as unpacking holds what a block
                // expands to: the streams across a cut stay as they are)
                if let Class::Deflate(_) = plan.class {
                    len = len.min(whole_files(plan, start, len as u64) as usize);
                }
                let (hint, mem, threads) = block_cost(plan, start, len, &dense, opts.mode, jobs);
                let threads = threads.min(jobs);
                // wait for room before reading, so blocks in memory stay within the budget
                if !gate.enter(mem, threads) {
                    break 'groups; // another block failed
                }
                let mut buf = Vec::new();
                if let Err(e) = reader.read(len, &mut buf) {
                    gate.leave(mem, threads);
                    fail(e);
                    break 'groups;
                }
                let (raw_start, n, block_len) = (start, seq, len as u64);
                let (sink, gate, key, header, fail) = (&sink, &gate, &key, &header, &fail);
                scope.spawn(move || {
                    // on any way out other than success (error or panic) stop the pipeline
                    let mut guard = Bail(Some(gate));
                    let mut held = mem;
                    let r = (|| -> Result<()> {
                        let raw_len = buf.len() as u64;
                        // Sound and pictures of a known layout are packed by prediction,
                        // from the bytes as they are; everything else through the
                        // group's filter.
                        let predicted = match plan.class.predictor() {
                            Some(how) if opts.mode != Mode::Fast => codec::predict(&buf, how, raw_start, opts.mode)?,
                            _ => None,
                        };
                        if predicted.is_none() {
                            filters::encode(plan.class.filter(), &mut buf);
                        }
                        let expanded = match &predicted {
                            Some((format::Codec::Deflate, out)) => codec::expanded_len(out),
                            _ => 0,
                        };
                        let compress = |buf: &mut Vec<u8>, direct: Option<&mut dyn Write>| match predicted {
                            Some((codec, out)) => Ok((codec, Some(out))),
                            None => codec::compress(buf, opts.mode, hint, threads, direct),
                        };
                        let info = |codec, clen| BlockInfo { group: gi as u32, codec, offset: 0, clen, raw_start, raw_len, expanded };
                        // The block at the head of the queue writes straight into the
                        // archive; the others buffer their output until it is their turn.
                        // (Encrypted blocks are sealed as a whole, so they always buffer.)
                        if key.is_none() && sink.claim(n) {
                            let mut file = sink.file.lock().unwrap();
                            let mut cw = Counting { w: &mut **file, n: 0 };
                            let (codec, out) = compress(&mut buf, Some(&mut cw))?;
                            if let Some(out) = out {
                                cw.write_all(&out)?;
                            }
                            let clen = cw.n;
                            drop(file);
                            return sink.done_direct(info(codec, clen));
                        }
                        let (codec, out) = compress(&mut buf, None)?;
                        let mut comp = out.expect("buffered output");
                        drop(buf);
                        if let Some(k) = key {
                            k.seal(crate::crypt::DOMAIN_BLOCK, n as u64, header, &mut comp)?;
                        }
                        // only the output is still held; it is given back when written
                        let keep = (comp.len() as u64).min(mem);
                        gate.leave(mem - keep, 0);
                        held = 0;
                        // raw_len is the plaintext block size; clen includes the GCM tag when encrypted
                        sink.deposit(n, info(codec, comp.len() as u64), comp, keep)
                    })();
                    gate.leave(held, threads);
                    match r {
                        Ok(()) => {
                            guard.0 = None;
                            crate::events::add(block_len);
                        }
                        Err(e) => fail(e),
                    }
                });
                seq += 1;
                start += len as u64;
                if opts.verbose {
                    eprint!("\r  {:?}: {} / {} MB   ", plan.class, start >> 20, plan.len >> 20);
                }
            }
            hashes.extend(reader.hashes);
        }
    });
    if opts.verbose {
        eprintln!();
    }
    if let Some(e) = failure.into_inner().unwrap() {
        return Err(e);
    }
    let SinkState { written, blocks, .. } = sink.st.into_inner().unwrap();

    // ---- index ----
    let mut loc: HashMap<usize, (u32, u64)> = HashMap::new();
    for (gi, plan) in plans.iter().enumerate() {
        for s in &plan.slots {
            loc.insert(s.item, (gi as u32, s.offset));
        }
    }
    let mut entries = Vec::with_capacity(items.len());
    for (i, it) in items.iter().enumerate() {
        let m = &it.meta;
        let ft = m.file_type();
        let kind = if ft.is_dir() {
            st.dirs += 1;
            Kind::Dir
        } else if ft.is_symlink() {
            st.symlinks += 1;
            Kind::Symlink(fs::read_link(&it.abs)?.as_os_str().as_bytes().to_vec())
        } else if ft.is_file() {
            st.files += 1;
            st.input_bytes += m.len();
            if m.len() == 0 {
                Kind::File { group: NO_GROUP, offset: 0, size: 0, hash: format::file_hash(blake3::hash(b"").as_bytes()) }
            } else {
                let src = match dup_of.get(&i) {
                    Some(&f) => {
                        st.dup_files += 1;
                        st.dup_bytes += m.len();
                        f
                    }
                    None => i,
                };
                let (group, offset) = loc[&src];
                Kind::File { group, offset, size: m.len(), hash: format::file_hash(&hashes[&src]) }
            }
        } else {
            if opts.verbose {
                eprintln!("skipping special file {}", it.abs.display());
            }
            continue;
        };
        entries.push(Entry { path: it.rel.clone(), mode: m.mode(), mtime: m.mtime(), mtime_ns: m.mtime_nsec() as u32, kind });
    }
    if entries.is_empty() {
        bail!("nothing to archive");
    }
    let index = Index { groups: plans.iter().map(|p| GroupInfo { filter: p.class.filter(), len: p.len }).collect(), blocks, entries };
    let comp = format::seal_index(&index, key.as_ref(), &header)?;
    w.write_all(&comp)?;
    w.write_all(&format::footer(written, comp.len() as u64))?;
    w.flush()?;
    drop(w);
    st.output_bytes = out_file.stream_position()?;
    out_file.sync_all().ok();
    Ok(st)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_that_dies_leaves_no_temporary_file_and_keeps_the_old_archive() {
        let t = tempfile::tempdir().unwrap();
        let out = t.path().join("a.e8");
        fs::write(&out, b"the archive from last time").unwrap();
        let partial = t.path().join("a.e8.partial");

        let failed = write_output(&out, |mut f, tmp, _| -> Result<()> {
            f.write_all(b"half")?;
            assert!(tmp.exists());
            bail!("disk full")
        });
        assert!(failed.is_err() && !partial.exists());

        // a panic, as when a worker thread dies and the scope passes it on
        let died = std::panic::catch_unwind(|| {
            write_output(&out, |mut f, _, _| -> Result<()> {
                f.write_all(b"half").unwrap();
                panic!("worker died")
            })
        });
        assert!(died.is_err() && !partial.exists());
        assert_eq!(fs::read(&out).unwrap(), b"the archive from last time");

        write_output(&out, |mut f, _, _| Ok(f.write_all(b"new")?)).unwrap();
        assert!(!partial.exists());
        assert_eq!(fs::read(&out).unwrap(), b"new");
    }
}
