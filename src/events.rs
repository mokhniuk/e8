//! What an app driving `e8` needs from a run: how far it has got, the contents of an
//! archive as data, and, when the run fails, what kind of failure it was.
//!
//! The program turns these into JSON lines on stdout with `--json` (see
//! `docs/app-protocol.md`); the library only keeps the counts and marks its errors.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static JSON: AtomicBool = AtomicBool::new(false);
static DONE: AtomicU64 = AtomicU64::new(0);
static TOTAL: AtomicU64 = AtomicU64::new(0);

/// Write listings (and the program its messages) as JSON lines.
pub fn set_json(on: bool) {
    JSON.store(on, Ordering::Relaxed);
}

pub fn json() -> bool {
    JSON.load(Ordering::Relaxed)
}

/// Start counting a new piece of work of `total` bytes (0: not known in advance).
pub fn start(total: u64) {
    DONE.store(0, Ordering::Relaxed);
    TOTAL.store(total, Ordering::Relaxed);
}

/// `n` more bytes of the work are done.
pub fn add(n: u64) {
    DONE.fetch_add(n, Ordering::Relaxed);
}

/// (done, total) so far. Done never passes a known total.
pub fn progress() -> (u64, u64) {
    let (d, t) = (DONE.load(Ordering::Relaxed), TOTAL.load(Ordering::Relaxed));
    (if t > 0 { d.min(t) } else { d }, t)
}

// ---------------------------------------------------------------------------------------
// errors an app tells apart

/// The archive is encrypted and no password was given.
#[derive(Debug)]
pub struct NeedPassword;
impl std::fmt::Display for NeedPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("archive is encrypted: a password is required")
    }
}
impl std::error::Error for NeedPassword {}

/// The password does not open the archive (for formats that cannot tell, it may also
/// be damaged).
#[derive(Debug)]
pub struct WrongPassword;
impl std::fmt::Display for WrongPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("wrong password, or the archive is corrupted")
    }
}
impl std::error::Error for WrongPassword {}

/// The file is not an archive this program reads.
#[derive(Debug)]
pub struct NotArchive(pub String);
impl std::fmt::Display for NotArchive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NotArchive {}

/// A path given to extract is not in the archive.
#[derive(Debug)]
pub struct NotInArchive(pub Vec<u8>);
impl std::fmt::Display for NotInArchive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not in the archive: {}", crate::format::shown(&self.0))
    }
}
impl std::error::Error for NotInArchive {}

/// What kind of run failed: an error from reading an archive that is none of the
/// specific kinds means the archive is damaged.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Read,
    Write,
}

/// A stable code for an error, for an app to choose what to show:
/// `password_needed`, `wrong_password`, `not_archive`, `not_in_archive`, `not_found`, `no_space`,
/// `no_permission`, `damaged` (reading only) or `failed`.
pub fn code(e: &anyhow::Error, op: Op) -> &'static str {
    for c in e.chain() {
        if c.is::<NeedPassword>() {
            return "password_needed";
        }
        if c.is::<WrongPassword>() {
            return "wrong_password";
        }
        if c.is::<NotArchive>() {
            return "not_archive";
        }
        if c.is::<NotInArchive>() {
            return "not_in_archive";
        }
    }
    for c in e.chain() {
        if let Some(io) = c.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind as K;
            match io.kind() {
                K::StorageFull | K::QuotaExceeded | K::FileTooLarge => return "no_space",
                K::PermissionDenied | K::ReadOnlyFilesystem => return "no_permission",
                K::NotFound => return "not_found",
                _ => {}
            }
        }
    }
    if op == Op::Read { "damaged" } else { "failed" }
}

// ---------------------------------------------------------------------------------------
// JSON

/// `s` as a JSON string. Bytes that are not UTF-8 become U+FFFD.
pub fn quote(s: &[u8]) -> String {
    let s = String::from_utf8_lossy(s);
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// Write one line to stdout at once (lines from several threads never mix).
pub fn emit(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(line.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// One entry of a listing: `t` is `-` file, `d` directory, `l` symlink, `h` hard link.
pub fn list_entry(out: &mut dyn Write, t: char, mode: u32, size: u64, mtime: Option<i64>, name: &[u8], link: Option<&[u8]>) -> std::io::Result<()> {
    if !json() {
        let link = link.map(|l| format!(" -> {}", crate::format::shown(l))).unwrap_or_default();
        return writeln!(out, "{t}{:04o} {:>12} {}{}", mode & 0o7777, size, crate::format::shown(name), link);
    }
    let kind = match t {
        'd' => "dir",
        'l' => "symlink",
        'h' => "hardlink",
        _ => "file",
    };
    let mut s = format!("{{\"event\":\"entry\",\"path\":{},\"kind\":\"{kind}\",\"size\":{size},\"mode\":{}", quote(name), mode & 0o7777);
    if let Some(m) = mtime {
        s.push_str(&format!(",\"mtime\":{m}"));
    }
    if let Some(l) = link {
        s.push_str(&format!(",\"link\":{}", quote(l)));
    }
    if std::str::from_utf8(name).is_err() {
        s.push_str(",\"exact\":false");
    }
    s.push('}');
    writeln!(out, "{s}")
}

/// The line after a listing.
pub fn list_end(out: &mut dyn Write, entries: u64, raw: u64, packed: u64) -> std::io::Result<()> {
    if json() {
        return writeln!(out, "{{\"event\":\"listed\",\"entries\":{entries},\"bytes\":{raw},\"packed\":{packed}}}");
    }
    writeln!(out, "{entries} entries, {raw} bytes -> {packed} bytes ({:.2}%)", 100.0 * packed as f64 / raw.max(1) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_what_json_needs_quoted() {
        assert_eq!(quote(b"a\"b\\c\nd\x01"), "\"a\\\"b\\\\c\\nd\\u0001\"");
        assert_eq!(quote(b"caf\xc3\xa9"), "\"caf\u{e9}\"");
        assert_eq!(quote(b"\xff"), "\"\u{fffd}\"");
    }

    #[test]
    fn errors_get_codes() {
        let e = anyhow::Error::new(WrongPassword).context("x.e8");
        assert_eq!(code(&e, Op::Read), "wrong_password");
        let e = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::StorageFull)).context("writing a");
        assert_eq!(code(&e, Op::Read), "no_space");
        let e = anyhow::anyhow!("checksum mismatch: a");
        assert_eq!(code(&e, Op::Read), "damaged");
        assert_eq!(code(&e, Op::Write), "failed");
    }
}
