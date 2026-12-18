//! Other formats: round trips, interop with system tools, hostile archives, passwords.

use e8::codec::Mode;
use e8::foreign::{self, Action, Format, NeedPassword};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

fn tree(root: &Path) {
    fs::create_dir_all(root.join("dir/empty")).unwrap();
    fs::create_dir_all(root.join("dir/sub")).unwrap();
    let text: String = (0..5000).map(|i| format!("line {i}\n")).collect();
    fs::write(root.join("dir/a.txt"), &text).unwrap();
    fs::write(root.join("dir/sub/ünïcødé 名前.txt"), "hi").unwrap();
    fs::write(root.join("dir/zero"), "").unwrap();
    fs::write(root.join("dir/pic.jpg"), [&b"\xFF\xD8\xFF"[..], &[9u8; 5000]].concat()).unwrap();
    let mut x: u64 = 1;
    let noise: Vec<u8> = (0..200_000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    fs::write(root.join("dir/noise.bin"), noise).unwrap();
    fs::write(root.join("dir/run.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(root.join("dir/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("a.txt", root.join("dir/link")).unwrap();
}

/// Same files, contents, symlink targets and exec bits.
fn same(a: &Path, b: &Path) {
    for e in walkdir::WalkDir::new(a).min_depth(1) {
        let e = e.unwrap();
        let rel = e.path().strip_prefix(a).unwrap();
        let o = b.join(rel);
        let (ma, mb) = (e.path().symlink_metadata().unwrap(), o.symlink_metadata().unwrap_or_else(|_| panic!("missing {}", o.display())));
        assert_eq!(ma.file_type().is_symlink(), mb.file_type().is_symlink(), "{}", rel.display());
        if ma.file_type().is_symlink() {
            assert_eq!(fs::read_link(e.path()).unwrap(), fs::read_link(&o).unwrap());
        } else if ma.is_file() {
            assert_eq!(fs::read(e.path()).unwrap(), fs::read(&o).unwrap(), "{}", rel.display());
            assert_eq!(ma.permissions().mode() & 0o111, mb.permissions().mode() & 0o111, "exec bit {}", rel.display());
        } else {
            assert!(mb.is_dir());
        }
    }
}

fn have(tool: &str) -> bool {
    Command::new("sh").arg("-c").arg(format!("command -v {tool}")).output().is_ok_and(|o| o.status.success())
}

const WRITABLE: &[&str] = &["a.zip", "a.tar", "a.tar.gz", "a.tar.xz", "a.tar.zst", "a.tar.bz2", "a.7z"];

#[test]
fn roundtrip_every_writable_format() {
    let t = tempfile::tempdir().unwrap();
    tree(&t.path().join("src"));
    let input = t.path().join("src/dir");
    for name in WRITABLE {
        for mode in [Mode::Fast, Mode::Max] {
            let arc = t.path().join(name);
            let fmt = foreign::output_format(&arc).unwrap();
            let s = foreign::create(&arc, &[input.clone()], fmt, mode, 4, None).unwrap();
            assert_eq!(s.files, 6, "{name}");
            assert_eq!(foreign::detect(&arc).unwrap(), fmt, "{name} detected wrong");
            let out = t.path().join(format!("out-{name}"));
            let st = foreign::read(&arc, fmt, Action::Extract, Some(&out), None, 4).unwrap();
            assert_eq!(st.files, 6, "{name}");
            same(&input, &out.join("dir"));
            foreign::read(&arc, fmt, Action::Test, None, None, 4).unwrap();
            foreign::read(&arc, fmt, Action::List, None, None, 4).unwrap();
            // extracting again over existing files works
            foreign::read(&arc, fmt, Action::Extract, Some(&out), None, 4).unwrap();
            fs::remove_dir_all(&out).unwrap();
        }
    }
    assert!(foreign::output_format(Path::new("x.rar")).is_err(), "RAR creation must be refused");
    assert_eq!(foreign::output_format(Path::new("x.e8")).unwrap(), Format::E8);
}

#[test]
fn interop_with_system_tools() {
    let t = tempfile::tempdir().unwrap();
    tree(&t.path().join("src"));
    let src = t.path().join("src");
    let run = |cmd: &str, dir: &Path| {
        let ok = Command::new("sh").arg("-c").arg(cmd).current_dir(dir).env("COPYFILE_DISABLE", "1").output().unwrap();
        assert!(ok.status.success(), "{cmd}: {}", String::from_utf8_lossy(&ok.stderr));
    };
    let ours = |name: &str| {
        let arc = t.path().join(name);
        foreign::create(&arc, &[src.join("dir")], foreign::output_format(&arc).unwrap(), Mode::Default, 4, None).unwrap();
        arc
    };
    let fresh = |n: &str| {
        let d = t.path().join(n);
        fs::create_dir_all(&d).unwrap();
        d
    };
    // they read ours
    if have("unzip") {
        let d = fresh("u-unzip");
        run(&format!("unzip -q {}", ours("o.zip").display()), &d);
        same(&src.join("dir"), &d.join("dir"));
    }
    for (tool, name) in [("bsdtar", "o.tar.gz"), ("bsdtar", "o.tar.xz"), ("bsdtar", "o.tar.bz2"), ("tar", "o.tar")] {
        if have(tool) {
            let d = fresh(&format!("u-{name}"));
            run(&format!("{tool} xf {}", ours(name).display()), &d);
            same(&src.join("dir"), &d.join("dir"));
        }
    }
    if have("7zz") {
        let d = fresh("u-7zz");
        run(&format!("7zz x -snl {}", ours("o.7z").display()), &d);
        same(&src.join("dir"), &d.join("dir"));
    }
    // we read theirs
    let mut theirs: Vec<(&str, String)> = Vec::new();
    if have("zip") {
        theirs.push(("t.zip", "zip -qry {} dir".into()));
    }
    if have("bsdtar") {
        theirs.push(("t.tgz", "bsdtar czf {} dir".into()));
        theirs.push(("t.txz", "bsdtar cJf {} dir".into()));
    }
    if have("7zz") {
        theirs.push(("t.7z", "7zz a -snl {} dir".into()));
    }
    for (name, cmd) in theirs {
        let arc = t.path().join(name);
        run(&cmd.replace("{}", &arc.display().to_string()), &src);
        let fmt = foreign::detect(&arc).unwrap();
        let out = fresh(&format!("x-{name}"));
        foreign::read(&arc, fmt, Action::Extract, Some(&out), None, 4).unwrap();
        same(&src.join("dir"), &out.join("dir"));
    }
}

#[test]
fn rar_is_refused_clearly() {
    let t = tempfile::tempdir().unwrap();
    let rar = t.path().join("a.rar");
    fs::write(&rar, b"Rar!\x1a\x07\x01\x00 rest of a RAR5 file").unwrap();
    let e = foreign::detect(&rar).unwrap_err();
    assert!(format!("{e:#}").contains("RAR archives are not supported"), "{e:#}");
}

/// Pseudo-random prose: compressible, but with no long repeats.
fn prose(seed: u64, len: usize) -> String {
    let mut x = seed | 1;
    let mut out = String::with_capacity(len + 16);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let w = x % 3000;
        out.push_str(&format!("w{}{} ", (b'a' + (w % 26) as u8) as char, w * w % 9973));
        if x % 11 == 0 {
            out.push('\n');
        }
    }
    out
}

/// The 7z writer picks coders by content: big enough text to reach PPMd, the
/// PPMd-vs-LZMA2 race and the split into near-duplicate / unique files.
#[test]
fn sevenz_content_aware_modes() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("src/dir");
    tree(&t.path().join("src"));
    fs::create_dir_all(dir.join("unique")).unwrap();
    fs::create_dir_all(dir.join("versions")).unwrap();
    for i in 0..12u64 {
        fs::write(dir.join(format!("unique/u{i}.txt")), prose(i + 1, 500_000)).unwrap();
    }
    let base = prose(99, 500_000);
    for i in 0..12usize {
        // the same document with one paragraph changed: mostly a copy of the others
        let mut v = base.clone();
        v.replace_range(i * 1000..i * 1000 + 200, &prose(1000 + i as u64, 200)[..200]);
        fs::write(dir.join(format!("versions/v{i}.txt")), v).unwrap();
    }
    for (mode, password) in [(Mode::Fast, None), (Mode::Default, None), (Mode::Max, None), (Mode::Ultra, None), (Mode::Ultra, Some(&b"pw"[..]))] {
        let arc = t.path().join("c.7z");
        let s = foreign::create(&arc, &[dir.clone()], Format::SevenZ, mode, 4, password).unwrap();
        assert_eq!(s.files, 30);
        assert!(s.output_bytes < 5_000_000, "{mode:?}: {} bytes", s.output_bytes);
        let out = t.path().join("out");
        foreign::read(&arc, Format::SevenZ, Action::Extract, Some(&out), password, 4).unwrap();
        same(&dir, &out.join("dir"));
        fs::remove_dir_all(&out).unwrap();
        if have("7zz") {
            let pw = if password.is_some() { "-ppw" } else { "-p" };
            let o = Command::new("7zz").args(["t", pw]).arg(&arc).output().unwrap();
            assert!(o.status.success(), "{mode:?}: 7zz rejects our archive: {}", String::from_utf8_lossy(&o.stdout));
            let o = Command::new("7zz").args(["l", "-slt", pw]).arg(&arc).output().unwrap();
            let listing = String::from_utf8_lossy(&o.stdout);
            // ultra picks per block whichever of PPMd / LZMA2 is smaller: no fixed
            // answer. The other modes are LZMA2 only (fast to unpack, modest memory).
            if mode != Mode::Ultra {
                assert!(!listing.contains("PPMD"), "{mode:?}: PPMd used");
            }
        }
    }
}

#[test]
fn encrypted_zip_and_7z() {
    let t = tempfile::tempdir().unwrap();
    tree(&t.path().join("src"));
    let input = t.path().join("src/dir");
    for name in ["e.zip", "e.7z"] {
        let arc = t.path().join(name);
        let fmt = foreign::output_format(&arc).unwrap();
        foreign::create(&arc, &[input.clone()], fmt, Mode::Default, 4, Some(b"secret")).unwrap();
        let bytes = fs::read(&arc).unwrap();
        assert!(!bytes.windows(9).any(|w| w == b"line 4999"), "{name}: content visible");
        if fmt == Format::SevenZ {
            assert!(!bytes.windows(5).any(|w| w == b"a.txt"), "7z: file names visible");
        }
        let e = foreign::read(&arc, fmt, Action::Test, None, None, 4).unwrap_err();
        assert!(e.downcast_ref::<NeedPassword>().is_some(), "{name}: {e:#}");
        assert!(foreign::read(&arc, fmt, Action::Test, None, Some(b"wrong"), 4).is_err(), "{name}");
        let out = t.path().join(format!("o-{name}"));
        foreign::read(&arc, fmt, Action::Extract, Some(&out), Some(b"secret"), 4).unwrap();
        same(&input, &out.join("dir"));
    }
    let e = foreign::create(&t.path().join("x.tar.gz"), &[input], Format::Tar(foreign::Comp::Gzip), Mode::Fast, 1, Some(b"pw"));
    assert!(e.is_err(), "tar cannot encrypt");
    assert!(!t.path().join("x.tar.gz").exists());
}

/// A backslash is an ordinary character in a Unix file name: it must survive a 7z round
/// trip instead of turning into a directory. Same rules as .e8 for clashing inputs.
#[test]
fn sevenz_keeps_backslash_names_and_rejects_clashes() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("d");
    fs::create_dir_all(d.join("sub")).unwrap();
    fs::write(d.join("notes\\2024.txt"), "kept").unwrap();
    fs::write(d.join("sub/plain.txt"), "x").unwrap();
    let arc = t.path().join("a.7z");
    foreign::create(&arc, &[d.clone()], Format::SevenZ, Mode::Default, 2, None).unwrap();
    let out = t.path().join("out");
    foreign::read(&arc, Format::SevenZ, Action::Extract, Some(&out), None, 2).unwrap();
    assert_eq!(fs::read(out.join("d/notes\\2024.txt")).unwrap(), b"kept");
    assert!(!out.join("d/notes").exists());
    same(&d, &out.join("d"));

    // clashing inputs: error, and the archive already there stays as it was
    let good = fs::read(&arc).unwrap();
    fs::create_dir_all(t.path().join("e")).unwrap();
    fs::write(t.path().join("e/plain.txt"), "y").unwrap();
    for name in ["a.7z", "b.zip", "b.tar.gz"] {
        let p = t.path().join(name);
        let fmt = foreign::output_format(&p).unwrap();
        let e = foreign::create(&p, &[d.join("sub/plain.txt"), t.path().join("e/plain.txt")], fmt, Mode::Fast, 2, None).unwrap_err();
        assert!(format!("{e:#}").contains("would both be stored"), "{name}: {e:#}");
        let left = fs::read_dir(t.path()).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".partial")).count();
        assert_eq!(left, 0, "{name}");
    }
    assert_eq!(fs::read(&arc).unwrap(), good);
    assert!(!t.path().join("b.zip").exists() && !t.path().join("b.tar.gz").exists());
}

