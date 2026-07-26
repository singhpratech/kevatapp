//! The copy engine. v0.1 is the raw (uncompressed) path: one reader thread and one
//! writer thread joined by a bounded channel, which is the correct shape for a rotational
//! USB disk. Adaptive write queue depth and the compression workers land in v0.2.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::thread;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::{xxh3_64, Xxh3};

use crate::journal::{self, Journal, Mode, Record, ResumeState};
use crate::scan::{self, Manifest};

pub const CHUNK: usize = 8 * 1024 * 1024;
/// Depth of the bounded ring. Blocking on a full channel *is* the backpressure.
const RING: usize = 4;
/// Distance between checkpoints for a large file in flight.
const CHECKPOINT_EVERY: u64 = 64 * 1024 * 1024;
/// In-progress outputs carry this suffix and are renamed on completion, so a yanked
/// drive leaves unambiguous evidence of what finished.
pub const PART_SUFFIX: &str = ".kpart";

/// What to do when the destination already holds a file that differs from the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnExists {
    #[default]
    /// Write the source over it. The historical behaviour, and still the default for a
    /// backup — but never silently: both front ends state the count first.
    Replace,
    /// Leave the destination file alone and count it as skipped.
    Keep,
    /// Refuse the whole transfer before byte zero, naming the count.
    Fail,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub mode: Mode,
    /// Policy for destination files that already exist and differ from the source.
    /// Without this the answer was always "replace", with no mention anywhere — so a
    /// destination holding a *newer* edit was clobbered by an older source and the run
    /// reported success.
    pub on_exists: OnExists,
    /// Distinguishes jobs that share a source path — a multi-selection keys on the
    /// folder holding the chosen items, so the selection itself must enter the journal
    /// key or two different selections from one folder would collide. `None` for an
    /// ordinary whole-folder or single-file transfer.
    pub job_tag: Option<String>,
    pub verify: bool,
    pub paranoid: bool,
    /// Copy everything again when none of the files an earlier run finished are at the
    /// destination. Without it that is refused: the likely cause is a drive that is not
    /// mounted, and going ahead would fill the disk underneath its mount point.
    pub start_over: bool,
    pub dry_run: bool,
    /// Recorded into the journal's session line so a resume can reproduce the same
    /// job: the multi-selection names (empty = whole folder) and the scan-filter
    /// choices the manifest was built with. The engine itself never filters by these —
    /// the manifest it receives is already filtered; these are the resume contract.
    pub selection: Vec<String>,
    pub skip_caches: bool,
    pub skip_cloud: bool,
}

/// Why a transfer ended early through no fault of any one file: something happened to the
/// destination drive. Every remaining file would fail the same way — or worse, succeed
/// somewhere else — so the run stops, says so once, and resumes from the same command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Halt {
    /// Unplugged or unmounted, or another volume now sits at the same path.
    Gone,
    Full,
    ReadOnly,
    /// Still connected, but reporting I/O errors.
    Failing,
    /// The place the files are being copied *from* went away.
    SourceGone,
}

#[derive(Debug, Default)]
pub struct Summary {
    pub halted: Option<Halt>,
    /// True only when the copy loop actually broke early on a cancel. Re-reading the
    /// cancel flag after the loop cannot tell that apart from Stop pressed during the
    /// last file, which marked a fully finished transfer "stopped — resumable".
    pub stopped: bool,
    pub files_copied: usize,
    pub files_skipped: usize,
    /// Destination files left untouched because they existed and differed.
    pub kept_existing: usize,
    pub files_verified: usize,
    pub bytes_written: u64,
    pub sources_deleted: usize,
    /// Move mode: source folders left empty by the deletions and removed.
    pub dirs_removed: usize,
    /// Symbolic links recreated (or found already correct) at the destination.
    pub links_copied: usize,
    /// Symbolic links the destination filesystem refused to hold (FAT, exFAT). Not
    /// errors — the run cannot do better on that drive — but not done either, so the
    /// CLI exits non-zero and the GUI lists them.
    pub links_unsupported: Vec<PathBuf>,
    pub elapsed_secs: f64,
    pub errors: Vec<(PathBuf, String)>,
}

/// Whether any of this file is there, finished or part-way.
pub fn begun_at(final_path: &Path) -> bool {
    final_path.exists() || part_path(final_path).exists()
}

fn part_path(final_path: &Path) -> PathBuf {
    // NAME_MAX is 255 bytes on every filesystem that matters; a 250-byte name is
    // legal everywhere and `name.kpart` is not. Those files failed identically on
    // every run. Stage them under a short sibling name derived from the final name —
    // deterministic, so a resume finds the same .kpart.
    const NAME_MAX: usize = 255;
    let name = final_path.file_name().map(|n| n.to_string_lossy().into_owned());
    if let Some(name) = name {
        if name.len() + PART_SUFFIX.len() > NAME_MAX {
            let h = xxh3_64(name.as_bytes());
            return final_path.with_file_name(format!(".{h:016x}{PART_SUFFIX}"));
        }
    }
    let mut s = final_path.as_os_str().to_os_string();
    s.push(PART_SUFFIX);
    PathBuf::from(s)
}

/// Windows: `rename` over a READONLY target and `remove_file` on a READONLY source
/// both fail with access denied — git's loose objects, anything copied off optical
/// media, many OneDrive items. Clear the attribute and let the caller retry once.
/// Elsewhere a no-op: permission bits are not an attribute to be cleared.
fn clear_readonly(p: &Path) -> bool {
    #[cfg(windows)]
    {
        if let Ok(md) = fs::metadata(p) {
            let mut perm = md.permissions();
            if perm.readonly() {
                perm.set_readonly(false);
                return fs::set_permissions(p, perm).is_ok();
            }
        }
        false
    }
    #[cfg(not(windows))]
    {
        let _ = p;
        false
    }
}

fn rename_over(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && clear_readonly(to) => {
            fs::rename(from, to)
        }
        r => r,
    }
}

fn remove_source(p: &Path) -> io::Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && clear_readonly(p) => {
            fs::remove_file(p)
        }
        r => r,
    }
}

/// A source that changed while it was being copied is not proven at the destination:
/// the bytes written are some prefix of some version of it. Re-stat at nanosecond
/// precision (the same identity the checkpoint gate uses) and refuse to call it done.
/// A file growing under an appending writer used to be copied short and reported as
/// complete with exit 0.
fn check_unchanged(src: &Path, size: u64, mtime_ns: i64, read: u64) -> io::Result<()> {
    let md = fs::metadata(src)?;
    if md.len() != size || scan::mtime_ns_of(&md) != mtime_ns || read != size {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!(
                "changed while it was being copied ({} → {} bytes) — run again once it is still",
                size,
                md.len()
            ),
        ));
    }
    Ok(())
}

/// A destination spelled with a trailing separator — `outdir/` — is an explicit
/// promise that the destination is a directory, honoured even before it exists.
/// Without this, a file source resolved `outdir/` to the *file* path `outdir/` and
/// the copy failed with a bare "No such file or directory" naming no path at all.
fn spelled_as_dir(p: &Path) -> bool {
    let s = p.to_string_lossy();
    s.ends_with('/') || (cfg!(windows) && s.ends_with('\\'))
}

/// A file fully written under its staging name.
struct Held {
    rel: String,
    size: u64,
    mtime: i64,
    mtime_ns: i64,
    path: PathBuf,
    part: PathBuf,
    /// The staging file's identity, for the alias guard in the copy loop.
    id: Option<(u64, u64)>,
    copied: Copied,
}

/// Files waiting to be flushed together. None of them has its final name yet: a file that
/// looks finished on the drive always is, whatever happens to the cable. They used to be
/// renamed first and flushed after, and a drive that failed in between left copies with the
/// right name, size and date and the wrong contents, which the next run took for done.
struct Batch {
    held: Vec<Held>,
    bytes: u64,
    since: std::time::Instant,
}

impl Batch {
    fn new() -> Self {
        Batch { held: Vec::new(), bytes: 0, since: std::time::Instant::now() }
    }

    fn push(&mut self, h: Held) {
        self.bytes += h.size;
        self.held.push(h);
    }

    fn due(&self) -> bool {
        self.held.len() >= journal::BATCH_FILES
            || self.bytes >= journal::COMMIT_BYTES
            || self.since.elapsed() >= journal::COMMIT_INTERVAL
    }
}

/// What `settle` keeps account of for the rest of the run.
#[derive(Default)]
struct Placed {
    /// Files whose copy is proven, and the hash it must have — the only ones a move may
    /// delete an original for.
    proven: std::collections::HashMap<String, String>,
    /// Files written or accepted by this run, by filesystem identity — see `file_id`. A
    /// second one landing on any of these is a name the volume folds onto a file already
    /// placed; copying it would overwrite that file under another name, and a move would
    /// then delete both originals.
    landed: std::collections::HashMap<(u64, u64), String>,
}

/// Finish a batch: flush it, check it if asked, give each file its final name, record it.
/// In that order. `Err` only for the journal, without which nothing can go on.
#[allow(clippy::too_many_arguments)]
fn settle(
    batch: &mut Batch,
    verify: bool,
    volume: &Volume,
    jr: &mut Journal,
    cancel: &AtomicBool,
    placed: &mut Placed,
    sum: &mut Summary,
    on: &mut dyn FnMut(Progress),
) -> io::Result<()> {
    let mut held = std::mem::replace(batch, Batch::new()).held;
    if sum.halted == Some(Halt::Gone) {
        return Ok(()); // there is no drive to finish them on
    }
    let files: Vec<File> = held.iter_mut().filter_map(|h| h.copied.unsynced.take()).collect();
    if let Err(err) = journal::flush(&files) {
        // Nothing vouches for any of them now.
        drop(files);
        sum.halted = sum.halted.or(volume.halt_for(&err)).or(Some(Halt::Failing));
        if volume.present() {
            for h in held.iter().filter(|h| h.size < CHECKPOINT_EVERY) {
                let _ = fs::remove_file(&h.part);
            }
        }
        return Ok(());
    }
    drop(files);

    let mut held = held.into_iter();
    for h in held.by_ref() {
        let rel = PathBuf::from(&h.rel);
        if verify {
            let large = h.size >= CHECKPOINT_EVERY;
            let mut tell = |bytes| {
                if large {
                    on(Progress::Checking { rel: h.rel.clone(), bytes });
                }
            };
            let never = AtomicBool::new(false);
            match read_back(&h.part, if large { cancel } else { &never }, &mut tell) {
                // Stopped while checking. The staging file and its checkpoints stay, so the
                // next run picks up at the last one and checks the file from the start.
                Ok(None) => {
                    sum.stopped = true;
                    return jr.commit();
                }
                Ok(Some(back)) if back == h.copied.hash => sum.files_verified += 1,
                Ok(Some(_)) => {
                    // These bytes are proven wrong, and some may sit below the last
                    // checkpoint: left in place, the next run resumed onto the same bad
                    // prefix and failed identically, forever. The zero checkpoint says the
                    // staging file is gone on purpose.
                    let _ = fs::remove_file(&h.part);
                    jr.append(&Record::Checkpoint {
                        rel: h.rel.clone(),
                        off: 0,
                        span: 0,
                        span_hash: String::new(),
                        src_size: 0,
                        src_mtime: 0,
                    })?;
                    sum.errors
                        .push((rel, "verify failed: destination differs, restarting this file next run".into()));
                    on(Progress::Errors { total: sum.errors.len() });
                    continue;
                }
                Err(err) => {
                    sum.halted = volume.halt_for(&err);
                    if sum.halted.is_some() {
                        break;
                    }
                    sum.errors.push((rel, format!("verify unreadable: {err}")));
                    on(Progress::Errors { total: sum.errors.len() });
                    continue;
                }
            }
        }

        // Asked again here: the file it folds onto may have been in this same batch.
        if let Some(other) = file_id(&h.path).and_then(|id| placed.landed.get(&id)) {
            let _ = fs::remove_file(&h.part);
            sum.errors.push((rel, shares_a_name(other)));
            on(Progress::Errors { total: sum.errors.len() });
            continue;
        }

        // A rename refused (a directory sits where the file should go) is this file's
        // problem, not the run's.
        if let Err(err) = rename_over(&h.part, &h.path) {
            sum.halted = volume.halt_for(&err);
            if sum.halted.is_some() {
                break;
            }
            sum.errors.push((rel, format!("cannot move into place at {}: {err}", h.path.display())));
            on(Progress::Errors { total: sum.errors.len() });
            // Only the structural case refuses identically on every resume, so only that
            // one may discard the staging file. A transient refusal — a Windows sharing
            // violation from an indexer, say — must keep those bytes, or the next run
            // re-copies the whole file for nothing.
            if fs::metadata(&h.path).map_or(false, |m| m.is_dir()) {
                let _ = fs::remove_file(&h.part);
            }
            continue;
        }
        // The drive may have gone in the middle of this one file. If so it is not recorded,
        // and a copy that landed on the disk underneath is taken away again.
        if !volume.present() {
            if volume_id(&h.path).is_some() && volume_id(&h.path) != volume.id {
                let _ = fs::remove_file(&h.path);
            }
            sum.halted = Some(Halt::Gone);
            break;
        }
        // Exact permissions last: a read-only file could not have been resumed or renamed
        // over. The owner can always read it, or a later check would fail.
        set_mode(&h.path, h.copied.mode | 0o400);
        if let Some(id) = file_id(&h.path) {
            placed.landed.insert(id, h.rel.clone());
        }
        let hash = format!("{:032x}", h.copied.hash);
        jr.append(&Record::FileDone {
            rel: h.rel.clone(),
            size: h.size,
            mtime: h.mtime,
            mtime_ns: Some(h.mtime_ns),
            hash: hash.clone(),
        })?;
        sum.files_copied += 1;
        on(Progress::FileDone);
        placed.proven.insert(h.rel, hash);
    }
    if volume.present() {
        for h in held.filter(|h| h.size < CHECKPOINT_EVERY) {
            let _ = fs::remove_file(&h.part);
        }
    }
    jr.commit()
}

