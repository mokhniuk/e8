//! Other archive formats.
//!
//! Read (extract / list / test): zip, tar, tar.gz / .xz / .zst / .bz2, single .gz / .xz /
//! .zst / .bz2 files, 7z. Write: zip, tar (+ compression), 7z. RAR is not supported: the
//! only decoder (UnRAR) is not open source.
//!
//! Every format goes through the same [`Sink`], which applies e8's extraction rules:
//! no absolute paths or `..`, never writes through a symlink, symlinks created last,
//! setuid/setgid stripped, hard links copied (never linked) from files already extracted.

use crate::classify::{self, Class};
use crate::codec::Mode;
use crate::pack::{Item, scan};
use crate::unpack::{Choice, ExtractStats, clear_existing, safe_path};
use anyhow::{Context, Result, anyhow, bail, ensure};
use rayon::prelude::*;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comp {
    None,
    Gzip,
    Xz,
    Zstd,
    Bzip2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    E8,
    Zip,
    Tar(Comp),
    SevenZ,
    /// One compressed file, not a tar (e.g. `notes.txt.gz`).
    Single(Comp),
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Format::E8 => "e8",
            Format::Zip => "zip",
            Format::Tar(Comp::None) => "tar",
            Format::Tar(Comp::Gzip) => "tar.gz",
            Format::Tar(Comp::Xz) => "tar.xz",
            Format::Tar(Comp::Zstd) => "tar.zst",
            Format::Tar(Comp::Bzip2) => "tar.bz2",
            Format::SevenZ => "7z",
            Format::Single(_) => "compressed file",
        }
    }
}

/// Returned when an archive is encrypted and no password was given; the CLI asks and retries.
pub use crate::events::NeedPassword;

fn wrong_password() -> anyhow::Error {
    anyhow::Error::new(crate::events::WrongPassword)
}

// ---------------------------------------------------------------------------------------
// detection

fn comp_magic(h: &[u8]) -> Option<Comp> {
    if h.starts_with(&[0x1f, 0x8b]) {
        Some(Comp::Gzip)
    } else if h.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0]) {
        Some(Comp::Xz)
    } else if h.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Some(Comp::Zstd)
    } else if h.starts_with(b"BZh") && h.len() > 3 && (b'1'..=b'9').contains(&h[3]) {
        Some(Comp::Bzip2)
    } else {
        None
    }
}

fn is_tar_header(h: &[u8]) -> bool {
    if h.len() < 512 {
        return false;
    }
    if &h[257..262] == b"ustar" {
        return true;
    }
    // old (v7) tar: verify the header checksum
    let stored = std::str::from_utf8(&h[148..156]).ok().map(|s| s.trim_matches(|c: char| c == '\0' || c == ' '));
    let Some(Ok(stored)) = stored.map(|s| u32::from_str_radix(s, 8)) else { return false };
    let sum: u32 = h[..512].iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { b as u32 }).sum();
    sum == stored && h[0] != 0
}

/// Identify an archive by its content (not its name).
pub fn detect(path: &Path) -> Result<Format> {
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut h = vec![0u8; 512];
    let n = read_up_to(&mut f, &mut h)?;
    h.truncate(n);
    if h.starts_with(crate::format::MAGIC) {
        return Ok(Format::E8);
    }
    if h.starts_with(b"PK\x03\x04") || h.starts_with(b"PK\x05\x06") || h.starts_with(b"PK\x07\x08") {
        return Ok(Format::Zip);
    }
    if h.starts_with(&[b'7', b'z', 0xbc, 0xaf, 0x27, 0x1c]) {
        return Ok(Format::SevenZ);
    }
    if h.starts_with(b"Rar!\x1a\x07") {
        return Err(crate::events::NotArchive("RAR archives are not supported (the only RAR decoder is not open source); extract it with another tool".into()).into());
    }
    if let Some(c) = comp_magic(&h) {
        f.rewind()?;
        let mut d = decoder(c, BufReader::new(f))?;
        let mut inner = vec![0u8; 512];
        let n = read_up_to(&mut d, &mut inner).unwrap_or(0);
        return Ok(if is_tar_header(&inner[..n]) { Format::Tar(c) } else { Format::Single(c) });
    }
    if is_tar_header(&h) {
        return Ok(Format::Tar(Comp::None));
    }
    bail!("{}: unknown archive format", path.display())
}

