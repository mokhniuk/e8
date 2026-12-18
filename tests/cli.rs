//! The program itself: what only a real process can show.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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

/// Start packing `src` on one thread (slow on purpose), wait until the temporary file is
/// there and the work under way, then send `signal`. Returns the signal the run ended by.
fn interrupt(src: &Path, out: &Path, signal: i32) -> Option<i32> {
    let mut child = e8().arg("c").arg(out).arg(src).args(["-j", "1"]).stderr(Stdio::null()).spawn().unwrap();
    let partial = out.with_file_name(format!("{}.{}-0.partial", out.file_name().unwrap().to_str().unwrap(), child.id()));
    let t = Instant::now();
    while !partial.exists() {
        assert!(t.elapsed() < Duration::from_secs(60), "no temporary file after a minute");
        assert!(child.try_wait().unwrap().is_none(), "packing ended before it could be interrupted");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert!(child.try_wait().unwrap().is_none(), "packing ended before it could be interrupted");
    // SAFETY: a signal to our own child process, which has not been waited for yet.
    assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
    let status = child.wait().unwrap();
    assert!(!partial.exists(), "the temporary file was left behind");
    std::os::unix::process::ExitStatusExt::signal(&status)
}

#[test]
fn an_interrupted_run_leaves_no_half_written_archive() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    fs::create_dir_all(&src).unwrap();
    for i in 0..6 {
        fs::write(src.join(format!("{i}.bin")), noise(16 << 20, 1000 + i)).unwrap();
    }
    for (name, signal) in [("ctrl-c.e8", libc::SIGINT), ("kill.e8", libc::SIGTERM), ("hangup.7z", libc::SIGHUP), ("ctrl-c.zip", libc::SIGINT)] {
        let out = t.path().join(name);
        fs::write(&out, b"the archive from last time").unwrap();
        assert_eq!(interrupt(&src, &out, signal), Some(signal), "{name}");
        assert_eq!(fs::read(&out).unwrap(), b"the archive from last time", "{name}");
    }
}

/// Text of random words, which ultra mode packs with PPMd: slow to unpack, so that an
/// extraction can be caught half-way.
fn words(n: usize, seed: u64) -> Vec<u8> {
    let r = noise(n, seed);
    let mut out = Vec::with_capacity(n + 16);
    let mut i = 0;
    while out.len() < n {
        let len = 2 + (r[i] % 8) as usize;
        out.extend((1..=len).map(|k| b'a' + r[(i + k) % n] % 16));
        out.push(b' ');
        i = (i + len + 1) % n;
    }
    out.truncate(n);
    out
}

/// Every regular file under `dir`, as paths relative to it.
fn files_in(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(list) = fs::read_dir(&d) else { continue };
        for e in list.flatten() {
            let t = e.file_type().unwrap();
            if t.is_dir() {
                todo.push(e.path());
            } else if t.is_file() {
                found.push(e.path().strip_prefix(dir).unwrap().to_path_buf());
            }
        }
    }
    found
}

/// Start extracting `archive` into `dest` on one thread, wait until `marker` (a big file
/// written over several seconds) is there and being written, then send `signal`.
/// Returns the signal the run ended by.
fn interrupt_extract(archive: &Path, dest: &Path, marker: &str, signal: i32) -> Option<i32> {
    let mut child = e8().arg("x").arg(archive).arg("-C").arg(dest).args(["-j", "1"]).stderr(Stdio::null()).spawn().unwrap();
    let t = Instant::now();
    while !dest.join(marker).exists() {
        assert!(t.elapsed() < Duration::from_secs(60), "nothing extracted after a minute");
        assert!(child.try_wait().unwrap().is_none(), "extraction ended before it could be interrupted");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(child.try_wait().unwrap().is_none(), "extraction ended before it could be interrupted");
    // SAFETY: a signal to our own child process, which has not been waited for yet.
    assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
    let status = child.wait().unwrap();
    std::os::unix::process::ExitStatusExt::signal(&status)
}

#[test]
fn an_interrupted_extraction_leaves_no_half_written_files() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    fs::create_dir_all(src.join("small")).unwrap();
    // spread over several blocks of the .e8 archive; written while they unpack
    fs::write(src.join("big.txt"), words(16 << 20, 7)).unwrap();
    for i in 0..40 {
        fs::write(src.join(format!("small/{i}.txt")), words(100_000, 100 + i)).unwrap();
    }
    for (name, signal) in [("a.e8", libc::SIGINT), ("b.e8", libc::SIGTERM), ("a.7z", libc::SIGINT)] {
        let archive = t.path().join(name);
        let ok = e8().arg("c").arg(&archive).arg(&src).args(["-m", "ultra", "-b", "4"]).stderr(Stdio::null()).status().unwrap();
        assert!(ok.success(), "{name}");
        let dest = t.path().join(format!("out-{name}"));
        assert_eq!(interrupt_extract(&archive, &dest, "src/big.txt", signal), Some(signal), "{name}");
        // what is there is whole; what is not complete is not there
        let left = files_in(&dest);
        assert!(!left.iter().any(|p| p.ends_with("big.txt")), "{name}: the half-written file was left behind");
        for p in &left {
            let rel = p.strip_prefix("src").unwrap();
            assert_eq!(fs::read(dest.join(p)).unwrap(), fs::read(src.join(rel)).unwrap(), "{name}: {} differs", p.display());
        }
    }
}

#[test]
fn listings_do_not_pass_control_characters_on() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    fs::create_dir_all(&src).unwrap();
    // clears the screen and starts a line that looks like another entry
    fs::write(src.join("a\x1b[2J\n-0644            9 not-there.txt"), b"payload").unwrap();
    fs::write(src.join("plain.txt"), b"plain").unwrap();
    for name in ["a.e8", "a.zip", "a.tar.gz", "a.7z"] {
        let out = t.path().join(name);
        assert!(e8().arg("c").arg(&out).arg(&src).stderr(Stdio::null()).status().unwrap().success(), "{name}");
        let listed = e8().arg("l").arg(&out).output().unwrap();
        assert!(listed.status.success(), "{name}");
        let text = String::from_utf8(listed.stdout).unwrap();
        assert!(!text.contains('\x1b'), "{name}: {text:?}");
        assert!(text.contains("a\\u{1b}[2J\\n-0644"), "{name}: {text:?}");
        // one line per entry (the folder and two files); .e8 adds a line of totals
        let lines = text.lines().filter(|l| l.contains("src")).count();
        assert_eq!(lines, 3, "{name}: {text:?}");
    }
}