/// Raw ustar header with arbitrary name/link bytes (bypasses the tar crate's checks).
fn tar_entry(out: &mut Vec<u8>, name: &[u8], kind: u8, link: &[u8], data: &[u8]) {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name);
    h[100..107].copy_from_slice(b"0000644");
    h[108..115].copy_from_slice(b"0000000");
    h[116..123].copy_from_slice(b"0000000");
    h[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
    h[136..147].copy_from_slice(b"00000000000");
    h[156] = kind;
    h[157..157 + link.len()].copy_from_slice(link);
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].fill(b' ');
    let sum: u32 = h.iter().map(|&b| b as u32).sum();
    h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
}

#[test]
fn hostile_archives_cannot_escape() {
    let t = tempfile::tempdir().unwrap();
    let outside = t.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let cases: Vec<(&str, Vec<(&[u8], u8, &[u8])>)> = vec![
        ("dotdot", vec![(b"../evil", b'0', b"")]),
        ("deep-dotdot", vec![(b"a/../../evil", b'0', b"")]),
        ("absolute", vec![(b"/tmp/e8-evil", b'0', b"")]),
        // symlink pointing outside, then a file written "through" it
        ("symlink-escape", vec![(b"link", b'2', b"../outside"), (b"link/evil", b'0', b"")]),
        ("symlink-escape-abs", vec![(b"link", b'2', b"/tmp"), (b"link/e8-evil", b'0', b"")]),
        // hard links must not reach outside either
        ("hardlink-abs", vec![(b"h", b'1', b"/etc/passwd")]),
        ("hardlink-dotdot", vec![(b"h", b'1', b"../outside/x")]),
    ];
    for (name, entries) in cases {
        let mut tar = Vec::new();
        for (n, kind, link) in entries {
            tar_entry(&mut tar, n, kind, link, if kind == b'0' { b"pwned" } else { b"" });
        }
        tar.extend_from_slice(&[0u8; 1024]);
        let arc = t.path().join(format!("{name}.tar"));
        fs::write(&arc, &tar).unwrap();
        let dest = t.path().join(format!("dest-{name}"));
        let r = foreign::read(&arc, Format::Tar(foreign::Comp::None), Action::Extract, Some(&dest), None, 1);
        // either refused, or nothing landed outside dest
        let _ = r;
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "{name}: wrote outside");
        assert!(!Path::new("/tmp/e8-evil").exists(), "{name}: wrote to /tmp");
        assert!(!t.path().join("evil").exists(), "{name}: wrote next to dest");
        if let Ok(m) = fs::symlink_metadata(dest.join("h")) {
            assert!(!m.is_file() || fs::read(dest.join("h")).unwrap() != fs::read("/etc/passwd").unwrap_or_default());
        }
    }
    // zip with a ../ name
    let arc = t.path().join("evil.zip");
    let mut z = zip::ZipWriter::new(fs::File::create(&arc).unwrap());
    z.start_file("../evil", zip::write::SimpleFileOptions::default()).unwrap();
    z.write_all(b"pwned").unwrap();
    z.finish().unwrap();
    assert!(foreign::read(&arc, Format::Zip, Action::Extract, Some(&t.path().join("dz")), None, 1).is_err());
    assert!(!t.path().join("evil").exists());
}