/// Format to create, from the output file name. Anything unknown is an E8 archive.
pub fn output_format(path: &Path) -> Result<Format> {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let ends = |s: &[&str]| s.iter().any(|e| name.ends_with(e));
    Ok(if ends(&[".zip"]) {
        Format::Zip
    } else if ends(&[".tar"]) {
        Format::Tar(Comp::None)
    } else if ends(&[".tar.gz", ".tgz"]) {
        Format::Tar(Comp::Gzip)
    } else if ends(&[".tar.xz", ".txz"]) {
        Format::Tar(Comp::Xz)
    } else if ends(&[".tar.zst", ".tzst", ".tar.zstd"]) {
        Format::Tar(Comp::Zstd)
    } else if ends(&[".tar.bz2", ".tbz2", ".tbz"]) {
        Format::Tar(Comp::Bzip2)
    } else if ends(&[".7z"]) {
        Format::SevenZ
    } else if ends(&[".rar"]) {
        bail!("E8 cannot make RAR archives; use .7z, .zip or .e8")
    } else {
        Format::E8
    })
}

fn read_up_to(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

fn decoder<'a>(c: Comp, r: impl Read + 'a) -> Result<Box<dyn Read + 'a>> {
    Ok(match c {
        Comp::None => Box::new(r),
        Comp::Gzip => Box::new(flate2::read::MultiGzDecoder::new(r)),
        Comp::Xz => Box::new(xz2::read::XzDecoder::new_multi_decoder(r)),
        Comp::Zstd => {
            let mut d = zstd::stream::read::Decoder::new(r)?;
            d.window_log_max(31)?; // accept --long archives
            Box::new(d)
        }
        Comp::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(r)),
    })
}

// ---------------------------------------------------------------------------------------
// the safe extraction sink

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Extract,
    Test,
    List,
}

struct Sink<'a> {
    action: Action,
    dest: Option<&'a Path>,
    choice: &'a Choice,
    /// entries not extracted must still be read through (the reader cannot skip them)
    drain: bool,
    /// where each extracted file went (for hard links to it)
    placed: std::collections::HashMap<Vec<u8>, PathBuf>,
    stats: ExtractStats,
    entries: u64,
    dirs: Vec<(PathBuf, u32, i64)>,
    links: Vec<(Vec<u8>, Vec<u8>, i64)>,
    /// held only while listing: progress lines from another thread must get through
    out: Option<io::StdoutLock<'static>>,
    /// which of `choice.only` matched an entry
    matched: std::cell::RefCell<Vec<bool>>,
}

/// Make a foreign entry name safe-looking: drop empty and `.` components (`./a`, `a//b`,
/// trailing `/`), refuse `..`, absolute paths and NUL. `None` = nothing left (e.g. `./`).
fn normalize(name: &[u8]) -> Result<Option<Vec<u8>>> {
    let shown = || crate::format::shown(name);
    ensure!(!name.contains(&0), "NUL byte in archive path");
    ensure!(!name.starts_with(b"/"), "absolute path in archive: {}", shown());
    let mut out = Vec::with_capacity(name.len());
    for c in name.split(|&b| b == b'/') {
        if c.is_empty() || c == b"." {
            continue;
        }
        ensure!(c != b"..", "unsafe path in archive: {}", shown());
        if !out.is_empty() {
            out.push(b'/');
        }
        out.extend_from_slice(c);
    }
    ensure!(out.len() <= crate::format::MAX_PATH_BYTES, "path too long in archive");
    Ok(if out.is_empty() { None } else { Some(out) })
}

fn file_mode(mode: u32, dir: bool) -> u32 {
    let m = mode & 0o1777; // drop setuid/setgid
    if m & 0o777 == 0 {
        if dir { 0o755 } else { 0o644 }
    } else {
        m
    }
}

impl<'a> Sink<'a> {
    fn new(action: Action, dest: Option<&'a Path>, choice: &'a Choice, drain: bool) -> Self {
        Sink {
            action,
            dest,
            choice,
            drain,
            placed: Default::default(),
            stats: ExtractStats::default(),
            entries: 0,
            dirs: Vec::new(),
            links: Vec::new(),
            out: (action == Action::List).then(|| io::stdout().lock()),
            matched: std::cell::RefCell::new(vec![false; choice.only.len()]),
        }
    }

    fn print(&mut self, t: char, mode: u32, size: u64, mtime: i64, name: &[u8], link: Option<&[u8]>) -> Result<()> {
        crate::events::list_entry(self.out.as_mut().context("listing")?, t, mode, size, Some(mtime), name, link)?;
        Ok(())
    }

