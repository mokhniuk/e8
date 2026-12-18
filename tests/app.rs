//! What an app gets from `e8 --json`: progress, entries, chosen files, the way files
//! already there are treated, and errors it can tell apart (docs/app-protocol.md).

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn e8() -> Command {
    Command::new(env!("CARGO_BIN_EXE_e8"))
}

fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut s = seed | 1;
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s as u8
        })
        .collect()
}

/// Run with `--json`, with `stdin` as the input. Returns the output and its JSON lines.
fn json(args: &[&str], stdin: &str) -> (Output, Vec<String>) {
    let mut c = e8().arg("--json").args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    c.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let o = c.wait_with_output().unwrap();
    let lines = String::from_utf8(o.stdout.clone()).unwrap().lines().map(str::to_owned).collect::<Vec<_>>();
    for l in &lines {
        assert!(l.starts_with("{\"event\":\"") && l.ends_with('}'), "not a JSON event line: {l}");
    }
    (o, lines)
}

/// The number after `"key":` in `line`.
fn num(line: &str, key: &str) -> u64 {
    let pat = format!("\"{key}\":");
    let at = line.find(&pat).unwrap_or_else(|| panic!("no {key} in {line}")) + pat.len();
    line[at..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap()
}

/// A tree with files over several blocks: big ones that cross blocks, small ones, a
/// copy of a file in another folder, and an empty file.
fn tree(root: &Path) {
    for d in ["docs/old", "media", "code"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    fs::write(root.join("media/a.bin"), noise(3 << 20, 1)).unwrap();
    fs::write(root.join("media/b.bin"), noise(3 << 20, 2)).unwrap();
    fs::write(root.join("docs/readme.txt"), b"read me\n".repeat(1000)).unwrap();
    fs::write(root.join("docs/old/notes.txt"), b"old notes\n".repeat(500)).unwrap();
    fs::write(root.join("code/copy.bin"), noise(3 << 20, 2)).unwrap(); // same as media/b.bin
    fs::write(root.join("code/empty"), b"").unwrap();
    std::os::unix::fs::symlink("../docs/readme.txt", root.join("code/link")).unwrap();
}

fn pack(src: &Path, out: &Path, extra: &[&str]) {
    let mut c = e8();
    c.arg("c").arg(out).arg(src).args(["-b", "1"]).args(extra).stderr(Stdio::null());
    assert!(c.status().unwrap().success());
}

#[test]
fn packing_and_extracting_report_progress_and_a_result() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    tree(&src);
    let out = t.path().join("a.e8");
    let (o, lines) = json(&["c", out.to_str().unwrap(), src.to_str().unwrap(), "-b", "1"], "");
    assert!(o.status.success());
    assert_eq!(lines[0], "{\"event\":\"start\",\"op\":\"create\"}");
    let done = lines.last().unwrap();
    assert!(done.starts_with("{\"event\":\"done\",\"op\":\"create\""), "{done}");
    assert_eq!(num(done, "files"), 6);
    assert_eq!(num(done, "duplicates"), 1);
    let last = lines.iter().rev().find(|l| l.contains("\"progress\"")).expect("no progress");
    assert_eq!(num(last, "done"), num(last, "total"));
    assert!(num(last, "total") > 6 << 20);

    let dest = t.path().join("out");
    let (o, lines) = json(&["x", out.to_str().unwrap(), "-C", dest.to_str().unwrap()], "");
    assert!(o.status.success());
    let last = lines.iter().rev().find(|l| l.contains("\"progress\"")).expect("no progress");
    assert_eq!(num(last, "done"), num(last, "total"));
    assert_eq!(num(lines.last().unwrap(), "files"), 6);
    assert_eq!(fs::read(dest.join("src/code/copy.bin")).unwrap(), noise(3 << 20, 2));
}

#[test]
fn a_listing_is_one_entry_a_line() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    tree(&src);
    let out = t.path().join("a.e8");
    pack(&src, &out, &[]);
    let (o, lines) = json(&["l", out.to_str().unwrap()], "");
    assert!(o.status.success());
    let entries: Vec<&String> = lines.iter().filter(|l| l.contains("\"entry\"")).collect();
    assert_eq!(entries.len(), 12); // 5 folders, 6 files, 1 link
    let readme = entries.iter().find(|l| l.contains("\"path\":\"src/docs/readme.txt\"")).unwrap();
    assert!(readme.contains("\"kind\":\"file\"") && readme.contains("\"mtime\":"));
    assert_eq!(num(readme, "size"), 8000);
    let link = entries.iter().find(|l| l.contains("\"kind\":\"symlink\"")).unwrap();
    assert!(link.contains("\"link\":\"../docs/readme.txt\""));
    assert!(lines.iter().any(|l| l.starts_with("{\"event\":\"listed\"") && l.contains("\"entries\":12")));
}