#[test]
fn unknown_format_rejected() {
    let t = tempfile::tempdir().unwrap();
    let p: PathBuf = t.path().join("x.bin");
    fs::write(&p, b"definitely not an archive, just some text here").unwrap();
    assert!(foreign::detect(&p).is_err());
}

/// Deterministic bytes that do not compress.
fn dense(n: usize, seed: u64) -> Vec<u8> {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 24) as u8
        })
        .collect()
}

/// A folder of media files: sound and pictures as plain samples, files that are
/// compressed already (with and without anything left to gain), two that share content.
fn media_tree(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    // two channels of slow waves with a little noise, 16 bits
    let hiss = dense(400_000, 1);
    let samples: Vec<i16> = (0..400_000usize)
        .map(|i| ((i as f64 / (600.0 + (i % 2) as f64 * 150.0)).sin() * 9000.0) as i16 + (hiss[i] as i16 & 7))
        .collect();
    let le: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let be: Vec<u8> = samples.iter().flat_map(|s| s.to_be_bytes()).collect();
    let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x44\xAC\0\0\x10\xB1\x02\0\x04\0\x10\0data".to_vec();
    wav.extend_from_slice(&(le.len() as u32).to_le_bytes());
    wav.extend_from_slice(&le);
    fs::write(dir.join("wave.wav"), wav).unwrap();
    let mut aiff = b"FORM\0\0\0\0AIFFCOMM\0\0\0\x12\0\x02\0\x03\x0D\x40\0\x10\x40\x0E\xAC\x44\0\0\0\0\0\0SSND".to_vec();
    aiff.extend_from_slice(&(be.len() as u32 + 8).to_be_bytes());
    aiff.extend_from_slice(&[0; 8]);
    aiff.extend_from_slice(&be);
    fs::write(dir.join("wave.aiff"), aiff).unwrap();

    // a picture of soft gradients with a little noise, 24 bits: over one 4 MiB block
    let (w, h) = (1500u32, 1200u32);
    let grain = dense((w * h) as usize, 2);
    let pixels: Vec<u8> = (0..w * h)
        .flat_map(|i| {
            let (x, y, g) = (i % w, i / w, grain[i as usize] as u32 & 3);
            [(x / 7 + y / 11 + g) as u8, (x / 5 + g) as u8, (y / 6 + x / 13 + g) as u8]
        })
        .collect();
    let mut bmp = b"BM\0\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0".to_vec();
    bmp.extend_from_slice(&w.to_le_bytes());
    bmp.extend_from_slice(&h.to_le_bytes());
    bmp.extend_from_slice(&[1, 0, 24, 0]);
    bmp.extend_from_slice(&[0; 24]);
    bmp.extend_from_slice(&pixels);
    fs::write(dir.join("picture.bmp"), bmp).unwrap();
    // the same as TIFF: the pixels, then the table that describes them
    let mut tiff = b"II*\0".to_vec();
    tiff.extend_from_slice(&(8 + pixels.len() as u32 + 6).to_le_bytes());
    tiff.extend_from_slice(&pixels);
    tiff.extend_from_slice(&[8, 0, 8, 0, 8, 0]);
    let entries: [(u16, u16, u32, u32); 8] =
        [(256, 4, 1, w), (257, 4, 1, h), (258, 3, 3, 8 + pixels.len() as u32), (259, 3, 1, 1), (262, 3, 1, 2), (273, 4, 1, 8), (277, 3, 1, 3), (279, 4, 1, pixels.len() as u32)];
    tiff.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for (tag, kind, count, value) in entries {
        tiff.extend_from_slice(&tag.to_le_bytes());
        tiff.extend_from_slice(&kind.to_le_bytes());
        tiff.extend_from_slice(&count.to_le_bytes());
        tiff.extend_from_slice(&value.to_le_bytes());
    }
    tiff.extend_from_slice(&[0; 4]);
    fs::write(dir.join("picture.tif"), tiff).unwrap();

    // JPEG pictures that can be repacked (one of them big enough for lanes of its own)
    let photos = [
        e8::jpeg::sample::picture(1200, 900, &[(2, 2), (1, 1), (1, 1)], 0, 2, 7),
        e8::jpeg::sample::picture(640, 480, &[(1, 1), (1, 1), (1, 1)], 8, 3, 8),
    ];
    fs::write(dir.join("shot.jpg"), &photos[0]).unwrap();
    fs::write(dir.join("shot.jpeg"), &photos[1]).unwrap();
    // and a progressive one
    fs::write(dir.join("web.jpg"), e8::jpeg::sample::progressive(800, 600, &[(2, 2), (1, 1), (1, 1)], 0, 3, 9, false)).unwrap();
    // compressed already, nothing left in it: more than one block
    fs::write(dir.join("photo.jpg"), [&b"\xFF\xD8\xFF\xE0"[..], &dense(5_000_000, 3)].concat()).unwrap();
    // compressed, with a little left: the same header on every frame of 400 bytes
    let song: Vec<u8> = dense(1_200_000, 4).chunks(400).flat_map(|frame| [&b"\xFF\xFB\x90\x64\0\0\0\0\0\0\0\0"[..], frame].concat()).collect();
    fs::write(dir.join("song.mp3"), [&b"ID3\x03\0\0\0\0\0\0"[..], &song].concat()).unwrap();
    // one film in two containers
    let film = dense(900_000, 5);
    let packets = |size: usize, header: usize| -> Vec<u8> {
        film.chunks(size).enumerate().flat_map(|(i, piece)| [&dense(header, 100 + i as u64)[..], piece].concat()).collect()
    };
    fs::write(dir.join("film.mpg"), [&b"\x00\x00\x01\xBA"[..], &packets(2000, 14)].concat()).unwrap();
    fs::write(dir.join("film.ts"), packets(184, 4)).unwrap();
}