    /// True if entry `rel` is listed, verified or extracted (extracting: if chosen).
    fn wants(&self, rel: &[u8]) -> bool {
        if self.action != Action::Extract {
            return true;
        }
        let mut m = self.matched.borrow_mut();
        let mut any = self.choice.only.is_empty();
        for (k, o) in self.choice.only.iter().enumerate() {
            if crate::unpack::Choice::covers(o, rel) {
                m[k] = true;
                any = true;
            }
        }
        any
    }

    /// Destination path for an extracted entry, with parent directories created.
    fn target(&self, rel: &[u8]) -> Result<PathBuf> {
        let dest = self.dest.context("no destination")?;
        let p = safe_path(dest, rel)?;
        if let Some(parent) = p.parent() {
            if parent != dest {
                fs::create_dir_all(parent)?;
                // create_dir_all may have walked into a just-created symlink; recheck
                safe_path(dest, rel)?;
            }
        }
        Ok(p)
    }

    fn dir(&mut self, name: &[u8], mode: u32, mtime: i64) -> Result<()> {
        let Some(rel) = normalize(name)? else { return Ok(()) };
        self.entries += 1;
        match self.action {
            Action::List => self.print('d', file_mode(mode, true), 0, mtime, &rel, None)?,
            Action::Test => {}
            Action::Extract if !self.wants(&rel) => {}
            Action::Extract => {
                let p = self.target(&rel)?;
                if fs::symlink_metadata(&p).is_ok_and(|m| !m.is_dir()) {
                    clear_existing(&p)?;
                }
                fs::create_dir_all(&p)?;
                self.dirs.push((p, file_mode(mode, true), mtime));
            }
        }
        Ok(())
    }

    /// Prepare a regular file's path (Extract) — for readers that write files themselves.
    /// None: the file is not extracted (not chosen, or one already there is kept).
    fn begin_file(&mut self, rel: &[u8]) -> Result<Option<PathBuf>> {
        if !self.wants(rel) {
            return Ok(None);
        }
        let Some(to) = self.choice.place(self.dest.context("no destination")?, rel, &|_| false) else {
            self.stats.skipped += 1;
            return Ok(None);
        };
        let p = self.target(&to)?;
        clear_existing(&p)?;
        self.placed.insert(rel.to_vec(), p.clone());
        Ok(Some(p))
    }

    fn end_file(&mut self, p: &Path, mode: u32, mtime: i64, size: u64) -> Result<()> {
        fs::set_permissions(p, fs::Permissions::from_mode(file_mode(mode, false)))?;
        filetime::set_file_mtime(p, filetime::FileTime::from_unix_time(mtime, 0))?;
        self.stats.files += 1;
        self.stats.bytes += size;
        Ok(())
    }

    fn file(&mut self, name: &[u8], mode: u32, mtime: i64, size: u64, r: &mut dyn Read) -> Result<()> {
        let Some(rel) = normalize(name)? else { return Ok(()) };
        self.entries += 1;
        match self.action {
            Action::List => {
                self.stats.bytes += size;
                self.print('-', file_mode(mode, false), size, mtime, &rel, None)?
            }
            Action::Test => {
                let n = io::copy(r, &mut Counted(io::sink())).with_context(|| format!("reading {}", crate::format::shown(&rel)))?;
                self.stats.files += 1;
                self.stats.bytes += n;
            }
            Action::Extract => {
                let Some(p) = self.begin_file(&rel)? else {
                    if self.drain {
                        io::copy(r, &mut io::sink()).with_context(|| format!("reading {}", crate::format::shown(&rel)))?;
                    }
                    return Ok(());
                };
                // create_new: never follow a symlink planted at the target. Until it
                // is complete the file is removed on an error or Ctrl-C (dropping
                // `unfinished`): no half-written files.
                let (f, unfinished) = crate::cleanup::create(&p, || OpenOptions::new().write(true).create_new(true).open(&p))?;
                let mut f = BufWriter::with_capacity(1 << 20, Counted(f));
                let n = io::copy(r, &mut f)
                    .and_then(|n| f.into_inner().map_err(|e| e.into_error()).map(|_| n))
                    .with_context(|| format!("extracting {}", crate::format::shown(&rel)))?;
                self.end_file(&p, mode, mtime, n)?;
                unfinished.keep();
            }
        }
        Ok(())
    }

    fn symlink(&mut self, name: &[u8], target: &[u8], mtime: i64) -> Result<()> {
        let Some(rel) = normalize(name)? else { return Ok(()) };
        ensure!(!target.is_empty() && !target.contains(&0), "bad symlink target in archive");
        self.entries += 1;
        match self.action {
            Action::List => self.print('l', 0o777, 0, mtime, &rel, Some(target))?,
            Action::Test => {}
            Action::Extract if !self.wants(&rel) => {}
            Action::Extract => self.links.push((rel, target.to_vec(), mtime)),
        }
        Ok(())
    }