fn shares_a_name(other: &str) -> String {
    format!(
        "shares one destination file with {other} on this drive (names the drive treats as \
         the same) — not copied"
    )
}

/// What `copy_file` did.
struct Copied {
    /// xxh3-128 of the source as it was read.
    hash: u128,
    written: u64,
    /// Cancelled part-way, at a durable checkpoint.
    stopped: bool,
    /// A small file's still-open handle, its data not yet flushed: `settle` flushes a
    /// batch of them at once, and only then gives each its final name and its record.
    unsynced: Option<File>,
    /// The source's permission bits.
    mode: u32,
}

/// Which side a copy failed on. A file that cannot be read costs that file; a drive that
/// cannot be written costs the run (see `Halt`); a journal that cannot be written means
/// nothing after it could be resumed.
enum Fault {
    Source(io::Error),
    Dest(io::Error),
    Journal(io::Error),
}

#[cfg(unix)]
fn mode_of(md: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    md.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn mode_of(_md: &fs::Metadata) -> u32 {
    0
}

/// Give `p` these permission bits. Best effort: FAT and exFAT have none to give.
fn set_mode(p: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (p, mode);
}

/// Create a staging file with the source's own permissions from the first byte, so a
/// private key is never readable by others, even while it is being written. The owner can
/// always write it, or an interrupted read-only file could not be resumed.
fn create_part(p: &Path, mode: u32) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(mode | 0o600);
    }
    #[cfg(not(unix))]
    let _ = mode;
    o.open(p)
}

/// Create a destination folder with its source's permissions, leaving one that is already
/// there alone. The owner always keeps full access, or its files could not be written.
fn make_dir(from: &Path, to: &Path) -> io::Result<()> {
    match fs::create_dir(to) {
        Ok(()) => {
            if let Ok(md) = fs::metadata(from) {
                set_mode(to, mode_of(&md) | 0o700);
            }
            Ok(())
        }
        Err(_) if to.is_dir() => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(to),
        Err(e) => Err(e),
    }
}

/// Copy one file.
///
/// `resume_from` is a destination offset already proven durable; the reader still streams
/// the whole source so the full-file hash stays a true hash of the source, while the
/// writer discards everything before the offset. Re-reading the source prefix is cheaper
/// than re-writing it, which is the point.
///
/// Files under `INLINE_MAX` take a different path: read whole, hashed, written, on this
/// thread, with no flush. The threaded path cost ~2 ms per file regardless of size — a
/// thread spawn, an 8 MiB zero-filled buffer and one fdatasync — so a 10k-file tree took
/// 20 s where `cp` takes a tenth of a second, and on a USB HDD the per-file flush alone
/// was far worse. Durability is unchanged: the journal flushes the deferred data before
/// the record that asserts it (J-after-D), in one batched flush per group commit.
///
/// The modification time is set through the handle that did the writing. Windows remembers
/// "the user chose this time" per handle: set through a second one while the first was
/// still open, it was overwritten with the current time when the first closed — so every
/// small file lost its date and was copied again on every later run.
const INLINE_MAX: u64 = 1 << 20;

fn copy_file(
    src: &Path,
    dst_part: &Path,
    resume_from: u64,
    rel: &str,
    jr: &mut Journal,
    cancel: &AtomicBool,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<Copied, Fault> {
    let mut src_file = File::open(src).map_err(Fault::Source)?;
    let md = src_file.metadata().map_err(Fault::Source)?;
    // Nanoseconds, not seconds: the checkpoint's identity check is the splice defense,
    // and a same-size source regenerated within the same second must still fail it.
    let (src_size, src_mtime, mode) = (md.len(), scan::mtime_ns_of(&md), mode_of(&md));
    let stamp = |f: &File| {
        if let Ok(t) = md.modified() {
            let _ = f.set_times(fs::FileTimes::new().set_modified(t));
        }
    };
    let stopped = |written| Copied { hash: 0, written, stopped: true, unsynced: None, mode };

    if src_size < INLINE_MAX && resume_from == 0 {
        if cancel.load(Ordering::Relaxed) {
            return Ok(stopped(0));
        }
        // Sized to the file: the old fixed 8 MiB buffer was zero-filled for every
        // 5-byte file, which was most of the per-file cost.
        let mut buf = Vec::with_capacity(src_size as usize + 1);
        src_file.read_to_end(&mut buf).map_err(Fault::Source)?;
        let mut h = Xxh3::new();
        h.update(&buf);
        let mut out = create_part(dst_part, mode).map_err(Fault::Dest)?;
        out.write_all(&buf).map_err(Fault::Dest)?;
        stamp(&out);
        on_bytes(buf.len() as u64);
        check_unchanged(src, src_size, src_mtime, buf.len() as u64).map_err(Fault::Source)?;
        let written = buf.len() as u64;
        return Ok(Copied { hash: h.digest128(), written, stopped: false, unsynced: Some(out), mode });
    }

    let (tx, rx) = sync_channel::<io::Result<Vec<u8>>>(RING);
    let reader = thread::spawn(move || -> io::Result<u128> {
        let mut f = src_file;
        let mut h = Xxh3::new();
        loop {
            let mut buf = vec![0u8; CHUNK];
            let mut filled = 0;
            // read() may return short; fill the buffer so chunk boundaries stay aligned.
            while filled < CHUNK {
                match f.read(&mut buf[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return Err(io::Error::new(io::ErrorKind::Other, "source read failed"));
                    }
                }
            }
            if filled == 0 {
                break;
            }
            buf.truncate(filled);
            h.update(&buf);
            if tx.send(Ok(buf)).is_err() {
                break; // writer is gone; it owns the error
            }
        }
        Ok(h.digest128())
    });

    let mut out = if resume_from > 0 {
        let open = || -> io::Result<File> {
            let mut f = OpenOptions::new().write(true).open(dst_part)?;
            f.set_len(resume_from)?;
            f.seek(SeekFrom::Start(resume_from))?;
            Ok(f)
        };
        open().map_err(Fault::Dest)?
    } else {
        create_part(dst_part, mode).map_err(Fault::Dest)?
    };

    let mut pos: u64 = 0; // position in the source stream
    let mut written: u64 = 0;
    let mut last_ckpt = resume_from;
    let mut fault: Option<Fault> = None;
    // A checkpoint advances the trusted offset by 64 MiB, so its hash has to cover all
    // 64 MiB. Hashing only the final chunk left seven eighths of every span accepted
    // unread on resume — corruption anywhere in it was trusted forever.
    let mut span = Xxh3::new();
    let mut span_len: u64 = 0;
    // Data first, then the record that asserts it. J-after-D.
    let checkpoint = |jr: &mut Journal, out: &File, off, span_len, span: &Xxh3| {
        journal::durable_sync(out).map_err(Fault::Dest)?;
        jr.append_and_commit(&Record::Checkpoint {
            rel: rel.to_string(),
            off,
            span: span_len,
            span_hash: format!("{:032x}", span.digest128()),
            src_size,
            src_mtime,
        })
        .map_err(Fault::Journal)
    };

    let mut cancelled = false;
    for msg in rx.iter() {
        // Stop must be felt inside the file, not only between files: the workload this
        // product exists for is one 80 GB file, and polling only at boundaries meant
        // "Stopping…" sat there for the remaining 75 GB. Stopping mid-file is safe
        // because resume-from-checkpoint is exactly this situation — so stop, write a
        // checkpoint at the current position, and let resume pick it up.
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let chunk = match msg {
            Ok(c) => c,
            Err(e) => {
                fault = Some(Fault::Source(e));
                break;
            }
        };
        let start = pos;
        let end = pos + chunk.len() as u64;
        pos = end;

        if end <= resume_from {
            continue; // already durable on the destination
        }
        // A chunk straddling the resume point is written only from the offset onward.
        let from = resume_from.saturating_sub(start) as usize;
        let payload = &chunk[from..];

        if let Err(e) = out.write_all(payload) {
            fault = Some(Fault::Dest(e));
            break;
        }
        written += payload.len() as u64;
        span.update(payload);
        span_len += payload.len() as u64;
        // Per-chunk rather than per-file: a multi-gigabyte file is the case this
        // product exists for, and a bar that only moves between files would sit
        // frozen for minutes on exactly the transfer the user is watching.
        on_bytes(payload.len() as u64);

        if end - last_ckpt >= CHECKPOINT_EVERY {
            if let Err(e) = checkpoint(jr, &out, end, span_len, &span) {
                fault = Some(e);
                break;
            }
            last_ckpt = end;
            span = Xxh3::new();
            span_len = 0;
        }
    }

    // A cancelled copy leaves the destination at a proven point: a checkpoint covering
    // what was written, so resume restarts from here rather than from the last 64 MiB
    // boundary.
    if cancelled && span_len > 0 {
        fault = checkpoint(jr, &out, resume_from + written, span_len, &span).err();
    }
    // Drop the receiver before joining, whatever ended the loop: the reader may be parked
    // on a full ring and only a closed channel wakes it. Joining first hung every
    // full-drive run forever, with Stop dead too.
    drop(rx);
    let read = reader.join();
    if let Some(f) = fault {
        return Err(f);
    }
    if cancelled {
        return Ok(stopped(written));
    }
    let hash = read
        .map_err(|_| Fault::Source(io::Error::new(io::ErrorKind::Other, "reader thread panicked")))?
        .map_err(Fault::Source)?;

    check_unchanged(src, src_size, src_mtime, pos).map_err(Fault::Source)?;
    stamp(&out);
    journal::durable_sync(&out).map_err(Fault::Dest)?;
    Ok(Copied { hash, written, stopped: false, unsynced: None, mode })
}

/// The volume a transfer started on, so it can tell when that volume is no longer there.
///
/// A mount point is an ordinary folder with a drive on top. Take the drive away and the
/// folder is still there, on the internal disk — and every write that follows succeeds,
/// in the wrong place. An unmount part-way through a copy used to send the rest of the
/// files to the internal disk and exit 0; in a move it then deleted the originals.
struct Volume {
    root: PathBuf,
    id: Option<u64>,
}

impl Volume {
    fn at(root: &Path) -> Self {
        Volume { root: root.to_path_buf(), id: volume_id(root) }
    }

    fn present(&self) -> bool {
        self.id.is_some() && volume_id(&self.root) == self.id
    }

    /// Whether a destination-side error is about the drive rather than the one file.
    fn halt_for(&self, err: &io::Error) -> Option<Halt> {
        if !self.present() {
            return Some(Halt::Gone);
        }
        let code = err.raw_os_error()?;
        #[cfg(unix)]
        return match code {
            libc::ENODEV | libc::ENXIO | libc::ENOTCONN => Some(Halt::Gone),
            libc::ENOSPC | libc::EDQUOT => Some(Halt::Full),
            libc::EROFS => Some(Halt::ReadOnly),
            libc::EIO => Some(Halt::Failing),
            _ => None,
        };
        // NOT_READY, DEV_NOT_EXIST, NO_SUCH_DEVICE, MEDIA_CHANGED, DEVICE_NOT_CONNECTED;
        // HANDLE_DISK_FULL, DISK_FULL, DISK_QUOTA_EXCEEDED; WRITE_PROTECT; CRC,
        // GEN_FAILURE, IO_DEVICE.
        #[cfg(windows)]
        return match code {
            21 | 55 | 433 | 1110 | 1167 => Some(Halt::Gone),
            39 | 112 | 1295 => Some(Halt::Full),
            19 => Some(Halt::ReadOnly),
            23 | 31 | 1117 => Some(Halt::Failing),
            _ => None,
        };
        #[cfg(not(any(unix, windows)))]
        {
            let _ = code;
            None
        }
    }
}

#[cfg(unix)]
fn volume_id(p: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(p).ok().map(|m| m.dev())
}

/// Windows has no folder left behind when a drive letter goes away, so being able to stat
/// the root is the whole test.
#[cfg(not(unix))]
fn volume_id(p: &Path) -> Option<u64> {
    fs::metadata(p).ok().map(|_| 0)
}

/// True when two paths name the same file on disk, however they are spelled.
///
/// String comparison of resolved paths cannot see *mount aliasing*: the same volume
/// visible at two places — `/media/user/USB` and an fstab bind at `/mnt/usb`, a Docker
/// volume, a `mount --bind` — canonicalises to two different strings that are one
/// inode. The kernel's answer is authoritative, so when both paths exist their
/// `(st_dev, st_ino)` pair decides. `fs::metadata` follows symlinks, which is wanted:
/// it is the final target's identity that matters. Either path missing means the
/// string comparison was the best available and already ran.
#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
        _ => false,
    }
}