#[test]
fn only_the_chosen_files_are_extracted() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    tree(&src);
    let out = t.path().join("a.e8");
    pack(&src, &out, &[]);
    // a folder, a file whose twin (media/b.bin) is not chosen, an empty file, a link
    let dest = t.path().join("out");
    let (o, lines) = json(
        &["x", out.to_str().unwrap(), "-C", dest.to_str().unwrap(), "--only", "src/docs", "--only", "./src/code/copy.bin", "--only", "src/code/empty", "--only", "src/code/link"],
        "",
    );
    assert!(o.status.success(), "{lines:?}");
    let mut got: Vec<String> = walk(&dest);
    got.sort();
    assert_eq!(got, ["src/code/copy.bin", "src/code/empty", "src/code/link", "src/docs/old/notes.txt", "src/docs/readme.txt"]);
    assert_eq!(fs::read(dest.join("src/code/copy.bin")).unwrap(), noise(3 << 20, 2));
    assert_eq!(fs::read(dest.join("src/docs/old/notes.txt")).unwrap(), b"old notes\n".repeat(500));
    // media/a.bin's blocks are left out: progress counts less than everything
    let last = lines.iter().rev().find(|l| l.contains("\"progress\"")).unwrap();
    assert!(num(last, "total") < 6 << 20, "{last}");
    assert_eq!(num(lines.last().unwrap(), "files"), 4);
}

/// Files and links under `dir`, relative.
fn walk(dir: &Path) -> Vec<String> {
    let mut v = Vec::new();
    for e in walkdir::WalkDir::new(dir) {
        let e = e.unwrap();
        if !e.file_type().is_dir() {
            v.push(e.path().strip_prefix(dir).unwrap().to_str().unwrap().to_owned());
        }
    }
    v
}

#[test]
fn files_already_there_are_replaced_kept_both_or_skipped() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    tree(&src);
    for (name, args) in [("a.e8", &["-m", "default"][..]), ("a.zip", &[][..])] {
        let out = t.path().join(name);
        pack(&src, &out, args);
        let dest = t.path().join(format!("out-{name}"));
        fs::create_dir_all(dest.join("src/docs")).unwrap();
        let mine = dest.join("src/docs/readme.txt");
        let run = |how: &str| {
            fs::write(&mine, b"mine").unwrap();
            let (o, lines) = json(&["x", out.to_str().unwrap(), "-C", dest.to_str().unwrap(), "--only", "src/docs/readme.txt", "--existing", how], "");
            assert!(o.status.success(), "{name} {how}: {lines:?}");
            lines.last().unwrap().clone()
        };
        let done = run("skip");
        assert_eq!(fs::read(&mine).unwrap(), b"mine", "{name}");
        assert_eq!((num(&done, "files"), num(&done, "skipped")), (0, 1), "{name}");

        run("keep-both");
        assert_eq!(fs::read(&mine).unwrap(), b"mine", "{name}");
        assert_eq!(fs::read(dest.join("src/docs/readme 2.txt")).unwrap(), b"read me\n".repeat(1000), "{name}");
        run("keep-both");
        assert!(dest.join("src/docs/readme 3.txt").exists(), "{name}");

        run("replace");
        assert_eq!(fs::read(&mine).unwrap(), b"read me\n".repeat(1000), "{name}");
    }
}