    /// tar hard link: copy an already-extracted regular file (never create a real link,
    /// which could point outside the destination).
    fn hardlink(&mut self, name: &[u8], target: &[u8], mode: u32, mtime: i64) -> Result<()> {
        let Some(rel) = normalize(name)? else { return Ok(()) };
        let Some(trel) = normalize(target)? else { bail!("bad hard link target in archive") };
        self.entries += 1;
        match self.action {
            Action::List => self.print('h', file_mode(mode, false), 0, mtime, &rel, Some(&trel))?,
            Action::Test => {}
            Action::Extract if !self.wants(&rel) => {}
            Action::Extract => {
                // (the copy is of the file this run wrote, wherever that went)
                let Some(src) = self.placed.get(&trel).cloned() else {
                    // the target was not chosen, or was kept as it was there: so is the link
                    let chose = !self.choice.only.is_empty() || self.choice.existing != crate::unpack::Existing::Replace;
                    ensure!(chose, "hard link target missing: {}", crate::format::shown(&trel));
                    self.stats.skipped += 1;
                    return Ok(());
                };
                let m = fs::symlink_metadata(&src).with_context(|| format!("hard link target missing: {}", src.display()))?;
                ensure!(m.is_file(), "hard link target is not a regular file: {}", src.display());
                let Some(p) = self.begin_file(&rel)? else { return Ok(()) };
                // (Ctrl-C waits for the copy, which is a clone where the file system can)
                let (n, unfinished) = crate::cleanup::create(&p, || fs::copy(&src, &p))?;
                self.end_file(&p, mode, mtime, n)?;
                unfinished.keep();
            }
        }
        Ok(())
    }

    fn finish(mut self, archive_len: u64) -> Result<ExtractStats> {
        if let Some(k) = self.matched.borrow().iter().position(|m| !m) {
            return Err(crate::events::NotInArchive(self.choice.only[k].clone()).into());
        }
        if self.action == Action::Extract {
            let dest = self.dest.unwrap();
            for (rel, target, mtime) in std::mem::take(&mut self.links) {
                let Some(rel) = self.choice.place(dest, &rel, &|_| false).map(|r| r.into_owned()) else {
                    self.stats.skipped += 1;
                    continue;
                };
                let p = self.target(&rel)?;
                if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
                    bail!("cannot replace directory {} with a symlink", p.display());
                }
                clear_existing(&p)?;
                std::os::unix::fs::symlink(OsStr::from_bytes(&target), &p)?;
                let t = filetime::FileTime::from_unix_time(mtime, 0);
                let _ = filetime::set_symlink_file_times(&p, t, t);
                let _ = dest;
            }
            // deepest first, so setting a parent's mtime/permissions comes last
            self.dirs.sort_by_key(|(p, _, _)| std::cmp::Reverse(p.components().count()));
            for (p, mode, mtime) in &self.dirs {
                fs::set_permissions(p, fs::Permissions::from_mode(*mode))?;
                filetime::set_file_mtime(p, filetime::FileTime::from_unix_time(*mtime, 0))?;
            }
        }
        if self.action == Action::List {
            crate::events::list_end(self.out.as_mut().context("listing")?, self.entries, self.stats.bytes, archive_len)?;
        }
        Ok(self.stats)
    }
}

/// Writes through, counting the bytes as work done (see [`crate::events`]).
struct Counted<W>(W);