/// Windows has no equally cheap identity check — file IDs need an open handle per
/// path — so the string comparison in `check_paths` stands alone there. A bind-style
/// alias (a mounted folder seen under two drive letters) is not caught on Windows.
#[cfg(not(unix))]
fn same_file(_a: &Path, _b: &Path) -> bool {
    false
}

/// Refuse source/destination pairs that cannot be served safely.
///
/// The dangerous one is `src == dst` **in move mode**: every file is copied to
/// `name.kpart`, renamed over itself — still fine, the bytes are identical — and then
/// the "source" is unlinked. The source and the destination are the same file, so the
/// unlink deletes the only copy, and the run reports success while the data ceases to
/// exist. Comparing the resolved paths, not the strings the user typed, is what makes
/// this catch `./data`, a trailing slash, and a symlink pointing back at the same
/// place; comparing inodes (`same_file`) is what makes it catch a bind mount or any
/// other alias the path strings cannot express.
///
/// Destination-inside-source is refused too. It is not destructive, but the copy walks a
/// tree it is simultaneously writing into, and re-running the same command — which is
/// exactly how Kevat is meant to be resumed — nests the data one level deeper each time.
/// Definitive same-directory test that needs no platform file-identity API.
///
/// Windows has no cheap `(dev, ino)`: `std::os::windows::fs::MetadataExt`'s
/// `volume_serial_number` and `file_index` are still unstable, and the alternative is an
/// FFI dependency for one call. So ask the filesystem rather than the OS — drop a
/// uniquely named marker in the source and look for it in the destination. If it appears
/// there, the two are the same directory whatever the paths look like: a junction, a
/// `subst` drive, a mapped network share, a bind mount, a case-folded spelling.
///
/// Only attempted for a move, and a move must already be able to write to the source
/// because it deletes files there. A source that cannot be written is left to the path
/// and inode comparisons; the marker is removed immediately either way.
fn probe_same_dir(src: &Path, dst: &Path) -> bool {
    if !src.is_dir() || !dst.is_dir() {
        return false;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let name = format!(".kevat-probe-{}-{stamp}", std::process::id());
    let marker = src.join(&name);
    if File::create(&marker).is_err() {
        return false;
    }
    let seen = dst.join(&name).exists();
    let _ = fs::remove_file(&marker);
    seen
}

/// Why two places cannot be used together.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Clash {
    /// They are one and the same.
    Same,
    /// The destination is inside the folder being copied.
    Inside,
}

/// The run's own check on its two places, asked before anything is started. Writes nothing.
#[cfg(feature = "gui")]
pub fn clash(src: &Path, dst: &Path) -> Option<Clash> {
    let landed = match src.file_name() {
        Some(name) if src.is_file() && dst.is_dir() => dst.join(name),
        _ => dst.to_path_buf(),
    };
    find_clash(src, &landed, false)
}

fn find_clash(src: &Path, dst: &Path, probe: bool) -> Option<Clash> {
    let s = journal::stable_key(src);
    let d = journal::stable_key(dst);

    // The probe is the only one of the three that holds on Windows, and it is reserved
    // for a move: it writes, so a dry run must not reach it, and a copy onto itself
    // wastes effort but destroys nothing.
    if s == d || same_file(src, dst) || (probe && probe_same_dir(src, dst)) {
        return Some(Clash::Same);
    }
    // Component-wise, not a string prefix: `stable_key("D:\\")` keeps the root's
    // trailing separator, so the old prefix `D:\\\\` never matched `D:\\backup` and
    // `kevat D:\\ D:\\backup` copied the drive into itself (then, with --move,
    // unlinked the originals of what it had just nested).
    if Path::new(&d).starts_with(Path::new(&s)) {
        return Some(Clash::Inside);
    }
    // The aliased spelling of destination-inside-source: `kevat /real /mnt/sub` where
    // `/mnt` is `/real` under another mount point. No ancestor *string* of the
    // destination matches the source, but an ancestor inode does. Walking the resolved
    // destination's ancestors costs one stat each — a handful at most.
    #[cfg(unix)]
    if Path::new(&d).ancestors().skip(1).any(|anc| same_file(src, anc)) {
        return Some(Clash::Inside);
    }
    None
}

fn check_paths(src: &Path, dst: &Path, mode: Mode, dry_run: bool) -> io::Result<()> {
    // "Path", not "folder": a file source arrives here as its resolved destination
    // file, and `kevat dir/f.txt dir` lands on exactly this branch.
    let what = match (find_clash(src, dst, mode == Mode::Move && !dry_run), mode) {
        (None, _) => return Ok(()),
        (Some(Clash::Same), Mode::Move) => {
            "source and destination are the same path — a move would delete the only copy"
        }
        (Some(Clash::Same), Mode::Copy) => "source and destination are the same path",
        (Some(Clash::Inside), _) => "destination is inside the source folder",
    };
    Err(io::Error::new(io::ErrorKind::InvalidInput, what))
}

/// Whether the filesystem holding `dir` treats names case-insensitively — decided by a
/// probe, never a platform guess: NTFS is usually insensitive but can be per-directory
/// sensitive, and an exFAT stick is insensitive even when mounted on Linux, which is
/// exactly the machine where this matters. The probe file lives for microseconds; a
/// kill in that window leaves one dotfile, the same accepted exposure as
/// `probe_same_dir`. An unprobeable destination answers `false` — unknown must never
/// refuse a legitimate transfer.
fn dest_case_insensitive(dir: &Path) -> bool {
    let name = format!(".kevat-case-{}", std::process::id());
    let lower = dir.join(&name);
    let upper = dir.join(name.to_uppercase());
    if fs::File::create(&lower).is_err() {
        return false;
    }
    let insensitive = upper.exists();
    let _ = fs::remove_file(&lower);
    insensitive
}

/// Refuse manifests whose names cannot land safely on this destination — before byte
/// zero, so the whole job is refused rather than half of it.
///
/// (a) Case collisions. Source filesystems are case-sensitive; FAT-family and NTFS
/// destinations are not. `README` and `readme` map to one destination file: the second
/// copy verifies against its own bytes and then renames over the first, and in move
/// mode both sources are subsequently unlinked — a file ends up existing in neither
/// location, with exit 0. Only fires when the destination actually folds case.
///
/// (b) Windows name rules, on Windows only: reserved device stems (`CON`, `NUL`,
/// `COM1`… — `con.kpart` is still the console, and reading it back for verify hangs),
/// `:` (silently redirects the bytes into an NTFS alternate data stream), and trailing
/// dots/spaces (Win32 strips them, so the rename lands on a different name than the
/// journal recorded).
fn check_manifest_names(dst: &Path, m: &Manifest) -> io::Result<()> {
    // A source named `x.kpart` has the staging name of a sibling `x`: copying `x`
    // truncates it. Ordinary runs sort `x` first and self-heal, but a resumed move
    // (source edited between phases, re-run) destroyed the only remaining copy and
    // exited 0. Such names only come from moving a yanked destination back — refuse
    // them up front rather than reason about ordering.
    for rel in m.dirs.iter().chain(m.files.iter().map(|e| &e.rel)) {
        let clashes = rel
            .components()
            .any(|c| c.as_os_str().to_string_lossy().ends_with(PART_SUFFIX));
        if clashes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "\"{}\" ends in {PART_SUFFIX}, the name Kevat stages in-progress files under — \
                     it would collide with another file's copy. Rename it and run again.",
                    rel.display()
                ),
            ));
        }
    }
    #[cfg(windows)]
    for e in &m.files {
        for comp in e.rel.components() {
            let name = comp.as_os_str().to_string_lossy();
            let stem = name.split('.').next().unwrap_or(&name);
            let reserved = matches!(
                stem.to_ascii_uppercase().as_str(),
                "CON" | "PRN" | "AUX" | "NUL"
                    | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
                    | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
            );
            if reserved || name.contains(':') || name.ends_with('.') || name.ends_with(' ') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "\"{}\" cannot be written on Windows ({}). Rename it and run again.",
                        e.rel.display(),
                        if reserved {
                            "a reserved device name"
                        } else if name.contains(':') {
                            "':' names an NTFS alternate data stream"
                        } else {
                            "Windows strips trailing dots and spaces"
                        }
                    ),
                ));
            }
        }
    }

    if m.files.len() + m.dirs.len() >= 2 {
        check_short_name_aliases(dst, m)?;
    }

    // The collision scan is pointless for a single file, and the probe writes to the
    // destination — skip both when there is nothing to collide.
    if m.files.len() + m.dirs.len() < 2 || !dest_case_insensitive(dst) {
        return Ok(());
    }
    let mut seen: std::collections::HashMap<String, &Path> = std::collections::HashMap::new();
    for rel in m.dirs.iter().chain(m.files.iter().map(|e| &e.rel)) {
        let folded = rel.to_string_lossy().to_lowercase();
        if let Some(first) = seen.insert(folded, rel) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "\"{}\" and \"{}\" are the same name on this drive's filesystem — \
                     copying both would leave only one. Rename one and run again.",
                    first.display(),
                    rel.display()
                ),
            ));
        }
    }
    Ok(())
}

