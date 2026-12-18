//! Repair records: damage protected archives in different ways and rebuild them.

use e8::codec::Mode;
use e8::pack::{PackOptions, pack};
use e8::repair;
use e8::unpack::extract;
use std::fs;
use std::path::{Path, PathBuf};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn make_tree(root: &Path) {
    fs::create_dir_all(root.join("sub")).unwrap();
    let mut rng = Rng(99);
    let noise: Vec<u8> = (0..400_000).map(|_| rng.next() as u8).collect();
    fs::write(root.join("noise.bin"), &noise).unwrap();
    let text: String = (0..20_000).map(|i| format!("row {i} value {}\n", i * 7 % 1000)).collect();
    fs::write(root.join("sub/data.csv"), text).unwrap();
}

/// Packed + protected archive; returns (path, original archive bytes before protection).
fn protected(dir: &Path, name: &str, pct: u32, password: Option<&str>) -> (PathBuf, Vec<u8>) {
    let src = dir.join("src");
    if !src.exists() {
        make_tree(&src);
    }
    let arc = dir.join(name);
    let opts = PackOptions {
        mode: Mode::Default,
        jobs: 2,
        block_size: Some(1 << 17),
        verbose: false,
        password: password.map(|p| zeroize::Zeroizing::new(p.as_bytes().to_vec())),
    };
    pack(&arc, &[src], &opts).unwrap();
    let plain = fs::read(&arc).unwrap();
    repair::protect(&arc, pct).unwrap();
    (arc, plain)
}

fn verify(arc: &Path, plain: &[u8], pw: Option<&[u8]>) {
    let now = fs::read(arc).unwrap();
    assert_eq!(&now[..plain.len()], plain, "archive bytes not restored exactly");
    extract(arc, None, 2, pw).unwrap();
    assert!(repair::check(arc).unwrap().is_clean());
}

fn damage(arc: &Path, f: impl FnOnce(&mut Vec<u8>)) {
    let mut b = fs::read(arc).unwrap();
    f(&mut b);
    fs::write(arc, b).unwrap();
}

#[test]
fn protected_archive_reads_normally() {
    let t = tempfile::tempdir().unwrap();
    let (arc, plain) = protected(t.path(), "a.e8", 5, None);
    let m = repair::read_meta(&arc).unwrap().unwrap();
    assert_eq!(m.archive_len, plain.len() as u64);
    assert_eq!(fs::metadata(&arc).unwrap().len(), m.total_len());
    let ratio = m.repair_bytes() as f64 / plain.len() as f64;
    assert!(ratio > 0.04 && ratio < 0.08, "repair overhead {ratio}");
    extract(&arc, Some(&t.path().join("out")), 2, None).unwrap();
    assert!(repair::check(&arc).unwrap().is_clean());
    // protecting again replaces, not stacks
    repair::protect(&arc, 5).unwrap();
    assert_eq!(fs::metadata(&arc).unwrap().len(), m.total_len());
    verify(&arc, &plain, None);
}

#[test]
fn repairs_scattered_damage() {
    let t = tempfile::tempdir().unwrap();
    let (arc, plain) = protected(t.path(), "a.e8", 5, None);
    let m = repair::read_meta(&arc).unwrap().unwrap();
    let mut rng = Rng(7);
    // hit fewer shards than the parity budget, all over the archive part
    damage(&arc, |b| {
        for _ in 0..m.parity / 2 {
            let p = rng.below(plain.len());
            b[p] ^= 0xFF;
        }
    });
    assert!(extract(&arc, None, 2, None).is_err());
    let before = fs::read(&arc).unwrap();
    let r = repair::check(&arc).unwrap();
    assert!(!r.is_clean() && r.repairable());
    assert_eq!(fs::read(&arc).unwrap(), before, "--check must not modify");
    repair::repair(&arc).unwrap();
    verify(&arc, &plain, None);
}

#[test]
fn repairs_contiguous_burst() {
    let t = tempfile::tempdir().unwrap();
    let (arc, plain) = protected(t.path(), "a.e8", 10, None);
    let m = repair::read_meta(&arc).unwrap().unwrap();
    // a burst of (parity - 2) shards' worth of bytes, unaligned: touches parity - 1 shards
    let len = (m.parity as u64 - 2) * m.shard_bytes;
    let start = plain.len() / 3 + 17;
    damage(&arc, |b| b[start..start + len as usize].fill(0));
    repair::repair(&arc).unwrap();
    verify(&arc, &plain, None);
}

#[test]
fn repairs_damaged_repair_section() {
    let t = tempfile::tempdir().unwrap();
    let (arc, plain) = protected(t.path(), "a.e8", 5, None);
    let m = repair::read_meta(&arc).unwrap().unwrap();
    let total = m.total_len() as usize;
    let al = m.archive_len as usize;

    // 1. footer and second meta copy wiped, plus some archive damage
    damage(&arc, |b| {
        b[total - 200..].fill(0xAA);
        b[100] ^= 1;
    });
    repair::repair(&arc).unwrap();
    verify(&arc, &plain, None);

    // 2. first meta copy wiped, plus parity and archive damage
    damage(&arc, |b| {
        b[al..al + 50].fill(0);
        b[al + 300] ^= 1;
        b[al / 2] ^= 1;
    });
    repair::repair(&arc).unwrap();
    verify(&arc, &plain, None);

    // 3. end of file cut off (second meta copy, footer, part of parity gone)
    damage(&arc, |b| b.truncate(total - 3000));
    repair::repair(&arc).unwrap();
    assert_eq!(fs::metadata(&arc).unwrap().len(), m.total_len());
    verify(&arc, &plain, None);
}