impl<W: Write> Write for Counted<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.0.write(buf)?;
        crate::events::add(n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Extract, test or list a non-E8 archive.
pub fn read(archive: &Path, format: Format, action: Action, dest: Option<&Path>, password: Option<&[u8]>, jobs: usize) -> Result<ExtractStats> {
    read_with(archive, format, action, dest, password, jobs, &Choice::default())
}

/// [`read`], extracting only what `choice` picks.
pub fn read_with(archive: &Path, format: Format, action: Action, dest: Option<&Path>, password: Option<&[u8]>, jobs: usize, choice: &Choice) -> Result<ExtractStats> {
    let len = fs::metadata(archive)?.len();
    if let (Action::Extract, Some(d)) = (action, dest) {
        fs::create_dir_all(d)?;
    }
    // (absolute: what Ctrl-C removes then does not depend on the working directory)
    let dest = dest.map(std::path::absolute).transpose()?;
    // (zip opens each entry on its own; tar passes over what is not read)
    let drain = !matches!(format, Format::Zip | Format::Tar(_));
    let mut sink = Sink::new(action, dest.as_deref(), choice, drain);
    crate::events::start(0);
    match format {
        Format::E8 => bail!("not a foreign format"),
        Format::Zip => read_zip(archive, &mut sink, password)?,
        Format::Tar(c) => read_tar(decoder(c, BufReader::with_capacity(1 << 20, File::open(archive)?))?, &mut sink)?,
        Format::Single(c) => {
            let mtime = fs::metadata(archive)?.mtime();
            let stem = archive.file_stem().unwrap_or(OsStr::new("data")).as_bytes().to_vec();
            let mut d = decoder(c, BufReader::with_capacity(1 << 20, File::open(archive)?))?;
            sink.file(&stem, 0o644, mtime, 0, &mut d)?;
        }
        Format::SevenZ => read_7z(archive, &mut sink, password, jobs)?,
    }
    sink.finish(len)
}

// ---------------------------------------------------------------------------------------
// readers

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

fn civil_to_unix(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + s
}

const NT_UNIX_DIFF: i64 = 11_644_473_600;

fn nt_to_unix(t: u64) -> i64 {
    (t / 10_000_000) as i64 - NT_UNIX_DIFF
}

#[cfg(test)]
fn unix_to_nt(t: i64) -> u64 {
    ((t + NT_UNIX_DIFF).max(0) as u64) * 10_000_000
}

const MAX_LINK: u64 = 4096;

fn zip_err(e: zip::result::ZipError) -> anyhow::Error {
    use zip::result::ZipError;
    match e {
        ZipError::UnsupportedArchive(m) if m == ZipError::PASSWORD_REQUIRED => NeedPassword.into(),
        ZipError::InvalidPassword => wrong_password(),
        e => anyhow!(e),
    }
}

fn read_zip(path: &Path, sink: &mut Sink, password: Option<&[u8]>) -> Result<()> {
    let mut z = zip::ZipArchive::new(BufReader::new(File::open(path)?)).map_err(zip_err).context("reading zip")?;
    if sink.action != Action::List {
        let mut total = 0;
        for i in 0..z.len() {
            let f = z.by_index_raw(i).map_err(zip_err)?;
            if f.is_file() && !f.is_symlink() && normalize(f.name_raw())?.is_some_and(|rel| sink.wants(&rel)) {
                total += f.size();
            }
        }
        crate::events::start(total);
    }
    for i in 0..z.len() {
        // listing: decode if possible (symlink targets), raw metadata if encrypted
        let encrypted = sink.action == Action::List && password.is_none() && z.by_index_raw(i).map_err(zip_err)?.encrypted();
        let mut f = match (sink.action, password) {
            (Action::List, _) if encrypted => z.by_index_raw(i),
            (Action::List, Some(pw)) => z.by_index_decrypt(i, pw),
            (Action::List, None) => z.by_index(i),
            (_, Some(pw)) => z.by_index_decrypt(i, pw),
            (_, None) => z.by_index(i),
        }
        .map_err(zip_err)?;
        let name = f.name_raw().to_vec();
        let mtime = f.last_modified().map_or(0, |d| {
            civil_to_unix(d.year() as i64, d.month() as i64, d.day() as i64, d.hour() as i64, d.minute() as i64, d.second() as i64)
        });
        let mode = f.unix_mode().unwrap_or(0);
        if f.is_dir() {
            sink.dir(&name, mode, mtime)?;
        } else if f.is_symlink() {
            let mut target = Vec::new();
            if encrypted {
                target = b"?".to_vec();
            } else {
                (&mut f).take(MAX_LINK).read_to_end(&mut target)?;
            }
            sink.symlink(&name, &target, mtime)?;
        } else {
            let size = f.size();
            sink.file(&name, mode, mtime, size, &mut f).map_err(|e| {
                // AES-zip authenticates at the end of each file
                if password.is_some() { e.context("wrong password, or the archive is corrupted") } else { e }
            })?;
        }
    }
    Ok(())
}

fn read_tar(r: impl Read, sink: &mut Sink) -> Result<()> {
    use tar::EntryType;
    let mut a = tar::Archive::new(r);
    for e in a.entries().context("reading tar")? {
        let mut e = e.context("reading tar")?;
        let name = e.path_bytes().into_owned();
        let h = e.header();
        let mode = h.mode().unwrap_or(0);
        let mtime = h.mtime().unwrap_or(0) as i64;
        match h.entry_type() {
            EntryType::Directory => sink.dir(&name, mode, mtime)?,
            EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
                let size = e.size();
                sink.file(&name, mode, mtime, size, &mut e)?
            }
            EntryType::Symlink => {
                let t = e.link_name_bytes().context("symlink without target")?.into_owned();
                sink.symlink(&name, &t, mtime)?
            }
            EntryType::Link => {
                let t = e.link_name_bytes().context("hard link without target")?.into_owned();
                sink.hardlink(&name, &t, mode, mtime)?
            }
            other => eprintln!("skipping {} ({other:?} entries are not supported)", crate::format::shown(&name)),
        }
    }
    Ok(())
}