/// (c) 8.3 short-name aliasing. FAT-family volumes, and NTFS volumes with 8.3
/// creation on, give every long name a generated alias — `Long file name.txt` is also
/// `LONGFI~1.TXT` — and the alias opens the SAME file. A manifest that carries both
/// the long name and a file literally named `LONGFI~1.TXT` therefore lands two
/// sources on one destination: the second copy replaces the first, verify passes
/// (it reads its own bytes back), and in move mode both sources are unlinked. Same
/// shape of loss as a case collision, one layer down.
///
/// The exact alias is the filesystem's to choose (NTFS switches to a hashed
/// `LO1234~1` form after four collisions), so this does not try to predict it; it
/// refuses the one pairing that is unambiguous and unrecoverable: a name shaped
/// exactly like a generated alias whose prefix and extension are what a long-named
/// sibling in the same folder would be assigned. Real data has no such pairs — they
/// arise only from copying a tree that was itself read off a FAT drive by its short
/// names — so the cost is a clear refusal in a case that would otherwise lose a file.
/// Gated on destinations that can alias at all: FAT-family anywhere, or a
/// case-folding volume on Windows (NTFS; exFAT has no short names, and is the one
/// place this can refuse a job that would have been safe — rename and re-run).
fn check_short_name_aliases(dst: &Path, m: &Manifest) -> io::Result<()> {
    let can_alias = dest_is_fat_family(dst) || (cfg!(windows) && dest_case_insensitive(dst));
    if !can_alias {
        return Ok(());
    }
    // Group every entry by the folder it lands in: aliases only collide with siblings.
    let mut by_dir: std::collections::HashMap<&Path, Vec<&Path>> =
        std::collections::HashMap::new();
    for rel in m.dirs.iter().chain(m.files.iter().map(|e| &e.rel)) {
        let parent = rel.parent().unwrap_or(Path::new(""));
        by_dir.entry(parent).or_default().push(rel);
    }
    for names in by_dir.values() {
        for alias in names.iter() {
            let Some(a) = alias.file_name().map(|n| n.to_string_lossy()) else { continue };
            let Some((a_base, a_ext)) = short_alias_parts(&a) else { continue };
            for long in names.iter() {
                if std::ptr::eq(*long, *alias) {
                    continue;
                }
                let Some(l) = long.file_name().map(|n| n.to_string_lossy()) else { continue };
                if short_alias_parts(&l).is_some() || fits_8_3(&l) {
                    continue; // would not be assigned an alias
                }
                let (l_base, l_ext) = short_name_prefix(&l);
                if a_ext == l_ext
                    && (a_base == l_base || (a_base.len() == 6 && a_base[..2] == l_base[..l_base.len().min(2)]
                        && a_base[2..].chars().all(|c| c.is_ascii_hexdigit())))
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "\"{}\" is the short (8.3) name this drive would give \"{}\" — \
                             both would land on one file. Rename \"{}\" and run again.",
                            alias.display(),
                            long.display(),
                            alias.display()
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Characters FAT keeps in a short name as-is; everything else becomes `_`.
fn short_name_char(c: char) -> Option<char> {
    let c = c.to_ascii_uppercase();
    match c {
        'A'..='Z' | '0'..='9' | '!' | '#' | '$' | '%' | '&' | '\'' | '(' | ')' | '-' | '@'
        | '^' | '_' | '`' | '{' | '}' | '~' => Some(c),
        ' ' | '.' => None,
        _ => Some('_'),
    }
}

/// If `name` has the exact shape of a generated alias — `BASE~N` (base 2–8 chars,
/// N ≥ 1 digit) with at most a 3-char extension — return `(base before ~, ext)`,
/// upper-cased. `PROGRA~1`, `LONGFI~1.TXT`, `LO1234~1.TXT` qualify; `a~b.txt` does not.
fn short_alias_parts(name: &str) -> Option<(String, String)> {
    if !name.is_ascii() || name.contains(' ') {
        return None;
    }
    let (base, ext) = match name.rsplit_once('.') {
        Some((b, e)) => (b, e),
        None => (name, ""),
    };
    if base.contains('.') || ext.len() > 3 || base.len() > 8 {
        return None;
    }
    let (pre, digits) = base.rsplit_once('~')?;
    if pre.is_empty() || digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if pre.chars().any(|c| short_name_char(c) != Some(c.to_ascii_uppercase())) {
        return None;
    }
    Some((pre.to_ascii_uppercase(), ext.to_ascii_uppercase()))
}

/// Whether `name` is already a valid 8.3 name, which gets no alias.
fn fits_8_3(name: &str) -> bool {
    if !name.is_ascii() {
        return false;
    }
    let (base, ext) = match name.rsplit_once('.') {
        Some((b, e)) => (b, e),
        None => (name, ""),
    };
    !base.is_empty()
        && base.len() <= 8
        && ext.len() <= 3
        && !base.contains('.')
        && base.chars().chain(ext.chars()).all(|c| short_name_char(c) == Some(c.to_ascii_uppercase()))
}

/// The `(first six base chars, three-char ext)` a filesystem derives from a long name
/// when building its numeric-tail alias: spaces and all but the last dot dropped,
/// invalid characters replaced, upper-cased.
fn short_name_prefix(name: &str) -> (String, String) {
    let (base, ext) = match name.rsplit_once('.') {
        Some((b, e)) if !b.is_empty() => (b, e),
        _ => (name, ""),
    };
    let base: String = base.chars().filter_map(short_name_char).take(6).collect();
    let ext: String = ext.chars().filter_map(short_name_char).take(3).collect();
    (base, ext)
}

/// Whether the filesystem holding `dst` is FAT-family (FAT12/16/32 — not exFAT), whose
/// on-disk format stores file sizes in 32 bits: no single file of 4 GiB or more can
/// exist on it, whatever tool writes it. Best-effort; unknown answers `false` so a
/// legitimate transfer is never refused on a guess.
fn dest_is_fat_family(dst: &Path) -> bool {
    // The destination may not exist yet (an explicit file path, a folder about to be
    // created). Probe the nearest existing ancestor, as free_space does — otherwise the
    // check silently passes exactly when it is needed.
    let mut probe = dst;
    while !probe.exists() {
        match probe.parent() {
            Some(p) => probe = p,
            None => return false,
        }
    }
    let dst = probe;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(dst.as_os_str().as_bytes()) else {
            return false;
        };
        let mut s: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
            return false;
        }
        // MSDOS_SUPER_MAGIC covers vfat (FAT12/16/32); exFAT has its own magic.
        s.f_type as i64 == 0x4d44
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(dst.as_os_str().as_bytes()) else {
            return false;
        };
        let mut s: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
            return false;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(s.f_fstypename.as_ptr()) };
        name.to_string_lossy().eq_ignore_ascii_case("msdos")
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            GetVolumeInformationW, GetVolumePathNameW,
        };
        // GetVolumePathNameW, not "take the first two chars and hope for a drive
        // letter": a relative destination, a UNC share and a \\?\-verbatim path all
        // have no `D:` prefix, and the old parse silently answered "not FAT" for
        // them — bypassing the 4 GB pre-check exactly where the user typed the path
        // an unusual way. Canonicalize first so relative paths gain their root.
        let abs = dst.canonicalize().unwrap_or_else(|_| dst.to_path_buf());
        let wide: Vec<u16> = abs.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut root = [0u16; 260];
        if unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0
        {
            return false;
        }
        let mut fsname = [0u16; 32];
        let ok = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fsname.as_mut_ptr(),
                fsname.len() as u32,
            )
        };
        if ok == 0 {
            return false;
        }
        let end = fsname.iter().position(|&c| c == 0).unwrap_or(0);
        let name = String::from_utf16_lossy(&fsname[..end]);
        // "FAT", "FAT32" — but not "exFAT".
        name.to_ascii_uppercase().starts_with("FAT")
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = dst;
        false
    }
}

/// Refuse, before byte zero, a manifest containing a file FAT32 cannot hold. The drive
/// would reject the write mid-copy anyway; knowing every size up front (enumerate
/// first) means the user hears it now, with the file named and the fix stated, instead
/// of an OS error an hour in.
fn check_fat_size_limit(dst: &Path, m: &Manifest) -> io::Result<()> {
    const FAT_MAX: u64 = u32::MAX as u64; // 4 GiB − 1, the format's hard ceiling
    if !dest_is_fat_family(dst) {
        return Ok(());
    }
    if let Some(e) = m.files.iter().find(|e| e.size > FAT_MAX) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "\"{}\" is {:.1} GB, but this drive is formatted FAT32, which cannot \
                 hold any file of 4 GB or more. Reformat the drive as exFAT, or leave \
                 that file out.",
                e.rel.display(),
                e.size as f64 / 1_000_000_000.0
            ),
        ));
    }
    Ok(())
}

/// Bytes free on the filesystem that holds `path`, for the current user.
///
/// Used to refuse a transfer that cannot fit before a single byte is written, rather than
/// discovering it when the drive fills mid-copy. Walks up to the nearest existing ancestor
/// because the destination folder itself may not have been created yet. `None` when the
/// figure cannot be read — the caller then simply proceeds rather than blocking on a guess.
pub fn free_space(path: &Path) -> Option<u64> {
    let mut probe = path;
    loop {
        if probe.exists() {
            break;
        }
        probe = probe.parent()?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(probe.as_os_str().as_bytes()).ok()?;
        // Safety: `stat` is written only if statvfs returns 0, and it is POD.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        // f_bavail is blocks available to a non-root user — the honest number, since a
        // filesystem can reserve blocks root alone may touch. f_frsize is their size.
        Some(stat.f_bavail as u64 * stat.f_frsize as u64)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = probe.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut avail: u64 = 0;
        // Bytes available *to this user* — quotas can make that smaller than the disk's
        // free total, and the caller's fit check should see the number that will bite.
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut avail,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return None;
        }
        Some(avail)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = probe;
        None
    }
}

/// Make a directory entry itself durable.
///
/// `fsync` on a file commits its *contents*; the name it lives under is metadata in the
/// parent directory, and POSIX does not promise a rename is durable until that directory
/// is synced. Move mode is the one place this matters enough to pay for: without it,
/// power loss just after `rename` can revert the destination to its `.kpart` name while
/// the unlink of the source — on a different filesystem, with its own commit cadence —
/// survives, leaving the file under neither final name.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Windows: a plain `File::open` on a directory fails only because std omits
/// `FILE_FLAG_BACKUP_SEMANTICS`, not because the OS forbids it — pass the flag and the
/// handle flushes like any other. NTFS's own log makes the rename *atomic*, but not
/// *durable* at the moment `MoveFileExW` returns; the log flushes lazily, and move mode
/// unlinks the source on a different volume with its own commit cadence. Flushing the
/// directory forces the log through the rename record. Should ACLs refuse the
/// write-access directory open, the caller falls back to flushing the renamed file
/// itself, which also drags the log past the rename's LSN.
#[cfg(windows)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)?
        .sync_all()
}

#[cfg(not(any(unix, windows)))]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Make the names of everything just placed durable, in one go rather than a flush per
/// folder: on a USB hard disk that would be minutes at the end of a big copy.
fn sync_names(root: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return journal::flush(&[File::open(root)?]);
    #[cfg(not(target_os = "linux"))]
    sync_dir(root)
}

/// Force one durability barrier over the whole destination before any source is
/// deleted. This is the proof the per-file design could not afford: it flushes the
/// directories the transfer actually touched (deduplicated), so a bridge or disk that
/// has been holding data in a volatile cache must commit it — or fail here, with every
/// original still in place.
fn sync_destination(dst: &Path, m: &Manifest) -> io::Result<()> {
    let mut dirs: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    // Windows only: a directory an ACL will not let us open for write is flushed by
    // way of every file the transfer put in it — each handle's flush drags the NTFS
    // log past that file's rename record, which is the fact the barrier is for.
    #[cfg(windows)]
    let mut files_in: std::collections::BTreeMap<PathBuf, Vec<PathBuf>> = Default::default();
    #[cfg(windows)]
    for e in &m.files {
        let d = dst.join(&e.rel);
        let parent = d.parent().map(Path::to_path_buf).unwrap_or_else(|| dst.to_path_buf());
        files_in.entry(parent).or_default().push(d);
    }
    // `dst` is normally the destination root directory — but a single file moved to an
    // explicitly spelled file path (`kevat big.bin /mnt/usb/big.bin --move`) makes it
    // the destination FILE. Syncing that file flushes bytes copy_file already made
    // durable and proves nothing about the `.kpart` → final-name rename, which lives
    // as an entry in the PARENT directory — the very thing this barrier exists to pin
    // down before any source is unlinked. Found by adversarial review.
    if dst.is_dir() {
        dirs.insert(dst.to_path_buf());
    } else if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        dirs.insert(parent.to_path_buf());
    } else {
        dirs.insert(dst.to_path_buf());
    }
    for e in &m.files {
        if let Some(parent) = e.rel.parent() {
            if !parent.as_os_str().is_empty() {
                dirs.insert(dst.join(parent));
            }
        }
    }
    for d in dirs {
        // A directory that cannot be flushed is not fatal on its own — but it must not
        // be reported as durable either, so the error propagates and the originals stay.
        match sync_dir(&d) {
            Ok(()) => {}
            #[cfg(windows)]
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                for f in files_in.get(&d).map(Vec::as_slice).unwrap_or(&[]) {
                    File::open(f)?.sync_all()?;
                }
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// A stable identity for a destination file, for catching two manifest entries that
/// the volume resolves to ONE file: names differing only in case on a case-folding
/// volume, or only in Unicode form (NFC vs NFD) on APFS/HFS+, or an 8.3 alias the
/// heuristic did not predict. Table-free: it asks the filesystem, which is the only
/// authority on what it folds. Unix only — Windows has no stable file id in std.
#[cfg(unix)]
fn file_id(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn file_id(_p: &Path) -> Option<(u64, u64)> {
    None
}

/// Recreate one symbolic link at `d` as `target`, honouring the on-exists policy.
/// `Ok(true)` = present and correct (made now or already there); `Ok(false)` = kept
/// an existing different entry as asked; `Err(Unsupported)` = this filesystem has no
/// symbolic links; any other `Err` is this link's own failure.
#[cfg(unix)]
fn place_link(target: &Path, d: &Path, on_exists: OnExists) -> io::Result<bool> {
    if let Ok(md) = fs::symlink_metadata(d) {
        if md.file_type().is_symlink() && fs::read_link(d).ok().as_deref() == Some(target) {
            return Ok(true);
        }
        if md.is_dir() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "a folder sits where the link should go"));
        }
        if on_exists == OnExists::Keep {
            return Ok(false);
        }
        fs::remove_file(d)?;
    }
    match std::os::unix::fs::symlink(target, d) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::Unsupported
            || matches!(e.raw_os_error(), Some(libc::EPERM) | Some(libc::ENOSYS) | Some(libc::ENOTSUP)) =>
        {
            Err(io::Error::new(io::ErrorKind::Unsupported, e))
        }
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
fn place_link(_target: &Path, _d: &Path, _on_exists: OnExists) -> io::Result<bool> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "symbolic links are not copied on this platform"))
}

