use e8::codec::Mode;
use e8::format::{self, BlockInfo, Codec, Entry, GroupInfo, Index, Kind};
use e8::pack::{PackOptions, pack};
use e8::unpack::extract;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

fn rnd(n: usize, seed: u64) -> Vec<u8> {
    let mut s = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s as u8
        })
        .collect()
}

fn opts(mode: Mode) -> PackOptions {
    PackOptions { mode, jobs: 4, block_size: Some(1 << 16), verbose: false, password: None }
}

fn build_tree(root: &Path) {
    fs::create_dir_all(root.join("a/b/c")).unwrap();
    fs::create_dir_all(root.join("empty_dir")).unwrap();
    fs::write(root.join("empty.txt"), b"").unwrap();
    fs::write(root.join("hello.txt"), b"hello world\n".repeat(1000)).unwrap();
    fs::write(root.join("a/random.bin"), rnd(300_000, 1)).unwrap(); // spans several 64K blocks
    fs::write(root.join("a/b/dup1.bin"), rnd(50_000, 2)).unwrap();
    fs::write(root.join("a/b/c/dup2.bin"), rnd(50_000, 2)).unwrap(); // duplicate
    fs::write(root.join("a/b/c/sameSizeDifferent.bin"), rnd(50_000, 3)).unwrap();
    fs::write(root.join("юникод файл 🎉.txt"), "привіт".repeat(100)).unwrap();
    let mut exe = vec![0xCF, 0xFA, 0xED, 0xFE, 0x0C, 0x00, 0x00, 0x01];
    exe.extend(rnd(70_000, 4));
    fs::write(root.join("a/prog"), &exe).unwrap();
    let mut elf = b"\x7FELF".to_vec();
    elf.resize(18, 0);
    elf.extend_from_slice(&[0x3E, 0]);
    elf.extend(rnd(33_333, 5));
    fs::write(root.join("a/prog_x86"), &elf).unwrap();
    let mut wav = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
    wav.resize(32, 0);
    wav.extend_from_slice(&[4, 0]);
    wav.extend(rnd(10_001, 6));
    fs::write(root.join("sound.wav"), &wav).unwrap();
    fs::write(root.join("photo.jpg"), [&b"\xFF\xD8\xFF"[..], &rnd(20_000, 7)].concat()).unwrap();
    symlink("hello.txt", root.join("link_to_hello")).unwrap();
    symlink("/etc/passwd", root.join("abs_link")).unwrap();
    fs::set_permissions(root.join("hello.txt"), fs::Permissions::from_mode(0o640)).unwrap();
    fs::write(root.join("readonly.txt"), b"ro").unwrap();
    fs::set_permissions(root.join("readonly.txt"), fs::Permissions::from_mode(0o444)).unwrap();
}

fn assert_same(a: &Path, b: &Path) {
    let ma = fs::symlink_metadata(a).unwrap();
    let mb = fs::symlink_metadata(b).unwrap_or_else(|_| panic!("missing {}", b.display()));
    assert_eq!(ma.file_type(), mb.file_type(), "{}", a.display());
    if ma.file_type().is_symlink() {
        assert_eq!(fs::read_link(a).unwrap(), fs::read_link(b).unwrap());
    } else if ma.is_dir() {
        let mut ea: Vec<_> = fs::read_dir(a).unwrap().map(|e| e.unwrap().file_name()).collect();
        let mut eb: Vec<_> = fs::read_dir(b).unwrap().map(|e| e.unwrap().file_name()).collect();
        ea.sort();
        eb.sort();
        assert_eq!(ea, eb, "dir {}", a.display());
        for n in ea {
            assert_same(&a.join(&n), &b.join(&n));
        }
    } else {
        assert_eq!(fs::read(a).unwrap(), fs::read(b).unwrap(), "content {}", a.display());
        assert_eq!(ma.permissions().mode() & 0o777, mb.permissions().mode() & 0o777, "mode {}", a.display());
        assert_eq!(ma.modified().unwrap(), mb.modified().unwrap(), "mtime {}", a.display());
    }
}

#[test]
fn roundtrip_all_modes() {
    for mode in [Mode::Fast, Mode::Default, Mode::Max, Mode::Ultra] {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("tree");
        build_tree(&src);
        let arc = t.path().join("t.e8");
        let st = pack(&arc, &[src.clone()], &opts(mode)).unwrap();
        assert_eq!(st.dup_files, 1, "{mode:?}");
        extract(&arc, None, 4, None).unwrap();
        let out = t.path().join("out");
        extract(&arc, Some(&out), 4, None).unwrap();
        assert_same(&src, &out.join("tree"));
        // extracting again over existing files must work
        extract(&arc, Some(&out), 4, None).unwrap();
        assert_same(&src, &out.join("tree"));
    }
}