fn sz_err(e: sevenz_rust2::Error) -> anyhow::Error {
    use sevenz_rust2::Error as E;
    match e {
        E::PasswordRequired => NeedPassword.into(),
        E::MaybeBadPassword(_) => wrong_password(),
        e => anyhow!("7z: {e}"),
    }
}

/// 7z stores Unix mode in the high 16 bits of the attributes when bit 0x8000 is set.
const SZ_UNIX_EXT: u32 = 0x8000;

/// An entry's name with `/` separators, and its Unix mode (0 if not stored).
fn sz_name(e: &sevenz_rust2::ArchiveEntry) -> (Vec<u8>, u32) {
    let unix = if e.has_windows_attributes && e.windows_attributes & SZ_UNIX_EXT != 0 { e.windows_attributes >> 16 } else { 0 };
    // Windows tools store `\` as the separator. An entry with Unix attributes was
    // written on Unix, where `/` separates and `\` is an ordinary character.
    let name = if unix != 0 { e.name.clone().into_bytes() } else { e.name.replace('\\', "/").into_bytes() };
    (name, unix)
}

fn read_7z(path: &Path, sink: &mut Sink, password: Option<&[u8]>, jobs: usize) -> Result<()> {
    let pw = match password {
        Some(p) => sevenz_rust2::Password::new(std::str::from_utf8(p).context("7z passwords must be UTF-8")?),
        None => sevenz_rust2::Password::empty(),
    };
    let mut r = sevenz_rust2::ArchiveReader::new(BufReader::new(File::open(path)?), pw).map_err(sz_err)?;
    r.set_thread_count(jobs.clamp(1, 64) as u32);
    let mut failure: Option<anyhow::Error> = None;
    let action = sink.action;
    if action != Action::List {
        let mut total = 0;
        for e in r.archive().files.iter().filter(|e| !e.is_directory && !e.is_anti_item) {
            if normalize(&sz_name(e).0)?.is_some_and(|rel| sink.wants(&rel)) {
                total += e.size;
            }
        }
        crate::events::start(total);
    }
    let mut visit = |e: &sevenz_rust2::ArchiveEntry, data: &mut dyn Read| -> Result<()> {
        if e.is_anti_item {
            return Ok(());
        }
        let mtime = if e.has_last_modified_date { nt_to_unix(e.last_modified_date.into()) } else { 0 };
        let (name, unix) = sz_name(e);
        if e.is_directory {
            sink.dir(&name, unix, mtime)
        } else if unix & 0o170000 == 0o120000 {
            let mut t = Vec::new();
            if action != Action::List {
                data.take(MAX_LINK).read_to_end(&mut t)?;
            } else {
                t = b"?".to_vec();
            }
            sink.symlink(&name, &t, mtime)
        } else {
            sink.file(&name, unix, mtime, e.size, data)
        }
    };
    if action == Action::List {
        let entries = r.archive().files.clone();
        for e in &entries {
            visit(e, &mut io::empty())?;
        }
        return Ok(());
    }
    let res = r.for_each_entries(|e, data| match visit(e, data) {
        Ok(()) => Ok(true),
        Err(err) => {
            failure = Some(err);
            Ok(false)
        }
    });
    if let Some(e) = failure {
        // a decoding error surfaces through our reader; map password problems
        let msg = format!("{e:#}");
        if password.is_some() && (msg.contains("password") || msg.contains("Password")) {
            return Err(wrong_password());
        }
        return Err(e);
    }
    res.map_err(sz_err)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// writers

#[derive(Debug, Default)]
pub struct CreateStats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub input_bytes: u64,
    pub output_bytes: u64,
}

fn count(items: &[Item]) -> CreateStats {
    let mut s = CreateStats::default();
    for it in items {
        let ft = it.meta.file_type();
        if ft.is_dir() {
            s.dirs += 1;
        } else if ft.is_symlink() {
            s.symlinks += 1;
        } else if ft.is_file() {
            s.files += 1;
            s.input_bytes += it.meta.len();
        }
    }
    s
}

