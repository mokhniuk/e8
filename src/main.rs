use anyhow::{Context, Result, bail};
use std::path::Path;
use zeroize::Zeroizing;
use clap::{Parser, Subcommand};
use e8::codec::Mode;
use e8::events::{self, Op};
use e8::foreign::{self, Action, Format};
use e8::{pack, repair, unpack};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Parser)]
#[command(name = "e8", version, about = "Solid, deduplicating, content-aware archiver. Also reads zip, tar(.gz/.xz/.zst/.bz2), 7z; writes zip, tar.*, 7z (chosen by output name)")]
struct Cli {
    /// Worker threads (default: all cores)
    #[arg(short, long, global = true)]
    jobs: Option<usize>,
    /// Report as JSON lines on stdout (progress, entries, the result or the error), for
    /// apps; never asks for a password (see --password-stdin)
    #[arg(long, global = true)]
    json: bool,
    /// Read the password from the first line of stdin
    #[arg(long, global = true)]
    password_stdin: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create an archive
    #[command(alias = "c")]
    Create {
        output: PathBuf,
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Compression mode
        #[arg(short, long, value_enum, default_value_t = Mode::Default)]
        mode: Mode,
        /// Block size in MiB (bigger = better ratio, less parallelism), max 1024
        #[arg(short, long, value_parser = clap::value_parser!(u64).range(1..=1024))]
        block_mb: Option<u64>,
        #[arg(short, long)]
        verbose: bool,
        /// Encrypt with a password (asked for, or taken from E8_PASSWORD)
        #[arg(short, long)]
        password: bool,
        /// Add repair data worth this % of the archive (1-50); rebuilds up to that much damage
        #[arg(short, long, value_name = "PERCENT", value_parser = clap::value_parser!(u32).range(1..=50))]
        repair: Option<u32>,
    },
    /// Add (or replace) repair data on an existing archive
    Protect {
        archive: PathBuf,
        /// Repair data size as % of the archive (1-50)
        #[arg(short, long, value_name = "PERCENT", default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=50))]
        repair: u32,
    },
    /// Find and fix damage using the archive's repair data
    Repair {
        archive: PathBuf,
        /// Only report damage, change nothing
        #[arg(long)]
        check: bool,
    },
    /// Extract an archive
    #[command(alias = "x")]
    Extract {
        archive: PathBuf,
        /// Destination directory
        #[arg(short = 'C', long, default_value = ".")]
        dir: PathBuf,
        /// Extract only this file or folder (as `e8 list` shows it); repeat for more
        #[arg(long, value_name = "PATH")]
        only: Vec<PathBuf>,
        /// What to do with a file that is already there
        #[arg(long, value_enum, default_value_t = unpack::Existing::Replace)]
        existing: unpack::Existing,
    },
    /// List contents
    #[command(alias = "l")]
    List { archive: PathBuf },
    /// Verify all checksums without writing anything
    #[command(alias = "t")]
    Test { archive: PathBuf },
}

fn mb(b: u64) -> String {
    format!("{:.1} MiB", b as f64 / (1 << 20) as f64)
}

fn human(b: u64) -> String {
    if b >= 1 << 20 { mb(b) } else { format!("{:.1} KiB", b as f64 / 1024.0) }
}

const PASSWORD_ENV: &str = "E8_PASSWORD";

/// Where a password may come from without asking: (read it from stdin, JSON mode).
static SOURCES: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
static STDIN_PASSWORD: std::sync::OnceLock<Option<Zeroizing<Vec<u8>>>> = std::sync::OnceLock::new();

/// A password given without asking: the first line of stdin (--password-stdin) or
/// E8_PASSWORD.
fn given_password() -> Result<Option<Zeroizing<Vec<u8>>>> {
    let (stdin, _) = *SOURCES.get().unwrap_or(&(false, false));
    if stdin {
        let p = STDIN_PASSWORD.get_or_init(|| {
            let mut line = Zeroizing::new(String::new());
            std::io::stdin().read_line(&mut line).ok()?;
            let p = line.trim_end_matches(['\n', '\r']);
            (!p.is_empty()).then(|| Zeroizing::new(p.as_bytes().to_vec()))
        });
        return match p {
            Some(p) => Ok(Some(p.clone())),
            None => Err(anyhow::Error::new(events::NeedPassword).context("no password on stdin")),
        };
    }
    if let Ok(p) = std::env::var(PASSWORD_ENV) {
        if p.is_empty() {
            bail!("{PASSWORD_ENV} is empty");
        }
        return Ok(Some(Zeroizing::new(p.into_bytes())));
    }
    Ok(None)
}