/// Many small blocks, several compressed (and later decoded) at once: they finish in any
/// order but must land in the archive, and come back out, in the order they were read.
/// Files are bigger than a block, so most of them span several.
#[test]
fn many_blocks_in_parallel() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("tree");
    build_tree(&src);
    for i in 0..24u64 {
        let text: Vec<u8> = (0..4000u64).flat_map(|k| format!("entry {k} of file {i}: {}\n", (k * 7919 + i * 31) % 1013).into_bytes()).collect();
        fs::write(src.join(format!("bulk{i}.txt")), text).unwrap();
        fs::write(src.join(format!("bulk{i}.dat")), [&rnd(90_000, i)[..], &vec![i as u8; 60_000][..]].concat()).unwrap();
    }
    for mode in [Mode::Fast, Mode::Default, Mode::Max, Mode::Ultra] {
        for pw in [None, Some("pw")] {
            let o = PackOptions { jobs: 5, block_size: Some(1 << 16), ..pw.map_or(opts(mode), |p| with_pw(mode, p)) };
            let arc = t.path().join("t.e8");
            pack(&arc, &[src.clone()], &o).unwrap();
            let pw = pw.map(str::as_bytes);
            let st = extract(&arc, None, 3, pw).unwrap();
            assert!(st.files >= 48, "{mode:?}");
            let out = t.path().join("out");
            extract(&arc, Some(&out), 7, pw).unwrap();
            assert_same(&src, &out.join("tree"));
            fs::remove_dir_all(&out).unwrap();
            // one job: everything strictly in sequence
            pack(&arc, &[src.clone()], &PackOptions { jobs: 1, ..o }).unwrap();
            extract(&arc, Some(&out), 1, pw).unwrap();
            assert_same(&src, &out.join("tree"));
            fs::remove_dir_all(&out).unwrap();
        }
    }
}

#[test]
fn single_file_and_dot_input() {
    let t = tempfile::tempdir().unwrap();
    let f = t.path().join("one.txt");
    fs::write(&f, b"abc").unwrap();
    let arc = t.path().join("one.e8");
    pack(&arc, &[f.clone()], &opts(Mode::Default)).unwrap();
    let out = t.path().join("o");
    extract(&arc, Some(&out), 1, None).unwrap();
    assert_eq!(fs::read(out.join("one.txt")).unwrap(), b"abc");

    // archive placed inside the directory being archived must not include itself
    let d = t.path().join("d");
    fs::create_dir(&d).unwrap();
    fs::write(d.join("x"), b"x").unwrap();
    let arc2 = d.join("self.e8");
    pack(&arc2, &[d.clone()], &opts(Mode::Fast)).unwrap();
    let out2 = t.path().join("o2");
    extract(&arc2, Some(&out2), 1, None).unwrap();
    assert!(!out2.join("d/self.e8").exists());
    assert!(out2.join("d/x").exists());
}

#[test]
fn corruption_detected() {
    let t = tempfile::tempdir().unwrap();
    let f = t.path().join("data.txt");
    fs::write(&f, b"some compressible text ".repeat(5000)).unwrap();
    let arc = t.path().join("c.e8");
    pack(&arc, &[f], &PackOptions { block_size: None, ..opts(Mode::Fast) }).unwrap();
    let mut bytes = fs::read(&arc).unwrap();
    bytes[20] ^= 0x55; // inside first block
    fs::write(&arc, &bytes).unwrap();
    assert!(extract(&arc, None, 1, None).is_err());
    // truncated
    fs::write(&arc, &bytes[..bytes.len() - 5]).unwrap();
    assert!(extract(&arc, None, 1, None).is_err());
}

/// Hand-craft an archive whose index contains `path`.
fn evil_archive(dir: &Path, path: &[u8], kind: Kind) -> PathBuf {
    let data = b"pwned";
    let (groups, blocks, kind) = match kind {
        Kind::File { .. } => (
            vec![GroupInfo { filter: format::Filter::None, len: 5 }],
            vec![BlockInfo { group: 0, codec: Codec::Store, offset: 8, clen: 5, raw_start: 0, raw_len: 5, expanded: 0 }],
            Kind::File { group: 0, offset: 0, size: 5, hash: e8::format::file_hash(blake3::hash(data).as_bytes()) },
        ),
        k => (vec![], vec![], k),
    };
    let entries = vec![Entry { path: path.to_vec(), mode: 0o644, mtime: 0, mtime_ns: 0, kind }];
    let idx = Index { groups, blocks, entries };
    let comp = format::seal_index(&idx, None, &format::header(None)).unwrap();
    let p = dir.join(format!("evil{}.e8", rand_suffix(path)));
    let mut f = fs::File::create(&p).unwrap();
    f.write_all(&format::header(None)).unwrap();
    let mut off = 8;
    if !idx.blocks.is_empty() {
        f.write_all(data).unwrap();
        off += 5;
    }
    f.write_all(&comp).unwrap();
    f.write_all(&format::footer(off, comp.len() as u64)).unwrap();
    p
}