#[test]
fn too_much_damage_fails_and_leaves_file() {
    let t = tempfile::tempdir().unwrap();
    let (arc, _) = protected(t.path(), "a.e8", 2, None);
    let m = repair::read_meta(&arc).unwrap().unwrap();
    let len = (m.parity as u64 + 3) * m.shard_bytes;
    damage(&arc, |b| b[64..64 + len as usize].fill(0));
    let before = fs::read(&arc).unwrap();
    let err = repair::repair(&arc).unwrap_err().to_string();
    assert!(err.contains("too damaged"), "{err}");
    assert_eq!(fs::read(&arc).unwrap(), before);
    assert!(!repair::check(&arc).unwrap().repairable());
    // no temp file left behind
    assert_eq!(fs::read_dir(t.path()).unwrap().count(), 2); // src + a.e8
}

#[test]
fn encrypted_archive_repairs() {
    let t = tempfile::tempdir().unwrap();
    let (arc, plain) = protected(t.path(), "e.e8", 5, Some("pw"));
    damage(&arc, |b| {
        b[60] ^= 4; // inside the encrypted index / first block
        let n = b.len();
        b[n / 3] ^= 4;
    });
    assert!(extract(&arc, None, 2, Some(b"pw")).is_err());
    repair::repair(&arc).unwrap();
    verify(&arc, &plain, Some(b"pw"));
}

#[test]
fn unprotected_archive_has_no_repair_data() {
    let t = tempfile::tempdir().unwrap();
    make_tree(&t.path().join("src"));
    let arc = t.path().join("p.e8");
    let opts = PackOptions { mode: Mode::Fast, jobs: 2, block_size: None, verbose: false, password: None };
    pack(&arc, &[t.path().join("src")], &opts).unwrap();
    assert!(repair::read_meta(&arc).unwrap().is_none());
    assert!(repair::check(&arc).is_err());
}

/// Protecting again must not throw away repair data the archive still needs.
#[test]
fn protect_refuses_to_replace_repair_data_of_damaged_archive() {
    let t = tempfile::tempdir().unwrap();
    let (arc, plain) = protected(t.path(), "a.e8", 10, None);
    damage(&arc, |b| b[plain.len() / 2] ^= 0x55);
    let before = fs::read(&arc).unwrap();
    let err = format!("{:#}", repair::protect(&arc, 20).unwrap_err());
    assert!(err.contains("damaged") && err.contains("e8 repair"), "{err}");
    assert_eq!(fs::read(&arc).unwrap(), before, "protect changed a damaged archive");
    // the old repair data still works; afterwards protecting again is allowed
    repair::repair(&arc).unwrap();
    verify(&arc, &plain, None);
    repair::protect(&arc, 20).unwrap();
    verify(&arc, &plain, None);

    // damage in the repair data alone does not block replacing it
    let len = fs::metadata(&arc).unwrap().len() as usize;
    damage(&arc, |b| b[plain.len() + (len - plain.len()) / 2] ^= 0x55);
    repair::protect(&arc, 5).unwrap();
    verify(&arc, &plain, None);
}

/// A temp file left by an interrupted repair must not block the next one.
#[test]
fn stale_temp_file_does_not_block_repair() {
    let t = tempfile::tempdir().unwrap();
    let (arc, plain) = protected(t.path(), "a.e8", 10, None);
    fs::write(t.path().join("a.e8.repairing"), b"left over").unwrap();
    damage(&arc, |b| b[plain.len() / 3] ^= 0xFF);
    repair::repair(&arc).unwrap();
    verify(&arc, &plain, None);
    assert!(!t.path().join("a.e8.repairing").exists());
}

#[test]
fn an_archive_left_half_protected_still_opens() {
    // `protect` grows the file first and writes the table of its repair data last. Killed
    // in between, it leaves the archive followed by bytes nothing describes.
    let t = tempfile::tempdir().unwrap();
    let (arc, plain) = protected(t.path(), "a.e8", 10, None);
    let full = fs::read(&arc).unwrap();
    let mut grown = plain.clone();
    grown.resize(full.len(), 0); // nothing written yet
    let mut no_tables = full.clone(); // parity written, both tables and the footer not
    no_tables[plain.len()..plain.len() + 64].fill(0); // the head of the first table
    let n = no_tables.len();
    no_tables[n - 1024..].fill(0); // the footer and the end of the second
    let mut junk = plain.clone(); // or simply something appended
    junk.extend_from_slice(b"appended by a careless tool");

    for (what, bytes) in [("grown", grown), ("no tables", no_tables), ("junk", junk)] {
        fs::write(&arc, &bytes).unwrap();
        assert!(repair::read_meta(&arc).unwrap().is_none(), "{what}");
        let st = extract(&arc, None, 2, None).unwrap_or_else(|e| panic!("{what}: {e:#}"));
        assert_eq!(st.files, 2, "{what}");
        // protecting again starts from the archive alone
        repair::protect(&arc, 10).unwrap_or_else(|e| panic!("{what}: {e:#}"));
        assert!(repair::check(&arc).unwrap().is_clean(), "{what}");
        assert_eq!(&fs::read(&arc).unwrap()[..plain.len()], &plain[..], "{what}");
    }
}