/// Password from stdin or E8_PASSWORD (for scripts and apps) or an interactive prompt
/// that does not echo. Never from a command-line argument: those are visible to other
/// users. In JSON mode nothing is asked: no password is the error `password_needed`.
fn read_password(confirm: bool) -> Result<Zeroizing<Vec<u8>>> {
    if let Some(p) = given_password()? {
        return Ok(p);
    }
    if events::json() {
        return Err(events::NeedPassword.into());
    }
    let ask = |prompt: &str| {
        rpassword::prompt_password(prompt)
            .map(Zeroizing::new)
            .map_err(|e| anyhow::anyhow!("cannot ask for a password ({e}); run in a terminal or set {PASSWORD_ENV}"))
    };
    let p = ask("Password: ")?;
    if p.is_empty() {
        bail!("empty password");
    }
    if confirm {
        let again = ask("Repeat password: ")?;
        if *again != *p {
            bail!("passwords do not match");
        }
    }
    Ok(Zeroizing::new(p.as_bytes().to_vec()))
}

/// Ask for a password only if the archive is encrypted.
fn password_for(archive: &Path) -> Result<Option<Zeroizing<Vec<u8>>>> {
    if e8::format::is_encrypted(archive)? { read_password(false).map(Some) } else { Ok(None) }
}

/// On failure, point at `e8 repair` if the file carries repair data.
fn hint_repair<T>(archive: &Path, r: Result<T>) -> Result<T> {
    r.map_err(|e| match repair::read_meta(archive) {
        Ok(Some(_)) => e.context(format!("archive has repair data: try `e8 repair {}`", archive.display())),
        _ => e,
    })
}

fn report_line(r: &repair::Report) -> String {
    let m = &r.meta;
    format!(
        "{} of {} archive shards damaged, {} of {} parity shards damaged (can rebuild up to {} shards of {})",
        r.bad_data.len(),
        m.data,
        r.bad_parity.len(),
        m.parity,
        m.parity,
        human(m.shard_bytes)
    )
}

/// Extract / test / list any supported format. Foreign archives ask for a password
/// only when they turn out to be encrypted.
fn read_any(archive: &Path, action: Action, dest: Option<&Path>, jobs: usize, choice: &unpack::Choice) -> Result<unpack::ExtractStats> {
    let fmt = foreign::detect(archive).unwrap_or(Format::E8); // e8 gives the precise error
    if fmt == Format::E8 {
        let pw = password_for(archive)?;
        let pw = pw.as_deref().map(|v| v.as_slice());
        return hint_repair(
            archive,
            match action {
                Action::Extract => unpack::extract_with(archive, dest, jobs, pw, choice),
                Action::Test => unpack::extract(archive, None, jobs, pw),
                Action::List => unpack::list(archive, pw).map(|_| Default::default()),
            },
        );
    }
    // (stdin is read only once a password turns out to be needed: an app may pass
    // --password-stdin with nothing on it for an archive that has none)
    let stdin = SOURCES.get().is_some_and(|s| s.0);
    let mut pw = if stdin { None } else { given_password()? };
    loop {
        match foreign::read_with(archive, fmt, action, dest, pw.as_deref().map(|v| v.as_slice()), jobs, choice) {
            Err(e) if pw.is_none() && e.downcast_ref::<foreign::NeedPassword>().is_some() => pw = Some(read_password(false)?),
            r => return r.with_context(|| format!("{} ({})", archive.display(), fmt.name())),
        }
    }
}

