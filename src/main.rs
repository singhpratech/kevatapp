//! Kevat — fast, resumable copy/move to external drives.
//!
//! One binary, two fronts: with arguments it is the CLI below; with none (and the
//! `gui` feature) it opens the window in `gui/`. Compression and adaptive write
//! concurrency are still later milestones.

// The kevatw.exe build: same source, GUI subsystem, so launching from Explorer or the
// Start Menu opens no console window. The plain build stays console-subsystem so the
// CLI keeps working pipes, redirection and exit codes. Rationale in Cargo.toml at the
// `windows-subsystem` feature. On non-Windows targets the attribute is compiled out.
#![cfg_attr(all(windows, feature = "windows-subsystem"), windows_subsystem = "windows")]

mod engine;
#[cfg(feature = "gui")]
mod gui;
mod journal;
mod scan;

use std::path::PathBuf;
use std::process::ExitCode;

use engine::Options;
use journal::Mode;

// concat!/env! so the help text cannot drift from the crate version the way a
// hand-written "0.1.0" here did.
const USAGE: &str = concat!(
    "kevat ",
    env!("CARGO_PKG_VERSION"),
    " — fast, resumable copy/move to external drives

USAGE:
    kevat <SRC> <DEST> [OPTIONS]

OPTIONS:
        --move          Delete each source file after its copy is verified and recorded
        --verify        Read the destination back and compare hashes (default on for --move)
        --no-verify     Disable the verify pass, including for --move
        --paranoid      Re-hash already-completed files instead of trusting size+mtime
        --exists=WHAT   When a destination file exists and differs: replace (default),
                        keep, or fail
        --skip-caches   Leave out rebuildable app-cache folders (AppData, node_modules,
                        .cache, __pycache__ and similar) — often ~90% of a user
                        profile's file count and the slowest part of the copy
        --skip-cloud    Leave out cloud-sync folders (OneDrive*, Dropbox*,
                        Google Drive*, iCloud*) — they already live on their
                        service's servers
        --exclude=NAME  Leave out every folder or file with this exact name, anywhere
                        in the tree (case-insensitive; repeatable)
        --start-over    Copy everything again when nothing an earlier run copied is at
                        DEST (otherwise refused: the drive is probably not mounted)
        --no-space-check
                        Start even if DEST looks too small — for a compressing
                        filesystem, where the free space understates what fits
        --dry-run       Report what would happen; write nothing
    -h, --help          Show this help
    -V, --version       Show version

EXAMPLES:
    kevat ~/Photos /media/usb            copy a folder onto a drive
    kevat ~/Photos /media/usb --move     move it, deleting originals only once proven
    kevat ~/Photos /media/usb --dry-run  report what would happen, write nothing

EXIT CODES:
    0  everything asked for was done
    1  something failed or was refused, or the drive filled up or went away
    2  the arguments could not be understood
    130  stopped with Ctrl-C

Resume is automatic: run the same command again after an interruption.
"
);

#[derive(Default)]
struct Args {
    src: Option<PathBuf>,
    dst: Option<PathBuf>,
    r#move: bool,
    verify: Option<bool>,
    paranoid: bool,
    dry_run: bool,
    on_exists: engine::OnExists,
    skip_caches: bool,
    skip_cloud: bool,
    exclude: Vec<String>,
    start_over: bool,
    no_space_check: bool,
}

fn parse() -> Result<Args, String> {
    let mut a = Args::default();
    let mut positional = Vec::new();
    // As the OS gave them: a path need not be valid UTF-8, and `env::args` panics on one
    // that is not.
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else {
            if arg.to_string_lossy().starts_with('-') {
                return Err(format!("unknown option: {}", arg.to_string_lossy()));
            }
            positional.push(PathBuf::from(arg));
            continue;
        };
        match text {
            // Everything after `--` is a path, so a folder named `-foo` can be copied.
            "--" => {
                positional.extend(args.by_ref().map(PathBuf::from));
                break;
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("kevat {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--move" => a.r#move = true,
            "--verify" => a.verify = Some(true),
            "--no-verify" => a.verify = Some(false),
            "--paranoid" => a.paranoid = true,
            v if v.starts_with("--exists=") => {
                a.on_exists = match &v["--exists=".len()..] {
                    "replace" => engine::OnExists::Replace,
                    "keep" => engine::OnExists::Keep,
                    "fail" => engine::OnExists::Fail,
                    other => {
                        return Err(format!(
                            "--exists must be replace, keep or fail (got {other:?})"
                        ))
                    }
                }
            }
            "--skip-caches" => a.skip_caches = true,
            "--skip-cloud" => a.skip_cloud = true,
            v if v.starts_with("--exclude=") => {
                let name = &v["--exclude=".len()..];
                if name.is_empty() {
                    return Err("--exclude needs a name (--exclude=node_modules)".into());
                }
                a.exclude.push(name.to_string());
            }
            "--start-over" => a.start_over = true,
            "--no-space-check" => a.no_space_check = true,
            "--dry-run" => a.dry_run = true,
            s if s.starts_with('-') => return Err(format!("unknown option: {s}")),
            s => positional.push(PathBuf::from(s)),
        }
    }
    let mut it = positional.into_iter();
    a.src = it.next();
    a.dst = it.next();
    if let Some(extra) = it.next() {
        return Err(format!("unexpected argument: {}", extra.display()));
    }
    Ok(a)
}

/// Is stderr a terminal? Progress redraws belong on a screen, never in a log file or a
/// pipe. `std::io::IsTerminal` is stable since 1.70; this crate targets 1.77.
fn is_terminal_stderr() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal()
}