fn rand_suffix(p: &[u8]) -> u64 {
    p.iter().fold(1469598103934665603u64, |h, &b| (h ^ b as u64).wrapping_mul(1099511628211))
}

#[test]
fn rejects_path_traversal() {
    let t = tempfile::tempdir().unwrap();
    let dest = t.path().join("dest");
    let file = || Kind::File { group: 0, offset: 0, size: 0, hash: [0; 8] };
    for bad in [&b"../escape"[..], b"/abs/path", b"a/../../x", b"a//b", b"./x", b"a/\0b"] {
        let arc = evil_archive(t.path(), bad, file());
        assert!(extract(&arc, Some(&dest), 1, None).is_err(), "accepted {:?}", String::from_utf8_lossy(bad));
    }
    assert!(!t.path().join("escape").exists());

    // symlink then file through it: a link "l" -> outside, plus file "l/x"
    let outside = t.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::create_dir_all(&dest).unwrap();
    symlink(&outside, dest.join("l")).unwrap(); // pre-existing hostile link
    let arc = evil_archive(t.path(), b"l/x", file());
    assert!(extract(&arc, Some(&dest), 1, None).is_err());
    assert!(!outside.join("x").exists());

    // a valid one still works
    let arc = evil_archive(t.path(), b"ok/file", file());
    extract(&arc, Some(&dest), 1, None).unwrap();
    assert_eq!(fs::read(dest.join("ok/file")).unwrap(), b"pwned");
}

/// Already-compressed files that share content are compressed (not in fast mode); the
/// ones that share nothing are stored. All of them come back.
#[test]
fn stored_files_that_share_content_are_compressed() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let shared = rnd(400_000, 41);
    fs::write(src.join("a.zip"), [&b"PK\x03\x04"[..], &rnd(50_000, 42), &shared].concat()).unwrap();
    fs::write(src.join("b.zip"), [&b"PK\x03\x04"[..], &shared, &rnd(70_000, 43)].concat()).unwrap();
    fs::write(src.join("c.jpg"), [&b"\xFF\xD8\xFF"[..], &rnd(300_000, 44)].concat()).unwrap();
    let raw = 4 + 50_000 + 400_000 + 4 + 400_000 + 70_000 + 3 + 300_000u64;
    for mode in [Mode::Fast, Mode::Default, Mode::Max, Mode::Ultra] {
        let arc = tmp.path().join(format!("{mode:?}.e8"));
        // (blocks big enough to hold both zips)
        let o = PackOptions { block_size: None, ..opts(mode) };
        pack(&arc, &[src.clone()], &o).unwrap();
        let out = tmp.path().join(format!("out_{mode:?}"));
        extract(&arc, Some(&out), 4, None).unwrap();
        for name in ["a.zip", "b.zip", "c.jpg"] {
            assert_same(&src.join(name), &out.join("src").join(name));
        }
        let on_disk = fs::metadata(&arc).unwrap().len();
        if mode == Mode::Fast {
            assert!(on_disk >= raw, "fast: {on_disk} of {raw}");
        } else {
            assert!(on_disk < raw - 380_000, "{mode:?}: {on_disk} of {raw}, the shared part was not found");
        }
    }
}

fn with_pw(mode: Mode, pw: &str) -> PackOptions {
    PackOptions { password: Some(zeroize::Zeroizing::new(pw.as_bytes().to_vec())), ..opts(mode) }
}

#[test]
fn encryption() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("tree");
    build_tree(&src);
    let arc = t.path().join("enc.e8");
    pack(&arc, &[src.clone()], &with_pw(Mode::Max, "correct horse")).unwrap();
    assert!(e8::format::is_encrypted(&arc).unwrap());

    // file names and contents are not visible in the archive bytes
    let bytes = fs::read(&arc).unwrap();
    for needle in [&b"hello.txt"[..], b"random.bin", b"hello world"] {
        assert!(!bytes.windows(needle.len()).any(|w| w == needle), "{:?} visible", String::from_utf8_lossy(needle));
    }

    // right password works
    let out = t.path().join("out");
    extract(&arc, Some(&out), 4, Some(b"correct horse")).unwrap();
    assert_same(&src, &out.join("tree"));
    e8::unpack::list(&arc, Some(b"correct horse")).unwrap();

    // missing or wrong password fails, writes nothing
    assert!(extract(&arc, None, 4, None).is_err());
    let out2 = t.path().join("out2");
    let err = extract(&arc, Some(&out2), 4, Some(b"wrong horse")).unwrap_err().to_string();
    assert!(err.contains("wrong password"), "{err}");
    assert!(!out2.join("tree").exists());

    // tampering anywhere is detected: KDF header, first block, index, footer
    let len = bytes.len();
    for pos in [12, 40, len / 2, len - 40, len - 5] {
        let mut b = bytes.clone();
        b[pos] ^= 0x01;
        let p = t.path().join(format!("tamper{pos}.e8"));
        fs::write(&p, &b).unwrap();
        assert!(extract(&p, None, 4, Some(b"correct horse")).is_err(), "tamper at {pos} undetected");
    }
}