fn main() -> Result<()> {
    // before any other thread exists: Ctrl-C removes a half-written archive and
    // half-extracted files (and so does SIGTERM, which is how an app stops a run)
    e8::cleanup::on_interrupt();
    let cli = Cli::parse();
    events::set_json(cli.json);
    let _ = SOURCES.set((cli.password_stdin, cli.json));
    let (op, archive) = match &cli.cmd {
        Cmd::Create { output, .. } => ("create", output.clone()),
        Cmd::Protect { archive, .. } => ("protect", archive.clone()),
        Cmd::Repair { archive, .. } => ("repair", archive.clone()),
        Cmd::Extract { archive, .. } => ("extract", archive.clone()),
        Cmd::List { archive } => ("list", archive.clone()),
        Cmd::Test { archive } => ("test", archive.clone()),
    };
    let reporter = cli.json.then(|| {
        events::emit(&format!("{{\"event\":\"start\",\"op\":\"{op}\"}}"));
        Reporter::start()
    });
    let r = run(cli);
    if let Some(rep) = reporter {
        rep.stop();
        match &r {
            Ok(fields) => events::emit(&format!("{{\"event\":\"done\",\"op\":\"{op}\"{fields}}}")),
            Err(e) => {
                let read = if op == "create" { Op::Write } else { Op::Read };
                let code = events::code(e, read);
                let repairable = code == "damaged" && op != "create" && matches!(repair::read_meta(&archive), Ok(Some(_)));
                events::emit(&format!(
                    "{{\"event\":\"error\",\"op\":\"{op}\",\"code\":\"{code}\",\"message\":{},\"repairable\":{repairable}}}",
                    events::quote(format!("{e:#}").as_bytes())
                ));
            }
        }
    }
    if r.is_err() {
        // (work that Ctrl-C stopped fails: let the cleanup finish and end the program)
        e8::cleanup::wait_if_interrupted();
    }
    r.map(|_| ())
}

/// Sends progress lines while a run works (JSON mode): at most ten a second, and only
/// when something changed.
struct Reporter {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl Reporter {
    fn start() -> Reporter {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut last = (u64::MAX, u64::MAX);
            loop {
                let now = events::progress();
                if now != last && (now.0 > 0 || now.1 > 0) {
                    events::emit(&format!("{{\"event\":\"progress\",\"done\":{},\"total\":{}}}", now.0, now.1));
                    last = now;
                }
                if s.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                std::thread::park_timeout(std::time::Duration::from_millis(100));
            }
        });
        Reporter { stop, thread }
    }

    /// Send the last count and end.
    fn stop(self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.thread.thread().unpark();
        let _ = self.thread.join();
    }
}

/// Paths as `e8 list` shows them: no leading `./`, no trailing `/`.
fn chosen(only: &[PathBuf]) -> Vec<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    only.iter()
        .map(|p| {
            let mut b = p.as_os_str().as_bytes();
            while let Some(r) = b.strip_prefix(b"./") {
                b = r;
            }
            while let Some(r) = b.strip_suffix(b"/") {
                b = r;
            }
            b.to_vec()
        })
        // ("." is everything)
        .filter(|b| !b.is_empty() && b != b".")
        .collect()
}