/// Create a zip, tar(.gz/.xz/.zst/.bz2) or 7z archive.
pub fn create(out: &Path, inputs: &[PathBuf], format: Format, mode: Mode, jobs: usize, password: Option<&[u8]>) -> Result<CreateStats> {
    crate::pack::write_output(out, |file, tmp, skip| {
        let items = scan(inputs, skip)?;
        let mut stats = count(&items);
        match format {
            Format::Zip => write_zip(file, &items, mode, jobs, password)?,
            Format::Tar(c) => {
                ensure!(password.is_none(), "tar has no encryption; use .e8, .7z or .zip with a password");
                write_tar(file, &items, c, mode, jobs)?
            }
            Format::SevenZ => crate::sevenz::write(file, &items, mode, jobs, password)?,
            _ => bail!("cannot create {} archives", format.name()),
        }
        stats.output_bytes = fs::metadata(tmp)?.len();
        Ok(stats)
    })
}

fn write_tar(file: File, items: &[Item], c: Comp, mode: Mode, jobs: usize) -> Result<()> {
    /// Write the tar stream into `w` and hand `w` back for an explicit finish.
    fn tar_into<W: Write>(w: W, items: &[Item]) -> Result<W> {
        let mut b = tar::Builder::new(w);
        b.follow_symlinks(false);
        b.mode(tar::HeaderMode::Complete);
        for it in items {
            b.append_path_with_name(&it.abs, OsStr::from_bytes(&it.rel))
                .with_context(|| format!("adding {}", it.abs.display()))?;
        }
        Ok(b.into_inner()?)
    }
    let w = BufWriter::with_capacity(1 << 20, file);
    // Every compressor is finished by hand: dropping one would throw away an error from
    // its last write (a full disk), and the archive would look fine but be cut short.
    let w = match c {
        Comp::None => tar_into(w, items)?,
        Comp::Gzip => {
            let lvl = if mode == Mode::Fast { 6 } else { 9 };
            tar_into(flate2::write::GzEncoder::new(w, flate2::Compression::new(lvl)), items)?.finish()?
        }
        Comp::Xz => {
            let preset = match mode {
                Mode::Fast => 3,
                Mode::Default => 6,
                Mode::Max | Mode::Ultra => 9 | XZ_EXTREME,
            };
            let s = xz2::stream::MtStreamBuilder::new().preset(preset).threads(jobs.max(1) as u32).encoder()?;
            tar_into(xz2::write::XzEncoder::new_stream(w, s), items)?.finish()?
        }
        Comp::Zstd => {
            let lvl = match mode {
                Mode::Fast => 3,
                Mode::Default => 19,
                Mode::Max | Mode::Ultra => 22,
            };
            let mut e = zstd::stream::write::Encoder::new(w, lvl)?;
            e.multithread(jobs.max(1) as u32)?;
            e.long_distance_matching(true)?;
            e.window_log(27)?;
            tar_into(e, items)?.finish()?
        }
        Comp::Bzip2 => tar_into(bzip2::write::BzEncoder::new(w, bzip2::Compression::best()), items)?.finish()?,
    };
    w.into_inner().map_err(|e| e.into_error())?.flush()?;
    Ok(())
}

fn zip_time(mtime: i64) -> zip::DateTime {
    let days = mtime.div_euclid(86400);
    let secs = mtime.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    zip::DateTime::from_date_and_time(
        y.clamp(1980, 2107) as u16,
        m as u8,
        d as u8,
        (secs / 3600) as u8,
        (secs / 60 % 60) as u8,
        (secs % 60) as u8,
    )
    .unwrap_or_default()
}

fn utf8_name(rel: &[u8]) -> String {
    match std::str::from_utf8(rel) {
        Ok(s) => s.to_owned(),
        Err(_) => {
            let s = String::from_utf8_lossy(rel).into_owned();
            eprintln!("warning: {s}: name is not UTF-8, stored with replacement characters");
            s
        }
    }
}

/// Files above this go straight into the output; smaller ones are compressed in
/// parallel batches (in memory) and merged.
/// `LZMA_PRESET_EXTREME` of liblzma (`xz -e`), which the `xz2` crate does not name.
const XZ_EXTREME: u32 = 1 << 31;
const ZIP_BATCH_BYTES: u64 = 16 << 20;