/// Two different inputs that would land on the same path inside the archive are an
/// error, not a silent loss; and a failed run keeps the archive that was there before.
#[test]
fn colliding_inputs_rejected_and_old_archive_kept() {
    let t = tempfile::tempdir().unwrap();
    for d in ["a", "b"] {
        fs::create_dir_all(t.path().join(d).join("src")).unwrap();
        fs::write(t.path().join(d).join("config.json"), d).unwrap();
        fs::write(t.path().join(d).join("src/main.rs"), d).unwrap();
    }
    let arc = t.path().join("out.e8");
    pack(&arc, &[t.path().join("a/config.json")], &opts(Mode::Fast)).unwrap();
    let good = fs::read(&arc).unwrap();

    // same file name
    let e = pack(&arc, &[t.path().join("a/config.json"), t.path().join("b/config.json")], &opts(Mode::Fast)).unwrap_err();
    let msg = format!("{e:#}");
    assert!(msg.contains("a/config.json") && msg.contains("b/config.json") && msg.contains("\"config.json\""), "{msg}");
    // same folder name, same file inside
    let e = pack(&arc, &[t.path().join("a/src"), t.path().join("b/src")], &opts(Mode::Fast)).unwrap_err();
    assert!(format!("{e:#}").contains("\"src\""), "{e:#}");
    // a missing input fails too
    assert!(pack(&arc, &[t.path().join("nope")], &opts(Mode::Fast)).is_err());

    // every failure left the previous archive untouched and no temporary file
    assert_eq!(fs::read(&arc).unwrap(), good);
    let left: Vec<_> = fs::read_dir(t.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left.len(), 3, "{left:?}"); // a, b, out.e8

    // the same file named twice is fine and stored once
    let st = pack(&arc, &[t.path().join("a/config.json"), t.path().join("a/config.json")], &opts(Mode::Fast)).unwrap();
    assert_eq!(st.files, 1);
    // overwriting an archive does not pack the old archive into the new one
    let st = pack(&arc, &[t.path().to_path_buf()], &opts(Mode::Fast)).unwrap();
    assert_eq!(st.files, 4, "old archive or temp file was archived");
    extract(&arc, None, 2, None).unwrap();
}

#[test]
fn a_file_with_the_wrong_content_is_not_left_behind() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    fs::create_dir_all(&src).unwrap();
    // stored as they are, so a changed byte reaches the checksum and no decoder
    let jpg = |n: usize, seed: u64| [&b"\xFF\xD8\xFF"[..], &rnd(n, seed)].concat();
    fs::write(src.join("tiny.jpg"), jpg(3_000, 7)).unwrap(); // inside one block
    fs::write(src.join("wide.jpg"), jpg(200_000, 8)).unwrap(); // over several blocks
    fs::write(src.join("fine.txt"), "all good\n".repeat(500)).unwrap();
    let arc = t.path().join("a.e8");
    pack(&arc, &[src], &opts(Mode::Default)).unwrap();
    let good = fs::read(&arc).unwrap();
    let idx = format::open_archive(fs::File::open(&arc).unwrap(), None).unwrap().index;

    for (name, at) in [("tiny.jpg", 100u64), ("wide.jpg", 100), ("wide.jpg", 199_000)] {
        let e = idx.entries.iter().find(|e| e.path.ends_with(name.as_bytes())).unwrap();
        let Kind::File { group, offset, .. } = e.kind else { unreachable!() };
        let x = offset + at; // the byte of the group's stream to change
        let b = idx.blocks.iter().find(|b| b.group == group && b.raw_start <= x && x < b.raw_start + b.raw_len).unwrap();
        assert_eq!(b.codec, Codec::Store);
        let mut bad = good.clone();
        bad[(b.offset + x - b.raw_start) as usize] ^= 0x40;
        fs::write(&arc, &bad).unwrap();

        let dest = t.path().join(format!("out-{name}-{at}"));
        let err = extract(&arc, Some(&dest), 2, None).unwrap_err();
        assert!(format!("{err:#}").contains("checksum mismatch"), "{err:#}");
        assert!(!dest.join("src").join(name).exists(), "{name} at {at}: the damaged file was left behind");
    }
}