/// Run the command. Returns the fields of the JSON `done` line (`,"key":value...`).
fn run(cli: Cli) -> Result<String> {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    // (each writer keeps within a memory budget of its own, whatever the thread count)
    let jobs = cli.jobs.unwrap_or(cores).max(1);
    rayon::ThreadPoolBuilder::new().num_threads(jobs).build_global()?;
    let t = Instant::now();
    let secs = |t: Instant| format!(",\"seconds\":{:.3}", t.elapsed().as_secs_f64());
    Ok(match cli.cmd {
        Cmd::Create { output, inputs, mode, block_mb, verbose, password, repair: rec } => {
            let fmt = foreign::output_format(&output)?;
            let password = if password { Some(read_password(true)?) } else { None };
            if fmt != Format::E8 {
                anyhow::ensure!(rec.is_none(), "repair data (-r) is only available for .e8 archives");
                if password.is_some() && fmt == Format::Zip {
                    eprintln!("note: zip encryption hides file contents but not file names; use .e8 or .7z to hide names too");
                }
                let s = foreign::create(&output, &inputs, fmt, mode, jobs, password.as_deref().map(|v| v.as_slice()))?;
                eprintln!("{} files, {} dirs, {} symlinks ({})", s.files, s.dirs, s.symlinks, fmt.name());
                eprintln!(
                    "{} -> {} ({:.2}%) in {:.2}s",
                    mb(s.input_bytes),
                    mb(s.output_bytes),
                    100.0 * s.output_bytes as f64 / s.input_bytes.max(1) as f64,
                    t.elapsed().as_secs_f64()
                );
                return Ok(format!(
                    ",\"files\":{},\"dirs\":{},\"symlinks\":{},\"bytes\":{},\"packed\":{}{}",
                    s.files, s.dirs, s.symlinks, s.input_bytes, s.output_bytes, secs(t)
                ));
            }
            let opts = pack::PackOptions { mode, jobs, block_size: block_mb.map(|m| (m as usize) << 20), verbose, password };
            let s = pack::pack(&output, &inputs, &opts)?;
            eprintln!(
                "{} files ({} duplicates, {} deduped), {} dirs, {} symlinks",
                s.files, s.dup_files, mb(s.dup_bytes), s.dirs, s.symlinks
            );
            eprintln!(
                "{} -> {} ({:.2}%) in {:.2}s",
                mb(s.input_bytes),
                mb(s.output_bytes),
                100.0 * s.output_bytes as f64 / s.input_bytes.max(1) as f64,
                t.elapsed().as_secs_f64()
            );
            let mut repair_bytes = 0;
            if let Some(pct) = rec {
                let m = repair::protect(&output, pct)?;
                repair_bytes = m.repair_bytes();
                eprintln!("repair data: +{} ({pct}%, rebuilds up to {} of damage)", human(m.repair_bytes()), human(m.parity as u64 * m.shard_bytes));
            }
            format!(
                ",\"files\":{},\"dirs\":{},\"symlinks\":{},\"duplicates\":{},\"bytes\":{},\"packed\":{},\"repair_bytes\":{repair_bytes}{}",
                s.files, s.dirs, s.symlinks, s.dup_files, s.input_bytes, s.output_bytes, secs(t)
            )
        }
        Cmd::Protect { archive, repair: pct } => {
            let m = repair::protect(&archive, pct)?;
            eprintln!(
                "repair data: +{} ({pct}%, rebuilds up to {} of damage) in {:.2}s",
                human(m.repair_bytes()),
                human(m.parity as u64 * m.shard_bytes),
                t.elapsed().as_secs_f64()
            );
            format!(",\"repair_bytes\":{},\"rebuilds_bytes\":{}{}", m.repair_bytes(), m.parity as u64 * m.shard_bytes, secs(t))
        }
        Cmd::Repair { archive, check } => {
            let r = if check { repair::check(&archive)? } else { repair::repair(&archive)? };
            let fields = format!(
                ",\"damaged_shards\":{},\"damaged_parity\":{},\"repairable\":{},\"repaired\":{}{}",
                r.bad_data.len(),
                r.bad_parity.len(),
                r.repairable(),
                !check && !r.is_clean(),
                secs(t)
            );
            if r.is_clean() {
                eprintln!("OK: no damage found");
            } else if check {
                eprintln!("{}", report_line(&r));
                // (a check that finds damage reports it as a result, not a failure)
                if !events::json() {
                    if r.repairable() {
                        bail!("archive is damaged but repairable: run `e8 repair {}`", archive.display());
                    }
                    bail!("archive is damaged beyond what the repair data can fix");
                }
            } else {
                eprintln!("{}", report_line(&r));
                eprintln!("repaired in {:.2}s", t.elapsed().as_secs_f64());
            }
            fields
        }
        Cmd::Extract { archive, dir, only, existing } => {
            let choice = unpack::Choice { only: chosen(&only), existing };
            let s = read_any(&archive, Action::Extract, Some(&dir), jobs, &choice)?;
            eprintln!("extracted {} files, {} in {:.2}s", s.files, mb(s.bytes), t.elapsed().as_secs_f64());
            if s.skipped > 0 {
                eprintln!("left {} already there as they were", s.skipped);
            }
            format!(",\"files\":{},\"bytes\":{},\"skipped\":{}{}", s.files, s.bytes, s.skipped, secs(t))
        }
        Cmd::List { archive } => {
            read_any(&archive, Action::List, None, jobs, &Default::default())?;
            String::new()
        }
        Cmd::Test { archive } => {
            let s = read_any(&archive, Action::Test, None, jobs, &Default::default())?;
            eprintln!("OK: {} files, {} verified in {:.2}s", s.files, mb(s.bytes), t.elapsed().as_secs_f64());
            format!(",\"files\":{},\"bytes\":{}{}", s.files, s.bytes, secs(t))
        }
    })
}