#[test]
fn errors_say_what_went_wrong() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    tree(&src);
    let code = |args: &[&str], stdin: &str| -> String {
        let (o, lines) = json(args, stdin);
        assert!(!o.status.success());
        let l = lines.last().unwrap();
        assert!(l.starts_with("{\"event\":\"error\""), "{l}");
        let at = l.find("\"code\":\"").unwrap() + 8;
        let repairable = l.contains("\"repairable\":true");
        format!("{}{}", &l[at..at + l[at..].find('"').unwrap()], if repairable { " repairable" } else { "" })
    };

    let locked = t.path().join("locked.e8");
    let (o, _) = json(&["--password-stdin", "c", locked.to_str().unwrap(), src.to_str().unwrap(), "-p"], "secret\n");
    assert!(o.status.success());
    let l = locked.to_str().unwrap();
    assert_eq!(code(&["l", l], ""), "password_needed");
    assert_eq!(code(&["--password-stdin", "l", l], "wrong\n"), "wrong_password");
    let (o, _) = json(&["--password-stdin", "t", l], "secret\n");
    assert!(o.status.success());

    let other = t.path().join("notes.txt");
    fs::write(&other, b"just text").unwrap();
    assert_eq!(code(&["t", other.to_str().unwrap()], ""), "not_archive");
    assert_eq!(code(&["t", t.path().join("gone.e8").to_str().unwrap()], ""), "not_found");

    // a damaged block: with repair data, the app can offer to repair
    for (name, extra) in [("damaged.e8", &[][..]), ("protected.e8", &["-r", "5"][..])] {
        let a = t.path().join(name);
        pack(&src, &a, extra);
        let mut bytes = fs::read(&a).unwrap();
        for b in &mut bytes[1 << 20..(1 << 20) + 64] {
            *b ^= 0x5a;
        }
        fs::write(&a, bytes).unwrap();
        let want = if extra.is_empty() { "damaged" } else { "damaged repairable" };
        assert_eq!(code(&["t", a.to_str().unwrap()], ""), want, "{name}");
    }

    let ro = t.path().join("ro");
    fs::create_dir_all(&ro).unwrap();
    fs::set_permissions(&ro, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();
    pack(&src, &t.path().join("ok.e8"), &[]);
    let e = code(&["x", t.path().join("ok.e8").to_str().unwrap(), "-C", ro.join("in").to_str().unwrap()], "");
    fs::set_permissions(&ro, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert_eq!(e, "no_permission");
}

#[test]
fn review_fixes_hold() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    tree(&src);
    let (e8a, zip) = (t.path().join("a.e8"), t.path().join("a.zip"));
    pack(&src, &e8a, &["-r", "5"]);
    pack(&src, &zip, &[]);
    let last = |args: &[&str], stdin: &str| {
        let (o, lines) = json(args, stdin);
        (o.status.success(), lines.last().unwrap().clone())
    };

    // --password-stdin with nothing on stdin, for archives that need no password
    for a in [&e8a, &zip] {
        let dest = t.path().join(format!("pw-{}", a.extension().unwrap().to_str().unwrap()));
        let (ok, done) = last(&["--password-stdin", "x", a.to_str().unwrap(), "-C", dest.to_str().unwrap()], "");
        assert!(ok, "{done}");
        assert_eq!(num(&done, "files"), 6);
    }

    // a path that is not in the archive is an error; "." is everything
    for a in [&e8a, &zip] {
        let dest = t.path().join("only");
        let (ok, err) = last(&["x", a.to_str().unwrap(), "-C", dest.to_str().unwrap(), "--only", "src/nothing"], "");
        assert!(!ok && err.contains("\"code\":\"not_in_archive\""), "{err}");
        let (ok, done) = last(&["x", a.to_str().unwrap(), "-C", dest.to_str().unwrap(), "--only", "."], "");
        assert!(ok);
        assert_eq!(num(&done, "files"), 6);
    }

    // progress of a zip with chosen files: the total is what is written
    let (o, lines) = json(&["x", zip.to_str().unwrap(), "-C", t.path().join("z").to_str().unwrap(), "--only", "./src/media/"], "");
    assert!(o.status.success());
    let p = lines.iter().rev().find(|l| l.contains("\"progress\"")).unwrap();
    assert_eq!((num(p, "done"), num(p, "total")), (6 << 20, 6 << 20));

    // checking a damaged archive in JSON mode is a result; in text mode a failure
    let mut bytes = fs::read(&e8a).unwrap();
    bytes[1 << 20] ^= 0xff;
    fs::write(&e8a, bytes).unwrap();
    let (ok, done) = last(&["repair", "--check", e8a.to_str().unwrap()], "");
    assert!(ok && done.contains("\"repairable\":true") && num(&done, "damaged_shards") > 0, "{done}");
    assert!(!e8().args(["repair", "--check"]).arg(&e8a).stderr(Stdio::null()).status().unwrap().success());
}

#[test]
fn a_hard_link_to_a_file_kept_as_it_was_is_left_out_too() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"from the archive").unwrap();
    fs::hard_link(src.join("a.txt"), src.join("b.txt")).unwrap();
    let tar = t.path().join("t.tar");
    assert!(Command::new("tar").arg("cf").arg(&tar).arg("-C").arg(&src).args(["a.txt", "b.txt"]).status().unwrap().success());
    let dest = t.path().join("out");
    fs::create_dir_all(&dest).unwrap();
    fs::write(dest.join("a.txt"), b"mine").unwrap();
    let (o, lines) = json(&["x", tar.to_str().unwrap(), "-C", dest.to_str().unwrap(), "--existing", "skip"], "");
    assert!(o.status.success(), "{lines:?}");
    assert_eq!(num(lines.last().unwrap(), "skipped"), 2);
    assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"mine");
    assert!(!dest.join("b.txt").exists());
    // with --only, a link whose target is not chosen is left out as well
    let dest = t.path().join("out2");
    let (o, lines) = json(&["x", tar.to_str().unwrap(), "-C", dest.to_str().unwrap(), "--only", "b.txt"], "");
    assert!(o.status.success(), "{lines:?}");
}