fn human(bytes: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", bytes, U[0])
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Set by Ctrl-C / SIGTERM (and the console close event on Windows). The engine polls
/// it between chunks, writes a checkpoint and stops cleanly — the same path the GUI's
/// Stop button takes — instead of dying mid-write with a half-painted progress line
/// and no word about how to resume.
static CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
fn install_stop_handler() {
    extern "C" fn on_signal(sig: libc::c_int) {
        // Stopping waits for the drive to take what it was given, which on a struggling
        // one can be minutes. A second signal quits on the spot — the same as a power cut,
        // which is the case the journal exists for. `write` and `_exit` are both safe here.
        if CANCEL.swap(true, std::sync::atomic::Ordering::Relaxed) {
            unsafe { libc::_exit(130) };
        }
        if sig == libc::SIGINT {
            const MSG: &[u8] = b"\n  stopping at a safe point - Ctrl-C again to quit now (also safe)\n";
            unsafe { libc::write(2, MSG.as_ptr().cast(), MSG.len()) };
        }
    }
    unsafe {
        libc::signal(libc::SIGINT, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
    }
}

#[cfg(windows)]
fn install_stop_handler() {
    use windows_sys::Win32::Foundation::BOOL;
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe extern "system" fn on_ctrl(_: u32) -> BOOL {
        // The second time, decline it: Windows then ends the process, as Ctrl-C does.
        !CANCEL.swap(true, std::sync::atomic::Ordering::Relaxed) as BOOL
    }
    unsafe {
        SetConsoleCtrlHandler(Some(on_ctrl), 1);
    }
}

#[cfg(not(any(unix, windows)))]
fn install_stop_handler() {}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("kevat: {e}\n");
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    // No arguments and a GUI build: open the window. With arguments it stays a CLI,
    // so one binary serves both without a flag to remember.
    #[cfg(feature = "gui")]
    if args.src.is_none() && args.dst.is_none() {
        return match gui::launch() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("kevat: {e}");
                ExitCode::from(1)
            }
        };
    }

    let (Some(src), Some(dst)) = (args.src, args.dst) else {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    };

    if !src.exists() {
        eprintln!("kevat: source does not exist: {}", src.display());
        return ExitCode::from(2);
    }

    let mode = if args.r#move { Mode::Move } else { Mode::Copy };
    // Verify defaults on for move, off for copy: a move deletes originals, so it must
    // only ever act on proven bytes.
    let verify = args.verify.unwrap_or(mode == Mode::Move);
    let opts = Options {
        mode,
        job_tag: None,
        verify,
        paranoid: args.paranoid,
        start_over: args.start_over,
        dry_run: args.dry_run,
        on_exists: args.on_exists,
        selection: Vec::new(),
        skip_caches: args.skip_caches,
        skip_cloud: args.skip_cloud,
    };

    let mut filter =
        if args.skip_caches { scan::Filter::caches() } else { scan::Filter::none() };
    if args.skip_cloud {
        for c in scan::CLOUD_PREFIXES {
            filter.add_prefix(c);
        }
    }
    for name in &args.exclude {
        filter.add(name);
    }
    let m = match scan::scan_with(&src, &filter) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("kevat: cannot scan {}: {e}", src.display());
            return ExitCode::from(1);
        }
    };
    println!(
        "{} file(s), {} to {}",
        m.file_count(),
        human(m.total_bytes),
        dst.display()
    );
    for (p, why) in &m.skipped {
        eprintln!("kevat: skipping {}: {}", p.display(), why);
    }
    // Chosen exclusions, stated so "why is folder X not on the drive?" has an answer
    // in the output. Capped: a profile can match the cache rule hundreds of times.
    if !m.excluded.is_empty() {
        println!("left out by --skip-caches/--exclude ({}):", m.excluded.len());
        for p in m.excluded.iter().take(20) {
            println!("  {}", p.display());
        }
        if m.excluded.len() > 20 {
            println!("  … and {} more", m.excluded.len() - 20);
        }
    }
    // A scan that found nothing *because everything was skipped* must not exit 0: a
    // script chaining `kevat "$f" "$d" && rm "$f"` reads 0 as "the data is safely
    // across". A genuinely empty tree (nothing skipped) stays a success, and a dry
    // run still gets its report.
    if m.file_count() == 0 && !m.skipped.is_empty() && !opts.dry_run {
        eprintln!("kevat: nothing copied — every entry was skipped");
        return ExitCode::from(1);
    }

    // Find out now, not three hours in.
    if !opts.dry_run && !args.no_space_check {
        if let Some((needed, free)) = engine::shortfall(&dst, &m, opts.on_exists) {
            eprintln!(
                "kevat: not enough room: {} still to copy, {} free at {} — nothing was written \
                 (--no-space-check starts anyway)",
                human(needed),
                human(free),
                dst.display()
            );
            return ExitCode::from(1);
        }
    }

    // Never overwrite silently: say how many destination files will be replaced before
    // a byte moves. --exists=keep or =fail change what happens; this only makes the
    // default visible.
    if !opts.dry_run && opts.on_exists == engine::OnExists::Replace {
        let clashes = engine::conflicts(&dst, &m);
        if !clashes.is_empty() {
            eprintln!(
                "kevat: {} file(s) already at the destination differ and will be replaced \
                 (use --exists=keep to leave them)",
                clashes.len()
            );
        }
    }

    // A live line on stderr while it works. Without it the CLI printed the scan line
    // and then nothing — possibly for hours — which reads as a hang on exactly the
    // long transfers this tool is for. stderr so `kevat … > list.txt` stays clean, and
    // only when stderr is a terminal so logs and pipes are not filled with redraws.
    let tty = is_terminal_stderr();
    let total = m.total_bytes;
    let started = std::time::Instant::now();
    // `done` moves the percentage; only `fresh`, written by this run, makes the speed. A
    // resume that skipped 200 GB in a second used to announce 200 GB/s.
    let (mut done, mut fresh) = (0u64, 0u64);
    let mut last_paint = std::time::Instant::now();
    let mut painted = false;
    let mut eta_note = String::new();
    let mut err_note = String::new();
    let mut on_progress = |p: engine::Progress| {
        if !tty {
            return;
        }
        match p {
            engine::Progress::Bytes(n) => {
                done += n;
                fresh += n;
            }
            engine::Progress::Skipped(n) => done += n,
            engine::Progress::Checking { bytes, .. } => {
                // Reading a large file back takes as long as writing it did.
                if last_paint.elapsed() >= std::time::Duration::from_millis(100) {
                    last_paint = std::time::Instant::now();
                    eprint!("\r\x1b[K  checking what is on the drive  {}", human(bytes));
                    painted = true;
                }
                return;
            }
            engine::Progress::Dirs { done, total } => {
                // Folder creation moves no file bytes; without its own line, a big
                // tree on a slow drive reads as a hang before the first byte.
                if last_paint.elapsed() >= std::time::Duration::from_millis(100) {
                    last_paint = std::time::Instant::now();
                    eprint!("\r\x1b[K  creating folders  {done} / {total}");
                    painted = true;
                }
                return;
            }
            engine::Progress::Eta { seconds, small_left, small_secs, .. } => {
                eta_note = match seconds {
                    Some(s) if s >= 3600 => format!("  about {} h {} m left", s / 3600, (s % 3600 + 30) / 60),
                    Some(s) if s >= 60 => format!("  about {} m left", (s + 30) / 60),
                    Some(_) => "  under a minute left".to_string(),
                    None => String::new(),
                };
                // Name the culprit when it is the small files: the MB/s beside it looks
                // like a fault, and the fix (--skip-caches) is a flag away.
                if let (Some(t), Some(s)) = (seconds, small_secs) {
                    if s > 600 && s * 2 > t && small_left > 10_000 {
                        eta_note.push_str(&format!("  ({small_left} small files are most of it)"));
                    }
                }
                return;
            }
            engine::Progress::Errors { total } => {
                // Live, because 24,000 failures must build up in view during the run,
                // not ambush the user in the final report.
                err_note = format!("  · {total} couldn't be read");
                return;
            }
            engine::Progress::DeletePhase { total } => {
                eprint!("\r\x1b[K  removing originals ({total})\n");
                painted = false;
                return;
            }
            _ => return,
        }
        if last_paint.elapsed() < std::time::Duration::from_millis(100) {
            return;
        }
        last_paint = std::time::Instant::now();
        let secs = started.elapsed().as_secs_f64();
        let rate = if secs > 0.0 { fresh as f64 / secs } else { 0.0 };
        let pct = if total > 0 { (done * 100 / total).min(100) } else { 0 };
        eprint!(
            "\r\x1b[K  {pct:3}%  {} / {}  {:.0} MiB/s{eta_note}{err_note}",
            human(done),
            human(total),
            rate / (1024.0 * 1024.0)
        );
        painted = true;
    };
    install_stop_handler();
    let result = engine::run_with(
        &src,
        &dst,
        &m,
        &opts,
        &CANCEL,
        &mut on_progress,
    );
    if painted {
        eprint!("\r\x1b[K");
    }

    match result {
        Ok(s) => {
            if opts.dry_run {
                return ExitCode::SUCCESS;
            }
            let rate = if s.elapsed_secs > 0.0 {
                s.bytes_written as f64 / s.elapsed_secs / (1024.0 * 1024.0)
            } else {
                0.0
            };
            println!(
                "copied {} file(s), skipped {}, {} in {:.2}s ({:.1} MiB/s)",
                s.files_copied,
                s.files_skipped,
                human(s.bytes_written),
                s.elapsed_secs,
                rate
            );
            if s.files_verified > 0 {
                println!("verified {} file(s)", s.files_verified);
            }
            if s.links_copied > 0 {
                println!("recreated {} symbolic link(s)", s.links_copied);
            }
            if s.sources_deleted > 0 {
                if s.dirs_removed > 0 {
                    println!(
                        "removed {} source file(s) and {} empty folder(s)",
                        s.sources_deleted, s.dirs_removed
                    );
                } else {
                    println!("removed {} source file(s)", s.sources_deleted);
                }
            }
            if let Some(why) = s.halted {
                let what = match why {
                    engine::Halt::Gone => "the drive went away. Reconnect it",
                    engine::Halt::SourceGone => "the place the originals are on went away. Reconnect it",
                    engine::Halt::Full => "the drive is full. Free some space on it",
                    engine::Halt::ReadOnly => {
                        "the drive turned read-only, often a sign it needs a filesystem check. \
                         Fix that"
                    }
                    engine::Halt::Failing => {
                        "the drive is reporting read or write errors. Check its cable and health"
                    }
                };
                eprintln!(
                    "kevat: stopped at {}: {what}, then run the same command again to continue.{}",
                    dst.display(),
                    if mode == Mode::Move && s.sources_deleted == 0 {
                        " No original was deleted."
                    } else {
                        ""
                    }
                );
            }
            if s.stopped {
                eprintln!("kevat: stopped — run the same command again to resume where it left off");
                return ExitCode::from(130);
            }
            if !s.errors.is_empty() {
                eprintln!("\n{} error(s):", s.errors.len());
                for (p, e) in &s.errors {
                    eprintln!("  {}: {e}", p.display());
                }
                return ExitCode::from(1);
            }
            if s.halted.is_some() {
                return ExitCode::from(1);
            }
            if !s.links_unsupported.is_empty() {
                eprintln!(
                    "kevat: {} symbolic link(s) could not be created — this drive's filesystem \
                     has no symbolic links:",
                    s.links_unsupported.len()
                );
                for p in s.links_unsupported.iter().take(20) {
                    eprintln!("  {}", p.display());
                }
                if s.links_unsupported.len() > 20 {
                    eprintln!("  …and {} more", s.links_unsupported.len() - 20);
                }
                return ExitCode::from(1);
            }
            // Exit 0 promises "everything asked for was done". Entries the scan could
            // not take — symbolic links, sockets, device files — were not done, and a
            // `kevat src dst && rm -rf src` must not read a run that dropped every
            // symlink as a success.
            if !m.skipped.is_empty() {
                eprintln!(
                    "kevat: {} entr{} not copied (listed above as \"skipping\") — \
                     the rest is complete",
                    m.skipped.len(),
                    if m.skipped.len() == 1 { "y was" } else { "ies were" }
                );
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kevat: {e}");
            ExitCode::from(1)
        }
    }
}