/// Validate a checkpoint against what is actually on the medium. A USB yank corrupts the
/// tail, so an offset on its own proves nothing — a checkpoint is never trusted blind.
fn checkpoint_is_intact(part: &Path, off: u64, span: u64, want_hex: &str) -> bool {
    if span == 0 || off < span {
        return false;
    }
    let Ok(mut f) = File::open(part) else {
        return false;
    };
    let Ok(md) = f.metadata() else { return false };
    if md.len() < off {
        return false; // destination is shorter than claimed
    }
    if f.seek(SeekFrom::Start(off - span)).is_err() {
        return false;
    }
    // Streamed: a span is now the full 64 MiB advance, and allocating that to validate
    // it would undo the point of a bounded-memory engine.
    let mut h = Xxh3::new();
    let mut left = span;
    let mut buf = vec![0u8; CHUNK.min(span as usize).max(1)];
    while left > 0 {
        let want = buf.len().min(left as usize);
        if f.read_exact(&mut buf[..want]).is_err() {
            return false;
        }
        h.update(&buf[..want]);
        left -= want as u64;
    }
    format!("{:032x}", h.digest128()) == want_hex
}

fn hash_file(path: &Path) -> io::Result<u128> {
    let read = read_back(path, &AtomicBool::new(false), &mut |_| {})?;
    read.ok_or_else(|| io::Error::from(io::ErrorKind::Interrupted))
}

/// Open for reading what the drive holds, not what memory remembers of it.
fn uncached(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
        // Some network and virtual drives have no unbuffered reads.
        if let Ok(f) = OpenOptions::new().read(true).custom_flags(FILE_FLAG_NO_BUFFERING).open(path) {
            return Ok(f);
        }
    }
    File::open(path)
}