#[test]
fn media_files_in_every_mode() {
    use e8::format::{Codec, Filter};
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("media");
    media_tree(&dir);
    let plain: u64 = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum();

    for mode in [Mode::Fast, Mode::Default, Mode::Max, Mode::Ultra] {
        // our format
        let arc = t.path().join("m.e8");
        let opts = e8::pack::PackOptions { mode, jobs: 4, block_size: None, verbose: false, password: None };
        let s = e8::pack::pack(&arc, &[dir.clone()], &opts).unwrap();
        let out = t.path().join("out");
        e8::unpack::extract(&arc, Some(&out), 4, None).unwrap();
        same(&dir, &out.join("media"));
        fs::remove_dir_all(&out).unwrap();

        let idx = e8::format::open_archive(fs::File::open(&arc).unwrap(), None).unwrap().index;
        let filters: Vec<Filter> = idx.groups.iter().map(|g| g.filter).collect();
        assert!(filters.contains(&Filter::Delta(4)), "{mode:?}: sound without its filter: {filters:?}");
        assert!(filters.contains(&Filter::Delta(3)), "{mode:?}: pictures without their filter: {filters:?}");
        // sound and pictures: bytes that barely repeat, far smaller as differences
        let of = |f: Filter| -> (u64, u64) {
            let blocks = idx.blocks.iter().filter(|b| idx.groups[b.group as usize].filter == f);
            blocks.fold((0, 0), |(raw, packed), b| (raw + b.raw_len, packed + b.clen))
        };
        for f in [Filter::Delta(4), Filter::Delta(3)] {
            let (raw, packed) = of(f);
            assert!(packed * 2 < raw, "{mode:?} {f:?}: {raw} -> {packed}");
        }
        if mode != Mode::Fast {
            // (small blocks, so that every core has one: the pictures are 10 MiB)
            let most = idx.blocks.iter().filter(|b| matches!(idx.groups[b.group as usize].filter, Filter::Delta(_))).map(|b| b.raw_len).max().unwrap();
            assert!(most <= if mode == Mode::Default { 4 << 20 } else { 16 << 20 }, "{mode:?}: a block of {most}");
        }
        // Sound (1.6 MB) and pictures (10.8 MB) whose layout is known are packed by
        // prediction, from their own bytes; not in fast mode
        let by = |c: Codec| idx.blocks.iter().filter(|b| b.codec == c).map(|b| b.raw_len).sum::<u64>();
        if mode == Mode::Fast {
            assert_eq!(by(Codec::Pcm) + by(Codec::Pix), 0, "{mode:?}");
        } else {
            assert!(by(Codec::Pcm) >= 1_600_000 && by(Codec::Pix) >= 10_800_000, "{mode:?}: {} predicted as sound, {} as pictures", by(Codec::Pcm), by(Codec::Pix));
        }
        // JPEG pictures are repacked by their coefficients, whole files to a block;
        // stored in fast mode
        let jpegs: u64 = ["shot.jpg", "shot.jpeg", "web.jpg"].iter().map(|n| fs::metadata(dir.join(n)).unwrap().len()).sum();
        if mode == Mode::Fast {
            assert_eq!(by(Codec::Jpeg), 0, "{mode:?}");
        } else {
            assert_eq!(by(Codec::Jpeg), jpegs, "{mode:?}");
            let packed: u64 = idx.blocks.iter().filter(|b| b.codec == Codec::Jpeg).map(|b| b.clen).sum();
            assert!(packed < jpegs * 95 / 100, "{mode:?}: JPEG {jpegs} -> {packed}");
        }
        // Compressed files (8 MB): all stored in fast mode. The others compress them
        // and keep a block as it was if that gained nothing: in default mode, with
        // its blocks of 4 MiB, the one that is all picture (the other has the song).
        let stored = idx.blocks.iter().filter(|b| b.codec == Codec::Store).map(|b| b.raw_len).sum::<u64>();
        match mode {
            Mode::Fast => assert!(stored >= 8_000_000, "{mode:?}: {stored} stored"),
            Mode::Default => assert!((2_000_000..6_000_000).contains(&stored), "{mode:?}: {stored} stored"),
            _ => assert!(stored < 1_000_000, "{mode:?}: {stored} stored"),
        }
        assert!(s.output_bytes < plain * 6 / 10, "{mode:?}: {} of {plain}", s.output_bytes);

        // 7z
        let arc = t.path().join("m.7z");
        let s7 = foreign::create(&arc, &[dir.clone()], Format::SevenZ, mode, 4, None).unwrap();
        foreign::read(&arc, Format::SevenZ, Action::Extract, Some(&out), None, 4).unwrap();
        same(&dir, &out.join("media"));
        fs::remove_dir_all(&out).unwrap();
        assert!(s7.output_bytes < plain * 6 / 10, "{mode:?}: 7z {} of {plain}", s7.output_bytes);
        if have("7zz") {
            let o = Command::new("7zz").args(["x", "-snl", &format!("-o{}", out.display())]).arg(&arc).output().unwrap();
            assert!(o.status.success(), "{mode:?}: 7zz rejects our archive: {}", String::from_utf8_lossy(&o.stdout));
            same(&dir, &out.join("media"));
            fs::remove_dir_all(&out).unwrap();
            let o = Command::new("7zz").args(["l", "-slt"]).arg(&arc).output().unwrap();
            let listing = String::from_utf8_lossy(&o.stdout);
            assert!(listing.contains("Delta:4") && listing.contains("Delta:3"), "{mode:?}: {listing}");
        }
    }
}