fn write_zip(file: File, items: &[Item], mode: Mode, jobs: usize, password: Option<&[u8]>) -> Result<()> {
    use zip::write::SimpleFileOptions;
    let pw = password.map(|p| std::str::from_utf8(p).context("zip passwords must be UTF-8")).transpose()?;
    let opts_for = |it: &Item| -> Result<zip::write::FileOptions<'_, 'static, ()>> {
        let ft = it.meta.file_type();
        let mut o = SimpleFileOptions::default()
            .unix_permissions(it.meta.mode() & 0o7777)
            .last_modified_time(zip_time(it.meta.mtime()));
        if ft.is_file() {
            let stored = it.meta.len() == 0 || matches!(classify::classify(&it.abs)?, Class::Compressed | Class::Jpeg | Class::Mp3);
            o = if stored {
                o.compression_method(zip::CompressionMethod::Stored)
            } else {
                // Deflate tops out at level 9 (zopfli measured: 5% smaller for 40-100x the
                // time, not worth it); for smaller archives use .7z or .e8
                let level = if mode == Mode::Fast { 6 } else { 9 };
                o.compression_method(zip::CompressionMethod::Deflated).compression_level(Some(level))
            };
            o = o.large_file(it.meta.len() >= u32::MAX as u64);
        }
        if let Some(p) = pw {
            o = o.with_aes_encryption(zip::AesMode::Aes256, p);
        }
        Ok(o)
    };
    fn add_to<W: Write + Seek>(z: &mut zip::ZipWriter<W>, it: &Item, o: zip::write::FileOptions<'_, 'static, ()>) -> Result<()> {
        let name = utf8_name(&it.rel);
        let ft = it.meta.file_type();
        let r = (|| -> Result<()> {
            if ft.is_dir() {
                z.add_directory(name, o)?;
            } else if ft.is_symlink() {
                let t = fs::read_link(&it.abs)?;
                z.add_symlink(name, t.to_string_lossy(), o)?;
            } else if ft.is_file() {
                z.start_file(name, o)?;
                io::copy(&mut File::open(&it.abs)?, z)?;
            }
            Ok(())
        })();
        r.with_context(|| format!("adding {}", it.abs.display()))
    }

    let mut out = zip::ZipWriter::new(BufWriter::with_capacity(1 << 20, file));
    // split into runs: big files alone, small ones in batches
    let mut batches: Vec<Vec<&Item>> = Vec::new();
    let mut cur: Vec<&Item> = Vec::new();
    let mut cur_bytes = 0u64;
    for it in items {
        let len = if it.meta.is_file() { it.meta.len() } else { 0 };
        if len > ZIP_BATCH_BYTES {
            if !cur.is_empty() {
                batches.push(std::mem::take(&mut cur));
                cur_bytes = 0;
            }
            batches.push(vec![it]);
            continue;
        }
        cur.push(it);
        cur_bytes += len;
        if cur_bytes >= ZIP_BATCH_BYTES {
            batches.push(std::mem::take(&mut cur));
            cur_bytes = 0;
        }
    }
    if !cur.is_empty() {
        batches.push(cur);
    }
    let big = |b: &Vec<&Item>| b.len() == 1 && b[0].meta.is_file() && b[0].meta.len() > ZIP_BATCH_BYTES;
    let mut i = 0;
    while i < batches.len() {
        if big(&batches[i]) {
            add_to(&mut out, batches[i][0], opts_for(batches[i][0])?)?;
            i += 1;
            continue;
        }
        // a wave of up to `jobs` small batches, compressed in parallel
        let mut j = i;
        while j < batches.len() && j - i < jobs.max(1) && !big(&batches[j]) {
            j += 1;
        }
        let parts: Vec<Result<Vec<u8>>> = batches[i..j]
            .par_iter()
            .map(|b| {
                let mut z = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
                for it in b {
                    add_to(&mut z, it, opts_for(it)?)?;
                }
                Ok(z.finish()?.into_inner())
            })
            .collect();
        for p in parts {
            out.merge_archive(zip::ZipArchive::new(io::Cursor::new(p?))?)?;
        }
        i = j;
    }
    out.finish()?.flush()?;
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_paths() {
        assert_eq!(normalize(b"./a//b/").unwrap(), Some(b"a/b".to_vec()));
        assert_eq!(normalize(b"./").unwrap(), None);
        for bad in [&b"../x"[..], b"/etc/passwd", b"a/../../x", b"a\0b"] {
            assert!(normalize(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn time_conversions() {
        assert_eq!(civil_to_unix(1970, 1, 1, 0, 0, 0), 0);
        assert_eq!(civil_to_unix(2024, 2, 29, 12, 30, 2), 1_709_209_802);
        assert_eq!(civil_from_days(19782), (2024, 2, 29));
        assert_eq!(nt_to_unix(unix_to_nt(1_700_000_000)), 1_700_000_000);
    }
}