/// Hash a file as it is on the drive, reporting the running total. `None` if cancelled,
/// which it checks between chunks: reading 80 GB back takes as long as writing it, and
/// used to do so with no sign of progress and a Stop button that did nothing.
///
/// "On the drive" is the point. Straight after a write the OS still holds the bytes in
/// memory and would happily hand them back, proving only that memory works. Linux and
/// macOS can be asked to go to the drive instead; data not yet flushed is unaffected, so
/// callers flush first where it matters.
fn read_back(
    path: &Path,
    cancel: &AtomicBool,
    on_total: &mut dyn FnMut(u64),
) -> io::Result<Option<u128>> {
    let mut f = uncached(path)?;
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::unix::io::AsRawFd;
        libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
    #[cfg(target_os = "macos")]
    unsafe {
        use std::os::unix::io::AsRawFd;
        libc::fcntl(f.as_raw_fd(), libc::F_NOCACHE, 1);
    }
    let len = f.metadata()?.len();
    let mut h = Xxh3::new();
    // Whole pages, on a page boundary: an unbuffered read on Windows takes nothing else.
    const PAGE: usize = 4096;
    let want = (len as usize).clamp(1, CHUNK).next_multiple_of(PAGE);
    let mut room = vec![0u8; want + PAGE];
    let at = room.as_ptr().align_offset(PAGE).min(PAGE);
    let buf = &mut room[at..at + want];
    let mut total = 0u64;
    loop {
        if total >= len {
            return Ok(Some(h.digest128()));
        }
        let n = match f.read(buf) {
            Ok(0) => return Ok(Some(h.digest128())),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        h.update(&buf[..n]);
        total += n as u64;
        on_total(total);
        if total < len && cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
    }
}

/// A previously completed file is re-checked cheaply by size + mtime; `--paranoid`
/// re-hashes it (per-file reconciliation, never a blanket restart).
///
/// Paranoid hashes both ends against the recorded hash, not just the destination.
/// `rec.hash` is the hash of the source *as it was copied*, so an edit that preserved
/// the source's size and mtime slips past the cheap check and still matches the
/// destination perfectly — the destination holds the old bytes. Hashing the source is
/// what catches exactly the case `--paranoid` exists for.
/// Whether the destination already holds this manifest entry, judged without any
/// journal: same size, same modification time (±2 s, since FAT stores times coarsely).
///
/// This is the ordinary-incremental test — used when no journal record exists because a
/// previous run *completed* and removed its journal. It is deliberately weaker than
/// `already_present`, which additionally checks the source's nanosecond identity against
/// what was recorded at copy time; here there is nothing recorded to check against. Good
/// enough to skip a re-copy, never good enough to delete a source.
fn matches_destination(dst: &Path, e: &scan::Entry) -> bool {
    let Ok(md) = fs::metadata(dst) else {
        return false;
    };
    if !md.is_file() || md.len() != e.size {
        return false;
    }
    mtime_close(scan::mtime_of(&md), e.mtime)
}

/// Whether two whole-second stamps agree within FAT's tolerances: ±2 s for its
/// 2-second resolution, plus an exact whole-hour offset (to ±14 h) for its LOCAL-time
/// storage — a DST flip or timezone change between runs shifts every stamp by exact
/// hours. Used by both the journal-backed and the journal-less comparisons: the latter
/// is what every repeat backup goes through, and with only the ±2 s there a November
/// re-run of a July backup onto a FAT stick saw every file as different — full
/// re-copy, a false "not enough space" refusal, `--exists=fail` refusing Kevat's own
/// output. Size still gates; the hour window only forgives the clock's frame.
///
/// Stamps before 1980 all read as 1980: FAT-family drives cannot store anything earlier,
/// and packages, containers and reproducible archives are full of files dated 1970.
fn mtime_close(a: i64, b: i64) -> bool {
    const FAT_EPOCH: i64 = 315_532_800;
    let dd = (a.max(FAT_EPOCH) - b.max(FAT_EPOCH)).abs();
    if dd <= 2 {
        return true;
    }
    let nearest_hour = ((dd + 1800) / 3600) * 3600;
    (3600..=14 * 3600).contains(&nearest_hour) && (dd - nearest_hour).abs() <= 2
}

/// `matches_destination`, plus the actual bytes under `--paranoid`.
///
/// The quick test is size + timestamp, which a same-size file modified within the same
/// two seconds can pass while holding different content. `--paranoid` promises to
/// re-hash rather than trust that — but it used to reach only journal-backed skips, so
/// after a *completed* run (journal removed) the incremental skips were never verified
/// no matter what the user asked for.
fn matches_destination_deep(src: &Path, dst: &Path, e: &scan::Entry, paranoid: bool) -> bool {
    if !matches_destination(dst, e) {
        return false;
    }
    if !paranoid {
        return true;
    }
    match (hash_file(src), hash_file(dst)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Destination files that already exist and differ from what is about to be written.
///
/// Free to compute because the manifest exists before byte zero (invariant 5), and it
/// is the fact both front ends need in order to stop being silent about overwriting.
pub fn conflicts(dst: &Path, m: &Manifest) -> Vec<PathBuf> {
    m.files
        .iter()
        .filter(|e| {
            let d = landing(dst, m, e);
            d.exists() && !matches_destination(&d, e)
        })
        .map(|e| e.rel.clone())
        .collect()
}

/// Where a manifest entry lands. A lone file goes *into* an existing folder but *to* any
/// other path, so `kevat a.txt b.txt` writes `b.txt`, not `b.txt/a.txt`.
fn landing(dst: &Path, m: &Manifest, e: &scan::Entry) -> PathBuf {
    if m.root_is_file && !dst.is_dir() && !spelled_as_dir(dst) {
        dst.to_path_buf()
    } else {
        dst.join(&e.rel)
    }
}

/// `room`, when it is not enough. `None` if it fits or the free space cannot be read —
/// never refuse on a guess.
pub fn shortfall(dst: &Path, m: &Manifest, on_exists: OnExists) -> Option<(u64, u64)> {
    room(dst, m, on_exists).filter(|r| !r.fits()).map(|r| (r.need, r.free))
}

/// What a transfer has left to do, and the space for it.
#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub struct Room {
    /// The most extra space it takes up at any moment.
    pub need: u64,
    pub free: u64,
    /// Files and bytes still to be written. More than `need` when files are replaced:
    /// each old one gives its space back.
    pub files: usize,
    pub bytes: u64,
}

impl Room {
    pub fn fits(&self) -> bool {
        self.need <= self.free
    }
}

/// `None` when the free space cannot be read.
///
/// Comparing the plain total would refuse exactly the transfers this tool is for: on a
/// resume or a repeat run, the files already on the drive are what used up its space. So
/// this walks the job in order the way it will run. A file already there needs nothing; a
/// half-written one needs only the rest; replacing a file needs room for the new copy
/// beside the old one, and then gives the old one's space back.
pub fn room(dst: &Path, m: &Manifest, on_exists: OnExists) -> Option<Room> {
    let free = free_space(dst)?;
    let (mut used, mut peak) = (0i128, 0i128);
    let (mut files, mut bytes) = (0, 0);
    for e in &m.files {
        let d = landing(dst, m, e);
        if matches_destination(&d, e) {
            continue;
        }
        let old = fs::symlink_metadata(&d).ok().filter(|md| md.is_file()).map(|md| md.len());
        if old.is_some() && on_exists == OnExists::Keep {
            continue;
        }
        let part = fs::metadata(part_path(&d)).map_or(0, |md| md.len());
        files += 1;
        bytes += e.size.saturating_sub(part);
        used += e.size as i128 - part as i128;
        peak = peak.max(used);
        used -= old.unwrap_or(0) as i128;
    }
    Some(Room { need: peak as u64, free, files, bytes })
}

fn already_present(
    src: &Path,
    dst: &Path,
    e: &scan::Entry,
    rec: &journal::DoneFile,
    paranoid: bool,
) -> bool {
    let Ok(md) = fs::metadata(dst) else {
        return false;
    };
    if md.len() != rec.size || rec.size != e.size || rec.mtime != e.mtime {
        return false;
    }
    // The *source* comparison is at nanosecond precision, exactly like the checkpoint
    // identity gate: whole seconds let an edit landing in the same second pass as
    // unchanged, and in move mode this branch's caller unlinks the source — the edited
    // file was deleted while the destination kept the stale bytes. `None` marks
    // a journal from a build that did not record nanoseconds: unproven, so re-copy
    // (bounded redo, invariant 6). The destination check below stays on whole seconds
    // deliberately — FAT-family drives cannot store finer, and demanding nanosecond
    // equality of the destination would break every resume onto them.
    if rec.mtime_ns != Some(e.mtime_ns) {
        return false;
    }
    // ±2 s, not equality: FAT32 stores modification times at 2-second resolution, so
    // the stamped mtime reads back rounded. Exact comparison failed for every odd-second
    // source on FAT32 — every resume onto the commonest cheap-stick format silently
    // re-copied the whole tree (safe, but the resume promise quietly evaporated).
    // Whole-hour offsets (to ±14 h) are equally FAT's fault: it stores LOCAL wall time,
    // so a DST flip or timezone change between runs shifts every stamp by exact hours
    // and broke every resume skip the same way. Size and the source's nanosecond
    // identity still gate above; the hour window only forgives the clock's frame.
    if !mtime_close(scan::mtime_of(&md), rec.mtime) {
        return false;
    }
    if paranoid {
        let matches_rec = |p: &Path| match hash_file(p) {
            Ok(h) => format!("{:032x}", h) == rec.hash,
            Err(_) => false,
        };
        matches_rec(src) && matches_rec(dst)
    } else {
        true
    }
}

/// What the engine reports as it works. The GUI needs a live readout; the CLI ignores
/// all of it and keeps printing its own lines.
///
/// Deliberately narrow: it carries what a caller cannot already work out for itself
/// from the manifest it passed in. Totals and file sizes are not repeated here.
///
/// The CLI passes a no-op closure, so in a CLI-only build nothing reads these fields.
/// Scoped to that build rather than blanket-allowed, so a field that goes genuinely
/// unused in a GUI build is still reported.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub enum Progress {
    /// Emitted once, before the first byte. Deliberately carries no carried-forward
    /// count: the journal's claim is only an estimate until each file passes its
    /// re-validation, and a counter seeded from it double-counts every file that fails
    /// the check and is re-copied. `FileSkipped` fires per *verified* skip instead.
    Start,
    /// The destination folder skeleton is going in — real drive work that moves no file
    /// bytes. A 363k-file tree can hold tens of thousands of folders, minutes of work on
    /// a USB HDD during which the byte counter reads 0; without this event that phase is
    /// indistinguishable from a hang.
    Dirs { done: usize, total: usize },
    /// A file is now in flight, by path relative to the source root.
    File { rel: String },
    /// Re-verifying an already-written prefix before resuming into it. `bytes` is the
    /// running total validated for this file. Emitted so a long validation reads as
    /// work in progress rather than a frozen app.
    Checking { rel: String, bytes: u64 },
    /// More bytes are durable. Deltas, not totals — the caller accumulates.
    Bytes(u64),
    /// Bytes carried forward without being written this run — a whole file already present
    /// on resume, or the proven prefix of a part-copied file. They count toward the
    /// progress bar (this much of the job is done) but NOT toward the speed, which must
    /// reflect only bytes actually moving now. Without this a resumed transfer shows a bar
    /// near zero and an ETA of hours for a job that is almost finished.
    Skipped(u64),
    /// A whole file was confirmed already present (size + mtime against the journal —
    /// or a re-hash under --paranoid) and will not be copied this run. Fires only after
    /// the check passes, so `FileDone + FileSkipped` counts are exact, monotonic, and
    /// can never exceed the manifest total.
    FileSkipped,
    /// A file finished, was verified if asked for, and is renamed into place.
    FileDone,
    /// Move mode: everything is copied and proven; the originals are now being removed.
    DeletePhase { total: usize },
    /// One original removed.
    Deleted,
    /// Running total of files that could not be copied so far (locked, unreadable,
    /// failed verify). Carried as a total, not a delta, so the UI cannot drift. The
    /// copy continues past every one of them; this exists so 24,000 failures surface
    /// as a live counter during the run instead of an ambush on the final screen.
    Errors { total: usize },
    /// Periodic time-remaining estimate, in whole seconds. Computed from the manifest's
    /// two populations — small files cost a per-file price (seeks, metadata, AV), large
    /// files cost per byte — because a single bytes/rate extrapolation is wrong by hours
    /// in both directions on mixed trees. `seconds` is the total; the parts are carried
    /// too so the UI can itemise ("214,000 small files ≈ 2 h, then 71 GB ≈ 30 m").
    /// `None` means that part has not been sampled yet; consumers should say "working
    /// out how long…" rather than invent a number.
    Eta {
        seconds: Option<u64>,
        small_left: u64,
        small_secs: Option<u64>,
        big_bytes: u64,
        big_secs: Option<u64>,
    },
}

/// Files below this size are timed per file, not per byte: their cost is the seek and
/// the metadata, and the payload is noise.
const ETA_SMALL: u64 = 1 << 20;

/// The two-population time model behind `Progress::Eta`. Fed from the copy loop; emits
/// at most once a second.
struct EtaModel {
    /// Small files not yet reached.
    small_left: u64,
    /// Bytes of large files not yet reached.
    big_left: u64,
    /// Size of the large file in flight (0 while a small file is), and how much of it
    /// is already accounted for — copied this run or carried forward from a resume.
    cur_big: u64,
    cur_big_done: u64,
    cur_is_small: bool,
    /// Sampling window: completions and large-file bytes since `win_start`.
    win_start: Instant,
    win_small: u64,
    win_big: u64,
    /// Smoothed rates: small files per second, large-file bytes per second.
    rate_small: f64,
    rate_big: f64,
    last_emit: Instant,
}

impl EtaModel {
    fn new(m: &scan::Manifest) -> Self {
        let now = Instant::now();
        EtaModel {
            small_left: m.files.iter().filter(|e| e.size < ETA_SMALL).count() as u64,
            big_left: m.files.iter().filter(|e| e.size >= ETA_SMALL).map(|e| e.size).sum(),
            cur_big: 0,
            cur_big_done: 0,
            cur_is_small: true,
            win_start: now,
            win_small: 0,
            win_big: 0,
            rate_small: 0.0,
            rate_big: 0.0,
            last_emit: now,
        }
    }

    /// A file is being taken up. It leaves "ahead" now whether it ends copied, skipped
    /// or errored — only `completed` adds a rate sample, so the failure paths need no
    /// calls of their own.
    fn start_file(&mut self, size: u64) {
        self.cur_big = 0;
        self.cur_big_done = 0;
        self.cur_is_small = size < ETA_SMALL;
        if self.cur_is_small {
            self.small_left = self.small_left.saturating_sub(1);
        } else {
            self.big_left = self.big_left.saturating_sub(size);
            self.cur_big = size;
        }
    }

    /// The current file finished for real (copied, verified if asked, renamed): count
    /// it toward the small-file rate. Large files sample through `wrote` instead.
    fn completed(&mut self) {
        if self.cur_is_small {
            self.win_small += 1;
        }
        self.cur_big = 0;
        self.cur_big_done = 0;
    }

    /// Freshly written bytes on the current file. Takes the sink too because a large
    /// file can be the whole job for hours — this is the only place its ETA can tick.
    fn wrote(&mut self, n: u64, on: &mut dyn FnMut(Progress)) {
        if self.cur_big > 0 {
            self.cur_big_done += n;
            self.win_big += n;
        }
        self.maybe_emit(on);
    }

    /// Bytes carried forward on the current file (a proven resume prefix): they shrink
    /// the remaining work but sample no rate — nothing was written now.
    fn carried(&mut self, n: u64) {
        if self.cur_big > 0 {
            self.cur_big_done += n;
        }
    }

    fn maybe_emit(&mut self, on: &mut dyn FnMut(Progress)) {
        if self.last_emit.elapsed().as_secs_f64() < 1.0 {
            return;
        }
        self.last_emit = Instant::now();
        let dt = self.win_start.elapsed().as_secs_f64();
        if dt >= 1.0 {
            // Fold the window into the smoothed rates. A rate only updates while its
            // population is actually being worked (its counter moved, or its kind of
            // file is the one in flight): an hour inside one huge file is not evidence
            // that small files got slower, but a stall *on* a small file is.
            let blend = |old: f64, sample: f64| if old > 0.0 { 0.7 * old + 0.3 * sample } else { sample };
            if self.win_small > 0 || self.cur_is_small {
                self.rate_small = blend(self.rate_small, self.win_small as f64 / dt);
            }
            if self.win_big > 0 || self.cur_big > 0 {
                self.rate_big = blend(self.rate_big, self.win_big as f64 / dt);
            }
            self.win_start = Instant::now();
            self.win_small = 0;
            self.win_big = 0;
        }
        let big_remaining =
            self.big_left + self.cur_big.saturating_sub(self.cur_big_done.min(self.cur_big));
        let small_secs = if self.small_left == 0 {
            Some(0)
        } else if self.rate_small > 0.0 {
            Some((self.small_left as f64 / self.rate_small) as u64)
        } else {
            None
        };
        let big_secs = if big_remaining == 0 {
            Some(0)
        } else if self.rate_big > 0.0 {
            Some((big_remaining as f64 / self.rate_big) as u64)
        } else {
            None
        };
        on(Progress::Eta {
            seconds: match (small_secs, big_secs) {
                (Some(a), Some(b)) => Some(a + b),
                _ => None,
            },
            small_left: self.small_left,
            small_secs,
            big_bytes: big_remaining,
            big_secs,
        });
    }
}

/// The engine proper.
///
/// `cancel` is polled between files. Stopping is safe at any point precisely because
/// resume is: the journal records only what is durable, so a cancelled transfer is
/// indistinguishable from an unplugged drive and the same command continues it.
pub fn run_with(
    src: &Path,
    dst: &Path,
    m: &Manifest,
    opts: &Options,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Progress),
) -> io::Result<Summary> {
    let started = Instant::now();
    let mut sum = Summary::default();

    // A file source: the manifest's single entry names the file itself, so the
    // destination must resolve to a *file* path — into an existing directory under
    // the source's name (the `cp` convention), or at the destination path exactly as
    // typed. Resolved once, up front, and the safety check runs against the resolved
    // file rather than the raw argument: `kevat dir/f.txt dir` resolves back onto the
    // source itself, and a move would otherwise delete the only copy.
    let single_dst: Option<PathBuf> = if m.root_is_file {
        let resolved = if dst.is_dir() || spelled_as_dir(dst) {
            match src.file_name() {
                Some(name) => dst.join(name),
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "source has no file name",
                    ))
                }
            }
        } else {
            dst.to_path_buf()
        };
        check_paths(src, &resolved, opts.mode, opts.dry_run)?;
        Some(resolved)
    } else {
        check_paths(src, dst, opts.mode, opts.dry_run)?;
        None
    };

    // Key on the *resolved* destination, not the argument as typed. For a file source,
    // `kevat big.bin out` and `kevat big.bin out/big.bin` name the same physical file;
    // keying on the raw argument gave them separate journals and separate locks, so both
    // ran at once on one .kpart and each truncated under the other's open descriptor.
    let key_dst: &Path = single_dst.as_deref().unwrap_or(dst);

    let jpath = journal::journal_path(src, key_dst, opts.mode, opts.job_tag.as_deref());
    let prev: ResumeState = journal::load(&jpath)?;
    let resuming = !prev.done.is_empty() || prev.partial.is_some();

    if opts.dry_run {
        println!(
            "dry run: would {} {} file(s), {} byte(s) → {}",
            match opts.mode { Mode::Copy => "copy", Mode::Move => "move" },
            m.file_count(),
            m.total_bytes,
            dst.display()
        );
        for (p, why) in &m.skipped {
            println!("  skip {}: {}", p.display(), why);
        }
        sum.elapsed_secs = started.elapsed().as_secs_f64();
        return Ok(sum);
    }

    // One transfer per destination, arbitrated on the destination alone. The journal's
    // own flock is keyed on (src, dst, mode), so it cannot see a second run that
    // differs in source or mode yet writes to the same place. Taken after the dry-run
    // return — a dry run writes nothing and may inspect while a transfer is live —
    // and held (by being bound here) until the run ends.
    let _dest_lock = journal::lock_destination(key_dst)?;

    // After the lock, so a second run refused for the destination says only that —
    // not "resuming: 0 file(s)" first, which read as lost progress.
    if resuming {
        println!(
            "resuming: {} file(s) already done{}",
            prev.done.len(),
            if prev.torn_tail { ", torn journal tail discarded" } else { "" }
        );
    }

    // Files an earlier run finished, and not one of them is here: this is not where they
    // went. Most likely the drive is not mounted and `dst` is the bare folder under it.
    //
    // Part of one file is evidence too, or a run killed inside its first file could not
    // tell. And a finished file may still be under its staging name: the power can go
    // between its record and its rename reaching the drive.
    let begun = prev.partial.as_ref().filter(|p| p.chain.last().map_or(false, |c| c.off > 0));
    if !opts.start_over && (!prev.done.is_empty() || begun.is_some()) {
        let at = |rel: &Path| single_dst.clone().unwrap_or_else(|| dst.join(rel));
        let known = |rel: &str| prev.done.contains_key(rel) || begun.map_or(false, |p| p.rel == rel);
        let found = m.files.iter().any(|e| known(&journal::path_key(&e.rel)) && begun_at(&at(&e.rel)))
            || prev.done.keys().any(|rel| begun_at(&dst.join(rel)));
        if !found {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "nothing copied earlier is at {} — is the drive connected and mounted \
                     there? To copy everything again, add --start-over",
                    dst.display()
                ),
            ));
        }
    }

    // A missing destination root is fatal — nothing can proceed without it. One
    // uncreatable subdirectory (say, the destination already holds a *file* by that
    // name) must cost only the files under it, not the whole transfer; the files
    // themselves then fail one by one, each under its own name. A file source creates
    // no directory at all: the destination path names the file to write.
    let explain = |e: io::Error| {
        io::Error::new(e.kind(), format!("cannot create destination {}: {e}", dst.display()))
    };
    if single_dst.is_none() {
        let fresh = !dst.exists();
        fs::create_dir_all(dst).map_err(explain)?;
        // A folder copied as itself keeps its own permissions; a selection's `src` is only
        // the folder the chosen items sat in.
        if fresh && opts.selection.is_empty() {
            if let Ok(md) = fs::metadata(src) {
                set_mode(dst, mode_of(&md) | 0o700);
            }
        }
    }

    // Refuse doomed or destructive names before byte zero — enumerate-first makes this
    // free. Two families: (a) manifest entries that collide on a case-insensitive
    // destination (an exFAT/NTFS drive — even mounted on Linux), where `README` and
    // `readme` map to ONE destination file: the second copy replaces the first, and in
    // move mode both sources are then unlinked, leaving a file in neither location;
    // (b) on Windows, reserved device names (`con.txt` opens the console — reading it
    // back hangs the transfer) and names Win32 silently rewrites (trailing dots/spaces,
    // `:` starts an alternate data stream that swallows the file's bytes).
    check_manifest_names(dst, m)?;
    check_fat_size_limit(dst, m)?;
    if opts.on_exists == OnExists::Fail {
        // A file source lands at `single_dst`, not `dst/<rel>` — checking the latter
        // found nothing, and `kevat a.txt out/b.txt --exists=fail` kept `b.txt` and
        // exited 0 instead of refusing as asked.
        let clashes = match (&single_dst, m.files.first()) {
            (Some(p), Some(e)) if p.exists() && !matches_destination(p, e) => vec![e.rel.clone()],
            (Some(_), _) => Vec::new(),
            (None, _) => conflicts(dst, m),
        };
        if !clashes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} file(s) already exist at the destination and differ — first: {}",
                    clashes.len(),
                    clashes[0].display()
                ),
            ));
        }
    }

    // From here on, every write has to land on the volume that is there now.
    let root = match &single_dst {
        None => dst.to_path_buf(),
        Some(file) => {
            let parent = file.parent().filter(|p| !p.as_os_str().is_empty());
            let parent = parent.unwrap_or(Path::new(".")).to_path_buf();
            fs::create_dir_all(&parent).map_err(explain)?;
            parent
        }
    };
    let volume = Volume::at(&root);
    // And every original has to come from, and be deleted from, the place they are on now.
    let origin = Volume::at(match src.parent().filter(|_| m.root_is_file) {
        Some(p) if p.as_os_str().is_empty() => Path::new("."),
        Some(p) => p,
        None => src,
    });

    // Tens of thousands of folders on a USB HDD is minutes of real work that moves no
    // file bytes: report it, and honour Stop during it — the file loop below sees the
    // same flag and winds down before the first byte.
    let dir_total = m.dirs.len();
    for (i, dir) in m.dirs.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !volume.present() {
            sum.halted = Some(Halt::Gone);
            break;
        }
        if let Err(err) = make_dir(&src.join(dir), &dst.join(dir)) {
            sum.halted = volume.halt_for(&err);
            if sum.halted.is_some() {
                break;
            }
            sum.errors
                .push((dir.clone(), format!("cannot create directory: {err}")));
            on(Progress::Errors { total: sum.errors.len() });
        }
        if (i + 1) % 128 == 0 || i + 1 == dir_total {
            on(Progress::Dirs { done: i + 1, total: dir_total });
        }
    }

    let mut jr = Journal::create(&jpath)?;
    if !resuming {
        // Absolute paths, not the arguments as typed: `kevat src dst` run from a shell
        // would otherwise record "src" and "dst", and the resume offer in the GUI would
        // display junk and test existence against *its* working directory. Lexical (no
        // symlink resolution) so the string stays human-readable — `stable_key` starts
        // from the same normalisation, so feeding these back resumes under the same key.
        jr.append_and_commit(&Record::Session {
            v: journal::JOURNAL_VERSION,
            names: opts.selection.clone(),
            skip_caches: opts.skip_caches,
            skip_cloud: opts.skip_cloud,
            on_exists: opts.on_exists,
            src: journal::abs_path(src).to_string_lossy().into_owned(),
            // key_dst, not dst: for a file source the destination resolves to the file
            // path, and recording the folder instead made a journal-sourced resume key
            // on a different string — a silent full re-copy.
            dst: journal::abs_path(key_dst).to_string_lossy().into_owned(),
            mode: opts.mode,
            files: m.file_count(),
            bytes: m.total_bytes,
        })?;
    }

    let already_deleted: std::collections::HashSet<String> =
        prev.deleted.iter().cloned().collect();
    let mut placed = Placed::default();
    let mut batch = Batch::new();

    on(Progress::Start);
    let mut eta = EtaModel::new(m);

    for e in &m.files {
        // Between files, never mid-file: the destination is left at a proven
        // checkpoint either way, but stopping on a boundary keeps the common case
        // free of a partial .kpart to reason about.
        if sum.halted.is_some() {
            break;
        }
        if cancel.load(Ordering::Relaxed) {
            sum.stopped = true;
            break;
        }

        let rel = journal::path_key(&e.rel);
        let s = if m.root_is_file {
            src.to_path_buf()
        } else {
            src.join(&e.rel)
        };
        let d = match &single_dst {
            Some(p) => p.clone(),
            None => dst.join(&e.rel),
        };
        let part = part_path(&d);
        eta.start_file(e.size);

        if let Some(rec) = prev.done.get(&rel) {
            if already_present(&s, &d, e, rec, opts.paranoid) {
                sum.files_skipped += 1;
                // Already on the drive from a previous run — count it toward the bar so a
                // resume shows how much is really done, not a bar stuck near zero.
                on(Progress::Skipped(e.size));
                on(Progress::FileSkipped);
                // A move interrupted between the destination being recorded and the
                // source being unlinked leaves the file in both places; that debt is
                // settled uniformly in phase 2 below, which is the single place any
                // source is ever removed.
                if opts.mode == Mode::Move {
                    placed.proven.insert(rel.clone(), rec.hash.clone());
                }
                if let Some(id) = file_id(&d) {
                    placed.landed.insert(id, rel.clone());
                }
                continue;
            }
            // The record proves Kevat once wrote this destination — but its mismatch
            // with the journal now may be the user's (or another tool's) NEWER edit of
            // the destination file, which is exactly what Keep protects. Falling
            // through to the copy path here silently overwrote it; the `if let` above
            // made the Keep arm below structurally unreachable for every journal-backed
            // file. Found by adversarial review.
            if opts.on_exists == OnExists::Keep && d.exists() && !matches_destination(&d, e) {
                sum.files_skipped += 1;
                sum.kept_existing += 1;
                on(Progress::Skipped(e.size));
                on(Progress::FileSkipped);
                continue;
            }
        } else if opts.on_exists != OnExists::Replace
            && d.exists()
            && !matches_destination(&d, e)
        {
            // The destination holds a different file and the user asked to keep it.
            // (OnExists::Fail is refused up front, before byte zero — see below.)
            sum.files_skipped += 1;
            sum.kept_existing += 1;
            on(Progress::Skipped(e.size));
            on(Progress::FileSkipped);
            continue;
        } else if opts.mode == Mode::Copy && matches_destination_deep(&s, &d, e, opts.paranoid) {
            // No journal record — a *previous run finished*, so its journal was removed —
            // but the destination already holds this exact file. Re-copying it would be
            // pure waste, and it is the ordinary case: back up a folder, add a few files
            // next month, run it again. Without this, the second session re-copied the
            // whole tree (and the GUI could refuse outright, since the destination was
            // already full of the first copy).
            //
            // Copy mode only, deliberately. In move mode a skip *unlinks the source*, and
            // size+mtime alone is not proof enough to delete data with no record that
            // Kevat ever wrote that destination — there, re-copy and let verify prove it.
            sum.files_skipped += 1;
            on(Progress::Skipped(e.size));
            on(Progress::FileSkipped);
            eta.maybe_emit(on);
            if let Some(id) = file_id(&d) {
                placed.landed.insert(id, rel.clone());
            }
            continue;
        }

        on(Progress::File { rel: rel.clone() });

        // Resume mid-file only if the checkpoint chain still matches the medium.
        let mut resume_from = 0u64;
        if let Some(p) = prev.partial.as_ref().filter(|p| p.rel == rel) {
            // Everything below the offset is reused unread, so it is only sound if the
            // source is byte-for-byte the file those bytes came from. A source edited
            // while the drive was unplugged would otherwise be spliced onto the old
            // prefix, yielding a destination matching no version that ever existed —
            // and a recorded hash for a file that never existed. A zero size marks a
            // checkpoint from a build that did not record this: treat it as unproven.
            // The mtime compares at nanosecond precision — an older journal's
            // seconds-valued checkpoint simply fails the match and the file restarts,
            // which is the bounded-redo direction (invariant 6).
            let same_source = p
                .chain
                .iter()
                .all(|c| c.src_size != 0 && c.src_size == e.size && c.src_mtime == e.mtime_ns);
            // Every span in the chain is re-hashed off the medium, and the chain must
            // reach back to byte zero. Validating only the newest span — which is what
            // used to happen — left [0, off - span) trusted blind, a region that grew
            // 64 MiB per checkpoint; a bit flipped anywhere in it rode through to the
            // final output with exit 0.
            let covers_from_zero = p.chain.first().map_or(false, |c| c.off == c.span);
            // Validating the chain re-hashes the whole proven prefix off the medium —
            // for a 1 TB file resumed at 95%, hours of reading before one new byte is
            // written. Reporting each span as it is verified is what keeps that from
            // looking like a hang and getting killed, which would restart the same wait.
            let mut checked: u64 = 0;
            let intact = same_source
                && covers_from_zero
                && p.chain.iter().all(|c| {
                    if cancel.load(Ordering::Relaxed) {
                        return false;
                    }
                    let ok = checkpoint_is_intact(&part, c.off, c.span, &c.span_hash);
                    if ok {
                        checked += c.span;
                        on(Progress::Checking { rel: rel.clone(), bytes: checked });
                    }
                    ok
                });
            if intact {
                resume_from = p.chain.last().map_or(0, |c| c.off);
                // The proven prefix is part of the job already done — count it on the bar.
                on(Progress::Skipped(resume_from));
                eta.carried(resume_from);
                println!("  resuming {rel} at {resume_from} byte(s)");
            } else if !same_source {
                println!(
                    "  {}",
                    if p.chain.iter().any(|c| c.src_size == 0) {
                        // Written by a build that did not record the source's identity,
                        // so it proves nothing either way — restart rather than guess.
                        format!("{rel}: earlier progress cannot be verified — copying it again")
                    } else {
                        format!("{rel} changed since it was interrupted — copying it again")
                    }
                );
                let _ = fs::remove_file(&part);
            }
        }

        // Stop pressed during the chain validation above: the cancelled check reads as
        // "not intact", which without this gate falls into copy_file at offset zero —
        // truncating a .kpart holding gigabytes of proven progress because the user
        // asked to STOP. Leave everything as it stands; the next run re-validates the
        // same chain. Found by adversarial review.
        if cancel.load(Ordering::Relaxed) {
            sum.stopped = true;
            break;
        }

        // Per-file, not fatal: a parent that cannot exist (a file sits where the
        // directory should) costs this file alone, and the journal keeps its
        // records for the files that did land.
        if !volume.present() {
            sum.halted = Some(Halt::Gone);
            break;
        }
        if let Some(parent) = d.parent().filter(|p| !p.is_dir()) {
            if let Err(err) = fs::create_dir_all(parent) {
                sum.halted = volume.halt_for(&err);
                if sum.halted.is_some() {
                    break;
                }
                sum.errors.push((
                    e.rel.clone(),
                    format!("cannot create directory {}: {err}", parent.display()),
                ));
                on(Progress::Errors { total: sum.errors.len() });
                continue;
            }
        }

        // Does the volume already fold this name onto a file placed this run? Asked of
        // the filesystem itself, so it is right for every folding rule the volume has.
        // A file still waiting in the batch has only its staging name to be found by.
        let folded = file_id(&d).and_then(|id| placed.landed.get(&id)).cloned().or_else(|| {
            let id = file_id(&part)?;
            batch.held.iter().find(|h| h.id == Some(id)).map(|h| h.rel.clone())
        });
        if let Some(other) = folded.filter(|other| *other != rel) {
            sum.errors.push((e.rel.clone(), shares_a_name(&other)));
            on(Progress::Errors { total: sum.errors.len() });
            continue;
        }

        let copied = match copy_file(
            &s,
            &part,
            resume_from,
            &rel,
            &mut jr,
            cancel,
            &mut |n| {
                on(Progress::Bytes(n));
                eta.wrote(n, &mut *on);
            },
        ) {
            Ok(v) => v,
            Err(fault) => {
                let err = match fault {
                    Fault::Source(err) => {
                        // One reason said once, not every remaining file failing by name.
                        if !origin.present() {
                            sum.halted = Some(Halt::SourceGone);
                        }
                        err
                    }
                    // Without the journal nothing after this could be resumed.
                    Fault::Journal(err) => return Err(err),
                    Fault::Dest(err) => {
                        sum.halted = volume.halt_for(&err);
                        err
                    }
                };
                // A staging file is worth keeping only for its checkpoints, and a file
                // this small has none. Left behind they litter the drive: a tree of cloud
                // placeholders that refuse to download used to leave 24,000 of them.
                let empty = fs::metadata(&part).map_or(false, |m| m.len() == 0);
                if (empty || e.size < CHECKPOINT_EVERY) && sum.halted != Some(Halt::Gone) {
                    let _ = fs::remove_file(&part);
                }
                if sum.halted.is_some() {
                    break;
                }
                // Name both ends: a bare os-error string ("No such file or directory")
                // gives the user nothing to act on when the run touches thousands of
                // paths. The *final* name, not the .kpart it was being staged as —
                // users read the temp suffix as "my file was saved wrong".
                sum.errors.push((
                    e.rel.clone(),
                    format!("cannot copy {} to {}: {err}", s.display(), d.display()),
                ));
                on(Progress::Errors { total: sum.errors.len() });
                continue;
            }
        };
        sum.bytes_written += copied.written;
        // Stopped inside this file: its .kpart and checkpoint are durable, so the next
        // run continues from here. Nothing is renamed, verified or recorded as done.
        if copied.stopped {
            sum.stopped = true;
            break;
        }

        // Flushed, checked, named and recorded together; a large file is flushed already
        // and does not wait. Nothing is deleted here in a move — see phase 2 below.
        let waits = copied.unsynced.is_some();
        let (size, mtime, mtime_ns) = (e.size, e.mtime, e.mtime_ns);
        batch.push(Held { rel, size, mtime, mtime_ns, id: file_id(&part), path: d, part, copied });
        eta.completed();
        eta.maybe_emit(on);
        if !waits || batch.due() {
            settle(&mut batch, opts.verify, &volume, &mut jr, cancel, &mut placed, &mut sum, on)?;
            if sum.stopped {
                break;
            }
        }
    }

    // Stop, a full drive or a missing original ends the loop with files still waiting;
    // they are written, so they are finished properly.
    settle(&mut batch, opts.verify, &volume, &mut jr, cancel, &mut placed, &mut sum, on)?;
    let proven = placed.proven;
    if sum.halted.is_none() && !volume.present() {
        sum.halted = Some(Halt::Gone);
    }

    // ── symbolic links ───────────────────────────────────────────────────────
    //
    // Recreated as links, after every file and folder exists so a relative target
    // already resolves. No journal record: placing a link is idempotent (one that is
    // already there and correct is accepted as done), so a resume simply does this
    // pass again. Links are recreated, never followed — the link's own text is the
    // thing copied, the way `cp -a` and `rsync -a` do it.
    let mut proven_links: Vec<usize> = Vec::new();
    if !sum.stopped && sum.halted.is_none() {
        for (i, l) in m.links.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                sum.stopped = true;
                break;
            }
            let d = dst.join(&l.rel);
            match place_link(&l.target, &d, opts.on_exists) {
                Ok(true) => {
                    sum.links_copied += 1;
                    proven_links.push(i);
                }
                Ok(false) => sum.kept_existing += 1,
                Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                    sum.links_unsupported.push(l.rel.clone());
                }
                Err(err) => {
                    sum.halted = volume.halt_for(&err);
                    if sum.halted.is_some() {
                        break;
                    }
                    sum.errors.push((l.rel.clone(), format!("cannot create link: {err}")));
                    on(Progress::Errors { total: sum.errors.len() });
                }
            }
        }
    }

    // The last batch's final names are still only in memory, and the journal that could
    // bring them back is about to be removed. A move does this below, before it deletes.
    if opts.mode == Mode::Copy && sum.files_copied > 0 && sum.halted.is_none() {
        // Best effort: every file's data is safe already, and some network drives have no
        // way to do this. Only a drive that is itself in trouble is worth stopping for.
        if let Err(err) = sync_names(&root) {
            sum.halted = volume.halt_for(&err);
        }
    }

    // ── phase 2: remove the originals ────────────────────────────────────────
    //
    // Move deletes nothing until everything is copied, verified and durable. Deleting
    // per file looked safe — each unlink followed that file's own proof — but the proof
    // was weaker than it appeared: the verify pass re-reads bytes written seconds
    // earlier, which the OS serves from its page cache, so it attests that the kernel
    // took the data, not that the drive holds it. A dying disk or a USB bridge that
    // acknowledges a flush it has not performed passes every per-file check while the
    // originals disappear one by one; by the time anything looks wrong, thousands of
    // sources exist only on failing hardware.
    //
    // Doing it in one phase makes a real proof affordable: a single barrier over the
    // whole destination, forced once, before the first source is touched. It also means
    // a wrong drive, a dying drive, a full drive or a change of mind costs nothing —
    // Stop before this point and the source tree is still whole.
    //
    // The barrier makes the copies durable; it does not say they are right, or that they
    // are there. So each original is given up only against its own copy, looked at now:
    // present on the volume this run started on, the right size, and, for the small files
    // where it costs little, read once more after the barrier.
    if opts.mode == Mode::Move && !sum.stopped && sum.halted.is_none() && sum.errors.is_empty() {
        // The barrier. Per-file this was `sync_dir` on each parent; once, here, it is
        // both stronger and cheaper.
        if let Err(err) = sync_destination(dst, m) {
            sum.errors.push((
                PathBuf::from("."),
                format!("cannot make the destination durable: {err} — originals kept"),
            ));
        } else {
            jr.append_and_commit(&Record::AllCopied)?;
            on(Progress::DeletePhase { total: proven.len() });
            for e in &m.files {
                if cancel.load(Ordering::Relaxed) {
                    sum.stopped = true;
                    break;
                }
                let rel = journal::path_key(&e.rel);
                let Some(hash) = proven.get(&rel).filter(|_| !already_deleted.contains(&rel)) else {
                    continue;
                };
                let s_path = if m.root_is_file { src.to_path_buf() } else { src.join(&e.rel) };
                let md = match fs::metadata(&s_path) {
                    Ok(md) => md,
                    // Not there, and not because the drive it is on has gone: an earlier
                    // run deleted it.
                    Err(err) if err.kind() == io::ErrorKind::NotFound && origin.present() => continue,
                    Err(_) if !origin.present() => {
                        sum.halted = Some(Halt::SourceGone);
                        break;
                    }
                    Err(err) => {
                        sum.errors.push((e.rel.clone(), format!("source not removed: {err}")));
                        continue;
                    }
                };
                // The one hazard this design introduces: the gap between copying a file
                // and deleting it is now the length of the whole job, and the user may
                // have edited it in between. Deleting then would destroy the edit while
                // the destination kept the stale bytes. Re-check identity at nanosecond
                // precision — the same gate `already_present` uses — and keep anything
                // that changed. Withholding `Complete` leaves the journal, so the next
                // run re-copies the new version and settles it properly.
                if md.len() != e.size || scan::mtime_ns_of(&md) != e.mtime_ns {
                    sum.errors.push((
                        e.rel.clone(),
                        "changed since it was copied — original kept".to_string(),
                    ));
                    continue;
                }
                let d = single_dst.clone().unwrap_or_else(|| dst.join(&e.rel));
                let there = volume.present()
                    && fs::metadata(&d).map_or(false, |md| md.is_file() && md.len() == e.size);
                if !there {
                    if !volume.present() {
                        sum.halted = Some(Halt::Gone);
                        break;
                    }
                    sum.errors.push((
                        e.rel.clone(),
                        "its copy is no longer on the drive — original kept".to_string(),
                    ));
                    continue;
                }
                if opts.verify && e.size < INLINE_MAX {
                    match hash_file(&d) {
                        Ok(back) if format!("{back:032x}") == *hash => {}
                        Ok(_) => {
                            // Take the bad copy away, or the next run would accept it by
                            // its size and date and arrive here again.
                            let _ = fs::remove_file(&d);
                            sum.errors.push((
                                e.rel.clone(),
                                "verify failed: what reached the drive differs — original kept"
                                    .to_string(),
                            ));
                            continue;
                        }
                        Err(err) => {
                            sum.halted = volume.halt_for(&err);
                            if sum.halted.is_some() {
                                break;
                            }
                            sum.errors.push((
                                e.rel.clone(),
                                format!("verify unreadable: {err} — original kept"),
                            ));
                            continue;
                        }
                    }
                }
                match remove_source(&s_path) {
                    Ok(()) => {
                        // Group-committed: losing this record redoes as an unlink of an
                        // already-absent file, which the next run skips.
                        jr.append(&Record::SourceDeleted { rel: rel.clone() })?;
                        if jr.should_commit() {
                            jr.commit()?;
                        }
                        sum.sources_deleted += 1;
                        on(Progress::Deleted);
                    }
                    Err(_) if !origin.present() => {
                        sum.halted = Some(Halt::SourceGone);
                        break;
                    }
                    Err(err) => sum
                        .errors
                        .push((e.rel.clone(), format!("source not removed: {err}"))),
                }
            }
            jr.commit()?;
            if sum.halted.is_none() && !origin.present() {
                sum.halted = Some(Halt::SourceGone);
            }
            // Source links whose destination link was placed above. Re-read each one
            // first: a link retargeted since the scan is kept, like a changed file.
            for i in &proven_links {
                if sum.stopped || sum.halted.is_some() {
                    break;
                }
                let l = &m.links[*i];
                let s_path = src.join(&l.rel);
                match fs::read_link(&s_path) {
                    Ok(t) if t == l.target => match fs::remove_file(&s_path) {
                        Ok(()) => sum.sources_deleted += 1,
                        Err(err) => sum
                            .errors
                            .push((l.rel.clone(), format!("source link not removed: {err}"))),
                    },
                    Ok(_) => sum.errors.push((
                        l.rel.clone(),
                        "link changed since it was copied — original kept".to_string(),
                    )),
                    Err(_) => {} // already gone
                }
            }
            // Empty source folders go too — that is what "move" means to anyone.
            // `remove_dir` refuses a non-empty directory, so a folder still holding a
            // kept (changed) original, a skipped symlink or a stranger's file stays, by
            // construction. Deepest first; the chosen root itself is left in place.
            if sum.errors.is_empty() && !sum.stopped && sum.halted.is_none() {
                let mut dirs: Vec<&PathBuf> = m.dirs.iter().collect();
                dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
                for dir in dirs {
                    if fs::remove_dir(src.join(dir)).is_ok() {
                        sum.dirs_removed += 1;
                    }
                }
            }
        }
    }

    let job_done = sum.errors.is_empty() && !sum.stopped && sum.halted.is_none();
    if job_done {
        jr.append_and_commit(&Record::Complete)?;
        jr.remove()?;
    }
    sum.elapsed_secs = started.elapsed().as_secs_f64();
    // Local history line, best-effort — recording must never fail a finished transfer.
    journal::history_append(&journal::HistoryEntry {
        at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
        src: journal::abs_path(src).to_string_lossy().into_owned(),
        dst: journal::abs_path(dst).to_string_lossy().into_owned(),
        mode: opts.mode,
        copied: sum.files_copied,
        skipped: sum.files_skipped,
        bytes: sum.bytes_written,
        secs: sum.elapsed_secs,
        errors: sum.errors.len(),
        done: job_done,
    });
    Ok(sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The probe is the only same-directory defence that works on Windows, where
    /// `same_file` cannot compare inodes. Exercised here through a symlink so it is
    /// tested on its own rather than shadowed by the inode check.
    #[test]
    fn probe_detects_the_same_directory_through_an_alias() {
        let base = std::env::temp_dir().join(format!("kevat-probe-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let real = base.join("real");
        let other = base.join("other");
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(&other).unwrap();

        #[cfg(unix)]
        {
            let alias = base.join("alias");
            std::os::unix::fs::symlink(&real, &alias).unwrap();
            assert!(probe_same_dir(&real, &alias), "alias of the same directory");
            assert!(!probe_same_dir(&real, &other), "genuinely different directories");
            // Nothing may be left behind by either outcome.
            assert_eq!(fs::read_dir(&real).unwrap().count(), 0, "probe not cleaned up");
        }

        let _ = fs::remove_dir_all(&base);
    }

    /// The 8.3 heuristic must fire on the one unambiguous pairing and on nothing else.
    #[test]
    fn short_name_alias_heuristic() {
        assert_eq!(
            short_alias_parts("LONGFI~1.TXT"),
            Some(("LONGFI".into(), "TXT".into()))
        );
        assert_eq!(short_alias_parts("progra~1"), Some(("PROGRA".into(), "".into())));
        assert_eq!(short_alias_parts("a~b.txt"), None, "tail must be digits");
        assert_eq!(short_alias_parts("notes~1.markdown"), None, "ext too long");
        assert_eq!(short_alias_parts("my file~1.txt"), None, "spaces never in an alias");

        assert_eq!(
            short_name_prefix("Long file name.txt"),
            ("LONGFI".into(), "TXT".into())
        );
        assert_eq!(short_name_prefix("Program Files"), ("PROGRA".into(), "".into()));
        assert_eq!(short_name_prefix("a.b.c.markdown"), ("ABC".into(), "MAR".into()));
        assert!(fits_8_3("README.TXT"));
        assert!(fits_8_3("readme.txt"), "case alone earns no alias");
        assert!(!fits_8_3("readme.markdown"));
        assert!(!fits_8_3("Long file name.txt"));
    }
}
