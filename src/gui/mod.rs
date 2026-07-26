//! The graphical front end.
//!
//! No eframe: it exists to bind egui to `glow` (OpenGL) or `wgpu`, and this GUI
//! deliberately links neither. So it drives `winit` directly, paints into a `softbuffer` framebuffer with
//! the CPU rasterizer in [`raster`], and pulls in no GL, no Mesa and no GPU driver.
//!
//! Threading model: the engine runs on a worker thread and publishes into atomics, and
//! the UI samples them at 10 fps. The UI thread never touches the filesystem while a
//! transfer is running, so a stalled drive cannot freeze the window.

mod canvas;
mod drives;
#[cfg(test)]
mod harness;
mod home;
mod icon;
mod picker;
mod raster;
mod theme;

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use egui::{Align, Color32, FontFamily, FontId, Layout, RichText, Rounding, Stroke, Vec2};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

use crate::engine::{self, Options, Progress, Summary};
use crate::journal;
use crate::journal::Mode;
use crate::scan;
use picker::Browser;
use theme::Palette;

/// Transfers repaint at 10 fps. A CPU rasterizer makes a full-window repaint costly,
/// and nothing in a progress readout benefits from more.
const TICK: Duration = Duration::from_millis(100);

static WAKE: OnceLock<Mutex<EventLoopProxy<()>>> = OnceLock::new();

/// Ask for a repaint from any thread. The window sleeps until something happens, so work
/// done elsewhere has to say when it is finished.
fn wake() {
    if let Some(p) = WAKE.get().and_then(|p| p.lock().ok()) {
        let _ = p.send_event(());
    }
}

// ── shared state between the UI and the worker ───────────────────────────────

#[derive(Default)]
struct Shared {
    /// Move mode phase 2: how many originals there are to remove, and how many are
    /// gone. `deleting_total` is 0 until every file is copied and proven.
    deleting_total: AtomicUsize,
    deleted: AtomicUsize,
    /// Bytes of an already-written prefix verified so far, while a resume re-checks it;
    /// 0 when not checking. Drives the "Checking what's already there" line.
    checking: AtomicU64,
    /// Entries the scan could not take (symlinks, unreadable files) with the reason.
    /// The CLI prints these; the GUI used to drop them silently and show a clean
    /// "Copied" over a transfer that had quietly omitted files.
    scan_skipped: Mutex<Vec<(PathBuf, String)>>,
    files_total: AtomicUsize,
    files_done: AtomicUsize,
    files_skipped: AtomicUsize,
    bytes_total: AtomicU64,
    /// Everything done so far — freshly written plus carried-forward — drives the bar.
    bytes_done: AtomicU64,
    /// Only bytes actually written this run — drives the speed and the ETA, so a resume
    /// that carries forward 39 of 40 GB does not report a false 4 GB/s or a wrong ETA.
    bytes_fresh: AtomicU64,
    finished: AtomicBool,
    cancel: AtomicBool,
    /// Set when the user presses Stop, so the button can show it was heard.
    stopping: AtomicBool,
    current: Mutex<String>,
    outcome: Mutex<Option<Result<Summary, String>>>,
    /// Why nothing was started. The person is taken back to where they pressed the button.
    back: Mutex<Option<String>>,
    /// Folder-skeleton phase: folders made so far and the total. Total stays 0 until
    /// the phase starts; on a big tree it is minutes of drive work that moves no file
    /// bytes, and without its own line it reads as a hang.
    dirs_done: AtomicUsize,
    dirs_total: AtomicUsize,
    /// The engine's itemised time estimate. Seconds, with 0 meaning "not known yet";
    /// a known sub-minute estimate is stored as 1. Split kept so the running screen
    /// can say *why* — "the small files are most of it".
    eta_secs: AtomicI64,
    eta_small_left: AtomicU64,
    eta_small_secs: AtomicI64,
    eta_big_bytes: AtomicU64,
    eta_big_secs: AtomicI64,
    /// How many manifest files sit inside app-cache folders (AppData, node_modules…)
    /// when the skip-caches choice was OFF. Drives the mid-copy hint that stopping and
    /// re-starting without them would finish much sooner.
    cache_files: AtomicUsize,
    /// Files that could not be copied so far. Shown live: 24,000 failures must build
    /// up in front of the user, not ambush them on the final screen.
    errors: AtomicUsize,
}

impl Shared {
    fn go_back(&self, why: &str) {
        *self.back.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.to_string());
        self.finished.store(true, Ordering::Release);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Screen {
    Pick,
    Running,
    Done,
    Erase,
    History,
}

/// State for the erase-a-drive flow, kept separate so the dangerous path shares nothing
/// with the ordinary copy state.
#[derive(Default)]
struct EraseState {
    drives: Vec<DriveInfo>,
    selected: Option<usize>,
    fs: Option<Fs>,
    /// The user must type the drive's name here to arm the Erase button.
    confirm: String,
    status: Option<Result<String, String>>,
    /// The format runs off the UI thread: it blocks through the polkit/UAC prompt
    /// and the whole mkfs, and a window frozen mid-format invites a yank.
    busy: Option<Arc<Mutex<Option<Result<String, String>>>>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Source,
    Dest,
}

/// Which way the transfer points. The drive restriction always sits on the drive side:
/// forward locks the destination to external drives, reverse locks the source. The
/// two pictures at the top always show which it is; it is never inferred from the paths.
#[derive(Clone, Copy, PartialEq)]
enum Direction {
    ToDrive,
    FromDrive,
}

struct Ui {
    screen: Screen,
    /// Forward ("to a drive") or reverse ("from a drive"). Toggling clears the picked
    /// paths — the two fields swap semantics, and predictability beats cleverness.
    direction: Direction,
    src: Option<PathBuf>,
    /// A multi-selection: `src` is then the folder holding these entries, and each keeps
    /// its own name at the destination. Empty for an ordinary single source.
    src_names: Vec<PathBuf>,
    /// What to do about destination files that already exist and differ. Replace is the
    /// backup default, but the count is always stated first — silently overwriting a
    /// newer file at the destination was the one way this app could lose data without
    /// saying so.
    on_exists: engine::OnExists,
    /// What the main screen has found out about the choice so far: how much there is,
    /// and what it would mean for the place it is going.
    counted: home::Later<home::Counted>,
    outlook: home::Later<home::Outlook>,
    options_open: bool,
    /// Height of the start button and what sits over it, as last drawn.
    foot: f32,
    /// Held while a transfer runs so the machine cannot sleep under it; dropped when
    /// the transfer ends, which releases the block.
    awake: Option<StayAwake>,
    dst: Option<PathBuf>,
    mode: Mode,
    verify: bool,
    /// Leave out app-cache folders (AppData, node_modules, .cache…) at scan time.
    /// Off by default: a copier that silently omits folders is worse than a slow one;
    /// this is a choice the user makes with the folder names in front of them.
    skip_caches: bool,
    /// Leave out cloud-sync folders — OneDrive/Dropbox/Google Drive/iCloud, matched by
    /// name prefix ("OneDrive - Tenant" carries the tenant in the name). Separate from
    /// caches on purpose: these are real data with a server-side copy, not rebuildable
    /// junk, so they get their own explicit choice. Names that don't exist on this
    /// platform simply never match.
    skip_cloud: bool,
    /// One-shot: relative paths to leave out of the next run — the "finish without
    /// the unreadable files" button. Consumed by `start()`, never persisted: giving
    /// up on a file must be chosen per run, not remembered silently.
    skip_rels: Vec<PathBuf>,
    /// One-shot, like `skip_rels`: copy everything again even though none of the files
    /// already copied were found where they went.
    start_over: bool,
    /// Smoothed files-per-second over the last few seconds, and the last sample point.
    /// Small-file stretches sit at 1–3 MB/s where the byte speed looks broken; the
    /// per-file rate is the number that is actually moving.
    file_rate: f64,
    file_rate_prev: Option<(Instant, usize)>,
    browser: Browser,
    shared: Arc<Shared>,
    started: Option<Instant>,
    error: Option<String>,
    dark: bool,
    logo: Option<egui::TextureHandle>,
    /// Result of a "safely remove" the user asked for on the done screen, kept so its
    /// outcome stays on screen. None until they press the button.
    eject_status: Option<Result<String, String>>,
    /// An eject running on its worker thread. Ejecting flushes — seconds on a slow
    /// drive — and a frozen window at exactly that moment invites the user to yank the
    /// cable, the one event eject exists to prevent. The UI shows "Removing safely…"
    /// and polls this instead.
    eject_busy: Option<Arc<Mutex<Option<Result<String, String>>>>>,
    /// The About panel is a modal overlay, not a screen, so opening it never disturbs a
    /// transfer running underneath — closing it returns to exactly where you were.
    show_about: bool,
    /// Whether a Devanagari fallback font was installed — the About text shows केवट only
    /// when it can actually be drawn, never as tofu.
    deva: bool,
    erase: EraseState,
    /// A Move deletes originals, so the Start button arms first: one click asks for
    /// confirmation, the second commits. Reset whenever the mode or selection changes.
    move_armed: bool,
    /// The removable drive we last auto-filled as the destination. Recorded so that when
    /// exactly one drive is present we fill it in once, but never re-fight the user if they
    /// clear or change it — a second auto-fill only happens for a *different* drive.
    auto_dst: Option<PathBuf>,
    /// Interrupted transfers found on launch — the "continue where you left off?" card.
    /// Loaded once; entries drop off when continued or dismissed. Never deletes a
    /// journal: dismissing hides the offer, the debt stays on disk for next launch.
    pending: Vec<journal::Pending>,
    /// Transfer history, loaded when the History screen is opened (never per frame).
    history: Vec<journal::HistoryEntry>,
    /// True when `dst` came from a journal's session line and is already the *effective*
    /// destination. `start()` must then skip `effective_dst` — re-applying it would nest
    /// a second folder level, change the journal key, and silently re-copy everything.
    /// Every manual destination pick resets this.
    exact_dst: bool,
    /// Where the last run started put things, for the finished screen and for Continue.
    landed: Option<PathBuf>,
    /// The screen that run was started from, and what it was showing.
    before: Option<(Screen, Arc<Shared>)>,
    /// What was found where the unfinished job on offer left off, and the answer before it.
    card: home::Later<CardLook>,
    card_was: Option<CardLook>,
    /// A connected drive being opened, and what came of the last try.
    opening: Option<Opening>,
    open_note: Option<(PathBuf, String)>,
    /// Second-click arming for the resume card's risky paths (a Move, or a destination
    /// where none of the already-done files can be found).
    pending_armed: bool,
}

impl Ui {
    fn new(dark: bool, deva: bool) -> Self {
        Ui {
            screen: Screen::Pick,
            direction: Direction::ToDrive,
            src: None,
            src_names: Vec::new(),
            on_exists: engine::OnExists::Replace,
            counted: home::Later::default(),
            outlook: home::Later::default(),
            options_open: false,
            foot: 0.0,
            awake: None,
            dst: None,
            mode: Mode::Copy,
            verify: false,
            skip_caches: false,
            skip_cloud: false,
            skip_rels: Vec::new(),
            start_over: false,
            file_rate: 0.0,
            file_rate_prev: None,
            browser: Browser::new(),
            shared: Arc::new(Shared::default()),
            started: None,
            error: None,
            dark,
            logo: None,
            eject_status: None,
            eject_busy: None,
            show_about: false,
            deva,
            erase: EraseState::default(),
            move_armed: false,
            auto_dst: None,
            // One read at launch. A directory of a few journals parses in microseconds,
            // and the card is the first thing a crash-survivor needs to see.
            pending: journal::pending(),
            history: Vec::new(),
            exact_dst: false,
            landed: None,
            before: None,
            card: home::Later::default(),
            card_was: None,
            opening: None,
            open_note: None,
            pending_armed: false,
        }
    }

    /// The scan filter the current checkboxes describe — one builder so the real run
    /// and the conflict pre-count can never disagree about what is in the job.
    fn scan_filter(&self) -> scan::Filter {
        let mut f =
            if self.skip_caches { scan::Filter::caches() } else { scan::Filter::none() };
        if self.skip_cloud {
            for c in scan::CLOUD_PREFIXES {
                f.add_prefix(c);
            }
        }
        f
    }

    /// The field the drive restriction sits on for the current direction.
    fn locked_field(&self) -> Field {
        match self.direction {
            Direction::ToDrive => Field::Dest,
            Direction::FromDrive => Field::Source,
        }
    }

    /// Switch direction, clearing everything the two fields' swapped semantics could
    /// poison: the picked paths (a dest has folder-nesting semantics a source does not),
    /// the auto-fill guard, an armed Move, a journal-sourced exact destination, and any
    /// stale refusal message.
    fn set_direction(&mut self, dir: Direction) {
        if self.direction == dir {
            return;
        }
        self.direction = dir;
        self.src = None;
        self.src_names.clear();
        self.dst = None;
        self.skip_rels.clear();
        self.auto_dst = None;
        self.move_armed = false;
        self.exact_dst = false;
        self.error = None;
        self.browser.open_for = None;
        self.browser.drive_root = None;
        self.browser.locked = self.locked_field();
    }

    /// Where the files actually end up, which is not always the folder chosen: one folder
    /// arrives as a folder of its own name inside it.
    fn landing(&self) -> Option<PathBuf> {
        let (src, dst) = (self.src.as_ref()?, self.dst.as_ref()?);
        // A resumed job's destination is already the final one, and a selection lands
        // directly in the folder chosen.
        Some(if self.exact_dst || !self.src_names.is_empty() {
            dst.clone()
        } else {
            // From what was counted when there is that, so that drawing asks no drive.
            effective_dst(src, dst, self.one_file().unwrap_or_else(|| !src.is_dir()))
        })
    }

    /// Leave this job, and start the next with a clean slate. If it is not finished it
    /// stays on offer.
    fn set_aside(&mut self) {
        if let (Some(src), Some(dst)) = (self.src.take(), self.landed.take()) {
            let (src, dst) = (journal::abs_path(&src), journal::abs_path(&dst));
            let same = |j: &journal::Pending| j.src == src && j.dst.starts_with(&dst);
            self.pending.retain(|j| !same(j));
            if let Some(job) = journal::pending().into_iter().find(same) {
                self.pending.insert(0, job);
            }
            (self.card_was, self.pending_armed) = (None, false);
        }
        // Deleting originals is chosen each time, never carried over to the next job by a
        // tick made for the last one.
        self.mode = Mode::Copy;
        self.verify = false;
        self.move_armed = false;
        self.on_exists = engine::OnExists::Replace;
        self.src_names.clear();
        self.skip_rels.clear();
        self.start_over = false;
        self.options_open = false;
        // A resumed job goes to the exact place it was going to; the next one does not.
        if std::mem::take(&mut self.exact_dst) {
            self.dst = None;
            self.auto_dst = None;
        }
    }

    /// Open a drive that is plugged in and waiting. `take`: it is what was being chosen, and
    /// not only somewhere to look.
    fn open_waiting(&mut self, w: &drives::Waiting, take: bool) {
        if self.opening.is_some() {
            return;
        }
        if w.locked {
            let s = "Locked. Unlock it in your file manager, and it can be used here.";
            self.open_note = Some((w.dev.clone(), s.into()));
            return;
        }
        self.open_note = None;
        let slot = Arc::new(Mutex::new(None));
        let (answer, dev) = (slot.clone(), w.dev.clone());
        std::thread::spawn(move || {
            let at = drives::open(&dev);
            if let Ok(mut a) = answer.lock() {
                *a = Some(at);
            }
            wake();
        });
        self.opening = Some(Opening { dev: w.dev.clone(), label: w.label.clone(), take, slot });
    }

    /// Act on a drive that has finished opening.
    fn opened(&mut self) {
        let Some(at) = self.opening.as_ref().and_then(|o| o.slot.lock().ok()?.take()) else { return };
        let Some(o) = self.opening.take() else { return };
        match at {
            Ok(root) => {
                #[cfg(test)]
                drives::pretend_opened(&o.dev);
                // Only while the question is still on the screen.
                if let Some(field) = self.browser.open_for {
                    picker::use_drive(self, field, root, o.take);
                }
            }
            Err(why) => {
                eprintln!("could not open {}: {why}", o.dev.display());
                let s = format!("“{}” couldn't be opened. Try it in your file manager first.", o.label);
                self.open_note = Some((o.dev, s));
            }
        }
    }

    /// Nothing was started: back to where the button was, with the reason beside it.
    fn go_back(&mut self, why: String) {
        let (screen, shared) = self.before.take().unwrap_or((Screen::Pick, Arc::default()));
        self.screen = screen;
        self.shared = shared;
        if screen == Screen::Pick && self.exact_dst {
            self.set_aside(); // the card it was started from comes back
        }
        self.error = Some(why);
    }

    fn palette(&self) -> Palette {
        if self.dark {
            theme::DARK
        } else {
            theme::LIGHT
        }
    }

    fn start(&mut self) {
        // Continue goes where the run before it went, whatever has become of either place.
        let again = self.landed.clone().filter(|_| self.screen == Screen::Done);
        let (Some(src), Some(picked), Some(dst)) =
            (self.src.clone(), self.dst.clone(), again.or_else(|| self.landing()))
        else {
            return;
        };
        // An eject worker may still be unmounting the very drive this would write to.
        if self.eject_busy.is_some() {
            self.error = Some("The drive is still being removed — wait a moment.".into());
            return;
        }
        let names = self.src_names.clone();
        let multi = !names.is_empty();
        let (exact, reverse) = (self.exact_dst, self.direction == Direction::FromDrive);
        // Files that differ there are replaced only if the person was told of them.
        let told = self.told_of().filter(|_| {
            self.screen == Screen::Pick && !exact && self.on_exists == engine::OnExists::Replace
        });
        self.landed = Some(dst.clone());
        self.before = Some((self.screen, self.shared.clone()));
        let shared = Arc::new(Shared::default());
        self.shared = shared.clone();
        self.started = Some(Instant::now());
        self.error = None;
        self.eject_status = None;
        self.awake = Some(StayAwake::new());
        self.screen = Screen::Running;
        self.file_rate = 0.0;
        self.file_rate_prev = None;
        let filter = self.scan_filter();
        // One-shot by construction: giving up on files is a per-run choice.
        let skip_rels = std::mem::take(&mut self.skip_rels);

        let opts = Options {
            mode: self.mode,
            // Verify defaults ON for move (set when the mode is chosen) but can be
            // turned off — the two-phase rule still holds either way: originals are
            // deleted only after every file is copied and one durability barrier has
            // been forced over the whole destination. A resume across a crash/power
            // cut always forces the check (ARCHITECTURE D2): the files written this
            // run are re-read, cheaply.
            on_exists: self.on_exists,
            verify: self.verify || self.exact_dst,
            // Two selections made in the same folder share that folder as their source
            // path, so the selection itself must enter the journal key or they would
            // resume each other's work.
            job_tag: if multi {
                let mut key = String::new();
                for n in &names {
                    key.push_str(&n.to_string_lossy());
                    key.push('\u{0}');
                }
                Some(format!("{:032x}", xxhash_rust::xxh3::xxh3_128(key.as_bytes())))
            } else {
                None
            },
            paranoid: false,
            start_over: std::mem::take(&mut self.start_over),
            dry_run: false,
            selection: names.iter().map(|n| n.to_string_lossy().into_owned()).collect(),
            skip_caches: self.skip_caches,
            skip_cloud: self.skip_cloud,
        };

        let guard = shared.clone();
        std::thread::spawn(move || {
            // A panic anywhere in the scan or the engine must not leave the Running
            // screen spinning forever with Stop dead and every chip hidden; report it
            // and finish like any other failure.
            let body = std::panic::AssertUnwindSafe(move || {
            if let Some(why) = cannot_start(&src, &picked, exact, reverse) {
                return shared.go_back(&why);
            }
            let mut manifest = match if multi {
                scan::scan_selected_with(&src, &names, &filter)
            } else {
                scan::scan_with(&src, &filter)
            } {
                Ok(m) => m,
                Err(e) => {
                    *shared.outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(Err(format!("What you chose can't be read: {e}")));
                    shared.finished.store(true, Ordering::Release);
                    return;
                }
            };
            // "Finish without the unreadable files": the files chosen on the error
            // screen leave the job before any totals are computed, so this run can
            // genuinely complete. Reported below like every other omission.
            let mut gave_up: Vec<PathBuf> = Vec::new();
            if !skip_rels.is_empty() {
                let skip: std::collections::HashSet<&PathBuf> = skip_rels.iter().collect();
                manifest.files.retain(|e| {
                    let keep = !skip.contains(&e.rel);
                    if !keep {
                        gave_up.push(e.rel.clone());
                    }
                    keep
                });
                manifest.total_bytes = manifest.files.iter().map(|e| e.size).sum();
            }
            shared
                .files_total
                .store(manifest.file_count(), Ordering::Relaxed);
            shared.bytes_total.store(manifest.total_bytes, Ordering::Relaxed);
            // When app caches were NOT left out, count how many manifest files a cache
            // filter would have pruned — the running screen turns a big number into a
            // "stop, tick the box, start again" hint, and resume makes that flow free.
            if filter.is_empty() {
                let would_skip = scan::Filter::caches();
                // For a multi-selection, skip the first component: it is a root the
                // user chose by name, which the filter is defined never to prune —
                // counting it promised savings the checkbox cannot deliver.
                let n = manifest
                    .files
                    .iter()
                    .filter(|e| {
                        if multi {
                            would_skip
                                .matches_path(&e.rel.components().skip(1).collect::<PathBuf>())
                        } else {
                            would_skip.matches_path(&e.rel)
                        }
                    })
                    .count();
                shared.cache_files.store(n, Ordering::Relaxed);
            }
            let mut noted = manifest.skipped.clone();
            for p in &manifest.excluded {
                noted.push((p.clone(), "left out, as asked".into()));
            }
            for p in &gave_up {
                noted.push((p.clone(), "couldn't be read last time — left out, as asked".into()));
            }
            if !noted.is_empty() {
                if let Ok(mut sk) = shared.scan_skipped.lock() {
                    *sk = noted;
                }
            }
            // Everything skipped means nothing was copied — never report that as done,
            // the same refusal the CLI makes.
            if manifest.file_count() == 0 && !manifest.skipped.is_empty() {
                *shared.outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(Err(
                    "nothing was copied — every entry was skipped (symlinks or unreadable files)"
                        .to_string(),
                ));
                shared.finished.store(true, Ordering::Release);
                return;
            }

            // Refuse a doomed transfer up front. Only when we can actually read the free
            // space *and* it is clearly short — an unreadable figure means proceed, never
            // block on a guess. A move within one filesystem needs no new space, but the
            // GUI cannot copy across into the same tree (check_paths forbids it), so the
            // straightforward size-versus-free comparison is the right one here.
            // Compare what is still to WRITE, not the manifest total: on a resume or a
            // repeat run the files already on the drive are exactly what consumed its
            // free space, so the full total refuses the transfer that is nearly done —
            // and a drive sized to the data is the headline case.
            if let Some((needed, free)) = engine::shortfall(&dst, &manifest, opts.on_exists) {
                *shared.outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(Err(format!(
                    "Not enough room: {} still to copy, {} free there. Nothing was written.",
                    human(needed),
                    human(free)
                )));
                shared.finished.store(true, Ordering::Release);
                return;
            }

            // The question was asked about what was there then. Anything that has turned up
            // since would be replaced without a word.
            if told.is_some_and(|n| engine::conflicts(&dst, &manifest).len() > n) {
                return shared.go_back("What is there has changed since it was checked. Nothing was copied yet.");
            }

            let s = shared.clone();
            let result = engine::run_with(&src, &dst, &manifest, &opts, &shared.cancel, &mut |p| {
                match p {
                    Progress::Start => {}
                    Progress::Dirs { done, total } => {
                        s.dirs_done.store(done, Ordering::Relaxed);
                        s.dirs_total.store(total, Ordering::Relaxed);
                    }
                    Progress::Eta { seconds, small_left, small_secs, big_bytes, big_secs } => {
                        // 0 = unknown; a known sub-minute value stores as 1.
                        let enc = |v: Option<u64>| v.map(|s| s.max(1) as i64).unwrap_or(0);
                        s.eta_secs.store(enc(seconds), Ordering::Relaxed);
                        s.eta_small_left.store(small_left, Ordering::Relaxed);
                        s.eta_small_secs.store(enc(small_secs), Ordering::Relaxed);
                        s.eta_big_bytes.store(big_bytes, Ordering::Relaxed);
                        s.eta_big_secs.store(enc(big_secs), Ordering::Relaxed);
                    }
                    Progress::FileSkipped => {
                        s.files_skipped.fetch_add(1, Ordering::Relaxed);
                    }
                    Progress::Errors { total } => {
                        s.errors.store(total, Ordering::Relaxed);
                    }
                    Progress::File { rel } => {
                        if let Ok(mut c) = s.current.lock() {
                            *c = rel;
                        }
                        s.checking.store(0, Ordering::Relaxed);
                    }
                    Progress::Checking { rel, bytes } => {
                        // Re-verifying an already-written prefix. Shown as its own state
                        // so hours of validating a huge file reads as work, not a hang.
                        if let Ok(mut c) = s.current.lock() {
                            *c = rel;
                        }
                        s.checking.store(bytes.max(1), Ordering::Relaxed);
                    }
                    Progress::Bytes(n) => {
                        // Freshly written: counts toward both the bar and the speed.
                        s.bytes_done.fetch_add(n, Ordering::Relaxed);
                        s.bytes_fresh.fetch_add(n, Ordering::Relaxed);
                    }
                    Progress::Skipped(n) => {
                        // Carried forward: the bar, but never the speed.
                        s.bytes_done.fetch_add(n, Ordering::Relaxed);
                    }
                    Progress::FileDone => {
                        s.files_done.fetch_add(1, Ordering::Relaxed);
                    }
                    Progress::DeletePhase { total } => {
                        // Everything is copied and proven; the originals go now. Its own
                        // state, because unlinks move no bytes — reusing the byte bar
                        // would look stalled at 100%.
                        s.deleting_total.store(total, Ordering::Relaxed);
                        s.deleted.store(0, Ordering::Relaxed);
                    }
                    Progress::Deleted => {
                        s.deleted.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });

            *shared.outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(result.map_err(|e| e.to_string()));
            shared.finished.store(true, Ordering::Release);
            });
            if std::panic::catch_unwind(body).is_err() {
                if let Ok(mut o) = guard.outcome.lock() {
                    *o = Some(Err(
                        "something went wrong inside the copy — nothing was deleted; \
                         run it again and it will resume"
                            .to_string(),
                    ));
                }
                guard.finished.store(true, Ordering::Release);
            }
        });
    }
}

/// Why a transfer cannot begin, asked of the drives themselves: what the screen shows may
/// be a second old. Off the drawing thread, because a sleeping drive takes its time.
///
/// Unplug a drive after choosing it and the path names a directory that no longer exists,
/// or an empty one left behind on the internal disk (on Fedora, `/run/media/<user>` is a
/// user-owned tmpfs — a multi-GB copy into RAM), and creating it there would "work".
fn cannot_start(src: &Path, picked: &Path, exact: bool, reverse: bool) -> Option<String> {
    drives::refresh();
    // Only blame a drive when a drive is actually involved.
    let gone = |p: &Path| -> String {
        if removable_root_of(p).is_some() || dest_is_removable(p) {
            "That drive isn't connected any more — plug it back in and try again.".into()
        } else {
            "That folder no longer exists — pick it again.".into()
        }
    };
    // A resumed job's folder may not have survived a power cut; the engine makes it again
    // under the same journal key. That is sound only when its parent is on a *connected*
    // drive: `/run/media/<user>` and `/Volumes` both outlive the drive that was in them.
    let parent_ok =
        picked.parent().is_some_and(|par| par.exists() && (reverse || removable_root_of(par).is_some()));
    if !(picked.exists() || (exact && parent_ok)) {
        return Some(gone(picked));
    }
    if !src.exists() {
        return Some(gone(src));
    }
    None
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Where a transfer actually lands. A folder arrives as a same-named folder *inside* the
/// place chosen, the way every file manager behaves — otherwise "Photos" would spill 800
/// loose files into the drive's root. A single file goes to the place as given.
/// Deterministic, so running it again keys the journal to the same place and resumes.
fn effective_dst(src: &Path, picked: &Path, is_file: bool) -> PathBuf {
    use std::path::{Component, Prefix};
    if is_file {
        return picked.to_path_buf();
    }
    if let Some(name) = src.file_name() {
        return picked.join(name);
    }
    // The whole of a drive that is only a letter, on Windows.
    match src.components().next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::Disk(l) | Prefix::VerbatimDisk(l) => picked.join(format!("Drive {}", l as char)),
            _ => picked.to_path_buf(),
        },
        _ => picked.to_path_buf(),
    }
}

/// Sizes in decimal units (kB/MB/GB), matching what a drive's label and every file manager
/// say — a "64 GB" stick, not "59.6 GiB". The engine and CLI keep binary units where they
/// belong; this is the friendly front-of-house number.
fn human(bytes: u64) -> String {
    const U: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Transfer speed in decimal MB/s, or GB/s once it is fast enough to warrant it.
fn speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec >= 1_000_000_000.0 {
        format!("{:.1} GB/s", bytes_per_sec / 1_000_000_000.0)
    } else {
        format!("{:.0} MB/s", bytes_per_sec / 1_000_000.0)
    }
}

/// Open a path in the system file manager. A file opens its containing folder, since you
/// cannot "open" a file into a folder view. Fire-and-forget: the file manager is the
/// user's, and whether it takes focus is the desktop's business, not ours.
fn reveal(path: &Path) {
    let target = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| path.to_path_buf())
    };
    #[cfg(target_os = "linux")]
    let program = "xdg-open";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let program = "xdg-open";
    let _ = std::process::Command::new(program).arg(target).spawn();
}

/// Hand a URL to the system's default browser. Kevat itself opens no socket — this spawns
/// the user's browser, exactly as clicking a link in any app does — so the "no network
/// code in the binary" promise is untouched.
fn open_url(url: &str) {
    #[cfg(target_os = "linux")]
    let program = "xdg-open";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let program = "xdg-open";
    let _ = std::process::Command::new(program).arg(url).spawn();
}

/// The mount point of the filesystem holding `path`: walk up while the device id stays the
/// same, and stop where it changes — that boundary is where the drive is mounted.
#[cfg(unix)]
fn mount_point(path: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let mut cur = std::fs::canonicalize(path).ok()?;
    if !cur.is_dir() {
        cur = cur.parent()?.to_path_buf();
    }
    let dev = std::fs::metadata(&cur).ok()?.dev();
    loop {
        match cur.parent() {
            Some(parent) => match std::fs::metadata(parent) {
                Ok(m) if m.dev() == dev => cur = parent.to_path_buf(),
                _ => return Some(cur), // parent is a different device, or unreadable
            },
            None => return Some(cur), // reached the root
        }
    }
}

/// The device backing a mount point, from /proc/self/mountinfo. Each line is
/// `… <mountpoint> … - <fstype> <source> <opts>`; we match the mount point and take the
/// source after the ` - ` separator.
#[cfg(target_os = "linux")]
fn device_for_mount(mp: &Path) -> Option<String> {
    let info = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let mps = mp.to_string_lossy();
    for line in info.lines() {
        // `?` here would abort the whole scan on one unparsable line; skip it instead.
        let Some((left, right)) = line.split_once(" - ") else { continue };
        let fields: Vec<&str> = left.split_whitespace().collect();
        // Compare unescaped: mountinfo writes a space as \040, so the automount of a
        // drive labelled "My Passport" never matched, the Eject button silently never
        // appeared for it, and those labels are the shipping defaults on WD and Seagate.
        if fields.get(4).map(|m| unescape_mountinfo(m) == mps).unwrap_or(false) {
            return right.split_whitespace().nth(1).map(str::to_string);
        }
    }
    None
}

/// Undo mountinfo's octal escaping of characters that would break its field splitting.
/// Backslash last, so a real backslash is not re-interpreted.
#[cfg(target_os = "linux")]
fn unescape_mountinfo(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

fn run_ok(program: &str, args: &[&str]) -> Result<(), String> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW — a GUI-subsystem app spawning a console tool would otherwise
        // flash a black console window, which is exactly what kevatw.exe exists to avoid.
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    match cmd.output() {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// Keep the machine awake for the duration of a transfer.
///
/// A laptop that suspends fifteen minutes into a three-hour copy is the quietest way
/// for a transfer to "fail": the user comes back to a fraction done and concludes the
/// app is broken. Held as a value — dropping it releases the block — so the wake-lock
/// cannot outlive the screen that owns it.
struct StayAwake {
    #[cfg(not(target_os = "windows"))]
    child: Option<std::process::Child>,
}

impl StayAwake {
    fn new() -> Self {
        #[cfg(target_os = "windows")]
        {
            use windows_sys::Win32::System::Power::SetThreadExecutionState;
            // ES_CONTINUOUS | ES_SYSTEM_REQUIRED: the system may blank the screen but
            // must not sleep. Cleared in Drop.
            unsafe { SetThreadExecutionState(0x8000_0000 | 0x0000_0001) };
            StayAwake {}
        }
        #[cfg(not(target_os = "windows"))]
        {
            // Spawning the OS's own inhibitor keeps the promise of no new dependencies
            // and no D-Bus client in the binary. Failure is silent and harmless: the
            // transfer still runs, the machine may just sleep as it normally would.
            let mut cmd = if cfg!(target_os = "macos") {
                let mut c = std::process::Command::new("caffeinate");
                c.arg("-i"); // prevent idle sleep
                c
            } else {
                let mut c = std::process::Command::new("systemd-inhibit");
                c.args([
                    "--what=idle:sleep",
                    "--who=Kevat",
                    "--why=Copying files to a drive",
                    "--mode=block",
                    "sleep",
                    "infinity",
                ]);
                c
            };
            let child = cmd
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok();
            StayAwake { child }
        }
    }
}

impl Drop for StayAwake {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            use windows_sys::Win32::System::Power::SetThreadExecutionState;
            unsafe { SetThreadExecutionState(0x8000_0000) }; // ES_CONTINUOUS alone
        }
        #[cfg(not(target_os = "windows"))]
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ── the Windows drive layer ───────────────────────────────────────────────────
//
// Windows has no mountinfo to read; drives are letters. Everything below funnels through
// `win_drives()`, one cached scan shared by the quick-jump list, the destination chooser,
// `dest_is_removable` and the erase screen — so a slow call (an unhappy card reader, a
// sleeping network drive) can cost at most one scan every couple of seconds, never one
// per frame.

/// The volume root holding `path`, e.g. `D:\` — from the path's prefix component, so it
/// works for a path that does not exist yet and for the `\\?\D:\…` verbatim form that
/// `canonicalize` produces.
#[cfg(target_os = "windows")]
fn volume_root(path: &Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};
    let p = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    match p.components().next()? {
        Component::Prefix(pre) => match pre.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                Some(PathBuf::from(format!("{}:\\", d.to_ascii_uppercase() as char)))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Whether the volume behind `letter` sits on the USB bus. `GetDriveTypeW` calls a USB
/// hard drive or portable SSD DRIVE_FIXED — the same "medium detection lies" trap as the
/// Linux `removable` flag — so ask the storage stack for the bus type directly. Opening
/// with zero access rights needs no permissions and touches no data.
#[cfg(target_os = "windows")]
fn volume_on_usb(letter: char) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, BusTypeUsb, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Ioctl::{
        PropertyStandardQuery, StorageDeviceProperty, IOCTL_STORAGE_QUERY_PROPERTY,
        STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let path: Vec<u16> = format!("\\\\.\\{letter}:").encode_utf16().chain(Some(0)).collect();
    let h = unsafe {
        CreateFileW(
            path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return false;
    }
    let mut query: STORAGE_PROPERTY_QUERY = unsafe { std::mem::zeroed() };
    query.PropertyId = StorageDeviceProperty;
    query.QueryType = PropertyStandardQuery;
    let mut desc: STORAGE_DEVICE_DESCRIPTOR = unsafe { std::mem::zeroed() };
    let mut ret: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            &query as *const _ as *const _,
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            &mut desc as *mut _ as *mut _,
            std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    unsafe { CloseHandle(h) };
    ok != 0 && desc.BusType == BusTypeUsb
}

/// One scan of every drive letter: display label ("USB STICK (D:)"), root path, and
/// whether it is an external drive Kevat may write onto. External means: not the system
/// drive, and either DRIVE_REMOVABLE or a fixed disk on the USB bus.
#[cfg(target_os = "windows")]
fn scan_win_drives() -> Vec<(String, PathBuf, bool)> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    };
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    // The drive Windows itself runs from is never offered as external, whatever bus it
    // claims — the same "never the disk backing /" rule as the other platforms.
    let sys_letter = std::env::var("SystemDrive")
        .ok()
        .and_then(|s| s.chars().next())
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('C');
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u8 {
        if mask & (1u32 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i) as char;
        let root = format!("{letter}:\\");
        let wide: Vec<u16> = root.encode_utf16().chain(Some(0)).collect();
        let kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
        if !matches!(kind, DRIVE_REMOVABLE | DRIVE_FIXED | DRIVE_REMOTE) {
            continue; // CD-ROM, RAM disk, unknown — not a copy target or source root
        }
        // Never query a network drive's volume: a disconnected mapped share makes
        // GetVolumeInformationW block for the whole SMB timeout, and this scan runs on
        // the UI thread every couple of seconds. The bare letter is label enough.
        let vol = if kind == DRIVE_REMOTE {
            String::new()
        } else {
            let mut name = [0u16; 64];
            let ok = unsafe {
                GetVolumeInformationW(
                    wide.as_ptr(),
                    name.as_mut_ptr(),
                    name.len() as u32,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                )
            };
            if ok == 0 {
                // Only ERROR_NOT_READY (21) means an empty card-reader slot. Everything
                // else — RAW after an interrupted format, an ext4 stick from a Linux
                // machine, a locked BitLocker volume — is a real drive that must stay
                // visible, not least so the Erase screen can rescue it.
                const ERROR_NOT_READY: u32 = 21;
                if kind == DRIVE_REMOVABLE
                    && unsafe { windows_sys::Win32::Foundation::GetLastError() } == ERROR_NOT_READY
                {
                    continue;
                }
                String::new()
            } else {
                let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
                String::from_utf16_lossy(&name[..end])
            }
        };
        let label = if vol.is_empty() { format!("{letter}:") } else { format!("{vol} ({letter}:)") };
        let external = letter != sys_letter
            && match kind {
                DRIVE_REMOVABLE => true,
                DRIVE_FIXED => volume_on_usb(letter),
                _ => false,
            };
        out.push((label, PathBuf::from(root), external));
    }
    out
}

#[cfg(target_os = "windows")]
static WIN_DRIVES: Mutex<Option<(Instant, Vec<(String, PathBuf, bool)>)>> = Mutex::new(None);

/// Make the next look at the drives a real one.
#[cfg(target_os = "windows")]
fn forget_win_drives() {
    *WIN_DRIVES.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// `scan_win_drives`, at most once every two seconds. The pick screen polls for a drive
/// being plugged in, and egui repaints on every mouse move — without this cache the bus
/// queries would run per frame.
#[cfg(target_os = "windows")]
fn win_drives() -> Vec<(String, PathBuf, bool)> {
    // Poison-proof: a panic mid-scan must not turn every later frame into a panic.
    let mut guard = WIN_DRIVES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, drives)) = guard.as_ref() {
        if at.elapsed() < Duration::from_secs(2) {
            return drives.clone();
        }
    }
    let drives = scan_win_drives();
    *guard = Some((Instant::now(), drives.clone()));
    drives
}

/// Display name for a drive root: the volume label on Windows ("USB STICK (D:)" — `D:\`
/// has no file_name to show), the mount directory's name elsewhere.
fn drive_label(d: &Path) -> String {
    if let Some(d) = drives::now().iter().find(|x| x.root == d) {
        return d.label.clone();
    }
    d.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| d.to_string_lossy().into_owned())
}

/// Every mounted drive, as (label, root). On Linux these are the udisks auto-mount roots
/// (/media, /run/media) plus /mnt; on macOS, /Volumes; on Windows, the drive letters.
/// Asks the system: drawing code reads `drives::now()` instead.
fn mounted_drives() -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let label = |p: &Path| {
        p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| p.to_string_lossy().into_owned())
    };
    #[cfg(target_os = "linux")]
    {
        if let Ok(info) = std::fs::read_to_string("/proc/self/mountinfo") {
            let mut seen = std::collections::BTreeSet::new();
            let mut elsewhere = Vec::new();
            for line in info.lines() {
                let Some((left, right)) = line.split_once(" - ") else {
                    continue;
                };
                let dev = right.split_whitespace().nth(1).unwrap_or_default();
                // Field 5 (index 4) is the mount point; mountinfo escapes spaces as \040.
                if let Some(raw) = left.split_whitespace().nth(4) {
                    let mp = unescape_mountinfo(raw);
                    let path = PathBuf::from(&mp);
                    if mp.starts_with("/media/") || mp.starts_with("/run/media/") || mp.starts_with("/mnt/") {
                        seen.insert(dev.to_string());
                        if !out.iter().any(|(_, p)| *p == path) {
                            out.push((label(&path), path));
                        }
                    } else if dev.starts_with("/dev/") && !dev.starts_with("/dev/loop") && mp != "/" {
                        elsewhere.push((dev.to_string(), path));
                    }
                }
            }
            // A drive given a place of its own in fstab is as external as any other.
            for (dev, path) in elsewhere {
                if external_disks(&physical_bases(&dev)) && seen.insert(dev) {
                    out.push((label(&path), path));
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(rd) = std::fs::read_dir("/Volumes") {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    out.push((label(&p), p));
                }
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = label; // drive letters have no file_name; win_drives carries the volume label
        for (name, root, _) in win_drives() {
            out.push((name, root));
        }
    }
    out
}

/// The whole-disk names a device ultimately sits on. `sdb1` → `[sdb]`; a
/// `/dev/mapper/luks-…` → its dm-N node → `/sys/block/dm-N/slaves` → `sdb1` → `[sdb]`,
/// through any depth of LVM-on-LUKS stacking. A device with no slaves is physical.
#[cfg(target_os = "linux")]
fn physical_bases(dev: &str) -> Vec<String> {
    fn walk(name: &str, depth: u8, out: &mut Vec<String>) {
        let slaves = std::fs::read_dir(format!("/sys/block/{name}/slaves"))
            .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>())
            .unwrap_or_default();
        if slaves.is_empty() || depth == 0 {
            let base = block_base(name);
            if !out.contains(&base) {
                out.push(base);
            }
            return;
        }
        for s in slaves {
            walk(&s, depth - 1, out);
        }
    }
    let name = std::fs::canonicalize(dev)
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| dev.rsplit('/').next().unwrap_or(dev).to_string());
    let mut out = Vec::new();
    walk(&name, 4, &mut out);
    out
}

/// Reduce a partition device to its whole-disk name: `sda1` → `sda`, `nvme0n1p5` →
/// `nvme0n1`, `mmcblk0p2` → `mmcblk0`. That whole-disk name is the key under /sys/block.
#[cfg(target_os = "linux")]
fn block_base(dev: &str) -> String {
    let name = dev.rsplit('/').next().unwrap_or(dev);
    if name.starts_with("nvme") || name.starts_with("mmcblk") {
        // These name partitions `…pN`; strip a trailing `p<digits>`.
        if let Some(idx) = name.rfind('p') {
            if idx + 1 < name.len() && name[idx + 1..].bytes().all(|b| b.is_ascii_digit()) {
                return name[..idx].to_string();
            }
        }
        name.to_string()
    } else {
        name.trim_end_matches(|c: char| c.is_ascii_digit()).to_string()
    }
}

/// Whether any of these disks is external, and none is the one the system runs from.
#[cfg(target_os = "linux")]
fn external_disks(bases: &[String]) -> bool {
    if let Some(root) = device_for_mount(Path::new("/")) {
        if physical_bases(&root).iter().any(|r| bases.contains(r)) {
            return false;
        }
    }
    // Two signals, either is enough. The `removable` flag catches classic USB sticks
    // and card readers, but USB hard drives and SSDs (and USB-SATA/UASP bridges)
    // routinely report removable=0 — so also treat anything sitting on the USB bus as
    // removable. `/sys/block/<base>` is a symlink into the device tree; if the resolved
    // path runs through a `usb` node, the drive is external. This is what makes an
    // ordinary portable SSD show up at all.
    bases.iter().any(|base| {
        let flag = std::fs::read_to_string(format!("/sys/block/{base}/removable"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        let on_usb = std::fs::canonicalize(format!("/sys/block/{base}"))
            .map(|p| p.to_string_lossy().contains("/usb"))
            .unwrap_or(false);
        flag || on_usb
    })
}

/// External drives that are connected but not mounted, from what the system noted down when
/// they were plugged in. Reads no drive, so a sleeping one stays asleep.
#[cfg(target_os = "linux")]
fn waiting_drives() -> Vec<drives::Waiting> {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    // By number, and by name for the filesystems that report a number of their own.
    let mut mounted = std::collections::BTreeSet::new();
    for line in mounts.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        mounted.extend(left.split_whitespace().nth(2));
        mounted.extend(right.split_whitespace().nth(1));
    }
    let mut out = Vec::new();
    for e in std::fs::read_dir("/sys/class/block").into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if ["loop", "ram", "zram", "sr"].iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let read = |what: &str| std::fs::read_to_string(e.path().join(what)).unwrap_or_default();
        let (id, dev) = (read("dev").trim().to_string(), format!("/dev/{name}"));
        if mounted.contains(id.as_str()) || mounted.contains(dev.as_str()) {
            continue;
        }
        let noted = std::fs::read_to_string(format!("/run/udev/data/b{id}")).unwrap_or_default();
        let Some((label, locked)) = volume_noted(&noted) else { continue };
        // Unlocked already: what is inside it is listed instead.
        let in_use = std::fs::read_dir(e.path().join("holders")).is_ok_and(|mut d| d.next().is_some());
        if in_use || !external_disks(&physical_bases(&dev)) {
            continue;
        }
        let size = read("size").trim().parse::<u64>().unwrap_or(0) * 512;
        let label = label.unwrap_or_else(|| format!("{} drive", human(size)));
        out.push(drives::Waiting { label, dev: dev.into(), size, locked });
    }
    out.sort_by(|a, b| a.dev.cmp(&b.dev));
    out
}

/// A volume's name, and whether it is locked, from udev's notes on it. `None` for anything
/// a person would not call a drive: swap, a disk's own table, the parts that start a system.
#[cfg(target_os = "linux")]
fn volume_noted(notes: &str) -> Option<(Option<String>, bool)> {
    const NOT_FOR_FILES: [&str; 4] = [
        "c12a7328-f81f-11d2-ba4b-00a0c93ec93b", // EFI
        "e3c9e316-0b5c-4db8-817d-f92df00215ae", // Microsoft reserved
        "de94bba4-06d1-4d40-a16a-bfd50179d6ac", // Windows recovery
        "0xef",
    ];
    let get = |key: &str| {
        notes.lines().find_map(|l| l.strip_prefix("E:")?.strip_prefix(key)?.strip_prefix('='))
    };
    let locked = match get("ID_FS_USAGE")? {
        "filesystem" => false,
        "crypto" => true,
        _ => return None,
    };
    let kind = get("ID_PART_ENTRY_TYPE").unwrap_or_default();
    if get("UDISKS_IGNORE") == Some("1") || NOT_FOR_FILES.contains(&kind) {
        return None;
    }
    // Spaces and the like are written \x20.
    let label = get("ID_FS_LABEL_ENC").filter(|l| !l.is_empty()).map(|l| {
        let (mut out, mut rest) = (Vec::new(), l.as_bytes());
        while let Some(&b) = rest.first() {
            let hex = rest.get(2..4).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
            match hex.filter(|_| rest.starts_with(b"\\x")) {
                Some(h) => {
                    out.push(h);
                    rest = &rest[4..];
                }
                None => {
                    out.push(b);
                    rest = &rest[1..];
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    });
    Some((label, locked))
}

/// Mount a drive the way the file manager does, as this person and without a password.
#[cfg(target_os = "linux")]
fn open_drive(dev: &Path) -> Result<PathBuf, String> {
    let said = run_ok("udisksctl", &["mount", "-b", &dev.to_string_lossy()]);
    // Asked of the system and not read out of the reply: something else may have opened it
    // in the meantime, which the command calls a failure.
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let at = mounts.lines().find_map(|line| {
        let (left, right) = line.split_once(" - ")?;
        let same = Path::new(right.split_whitespace().nth(1)?) == dev;
        same.then(|| left.split_whitespace().nth(4).map(|m| PathBuf::from(unescape_mountinfo(m))))?
    });
    at.ok_or_else(|| said.err().unwrap_or_else(|| "it did not open".into()))
}

/// macOS and Windows open every drive they can read as soon as it is plugged in.
#[cfg(not(target_os = "linux"))]
fn waiting_drives() -> Vec<drives::Waiting> {
    Vec::new()
}

#[cfg(not(target_os = "linux"))]
fn open_drive(_dev: &Path) -> Result<PathBuf, String> {
    Err("it did not open".into())
}

/// Whether it is safe and sensible to offer "Eject" for the drive holding `dst`: a
/// removable device that is not the one backing `/`. Without this the eject button would,
/// on an ordinary internal-disk destination, ask the OS to unmount the system disk — which
/// pops an admin-auth prompt and is never what the user wanted. Better to hide the button.
fn dest_is_removable(dst: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        let mp = match mount_point(dst) {
            Some(m) => m,
            None => return false,
        };
        let dev = match device_for_mount(&mp) {
            Some(d) => d,
            None => return false,
        };
        // The physical disk(s) under the mount. A plain partition is one name away;
        // an encrypted (LUKS) or LVM volume is mounted from /dev/mapper and must be
        // walked down through its slaves, or an encrypted portable drive — the careful
        // user's drive — never appears in the chooser at all.
        let bases = physical_bases(&dev);
        external_disks(&bases)
    }
    #[cfg(target_os = "macos")]
    {
        // Being under /Volumes is not enough: macOS mounts *every* non-boot volume
        // there, internal ones included — a Boot Camp partition or a second internal
        // APFS volume. Treating those as removable offered them on the Erase screen,
        // whose contract is "only removable drives are ever listed". Ask diskutil.
        let Some(mp) = mount_point(dst) else { return false };
        if !mp.starts_with("/Volumes") {
            return false;
        }
        mac_volume_is_external(&mp)
    }
    #[cfg(target_os = "windows")]
    {
        // The scan already decided which letters are external (removable, or fixed on
        // the USB bus, never the system drive) — just resolve dst to its root and look
        // it up.
        match volume_root(dst) {
            Some(root) => win_drives().into_iter().any(|(_, r, ext)| ext && r == root),
            None => false,
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = dst;
        false
    }
}

/// Whether the volume mounted at `mp` is genuinely external, per `diskutil`. Cached for
/// two seconds per mount point: this is called from `dest_is_removable`, which the pick
/// screen runs twice a frame per drive, and egui repaints on every mouse move — without
/// the cache that is one subprocess spawn per volume per frame, i.e. a frozen window.
/// The Windows scan makes exactly the same trade for exactly the same reason.
#[cfg(target_os = "macos")]
fn mac_volume_is_external(mp: &Path) -> bool {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static CACHE: Mutex<Option<HashMap<PathBuf, (Instant, bool)>>> = Mutex::new(None);
    // Poison-proof: a panic while probing must not turn every later frame into a panic.
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some((at, v)) = map.get(mp) {
        if at.elapsed() < Duration::from_secs(2) {
            return *v;
        }
    }
    let probe = || -> bool {
        let Some(p) = mp.to_str() else { return false };
        let Ok(out) = std::process::Command::new("diskutil").args(["info", p]).output() else {
            return false; // unknown answers no — never offer a disk we cannot vouch for
        };
        if !out.status.success() {
            return false;
        }
        let info = String::from_utf8_lossy(&out.stdout);
        info.lines().any(|l| {
            let l = l.trim();
            (l.starts_with("Device Location:") && l.contains("External"))
                || (l.starts_with("Removable Media:") && l.contains("Removable"))
        })
    };
    let v = probe();
    map.insert(mp.to_path_buf(), (Instant::now(), v));
    v
}

/// The roots of every connected external drive — the only places the drive-locked field
/// may point.
fn removable_drives() -> Vec<PathBuf> {
    drives::now().iter().filter(|d| d.external).map(|d| d.root.clone()).collect()
}

/// If `path` sits inside a connected external drive, the root of that drive; otherwise None.
/// Used to keep destination browsing inside the drive the user is on — "Up" stops at the
/// drive root instead of escaping into the internal filesystem.
fn removable_root_of(path: &Path) -> Option<PathBuf> {
    removable_drives()
        .into_iter()
        .find(|root| path == root || path.starts_with(root))
}

/// Best-effort "safely remove" of the drive holding `dst`. Honest by construction: it
/// reports exactly what the OS tools said, so a non-removable disk (which refuses to power
/// off) produces a clear message rather than a false "done".
fn eject(dst: &Path) -> Result<String, String> {
    // `mount_point` is unix-only, so it is referenced only inside the unix branches —
    // otherwise a Windows build fails to find it (E0425).
    #[cfg(target_os = "linux")]
    {
        let mp =
            mount_point(dst).ok_or_else(|| "could not find the drive's mount point".to_string())?;
        let dev = device_for_mount(&mp)
            .ok_or_else(|| "could not find the device for this drive".to_string())?;
        let base = block_base(&dev);
        // Unmount EVERY mounted partition of this physical drive, not just the one we
        // wrote to. `udisksctl power-off` acts on the whole device; powering it off
        // while a sibling partition is still mounted dirty would lose that partition's
        // data — the one sin this feature exists to prevent.
        let mounts = mounts_on_drive(&base);
        let mut mounts = mounts;
        if mounts.is_empty() {
            mounts.push((dev.clone(), mp.to_string_lossy().into_owned()));
        }
        for (d, mpoint) in &mounts {
            if let Err(e) = run_ok("udisksctl", &["unmount", "-b", d]) {
                // Already unmounted (a device listed under several mountinfo lines) is
                // the outcome we wanted, not a failure.
                if e.contains("NotMounted") || e.contains("not mounted") {
                    continue;
                }
                return Err(map_eject_err_linux(&e, mpoint));
            }
        }
        // Powering the drive off is the extra courtesy that makes the LED go dark; not
        // every bus supports it. But a failure can equally mean "something on this drive
        // is still mounted", and reporting *that* as flushed-and-safe is the one lie
        // this feature must never tell — so before claiming anything, re-scan and
        // require the drive to be genuinely clear.
        let powered = std::process::Command::new("udisksctl")
            .args(["power-off", "-b", &dev])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if powered {
            return Ok("Powered off — unplug it.".to_string());
        }
        let still = mounts_on_drive(&base);
        if let Some((_, mpoint)) = still.first() {
            return Err(format!(
                "Another part of this drive ({mpoint}) is still in use — it was not removed."
            ));
        }
        Ok("Unmounted and flushed — you can unplug it.".to_string())
    }
    #[cfg(target_os = "macos")]
    {
        // diskutil eject on a mount point resolves the containing whole disk, unmounts
        // every volume on it (including the rest of an APFS container) and ejects the
        // disk — the correct whole-device semantics, so success genuinely means safe.
        let mp =
            mount_point(dst).ok_or_else(|| "could not find the drive's mount point".to_string())?;
        let p = mp.to_str().ok_or_else(|| "bad mount path".to_string())?;
        run_ok("diskutil", &["eject", p]).map_err(|e| {
            if e.contains("dissented") || e.contains("busy") {
                "Something still has the drive open — close Finder windows showing it \
                 and try again."
                    .to_string()
            } else {
                "macOS declined to release the drive. Your files are copied; eject it \
                 from Finder."
                    .to_string()
            }
        })?;
        Ok("Ejected — safe to unplug.".to_string())
    }
    #[cfg(target_os = "windows")]
    {
        // PnP eject — what the taskbar's own "Safely Remove Hardware" drives. It works
        // for standard users (the old lock→dismount→eject ioctl chain needed a
        // write-access volume open, which Windows denies unelevated for fixed-class USB
        // sticks — exactly the drives our scan admits), it flushes and dismounts every
        // volume on the device itself, and on refusal it names the vetoing program, so
        // every failure message below states a fact the PnP manager reported, not a
        // guess.
        eject_windows_pnp(dst)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = dst;
        Err("Safe-remove isn't wired up on this platform yet.".to_string())
    }
}

/// Every mount that lives on the physical drive whose whole-disk name is `base`, as
/// `(device, mountpoint)`.
///
/// Plain partitions match by name (`sdb1` → `sdb`). Encrypted and LVM volumes do not:
/// they are mounted from `/dev/mapper/<name>`, whose name says nothing about the disk
/// underneath — so those are matched by walking `/sys/block/<dm>/slaves` down to the
/// real partitions. Missing them was a data-loss bug: the sibling stayed mounted with
/// dirty pages while the drive was declared safe to unplug.
#[cfg(target_os = "linux")]
fn mounts_on_drive(base: &str) -> Vec<(String, String)> {
    // Does this device sit on `base`, directly or through any depth of dm mapping?
    fn on_disk(dev: &str, base: &str, _depth: u8) -> bool {
        physical_bases(dev).iter().any(|b| b == base)
    }
    let Ok(info) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for line in info.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        let Some(mp_raw) = left.split_whitespace().nth(4) else { continue };
        let Some(d) = right.split_whitespace().nth(1) else { continue };
        if !d.starts_with("/dev/") || !on_disk(d, base, 4) {
            continue;
        }
        let mount = unescape_mountinfo(mp_raw);
        // One device can appear on several lines (bind mounts); unmounting by device
        // once is enough, and a second attempt would fail and be misreported.
        if !out.iter().any(|(dev, _)| dev == d) {
            out.push((d.to_string(), mount));
        }
    }
    out
}

/// Turn udisksctl's stderr into a sentence that names the actual cause. Raw tool output
/// never reaches the surface: it leaks internals, and the common failures have better
/// words.
#[cfg(target_os = "linux")]
fn map_eject_err_linux(e: &str, mountpoint: &str) -> String {
    if e.contains("No such file or directory") {
        // udisksctl itself is missing — servers, minimal installs.
        "This system has no removal service (udisks). Your files are copied; unmount \
         the drive from your desktop or with umount."
            .to_string()
    } else if e.contains("busy") || e.contains("Error.DeviceBusy") {
        "Something still has the drive open — maybe the folder window you just opened. \
         Close it and try again."
            .to_string()
    } else if e.contains("Not authorized") || e.contains("polkit") || e.contains("Error.NotAuthorized") {
        "The system would not let this session remove the drive.".to_string()
    } else if e.is_empty() {
        format!("could not unmount {mountpoint}")
    } else {
        // Unknown cause: say what happened, and claim nothing about why.
        format!("The drive was not removed ({mountpoint} would not unmount).")
    }
}

/// The full Windows PnP route: volume letter → its disk's device number → the matching
/// disk devnode (SetupDi enumeration) → the nearest removable ancestor (capability
/// walk, at most 3 hops so it can never climb past the device to a hub) →
/// CM_Request_Device_EjectW with a veto buffer.
#[cfg(target_os = "windows")]
fn eject_windows_pnp(dst: &Path) -> Result<String, String> {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_DevNode_Registry_PropertyW, CM_Get_Parent, CM_Request_Device_EjectW,
        SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
        SetupDiGetDeviceInterfaceDetailW, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, CM_DRP_CAPABILITIES, CR_SUCCESS,
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    };
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    // GUID_DEVINTERFACE_DISK lives in Ioctl, not DeviceAndDriverInstallation.
    use windows_sys::Win32::System::Ioctl::{
        GUID_DEVINTERFACE_DISK, IOCTL_STORAGE_GET_DEVICE_NUMBER, STORAGE_DEVICE_NUMBER,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const CM_DEVCAP_REMOVABLE: u32 = 4;
    const CR_REMOVE_VETOED: u32 = 23;
    const FILE_DEVICE_DISK: u32 = 7;

    // Device number of the disk behind the volume. A 0-access open grants only
    // attribute access and works for standard users on every drive class; the ioctl is
    // FILE_ANY_ACCESS, so that handle suffices.
    let device_number = |wpath: &[u16]| -> Option<STORAGE_DEVICE_NUMBER> {
        let h = unsafe {
            CreateFileW(
                wpath.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut sdn: STORAGE_DEVICE_NUMBER = unsafe { std::mem::zeroed() };
        let mut ret: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_STORAGE_GET_DEVICE_NUMBER,
                std::ptr::null(),
                0,
                &mut sdn as *mut _ as *mut _,
                std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
                &mut ret,
                std::ptr::null_mut(),
            )
        };
        unsafe { CloseHandle(h) };
        if ok != 0 { Some(sdn) } else { None }
    };

    let root = volume_root(dst).ok_or_else(|| "could not find the drive".to_string())?;
    let letter = root
        .to_string_lossy()
        .chars()
        .next()
        .ok_or_else(|| "could not find the drive".to_string())?;
    // A volume can be mounted into a folder on ANOTHER volume and have no letter of its
    // own. The letter prefix would then name the host drive, and ejecting that while the
    // real destination stayed mounted would be a false "safe to unplug". Ask Windows for
    // the path's actual mount root and refuse unless it is the bare letter root.
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
        let wide: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut buf = [0u16; 260];
        let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if ok != 0 {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
            let mount_root = String::from_utf16_lossy(&buf[..end]);
            let expected = format!("{letter}:\\");
            if !mount_root.eq_ignore_ascii_case(&expected) {
                return Err(
                    "this drive is attached as a folder — remove it from Windows itself."
                        .to_string(),
                );
            }
        }
    }
    let vol_path: Vec<u16> = format!("\\\\.\\{letter}:").encode_utf16().chain(Some(0)).collect();
    let Some(vol) = device_number(&vol_path) else {
        return Err("couldn't reach the drive — it may already be unplugged.".to_string());
    };
    if vol.DeviceType != FILE_DEVICE_DISK {
        // Spanned/dynamic volumes fail here; never guess a disk to eject.
        return Err("this volume spans more than one disk — eject it from Windows itself.".to_string());
    }

    // Find the disk devnode with the same device number among all present disks.
    let hdev = unsafe {
        SetupDiGetClassDevsW(
            &GUID_DEVINTERFACE_DISK,
            std::ptr::null(),
            std::ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    // HDEVINFO is an isize in windows-sys; its invalid value is -1, not the
    // pointer-typed INVALID_HANDLE_VALUE.
    if hdev == -1 {
        return Err("Windows declined to release the drive. Your files are copied; use \
                    the Safely Remove icon in the taskbar."
            .to_string());
    }
    let mut devinst: Option<u32> = None;
    let mut index: u32 = 0;
    loop {
        let mut ifd: SP_DEVICE_INTERFACE_DATA = unsafe { std::mem::zeroed() };
        ifd.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
        let ok = unsafe {
            SetupDiEnumDeviceInterfaces(hdev, std::ptr::null(), &GUID_DEVINTERFACE_DISK, index, &mut ifd)
        };
        if ok == 0 {
            break;
        }
        index += 1;
        // Fixed header + generous path tail. cbSize must be the STRUCT's fixed size
        // (8 on x64), never the allocation size — the classic invalid-user-buffer trap.
        let mut buf = [0u8; 8 + 512 * 2];
        let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        unsafe {
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        }
        let mut devinfo: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
        devinfo.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let ok = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                hdev,
                &ifd,
                detail,
                buf.len() as u32,
                std::ptr::null_mut(),
                &mut devinfo,
            )
        };
        if ok == 0 {
            continue;
        }
        let path_ptr = unsafe { std::ptr::addr_of!((*detail).DevicePath) as *const u16 };
        let mut wpath: Vec<u16> = Vec::with_capacity(512);
        for i in 0..512 {
            let c = unsafe { *path_ptr.add(i) };
            wpath.push(c);
            if c == 0 {
                break;
            }
        }
        if let Some(d) = device_number(&wpath) {
            if d.DeviceNumber == vol.DeviceNumber && d.DeviceType == FILE_DEVICE_DISK {
                devinst = Some(devinfo.DevInst);
                break;
            }
        }
    }
    unsafe { SetupDiDestroyDeviceInfoList(hdev) };
    let Some(mut target) = devinst else {
        return Err("Windows declined to release the drive. Your files are copied; use \
                    the Safely Remove icon in the taskbar."
            .to_string());
    };

    // The disk devnode (USBSTOR\Disk…) usually isn't the removable node — that's its
    // parent (the USB device), and for a composite card reader it is the composite
    // parent above that. Walk up to the first node with the removable capability, at
    // most 3 hops. The hop limit alone is NOT enough to stay below a hub: for a plain
    // (non-composite) stick the third node IS the hub, and an external hub's own devnode
    // reports removable — ejecting it would surprise-remove every other device plugged
    // into it, possibly mid-write, and we would call that success. So refuse to crown
    // any node whose driver service is a USB hub.
    const CM_DRP_SERVICE: u32 = 5;
    let service_of = |node: u32| -> String {
        let mut buf = [0u16; 64];
        let mut len: u32 = (buf.len() * 2) as u32;
        let mut regtype: u32 = 0;
        let cr = unsafe {
            CM_Get_DevNode_Registry_PropertyW(
                node,
                CM_DRP_SERVICE,
                &mut regtype,
                buf.as_mut_ptr() as *mut _,
                &mut len,
                0,
            )
        };
        if cr != CR_SUCCESS {
            return String::new();
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
        String::from_utf16_lossy(&buf[..end]).to_ascii_uppercase()
    };
    let mut node = target;
    for hop in 0..3 {
        if hop > 0 {
            let svc = service_of(node);
            if svc.starts_with("USBHUB") {
                break; // a hub is never ours to eject
            }
        }
        let mut caps: u32 = 0;
        let mut len: u32 = 4;
        let mut regtype: u32 = 0;
        let cr = unsafe {
            CM_Get_DevNode_Registry_PropertyW(
                node,
                CM_DRP_CAPABILITIES,
                &mut regtype,
                &mut caps as *mut u32 as *mut _,
                &mut len,
                0,
            )
        };
        if cr == CR_SUCCESS && caps & CM_DEVCAP_REMOVABLE != 0 {
            target = node;
            break;
        }
        let mut parent: u32 = 0;
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS {
            break;
        }
        node = parent;
    }

    // The eject. PnP query-remove flushes and dismounts every volume on the device
    // itself; a veto is a fact with a name, not a guess. One retry covers a close that
    // was mid-flight (the shell UI does the same).
    let request = || -> (u32, i32, String) {
        let mut veto_type: i32 = 0;
        let mut veto_name = [0u16; 260];
        let cr = unsafe {
            CM_Request_Device_EjectW(target, &mut veto_type, veto_name.as_mut_ptr(), 260, 0)
        };
        // A full 260-char buffer may carry no NUL; keep the truncated name rather
        // than falling back to the vaguer message that names nobody.
        let end = veto_name.iter().position(|&c| c == 0).unwrap_or(veto_name.len());
        (cr, veto_type, String::from_utf16_lossy(&veto_name[..end]))
    };
    let (mut cr, mut veto_type, mut veto_name) = request();
    const PNP_VETO_PENDING_CLOSE: i32 = 2;
    if cr == CR_REMOVE_VETOED && veto_type == PNP_VETO_PENDING_CLOSE {
        std::thread::sleep(Duration::from_millis(400));
        (cr, veto_type, veto_name) = request();
    }

    const PNP_VETO_WINDOWS_APP: i32 = 3;
    const PNP_VETO_WINDOWS_SERVICE: i32 = 4;
    const PNP_VETO_OUTSTANDING_OPEN: i32 = 5;
    const PNP_VETO_INSUFFICIENT_RIGHTS: i32 = 12;
    const PNP_VETO_ALREADY_REMOVED: i32 = 13;
    if cr == CR_SUCCESS {
        return Ok("Ejected — safe to unplug.".to_string());
    }
    if cr == CR_REMOVE_VETOED {
        return match veto_type {
            PNP_VETO_ALREADY_REMOVED => Ok("The drive is already ejected — safe to unplug.".to_string()),
            PNP_VETO_OUTSTANDING_OPEN | PNP_VETO_WINDOWS_APP | PNP_VETO_WINDOWS_SERVICE => {
                Err(if veto_name.is_empty() {
                    "Windows says a program still has the drive open. Close windows \
                     showing the drive, then try again."
                        .to_string()
                } else {
                    format!(
                        "Windows says {veto_name} still has the drive open — close it \
                         and try again."
                    )
                })
            }
            PNP_VETO_INSUFFICIENT_RIGHTS => Err(
                "Windows would not let Kevat request the removal. Use the Safely Remove \
                 icon in the taskbar."
                    .to_string(),
            ),
            _ => Err(
                "Windows declined to release the drive. Your files are copied; use the \
                 Safely Remove icon in the taskbar."
                    .to_string(),
            ),
        };
    }
    Err("Windows declined to release the drive. Your files are copied; use the Safely \
         Remove icon in the taskbar."
        .to_string())
}

// ── formatting an external drive (heavily guarded) ───────────────────────────
//
// This erases a drive, which is the most destructive thing the app can do — the exact
// opposite of Kevat's usual promise. Every guard here exists to make an accident hard:
// only removable drives are ever listed, never the disk backing the running system; the
// user must type the drive's name to arm the button; and the format runs through the OS's
// own privileged tool (pkexec/diskutil/format), so it goes through the system's auth.

/// A filesystem the user can format to. The set offered is filtered per platform to what
/// can actually be created there — ext4 on Linux only, and only if its mkfs tool is present.
#[derive(Clone, Copy, PartialEq)]
enum Fs {
    ExFat,
    Fat32,
    // Only `available()` on Linux ever constructs this — the other platforms cannot
    // create ext4, so there it exists purely as a match arm.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Ext4,
    Ntfs,
}

impl Fs {
    fn label(self) -> &'static str {
        match self {
            Fs::ExFat => "exFAT — best for USB drives, any OS, no size limit",
            Fs::Fat32 => "FAT32 — universal, but no single file over 4 GB",
            Fs::Ext4 => "ext4 — Linux native",
            Fs::Ntfs => "NTFS — Windows native",
        }
    }
    fn short(self) -> &'static str {
        match self {
            Fs::ExFat => "exFAT",
            Fs::Fat32 => "FAT32",
            Fs::Ext4 => "ext4",
            Fs::Ntfs => "NTFS",
        }
    }

    /// The filesystems offerable on this platform, in a sensible default order. On Linux
    /// each is included only if its `mkfs` tool is actually installed, so the menu never
    /// promises a format it cannot perform.
    fn available() -> Vec<Fs> {
        #[cfg(target_os = "linux")]
        {
            let has = |tool: &str| {
                std::env::var_os("PATH").is_some_and(|paths| {
                    std::env::split_paths(&paths).any(|d| {
                        d.join(tool).is_file()
                            || Path::new("/usr/sbin").join(tool).is_file()
                            || Path::new("/sbin").join(tool).is_file()
                    })
                })
            };
            let mut v = Vec::new();
            if has("mkfs.exfat") {
                v.push(Fs::ExFat);
            }
            if has("mkfs.vfat") {
                v.push(Fs::Fat32);
            }
            if has("mkfs.ext4") {
                v.push(Fs::Ext4);
            }
            if has("mkfs.ntfs") {
                v.push(Fs::Ntfs);
            }
            v
        }
        #[cfg(target_os = "macos")]
        {
            // diskutil speaks these; it has no ext4.
            vec![Fs::ExFat, Fs::Fat32, Fs::Ntfs]
        }
        #[cfg(target_os = "windows")]
        {
            // The `format` command; no ext4.
            vec![Fs::ExFat, Fs::Fat32, Fs::Ntfs]
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            Vec::new()
        }
    }
}

/// A removable drive the user could erase.
#[derive(Clone)]
struct DriveInfo {
    /// Used by the macOS formatter (diskutil takes the mount path); on Linux the device
    /// node is what mkfs needs, so the field is read only under cfg(macos).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    mount: PathBuf,
    device: String,
    label: String,
    size: u64,
}

/// Total size of the filesystem mounted at `mount`.
#[cfg(unix)]
fn drive_total(mount: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(mount.as_os_str().as_bytes()) else {
        return 0;
    };
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return 0;
    }
    s.f_blocks as u64 * s.f_frsize as u64
}
#[cfg(windows)]
fn drive_total(mount: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = mount.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut total: u64 = 0;
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            &mut total,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 { 0 } else { total }
}
#[cfg(not(any(unix, windows)))]
fn drive_total(_mount: &Path) -> u64 {
    0
}

/// Every mounted removable drive that is safe to offer for erasing — removable, and never
/// the disk backing `/`. The same conservative test the Eject button uses.
fn list_removable_drives() -> Vec<DriveInfo> {
    let mut out: Vec<DriveInfo> = Vec::new();
    #[cfg(target_os = "linux")]
    {
        let Ok(info) = std::fs::read_to_string("/proc/self/mountinfo") else {
            return out;
        };
        let mut seen = std::collections::BTreeSet::new();
        for line in info.lines() {
            let Some((left, right)) = line.split_once(" - ") else {
                continue;
            };
            let fields: Vec<&str> = left.split_whitespace().collect();
            let Some(mp_raw) = fields.get(4) else { continue };
            let mp = unescape_mountinfo(mp_raw);
            if !(mp.starts_with("/media/") || mp.starts_with("/run/media/") || mp.starts_with("/mnt/")) {
                continue;
            }
            if !seen.insert(mp.clone()) {
                continue;
            }
            let mount = PathBuf::from(&mp);
            if !dest_is_removable(&mount) {
                continue;
            }
            let device = right
                .split_whitespace()
                .nth(1)
                .map(str::to_string)
                .unwrap_or_default();
            let label = mount
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| mp.clone());
            out.push(DriveInfo {
                size: drive_total(&mount),
                mount,
                device,
                label,
            });
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(rd) = std::fs::read_dir("/Volumes") {
            for e in rd.flatten() {
                let mount = e.path();
                if mount.is_dir() && dest_is_removable(&mount) {
                    let label = mount
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    out.push(DriveInfo {
                        size: drive_total(&mount),
                        device: String::new(),
                        mount,
                        label,
                    });
                }
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        for (display, root, external) in win_drives() {
            if !external {
                continue;
            }
            // `device` carries the bare letter ("D:") for format.com; `label` the plain
            // volume name without the "(D:)" suffix, so it can become the new label.
            let device = root.to_string_lossy().trim_end_matches('\\').to_string();
            let label = display
                .rsplit_once(" (")
                .map(|(name, _)| name.to_string())
                .unwrap_or(display);
            out.push(DriveInfo {
                size: drive_total(&root),
                mount: root,
                device,
                label,
            });
        }
    }
    out
}

/// A FAT label must be uppercase and at most 11 characters; keep it tame everywhere.
/// (macOS formats through diskutil, which sanitises labels itself — hence unused there.)
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn fat_label(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(11)
        .collect::<String>()
        .to_uppercase()
}

/// Erase `drive` and lay down a fresh `fs`. Runs the OS's own privileged formatter, so the
/// destructive step goes through the system's authorization (a polkit/UAC prompt), never a
/// silent super-user action from inside the app.
fn format_drive(drive: &DriveInfo, fs: Fs) -> Result<String, String> {
    #[cfg(target_os = "linux")]
    {
        if drive.device.is_empty() {
            return Err("could not identify the drive's device".to_string());
        }
        // Unmount first; a mounted filesystem cannot be reformatted.
        let _ = std::process::Command::new("udisksctl")
            .args(["unmount", "-b", &drive.device])
            .output();
        let dev = drive.device.as_str();
        let name = fat_label(&drive.label);
        let (tool, args): (&str, Vec<String>) = match fs {
            Fs::ExFat => ("mkfs.exfat", vec!["-L".into(), name, dev.into()]),
            Fs::Fat32 => (
                "mkfs.vfat",
                vec!["-F".into(), "32".into(), "-n".into(), name, dev.into()],
            ),
            Fs::Ext4 => (
                "mkfs.ext4",
                vec!["-F".into(), "-L".into(), drive.label.clone(), dev.into()],
            ),
            Fs::Ntfs => (
                "mkfs.ntfs",
                vec!["-Q".into(), "-L".into(), drive.label.clone(), dev.into()],
            ),
        };
        // pkexec raises the single mkfs call to root through polkit — the user sees the
        // system's own auth dialog, and nothing is erased without it.
        let mut full = vec![tool.to_string()];
        full.extend(args);
        let refs: Vec<&str> = full.iter().map(String::as_str).collect();
        run_ok("pkexec", &refs)
            .map_err(|e| if e.is_empty() { "format failed".into() } else { e })?;
        Ok(format!("Formatted as {} — the drive is ready.", fs.short()))
    }
    #[cfg(target_os = "macos")]
    {
        let mount = drive.mount.to_str().ok_or_else(|| "bad mount path".to_string())?;
        let fmt = match fs {
            Fs::ExFat => "ExFAT",
            Fs::Fat32 => "MS-DOS FAT32",
            Fs::Ntfs => "NTFS",
            Fs::Ext4 => return Err("macOS cannot create ext4".to_string()),
        };
        let name = if drive.label.is_empty() { "KEVAT" } else { &drive.label };
        run_ok("diskutil", &["eraseVolume", fmt, name, mount])?;
        Ok(format!("Formatted as {} — the drive is ready.", fs.short()))
    }
    #[cfg(target_os = "windows")]
    {
        // Format-Volume through an elevated PowerShell — Start-Process -Verb RunAs
        // raises the UAC prompt, so the destructive step goes through the system's own
        // authorization, exactly like pkexec/diskutil on the other platforms.
        // Format-Volume, not format.com: format.com prompts interactively on removable
        // media ("press ENTER when ready") even with /Y, in a console this process
        // cannot reach. Two honesty guards, learned the hard way in review: a UAC
        // *cancel* makes Start-Process raise a non-terminating error, leaving $p null
        // and `exit $p.ExitCode` exiting 0 — a cancelled format must never be reported
        // as done, hence the explicit null checks.
        let fmt = match fs {
            Fs::ExFat => "exFAT",
            Fs::Fat32 => "FAT32",
            Fs::Ntfs => "NTFS",
            Fs::Ext4 => return Err("Windows cannot create ext4".to_string()),
        };
        let letter = drive
            .device
            .chars()
            .next()
            .filter(|c| c.is_ascii_alphabetic())
            .ok_or_else(|| "could not identify the drive letter".to_string())?;
        // Windows reassigns freed letters to the next drive plugged in. The snapshot
        // this screen armed against may be minutes old; formatting by letter without
        // re-checking could erase a drive that was swapped in since. Same label on the
        // same root, or no format.
        let still_there = scan_win_drives().into_iter().any(|(display, root, external)| {
            external
                && root == drive.mount
                && display
                    .rsplit_once(" (")
                    .map(|(name, _)| name)
                    .unwrap_or(&display)
                    == drive.label
        });
        if !still_there {
            return Err("the drive changed since this screen was opened — go back and reselect it".to_string());
        }
        let mut name = fat_label(&drive.label);
        // An unlabelled drive's display name is its bare letter — don't enshrine "D"
        // as a volume label; give it the same default the macOS branch uses.
        if name.is_empty() || drive.label == format!("{letter}:") {
            name = "KEVAT".to_string();
        }
        let script = format!(
            "$p = Start-Process -Verb RunAs -Wait -PassThru -FilePath powershell.exe \
             -ArgumentList '-NoProfile','-Command','Format-Volume -DriveLetter {letter} \
             -FileSystem {fmt} -NewFileSystemLabel {name} -Force -Confirm:$false; \
             exit (1 - [int]$?)'; \
             if ($null -eq $p) {{ exit 1 }}; \
             if ($null -eq $p.ExitCode) {{ exit 1 }}; \
             exit $p.ExitCode"
        );
        run_ok("powershell", &["-NoProfile", "-Command", &script]).map_err(|e| {
            if e.is_empty() {
                "format failed or was cancelled — the drive was not changed".into()
            } else {
                e
            }
        })?;
        Ok(format!("Formatted as {} — the drive is ready.", fs.short()))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (drive, fs);
        Err("Formatting isn't wired up on this platform yet.".to_string())
    }
}

/// Format a modification time (unix seconds) as `YYYY-MM-DD HH:MM` in local time for the
/// browser's Date column. Empty for an unknown time.
fn fmt_mtime(secs: i64) -> String {
    if secs <= 0 {
        return String::new();
    }
    #[cfg(unix)]
    {
        let t = secs as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // localtime_r for the user's own clock, not UTC — the date they expect to see.
        if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
            return String::new();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min
        )
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
        // FILETIME counts 100 ns ticks since 1601-01-01; the user's own zone, not UTC.
        let ticks = (secs + 11_644_473_600) * 10_000_000;
        let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
        let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
        let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
        if unsafe { FileTimeToSystemTime(&ft, &mut utc) } == 0
            || unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) } == 0
        {
            return String::new();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        // Civil date from days since the epoch (Howard Hinnant's algorithm), in UTC.
        let days = secs.div_euclid(86_400);
        let rem = secs.rem_euclid(86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m <= 2 { y + 1 } else { y };
        format!("{:04}-{:02}-{:02} {:02}:{:02}", y, m, d, rem / 3600, (rem % 3600) / 60)
    }
}

/// Human time-remaining from bytes left and the current rate. Deliberately coarse — a
/// copy's rate wobbles, so a false-precision "4 m 37 s" would just flicker. Rounded to the
/// unit that matters at that scale, and honest about not knowing until there is a rate.
fn eta(remaining: u64, rate: f64) -> Option<String> {
    if rate <= 0.0 || remaining == 0 {
        return None;
    }
    Some(format!("{} left", eta_words((remaining as f64 / rate).round() as u64)))
}

/// 214000 → "214,000". Counts in the hundreds of thousands are unreadable without the
/// separators, and the small-file breakdown is exactly where such counts appear.
fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The duration words alone — "less than a minute", "about 4 minutes", "about 2 h 10 m"
/// — so callers can end the sentence their own way ("left", "of small files", …).
fn eta_words(secs: u64) -> String {
    if secs < 60 {
        "less than a minute".to_string()
    } else if secs < 3600 {
        let m = (secs + 30) / 60;
        format!("about {m} minute{}", if m == 1 { "" } else { "s" })
    } else {
        let h = secs / 3600;
        let m = (secs % 3600 + 30) / 60;
        format!("about {h} h {m} m")
    }
}

fn shorten(p: &Path, max: usize) -> String {
    let s = p.to_string_lossy();
    if s.chars().count() <= max {
        return s.into_owned();
    }
    let tail: String = s.chars().rev().take(max - 1).collect::<Vec<_>>().into_iter().rev().collect();
    format!("…{tail}")
}

// ── the screens ──────────────────────────────────────────────────────────────

fn draw(ctx: &egui::Context, ui_state: &mut Ui) {
    let p = ui_state.palette();

    // Keyboard shortcuts a desktop user expects. Esc backs out of whatever is open;
    // Enter starts a ready transfer from the pick screen.
    let (esc, enter) =
        ctx.input(|i| (i.key_pressed(egui::Key::Escape), i.key_pressed(egui::Key::Enter)));
    let picking = ui_state.browser.open_for.is_some();
    if picking && !ui_state.show_about && matches!(ui_state.screen, Screen::Pick) {
        picker::keys(ctx, ui_state);
    }
    if esc {
        if ui_state.show_about {
            ui_state.show_about = false;
        } else if picker::escape(&mut ui_state.browser) {
        } else if matches!(ui_state.screen, Screen::Erase) {
            ui_state.screen = Screen::Pick;
        } else if ui_state.move_armed {
            ui_state.move_armed = false;
        }
    }
    // Enter starts a copy that is ready, and only when the keyboard is not on some other
    // control. `ready` means everything the screen has to say first is on it: a stray Enter
    // used to start an overwriting copy before the warning about it had been drawn.
    if enter
        && !ui_state.show_about
        && matches!(ui_state.screen, Screen::Pick)
        && !picking
        && ctx.memory(|m| m.focused().is_none())
        && ui_state.mode == Mode::Copy
        && ui_state.ready()
    {
        // A Move must go through its explicit confirm.
        ui_state.start();
    }

    // A folder or file dragged onto the window becomes the source — the gesture people try
    // first. It sets the source and leaves the destination to them.
    let dropped: Vec<PathBuf> = ctx.input(|i| {
        i.raw
            .dropped_files
            .iter()
            .filter_map(|f| f.path.clone())
            .collect()
    });
    if !dropped.is_empty() && matches!(ui_state.screen, Screen::Pick) {
        // In "From a drive" mode the source is locked to external drives; a dropped
        // internal folder can only be meant as a forward copy's source, so switch
        // (visibly — the picture at the top changes) rather than accept a source the locked
        // picker itself would refuse.
        if ui_state.direction == Direction::FromDrive && removable_root_of(&dropped[0]).is_none() {
            ui_state.set_direction(Direction::ToDrive);
        }
        let parent = dropped[0].parent().map(Path::to_path_buf);
        let together = dropped.iter().all(|d| d.parent().map(Path::to_path_buf) == parent);
        match parent.filter(|_| together) {
            Some(dir) => {
                let mut names: Vec<PathBuf> =
                    dropped.iter().filter_map(|d| d.file_name().map(PathBuf::from)).collect();
                names.sort();
                names.dedup();
                picker::set_source(ui_state, dir, names);
            }
            None if dropped.len() == 1 => {
                picker::set_source(ui_state, dropped[0].clone(), Vec::new()); // a whole drive
            }
            // Taking the first and dropping the rest without a word is how files get
            // left behind.
            None => {
                ui_state.browser.open_for = None;
                ui_state.error =
                    Some("Those came from different folders. Drop things from one folder at a time.".into());
            }
        }
    }

    egui::CentralPanel::default()
        .frame(egui::Frame::none().fill(p.ground).inner_margin(28.0))
        .show(ctx, |ui| {
            header(ui, ui_state, &p);
            ui.add_space(18.0);
            if ui_state.show_about {
                about(ui, ui_state, &p);
            } else {
                match ui_state.screen {
                    Screen::Pick => pick(ui, ui_state, &p),
                    Screen::Running => running(ui, ui_state, &p),
                    // Scrolls: a list of files that failed must not push the buttons away.
                    Screen::Done => {
                        home::scroll(ui, "done", |ui| done(ui, ui_state, &p));
                    }
                    Screen::Erase => erase(ui, ui_state, &p),
                    Screen::History => history(ui, ui_state, &p),
                }
            }
        });
}

fn header(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    ui.horizontal(|ui| {
        // Loaded once and cached on the Ui; egui uploads it to the painter as a texture
        // on first use, and the rasterizer samples it like any other.
        if st.logo.is_none() {
            if let Some(img) = icon::header() {
                let colour = egui::ColorImage::from_rgba_unmultiplied(
                    [img.width as usize, img.height as usize],
                    &img.rgba,
                );
                st.logo = Some(ui.ctx().load_texture("kevat-logo", colour, egui::TextureOptions::LINEAR));
            }
        }
        if let Some(tex) = &st.logo {
            ui.add(
                egui::Image::new(egui::load::SizedTexture::new(
                    tex.id(),
                    Vec2::new(26.0, 26.0),
                ))
                // The mark is a filled tile with no alpha, so rounding it here is what
                // stops it reading as a hard block dropped onto the header.
                .rounding(Rounding::same(6.0)),
            );
            ui.add_space(3.0);
        }
        ui.label(
            RichText::new("Kevat")
                .font(FontId::new(21.0, FontFamily::Proportional))
                .strong()
                .color(p.ink),
        );
        // The version sits right on the wordmark, always visible — "which build am I
        // running?" must never require opening a menu, least of all when reporting a bug.
        ui.label(
            RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                .font(FontId::new(12.0, FontFamily::Monospace))
                .color(p.ink_3),
        );
        ui.label(
            RichText::new("every byte reaches the far shore")
                .font(FontId::new(13.0, FontFamily::Proportional))
                .color(p.ink_3),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            // Sun/moon drawn with the painter, not a glyph — egui's bundled font has no
            // reliable weather symbols, and a hand-drawn mark matches the website's toggle.
            // The icon shows the CURRENT theme: a sun on the light ground, a moon on dark.
            let (rect, resp) =
                ui.allocate_exact_size(Vec2::new(26.0, 26.0), egui::Sense::click());
            let hovered = resp.hovered();
            let stroke_col = if hovered { p.teal } else { p.ink_2 };
            let c = rect.center();
            let painter = ui.painter();
            if st.dark {
                // Crescent: a disc, then the ground colour carved out from the side.
                painter.circle_filled(c, 7.0, stroke_col);
                painter.circle_filled(c + Vec2::new(3.2, -2.2), 6.0, p.ground);
            } else {
                painter.circle_filled(c, 4.2, stroke_col);
                for k in 0..8 {
                    let a = std::f32::consts::TAU * (k as f32) / 8.0;
                    let d = Vec2::new(a.cos(), a.sin());
                    painter.line_segment(
                        [c + d * 6.5, c + d * 9.0],
                        Stroke::new(1.6_f32, stroke_col),
                    );
                }
            }
            if resp.clicked() {
                st.dark = !st.dark;
            }

            ui.add_space(12.0);
            // One quiet menu. "Erase drive" used to sit among the everyday buttons, one
            // slip away from the most dangerous thing this app can do.
            let button = |text: &str| {
                egui::Button::new(RichText::new(text).size(13.5).color(p.ink_2))
                    .fill(p.surface)
                    .stroke(Stroke::new(1.0_f32, p.line))
                    .rounding(Rounding::same(8.0))
                    .min_size(Vec2::new(64.0, 28.0))
            };
            if st.show_about {
                if ui.add(button("Close")).clicked() {
                    st.show_about = false;
                }
                return;
            }
            // Leaving the progress screen for an errand makes no sense, and leaving while a
            // drive is being removed could race a new transfer onto that same drive.
            let away = matches!(st.screen, Screen::History | Screen::Erase);
            let busy = matches!(st.screen, Screen::Running) || st.eject_busy.is_some();
            if away {
                if st.erase.busy.is_none() && ui.add(button("Back")).clicked() {
                    st.screen = Screen::Pick;
                }
                return;
            }
            let size = Vec2::new(100.0, 30.0);
            egui::menu::menu_custom_button(ui, button("More"), |ui| {
                let mut item = |text: &str| {
                    let label = RichText::new(text).size(14.0).color(p.ink);
                    let hit = ui.add(egui::Button::new(label).frame(false).min_size(size)).clicked();
                    if hit {
                        ui.close_menu();
                    }
                    hit
                };
                if !busy && item("History") {
                    st.history = journal::history();
                    st.screen = Screen::History;
                }
                if item("About Kevat") {
                    st.show_about = true;
                }
                if !busy && item("Erase a drive…") {
                    st.erase =
                        EraseState { drives: list_removable_drives(), ..EraseState::default() };
                    st.screen = Screen::Erase;
                }
            });
        });
    });
    ui.add_space(14.0);
    let line = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(line, 1.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, Rounding::ZERO, p.line_soft);
}

/// The About overlay — version and credits, in the spirit of Diskhoji's about box. URLs
/// are shown as plain text, not opened: the binary has no network code and no browser
/// dependency, and printing the address keeps that promise visible.
fn about(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    ui.label(
        RichText::new("Kevat")
            .font(FontId::new(30.0, FontFamily::Proportional))
            .strong()
            .color(p.ink),
    );
    ui.label(
        RichText::new(format!("version {}", env!("CARGO_PKG_VERSION")))
            .font(FontId::new(13.0, FontFamily::Monospace))
            .color(p.ink_3),
    );
    ui.add_space(4.0);
    ui.label(
        RichText::new("A fast, resumable copier and mover for external drives.")
            .font(FontId::new(14.5, FontFamily::Proportional))
            .color(p.ink_2),
    );

    ui.add_space(20.0);
    let key = |ui: &mut egui::Ui, k: &str| {
        ui.label(
            RichText::new(k)
                .font(FontId::new(11.0, FontFamily::Monospace))
                .color(p.ink_3)
                .strong(),
        );
        ui.add_space(4.0);
    };
    // Plain text rows.
    // Plain text row.
    ui.horizontal(|ui| {
        key(ui, "LICENSE");
        ui.label(
            RichText::new("MIT — no network, no telemetry")
                .font(FontId::new(14.0, FontFamily::Proportional))
                .color(p.ink),
        );
    });
    ui.add_space(6.0);
    // Clickable rows — the value opens in the browser, like Diskhoji's about box. The
    // trailing text after a link (the Diskhoji blurb) stays plain.
    for (k, link, url, tail) in [
        ("CREATED BY", "Prateek Singh", "https://theaivibe.org/about", ""),
        ("HOME", "kevat.app", "https://kevat.app", ""),
        (
            "SOURCE",
            "github.com/singhpratech/kevatapp",
            "https://github.com/singhpratech/kevatapp",
            "",
        ),
        (
            "SIBLING",
            "diskhoji.org",
            "https://diskhoji.org",
            " — finds what is eating your disk",
        ),
    ] {
        ui.horizontal(|ui| {
            key(ui, k);
            let hovered = ui
                .add(
                    egui::Button::new(
                        RichText::new(link)
                            .font(FontId::new(14.0, FontFamily::Proportional))
                            .color(p.teal)
                            .underline(),
                    )
                    .frame(false),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if hovered.clicked() {
                open_url(url);
            }
            if !tail.is_empty() {
                ui.label(
                    RichText::new(tail)
                        .font(FontId::new(14.0, FontFamily::Proportional))
                        .color(p.ink),
                );
            }
        });
        ui.add_space(6.0);
    }

    ui.add_space(16.0);
    // With a Devanagari fallback font installed, show the name in its own script and the
    // macron in Rām, matching the website; otherwise degrade to plain Latin rather than
    // draw boxes.
    let lore = if st.deva {
        "Kevat (केवट) is the ferryman who carried Rām (राम) across the river. He does not own the \
         water and he does not hurry it — he simply gets everything to the other side, and nothing \
         is lost on the way."
    } else {
        "Kevat is the ferryman who carried Rām across the river. He does not own the water and he \
         does not hurry it — he simply gets everything to the other side, and nothing is lost on \
         the way."
    };
    ui.label(
        RichText::new(lore)
            .font(FontId::new(13.5, FontFamily::Proportional))
            .color(p.ink_3),
    );

    ui.add_space(22.0);
    if ui
        .add_sized(
            [110.0, 38.0],
            egui::Button::new(RichText::new("Back").size(14.0).color(p.ink))
                .fill(p.surface)
                .stroke(Stroke::new(1.0_f32, p.line)),
        )
        .clicked()
    {
        st.show_about = false;
    }
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

/// How long something took, in words.
fn took(secs: f64) -> String {
    let s = secs.round() as u64;
    match s {
        0 => "under a second".into(),
        1..=59 => plural(s as usize, "second"),
        60..=3599 => plural(((s + 30) / 60) as usize, "minute"),
        _ => format!("{} h {} m", s / 3600, s % 3600 / 60),
    }
}

struct Opening {
    dev: PathBuf,
    label: String,
    take: bool,
    slot: Arc<Mutex<Option<Result<PathBuf, String>>>>,
}

/// What is where an unfinished job left off.
#[derive(Clone, Copy)]
struct CardLook {
    src_ok: bool,
    dst_ok: bool,
    /// False when a different drive seems to be wearing the old one's letter or name: none
    /// of the files the journal has as copied are on it. Going on blind would copy
    /// everything onto the wrong stick, and a move would then delete the originals.
    same_drive: bool,
}

impl CardLook {
    /// `reverse`: the originals are on the drive. `parent_ok`: the folder it was going
    /// into may be made again, because what holds it is where it should be.
    fn at(job: &journal::Pending, reverse: bool, parent_ok: bool) -> Self {
        // The folder may be missing although the drive is back: power died before it was
        // durable. The drive being there is the real requirement. An unplugged one leaves
        // its `/run/media/<user>` or `/Volumes` parent behind, which is not that.
        let dst_ok = job.dst.exists() || (parent_ok && job.dst.parent().is_some_and(Path::exists));
        let src_ok = job.src.exists();
        let one_file = job.src.is_file();
        let same_drive = job.sample.is_empty()
            || if reverse {
                // Moving off a drive removes the files from it, so their absence says
                // nothing; the second click and the warning carry that risk instead.
                job.mode == Mode::Move
                    || !src_ok
                    || job.sample.iter().any(|rel| one_file || job.src.join(rel).exists())
            } else {
                !job.dst.exists()
                    || job.sample.iter().any(|rel| {
                        engine::begun_at(&if one_file { job.dst.clone() } else { job.dst.join(rel) })
                    })
            };
        CardLook { src_ok, dst_ok, same_drive }
    }
}

/// The "continue where you left off?" card — the visible face of the resume promise.
/// A power cut, a yanked cable and a crash all leave the same thing behind: a journal.
/// Without this card the machinery exists but is invisible, and an interrupted transfer
/// *looks* lost. Continue re-runs the same (src, dst, mode) pair; the engine then
/// re-validates every file the journal claims is done before copying anything new.
fn resume_card(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    let Some(job) = st.pending.first().cloned() else {
        return;
    };
    // Watch for the drive: the natural first move after "plug it back in" is plugging it
    // back in, and the button should light up when that happens. Asked off the drawing
    // thread, and the last answer stays up until there is a new one.
    let reverse = drives::is_external(&job.src);
    let parent_ok = reverse || job.dst.parent().is_some_and(|par| removable_root_of(par).is_some());
    let missing = st.card_was.is_some_and(|l| !l.src_ok || !l.dst_ok);
    let tick = if missing { ui.input(|i| i.time) as u64 / 2 } else { 0 };
    let roots: Vec<PathBuf> = drives::now().iter().map(|d| d.root.clone()).collect();
    let key = format!("{:?}{:?}{roots:?}{tick}", job.src, job.dst);
    let look = st.card.ask(&key, || {
        let job = job.clone();
        move || CardLook::at(&job, reverse, parent_ok)
    });
    if let Some(look) = look {
        st.card_was = Some(*look);
    }
    let known = st.card_was.is_some();
    let CardLook { src_ok, dst_ok, same_drive } =
        st.card_was.unwrap_or(CardLook { src_ok: false, dst_ok: false, same_drive: true });
    if known && (!src_ok || !dst_ok) {
        ui.ctx().request_repaint_after(Duration::from_secs(2));
    }
    // One filled button on the screen: this one, until there is something else to start.
    let lead = !st.ready();
    egui::Frame::none()
        .fill(p.teal_wash)
        .stroke(Stroke::new(1.0_f32, p.teal_bright))
        .rounding(Rounding::same(10.0))
        .inner_margin(egui::Margin::symmetric(16.0, 12.0))
        .show(ui, |ui| {
            ui.label(
                RichText::new(match job.mode {
                    Mode::Copy => "Unfinished copy — nothing is lost",
                    Mode::Move => "Unfinished move — nothing is lost",
                })
                .font(FontId::new(15.0, FontFamily::Proportional))
                .strong()
                .color(p.ink),
            );
            ui.add_space(2.0);
            ui.label(
                RichText::new(format!(
                    "{}  →  {}   ·   {} of {} files finished ({} of {})",
                    job.src.display(),
                    job.dst.display(),
                    job.files_done,
                    job.files_total,
                    human(job.bytes_done),
                    human(job.bytes_total),
                ))
                .font(FontId::new(12.0, FontFamily::Monospace))
                .color(p.ink_2),
            );
            ui.add_space(2.0);
            ui.label(
                RichText::new(
                    "Continue checks everything already on the drive before copying the rest.",
                )
                .font(FontId::new(12.0, FontFamily::Proportional))
                .color(p.ink_3),
            );
            if known && (!dst_ok || !src_ok) {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(if !dst_ok {
                        format!(
                            "Plug in the drive this was going to ({}) and this will light up. \
                             If it comes back under a different letter or name, choose the files \
                             and the drive again. The copy restarts, but nothing is lost.",
                            job.dst.display()
                        )
                    } else {
                        "The folder with the originals can't be reached right now.".to_string()
                    })
                    .font(FontId::new(12.5, FontFamily::Proportional))
                    .color(p.amber),
                );
            }
            // The letter is present but holds none of the recorded files: a different
            // drive is probably wearing the old path.
            let wrong_drive_move = !same_drive && job.mode == Mode::Move;
            if !same_drive && dst_ok {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(if wrong_drive_move {
                        "None of the files already moved were found on this drive — it looks \
                         like a different drive at the same location. For a move, choose \
                         the drive again yourself."
                    } else {
                        "None of the files already copied were found on this drive — it may be \
                         a different drive at the same location."
                    })
                    .font(FontId::new(12.5, FontFamily::Proportional))
                    .color(p.amber),
                );
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let ready = src_ok && dst_ok && !wrong_drive_move;
                // A move deletes originals, and so does continuing one — it stays a
                // two-click action here exactly as on the pick screen. A copy onto a
                // suspect drive also asks twice.
                let needs_arm = job.mode == Mode::Move || !same_drive;
                let label = if st.pending_armed {
                    match job.mode {
                        Mode::Copy => "Press again to continue".to_string(),
                        Mode::Move => "Confirm — originals are deleted after copying".to_string(),
                    }
                } else {
                    match (job.mode, same_drive) {
                        (Mode::Copy, true) => "Continue copying".to_string(),
                        (Mode::Copy, false) => "Copy everything again".to_string(),
                        (Mode::Move, _) => "Continue the move".to_string(),
                    }
                };
                let (fill, ink) = if st.pending_armed && job.mode == Mode::Move {
                    (p.amber, if p.dark { p.ground } else { Color32::WHITE })
                } else if lead {
                    (p.teal_bright, theme::on_accent(p))
                } else {
                    (p.surface, p.ink)
                };
                let mut go = egui::Button::new(RichText::new(label).size(13.5).strong().color(ink))
                    .fill(fill)
                    .rounding(Rounding::same(8.0))
                    .min_size(Vec2::new(150.0, 34.0));
                if fill == p.surface {
                    go = go.stroke(Stroke::new(1.0_f32, p.line));
                }
                if ui.add_enabled(ready, go).clicked()
                {
                    if needs_arm && !st.pending_armed {
                        st.pending_armed = true;
                    } else {
                        st.pending_armed = false;
                        // The toggle follows the job, never the other way round — a
                        // resumed transfer's direction is a recorded fact, and the
                        // control on screen must agree with what is actually running.
                        st.direction = if !drives::is_external(&job.dst)
                            && drives::is_external(&job.src)
                        {
                            Direction::FromDrive
                        } else {
                            Direction::ToDrive
                        };
                        st.browser.locked = st.locked_field();
                        st.src = Some(job.src.clone());
                        // The recorded selection and filters, not defaults: without
                        // them Continue silently widened a three-folder selection into
                        // a whole-parent job and rescanned everything the user chose
                        // to leave out. Found by adversarial review.
                        st.src_names = job.names.clone();
                        st.skip_caches = job.skip_caches;
                        st.skip_cloud = job.skip_cloud;
                        // And the keep/replace choice: resuming a "keep what's there"
                        // job as "replace" overwrote exactly the files it protected.
                        st.on_exists = job.on_exists;
                        st.dst = Some(job.dst.clone());
                        // The session line records the *effective* destination — start()
                        // must not derive it a second time.
                        st.exact_dst = true;
                        st.mode = job.mode;
                        // Setting the mode directly bypasses the toggle's click handler,
                        // which is where the verify default is normally established — a
                        // resumed Move left verify=false behind, and the user's NEXT
                        // manual Move then ran unverified without one click asking for
                        // it. (This run itself is safe: exact_dst forces verify on.)
                        st.verify = job.mode == Mode::Move;
                        st.move_armed = false;
                        st.auto_dst = None;
                        // They were told the earlier copies aren't there, and went ahead.
                        st.start_over = !same_drive;
                        st.pending.remove(0);
                        st.card_was = None;
                        st.start();
                        return;
                    }
                }
                if ui
                    .add(
                        egui::Button::new(RichText::new("Not now").size(13.0).color(p.ink))
                            .min_size(Vec2::new(84.0, 34.0))
                            .rounding(Rounding::same(8.0))
                            .fill(p.surface)
                            .stroke(Stroke::new(1.0_f32, p.line)),
                    )
                    .clicked()
                {
                    // Hide the offer for this session only. The journal stays: the debt
                    // is real and next launch offers it again.
                    st.pending_armed = false;
                    st.pending.remove(0);
                    st.card_was = None;
                }
            });
            if st.pending.len() > 1 {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("…and {} more unfinished", st.pending.len() - 1))
                        .font(FontId::new(11.5, FontFamily::Proportional))
                        .color(p.ink_3),
                );
            }
        });
    ui.add_space(14.0);
}

fn pick(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    // Belt-and-braces: the browser's notion of the locked field must always match
    // the direction, whatever path led here.
    st.browser.locked = st.locked_field();
    st.opened();
    if st.browser.open_for.is_some() {
        picker::panel(ui, st, p);
    } else {
        home::screen(ui, st, p);
    }
}

/// The History screen: every finished run, newest first, from the local
/// `history.jsonl`. Strictly this machine's file — nothing is sent anywhere, which is
/// why the header says so. A resume shows the files *that run* actually copied, so a
/// transfer interrupted twice reads as three honest rows, not one inflated one.
fn history(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    ui.label(
        RichText::new("History")
            .font(FontId::new(27.0, FontFamily::Proportional))
            .strong()
            .color(p.ink),
    );
    ui.add_space(4.0);
    ui.label(
        RichText::new("Every transfer this machine has run. Stored only on this computer.")
            .font(FontId::new(13.0, FontFamily::Proportional))
            .color(p.ink_3),
    );
    ui.add_space(14.0);

    if st.history.is_empty() {
        ui.label(
            RichText::new("No transfers recorded yet.")
                .font(FontId::new(14.0, FontFamily::Proportional))
                .color(p.ink_2),
        );
        return;
    }

    let list_h = (ui.available_height() - 24.0).max(120.0);
    egui::ScrollArea::vertical()
        .max_height(list_h)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for e in st.history.iter().rev() {
                egui::Frame::none()
                    .fill(p.surface)
                    .stroke(Stroke::new(1.0_f32, p.line_soft))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(egui::Margin::symmetric(14.0, 10.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(fmt_mtime(e.at))
                                    .font(FontId::new(12.0, FontFamily::Monospace))
                                    .color(p.ink_3),
                            );
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(match e.mode {
                                    Mode::Copy => "Copy",
                                    Mode::Move => "Move",
                                })
                                .font(FontId::new(12.0, FontFamily::Monospace))
                                .strong()
                                .color(if e.mode == Mode::Move { p.amber } else { p.teal }),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let (status, colour) = if e.done {
                                    ("finished".to_string(), p.teal)
                                } else if e.errors > 0 {
                                    (format!("{} error(s)", e.errors), p.amber)
                                } else {
                                    ("stopped — resumable".to_string(), p.amber)
                                };
                                ui.label(
                                    RichText::new(status)
                                        .font(FontId::new(12.0, FontFamily::Monospace))
                                        .color(colour),
                                );
                            });
                        });
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(format!("{}  →  {}", e.src, e.dst))
                                .font(FontId::new(13.0, FontFamily::Proportional))
                                .color(p.ink),
                        );
                        ui.add_space(2.0);
                        let skipped = if e.skipped > 0 {
                            format!(" · {} already there", e.skipped)
                        } else {
                            String::new()
                        };
                        ui.label(
                            RichText::new(format!(
                                "{} file(s), {}{} · {}",
                                e.copied,
                                human(e.bytes),
                                skipped,
                                if e.secs >= 60.0 {
                                    format!("{:.0} min", e.secs / 60.0)
                                } else {
                                    format!("{:.0} s", e.secs.max(1.0))
                                },
                            ))
                            .font(FontId::new(12.5, FontFamily::Proportional))
                            .color(p.ink_2),
                        );
                    });
                ui.add_space(8.0);
            }
        });
}

fn erase(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    // Collect a finished format first, so the rest of the screen draws its result.
    if let Some(slot) = st.erase.busy.clone() {
        let done = slot.lock().ok().and_then(|mut r| r.take());
        match done {
            Some(result) => {
                st.erase.status = Some(result);
                // Rescan; the drive's identity may have changed after formatting.
                st.erase.drives = list_removable_drives();
                st.erase.selected = None;
                st.erase.confirm.clear();
                st.erase.busy = None;
            }
            None => ui.ctx().request_repaint_after(Duration::from_millis(300)),
        }
    }
    ui.label(
        RichText::new("Erase a drive")
            .font(FontId::new(27.0, FontFamily::Proportional))
            .strong()
            .color(p.ink),
    );
    ui.add_space(6.0);
    ui.label(
        RichText::new(
            "Formatting erases everything on the drive, permanently — there is no undo. Only \
             removable drives are shown; your system disk can never appear here.",
        )
        .font(FontId::new(14.0, FontFamily::Proportional))
        .color(p.amber),
    );
    ui.add_space(20.0);

    if st.erase.drives.is_empty() {
        ui.label(
            RichText::new("No removable drive is plugged in. Connect one and reopen this screen.")
                .font(FontId::new(14.0, FontFamily::Proportional))
                .color(p.ink_2),
        );
    } else {
        ui.label(
            RichText::new("DRIVE")
                .font(FontId::new(11.0, FontFamily::Monospace))
                .color(p.ink_3)
                .strong(),
        );
        ui.add_space(6.0);
        let drives = st.erase.drives.clone();
        for (i, d) in drives.iter().enumerate() {
            let selected = st.erase.selected == Some(i);
            let text = format!("{}   ({}, {})", d.label, human(d.size), d.device);
            if ui
                .add(egui::SelectableLabel::new(
                    selected,
                    RichText::new(text).font(FontId::new(14.0, FontFamily::Monospace)),
                ))
                .clicked()
            {
                st.erase.selected = Some(i);
                st.erase.confirm.clear();
                st.erase.status = None;
                if st.erase.fs.is_none() {
                    // FAT32 by default: the format every device on earth reads — TVs,
                    // cameras, car stereos, decade-old machines. The 4 GB per-file limit
                    // is stated beside the choice, so picking exFAT for big files is one
                    // informed click away.
                    let formats = Fs::available();
                    st.erase.fs = formats
                        .iter()
                        .copied()
                        .find(|f| *f == Fs::Fat32)
                        .or_else(|| formats.first().copied());
                }
            }
        }
    }

    // Everything below only appears once a drive is chosen.
    if let Some(idx) = st.erase.selected {
        let drive = st.erase.drives[idx].clone();
        let formats = Fs::available();

        ui.add_space(18.0);
        ui.label(
            RichText::new("FORMAT AS")
                .font(FontId::new(11.0, FontFamily::Monospace))
                .color(p.ink_3)
                .strong(),
        );
        ui.add_space(6.0);
        if formats.is_empty() {
            ui.label(
                RichText::new("No formatting tools are installed on this system.")
                    .font(FontId::new(13.5, FontFamily::Proportional))
                    .color(p.amber),
            );
        }
        for f in &formats {
            let on = st.erase.fs == Some(*f);
            if ui
                .add(egui::SelectableLabel::new(
                    on,
                    RichText::new(f.label()).size(13.5),
                ))
                .clicked()
            {
                st.erase.fs = Some(*f);
            }
        }
        // The one fact that changes the choice: FAT32 cannot hold a file over 4 GB.
        // Stated where the decision is made, not discovered mid-copy.
        if st.erase.fs == Some(Fs::Fat32) {
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "FAT32 works in everything, but cannot hold a single file over 4 GB — \
                     pick exFAT if you copy large files.",
                )
                .font(FontId::new(12.5, FontFamily::Proportional))
                .color(p.ink_3),
            );
        }

        ui.add_space(18.0);
        egui::Frame::none()
            .fill(p.teal_wash)
            .stroke(Stroke::new(1.0_f32, p.amber))
            .rounding(Rounding::same(10.0))
            .inner_margin(14.0)
            .show(ui, |ui| {
                ui.label(
                    RichText::new(format!(
                        "This will erase everything on “{}” ({}). This cannot be undone.",
                        drive.label,
                        human(drive.size)
                    ))
                    .font(FontId::new(14.0, FontFamily::Proportional))
                    .strong()
                    .color(p.ink),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("Type the drive's name  ({})  to confirm:", drive.label))
                        .font(FontId::new(13.0, FontFamily::Proportional))
                        .color(p.ink_2),
                );
                ui.add_space(4.0);
                ui.add(
                    egui::TextEdit::singleline(&mut st.erase.confirm)
                        .hint_text(&drive.label)
                        .desired_width(240.0),
                );
            });

        ui.add_space(16.0);
        let armed = st.erase.fs.is_some() && st.erase.confirm == drive.label && st.erase.busy.is_none();
        ui.horizontal(|ui| {
            ui.add_enabled_ui(armed, |ui| {
                if ui
                    .add_sized(
                        [150.0, 40.0],
                        egui::Button::new(
                            RichText::new("Erase drive").size(14.0).strong().color(Color32::WHITE),
                        )
                        .fill(p.amber)
                        .rounding(Rounding::same(8.0)),
                    )
                    .clicked()
                {
                    if let Some(fs) = st.erase.fs {
                        // The list was taken when this screen opened. Re-enumerate at
                        // the moment of truth and insist the chosen drive is still the
                        // same device at the same mount with the same label and size:
                        // unplug stick A, plug in stick B, and the kernel hands B the
                        // same /dev/sdb and the same "USB DISK" mount — the old code
                        // would have formatted B on A's confirmation. (Windows's own
                        // branch already re-checked; now every platform does.)
                        let now = list_removable_drives();
                        let same = now.iter().any(|d| {
                            d.device == drive.device
                                && d.mount == drive.mount
                                && d.label == drive.label
                                && d.size == drive.size
                        });
                        if !same {
                            st.erase.status = Some(Err(
                                "The drives changed since you chose — one was unplugged or \
                                 swapped. Nothing was erased. Choose again."
                                    .to_string(),
                            ));
                            st.erase.drives = now;
                            st.erase.selected = None;
                            st.erase.confirm.clear();
                        } else {
                            let slot: Arc<Mutex<Option<Result<String, String>>>> =
                                Arc::new(Mutex::new(None));
                            let worker = slot.clone();
                            let target = drive.clone();
                            std::thread::spawn(move || {
                                let result = std::panic::catch_unwind(
                                    std::panic::AssertUnwindSafe(|| format_drive(&target, fs)),
                                )
                                .unwrap_or_else(|_| {
                                    Err("something went wrong while erasing the drive".to_string())
                                });
                                if let Ok(mut r) = worker.lock() {
                                    *r = Some(result);
                                }
                            });
                            st.erase.busy = Some(slot);
                            st.erase.status = None;
                            ui.ctx().request_repaint_after(Duration::from_millis(300));
                        }
                    }
                }
            });
            if ui
                .add_sized(
                    [96.0, 40.0],
                    egui::Button::new(RichText::new("Cancel").size(14.0).color(p.ink))
                        .fill(p.surface)
                        .stroke(Stroke::new(1.0_f32, p.line)),
                )
                .clicked()
            {
                st.erase.selected = None;
                st.erase.confirm.clear();
            }
        });
    }

    if st.erase.busy.is_some() {
        ui.add_space(14.0);
        ui.label(
            RichText::new("Erasing… keep the drive plugged in.")
                .font(FontId::new(14.0, FontFamily::Proportional))
                .color(p.amber),
        );
    }
    if let Some(result) = &st.erase.status {
        ui.add_space(14.0);
        match result {
            Ok(msg) => ui.label(
                RichText::new(msg)
                    .font(FontId::new(14.0, FontFamily::Proportional))
                    .color(p.teal),
            ),
            Err(msg) => ui.label(
                RichText::new(format!("Could not erase it: {msg}"))
                    .font(FontId::new(14.0, FontFamily::Proportional))
                    .color(p.amber),
            ),
        };
    }

    ui.add_space(24.0);
    if ui
        .add_sized(
            [110.0, 38.0],
            egui::Button::new(RichText::new("Back").size(14.0).color(p.ink))
                .fill(p.surface)
                .stroke(Stroke::new(1.0_f32, p.line)),
        )
        .clicked()
    {
        st.screen = Screen::Pick;
    }
}

fn running(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    let s = &st.shared;
    let total = s.bytes_total.load(Ordering::Relaxed);
    let done = s.bytes_done.load(Ordering::Relaxed);
    let fresh = s.bytes_fresh.load(Ordering::Relaxed);
    let files_total = s.files_total.load(Ordering::Relaxed);
    let files_done = s.files_done.load(Ordering::Relaxed);
    let skipped = s.files_skipped.load(Ordering::Relaxed);
    let elapsed = st.started.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
    // Speed and ETA from freshly-written bytes only — carried-forward bytes are already
    // on the disk and must not inflate the rate or shorten the estimate falsely.
    let rate = if elapsed > 0.0 { fresh as f64 / elapsed } else { 0.0 };
    let finished = s.finished.load(Ordering::Acquire);

    let verb = if st.mode == Mode::Copy { "Copying" } else { "Moving" };
    let to = st.dst.as_deref().map(drive_label).unwrap_or_default();
    ui.add(egui::Label::new(home::say(27.0, format!("{verb} to {to}"), p.ink).strong()).truncate());

    // Before the first file is known, the manifest is still being built. Four zeros and a
    // dead bar read as "crashed", so show an explicit, moving-looking pre-flight instead.
    if files_total == 0 && !finished {
        ui.add_space(16.0);
        ui.label(
            RichText::new("Looking through your files…")
                .font(FontId::new(15.0, FontFamily::Proportional))
                .color(p.ink),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("Large folders can take a moment before the copy begins.")
                .font(FontId::new(13.0, FontFamily::Proportional))
                .color(p.ink_2),
        );
        return;
    }

    // How long is left is what people came to look at, so it leads. The figures behind it
    // are underneath, and the bar between them.
    let checking = s.checking.load(Ordering::Relaxed);
    let deleting_total = s.deleting_total.load(Ordering::Relaxed);
    let deleted = s.deleted.load(Ordering::Relaxed);
    let dirs_done = s.dirs_done.load(Ordering::Relaxed);
    let dirs_total = s.dirs_total.load(Ordering::Relaxed);
    let cur = s.current.lock().map(|c| c.clone()).unwrap_or_default();
    // Prefer the engine's two-population estimate: it knows that 200k small files and
    // 70 GB of large ones move at unrelated speeds. Fall back to the plain byte
    // extrapolation until it has sampled enough to speak.
    let eng_secs = s.eta_secs.load(Ordering::Relaxed);
    let left = if eng_secs > 0 {
        Some(format!("{} left", eta_words(eng_secs as u64)))
    } else {
        eta(total.saturating_sub(done), rate)
    };
    let headline = if deleting_total > 0 {
        // Named, or "it says copied but my originals are still there" reads as a stall.
        "Removing the originals".to_string()
    } else if checking > 0 {
        // A resume re-reads what is on the drive before writing anything new. On a huge
        // file that is minutes to hours; say so instead of showing a stuck bar.
        "Checking the copies".to_string()
    } else if cur.is_empty() && dirs_total > 0 {
        // Real drive work that moves no file bytes.
        "Making the folders".to_string()
    } else if let Some(left) = left {
        capital(&left)
    } else if total > 0 && done >= total {
        "Finishing up".to_string()
    } else {
        "Working out how long it takes".to_string()
    };
    ui.add_space(14.0);
    // Monospace, like every figure that changes while you look at it.
    ui.label(RichText::new(headline).font(FontId::new(20.0, FontFamily::Monospace)).color(p.ink));
    ui.add_space(10.0);

    let frac = if total > 0 { (done as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 9.0), egui::Sense::hover());
    home::gauge(ui, rect, frac, p);
    ui.add_space(12.0);

    // Smoothed files-per-second. During a small-file stretch the MB/s sits at 1–5 and
    // looks like a fault; files-per-second is the number that is actually moving.
    match st.file_rate_prev {
        Some((t0, n0)) => {
            let dt = t0.elapsed().as_secs_f64();
            if dt >= 1.0 {
                let sample = files_done.saturating_sub(n0) as f64 / dt;
                st.file_rate =
                    if st.file_rate > 0.0 { 0.7 * st.file_rate + 0.3 * sample } else { sample };
                st.file_rate_prev = Some((Instant::now(), files_done));
            }
        }
        None => st.file_rate_prev = Some((Instant::now(), files_done)),
    }

    // Live figures are monospace so the digits do not jitter as they update.
    let mono = |t: String, size: f32, c: Color32| {
        RichText::new(t).font(FontId::new(size, FontFamily::Monospace)).color(c)
    };
    // One accounting rule for the whole screen: like the bar, the file count includes what
    // earlier runs already copied.
    let figures = if deleting_total > 0 {
        format!("Everything is copied. {} of {} removed", thousands(deleted as u64), thousands(deleting_total as u64))
    } else if checking > 0 {
        format!("{} read back", human(checking))
    } else if cur.is_empty() && dirs_total > 0 {
        format!("{} of {}", thousands(dirs_done as u64), thousands(dirs_total as u64))
    } else {
        let mut t = format!(
            "{} of {} · {} of {} · {}",
            thousands((files_done + skipped) as u64),
            home::files(files_total),
            human(done),
            human(total),
            speed(rate)
        );
        if st.file_rate >= 1.0 && rate < 20e6 {
            t.push_str(&format!(" · {:.0} files a second", st.file_rate));
        }
        t
    };
    ui.label(mono(figures, 14.0, p.ink_2));
    if skipped > 0 {
        ui.add_space(2.0);
        ui.label(mono(format!("{} of them from earlier", thousands(skipped as u64)), 13.0, p.ink_3));
    }

    // The two populations move at unrelated speeds, and saying so is the difference
    // between "why does 100 GB say 5 hours at 2 MB/s" and an answer. Only when both parts
    // exist and the engine actually knows.
    let small_left = s.eta_small_left.load(Ordering::Relaxed);
    let small_secs = s.eta_small_secs.load(Ordering::Relaxed);
    let big_bytes = s.eta_big_bytes.load(Ordering::Relaxed);
    let big_secs = s.eta_big_secs.load(Ordering::Relaxed);
    if !finished
        && deleting_total == 0
        && checking == 0
        && small_left >= 100
        && big_bytes > 0
        && small_secs > 0
        && big_secs > 0
        // It explains a long wait; on a short one it is noise.
        && eng_secs >= 120
    {
        ui.add_space(2.0);
        ui.label(mono(
            format!(
                "{} small files ({}), then {} in larger files ({})",
                thousands(small_left),
                eta_words(small_secs as u64),
                human(big_bytes),
                eta_words(big_secs as u64),
            ),
            13.0,
            p.ink_3,
        ));
    }
    if !cur.is_empty() && deleting_total == 0 {
        ui.add_space(2.0);
        ui.add(egui::Label::new(mono(cur, 13.0, p.ink_3)).truncate());
    }

    // Failures build up in view, not as an ambush on the final screen. The copy is
    // still going — the wording must say so, or a growing count reads as "it's dying"
    // and invites a needless Stop.
    let errs = s.errors.load(Ordering::Relaxed);
    if errs > 0 && !finished {
        ui.add_space(6.0);
        ui.label(
            RichText::new(format!(
                "{} couldn't be read so far — the copy keeps going; the full list comes \
                 at the end",
                plural(errs, "file")
            ))
            .font(FontId::new(13.0, FontFamily::Monospace))
            .color(p.amber),
        );
    }

    // The creative way out of the small-file swamp: when a big share of the manifest is
    // app caches and they were not left out, say so mid-copy — Stop, tick the box,
    // start again. Resume keeps everything already copied, so the advice costs nothing.
    let cache_files = s.cache_files.load(Ordering::Relaxed);
    let remaining = files_total.saturating_sub(files_done + skipped);
    if !finished && cache_files > 10_000 && remaining > 20_000 && cache_files * 3 > files_total {
        ui.add_space(12.0);
        ui.label(
            RichText::new(format!(
                "This can finish much sooner: {} of these files are app caches — browser \
                 data, AppData and similar, which apps rebuild on their own. Stop, tick \
                 \"Leave out app caches\", and start again; everything already copied \
                 is kept.",
                thousands(cache_files as u64)
            ))
            .font(FontId::new(13.0, FontFamily::Proportional))
            .color(p.amber),
        );
    }

    ui.add_space(24.0);
    let stopping = s.stopping.load(Ordering::Relaxed);
    if stopping {
        // The click was heard; cancel is polled between files, so acknowledge it rather
        // than leave a live-looking button the user hammers.
        ui.add_sized(
            [150.0, 40.0],
            egui::Button::new(RichText::new("Stopping…").size(14.0).color(p.ink_3))
                .fill(p.sunk)
                .stroke(Stroke::new(1.0_f32, p.line)),
        );
        ui.add_space(8.0);
        ui.label(
            RichText::new("Finishing the current file safely, then stopping. Nothing is lost.")
                .font(FontId::new(13.0, FontFamily::Proportional))
                .color(p.ink_2),
        );
    } else {
        if ui
            .add_sized(
                [128.0, 40.0],
                egui::Button::new(RichText::new("Stop").size(14.0).color(p.ink))
                    .fill(p.surface)
                    .stroke(Stroke::new(1.0_f32, p.line)),
            )
            .clicked()
        {
            s.cancel.store(true, Ordering::Relaxed);
            s.stopping.store(true, Ordering::Relaxed);
        }
        ui.add_space(8.0);
        ui.label(
            RichText::new(home::ANY_TIME)
            .font(FontId::new(13.0, FontFamily::Proportional))
            .color(p.ink_2),
        );
    }

    if finished {
        let back = s.back.lock().ok().and_then(|mut b| b.take());
        match back {
            Some(why) => st.go_back(why),
            None => st.screen = Screen::Done,
        }
        st.look_again();
        // Release the wake-lock the moment the work is over, not when the window closes.
        st.awake = None;
    }
}

fn done(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    let outcome = st.shared.outcome.lock().ok().and_then(|o| o.clone_summary());
    let have_pair = st.src.is_some() && st.dst.is_some();
    // Offering "Continue" only makes sense when the run left something unfinished and the
    // same source/destination are still on hand to resume from.
    let mut can_continue = false;
    let mut start_over = false;
    // Copy mode with per-file failures: offer to re-run with exactly those files left
    // out, so a wall of unreadable cloud placeholders doesn't hold the job hostage.
    // Copy only — in a move this would delete the originals of everything that DID
    // copy, a decision that deserves more ceremony than one button.
    let mut finish_without: Vec<PathBuf> = Vec::new();
    // While the drive is still to be removed, that is the next step, not another copy.
    let mut remove_next = false;

    match &outcome {
        Some(Ok(sum)) => {
            // Whether the loop actually broke early — not whether Stop was ever pressed.
            // Reading the flag here called a transfer that finished its last file after
            // the press "Stopped", offered Continue, and that Continue found no journal
            // (the run completed, so it was removed) and silently re-copied everything.
            let stopped = sum.stopped;
            let has_errors = !sum.errors.is_empty();
            can_continue = have_pair && (stopped || has_errors || sum.halted.is_some());
            if has_errors && !stopped && sum.halted.is_none() && st.mode == Mode::Copy && have_pair {
                // Only files that could not be READ. A verify failure is a drive-health
                // signal and a directory error is structural; neither is something to
                // "finish without" and record as a clean run.
                finish_without = sum
                    .errors
                    .iter()
                    .filter(|(_, why)| !why.starts_with("verify") && !why.starts_with("cannot create directory"))
                    .map(|(rel, _)| rel.clone())
                    .collect();
            }

            // The heading must not say "Copied" in 27pt when files failed — the big word
            // is all a hurried person reads before ejecting.
            let (heading, head_color) = if let Some(why) = sum.halted {
                (
                    match why {
                        engine::Halt::Gone => "The drive was disconnected",
                        engine::Halt::SourceGone => "The originals can't be reached",
                        engine::Halt::Full => "The drive is full",
                        engine::Halt::ReadOnly => "The drive stopped accepting files",
                        engine::Halt::Failing => "The drive is having trouble",
                    }
                    .to_string(),
                    p.ink,
                )
            } else if has_errors {
                (
                    format!("{} couldn't be copied", plural(sum.errors.len(), "file")),
                    p.amber,
                )
            } else if stopped {
                ("Stopped".to_string(), p.ink)
            } else if sum.files_copied == 0 && sum.files_skipped > 0 && sum.sources_deleted == 0 {
                let words = if sum.kept_existing > 0 { "Nothing was copied" } else { "It was all there already" };
                (words.to_string(), p.ink)
            } else if st.mode == Mode::Copy {
                ("Copied".to_string(), p.ink)
            } else {
                ("Moved".to_string(), p.ink)
            };
            ui.label(
                RichText::new(heading)
                    .font(FontId::new(27.0, FontFamily::Proportional))
                    .strong()
                    .color(head_color),
            );
            ui.add_space(10.0);
            if let Some(why) = sum.halted {
                let mut words = match why {
                    engine::Halt::Gone => {
                        "What finished copying is kept. Plug the drive back in and press \
                         Continue to carry on from there."
                    }
                    engine::Halt::SourceGone => {
                        "The place they are on went away. What finished copying is kept. Bring it \
                         back and press Continue to carry on from there."
                    }
                    engine::Halt::Full => {
                        "What finished copying is kept. Free some space on the drive, then \
                         press Continue."
                    }
                    engine::Halt::ReadOnly => {
                        "This often means the drive needs checking for errors: Windows, macOS \
                         and Linux each have a repair tool. What finished copying is kept."
                    }
                    engine::Halt::Failing => {
                        "It reported errors while reading or writing. Try another cable or \
                         port first. If it happens again the drive may be failing, so don't \
                         rely on it for your only copy."
                    }
                }
                .to_string();
                if st.mode == Mode::Move && sum.sources_deleted == 0 {
                    words.push_str(" None of the originals were deleted.");
                }
                ui.label(
                    RichText::new(words)
                        .font(FontId::new(14.0, FontFamily::Proportional))
                        .color(p.amber),
                );
                ui.add_space(10.0);
            }
            let rate = if sum.elapsed_secs > 0.0 {
                sum.bytes_written as f64 / sum.elapsed_secs
            } else {
                0.0
            };
            let line = |ui: &mut egui::Ui, t: String| {
                ui.label(
                    RichText::new(t)
                        .font(FontId::new(14.0, FontFamily::Monospace))
                        .color(p.ink_2),
                );
            };
            if sum.files_copied > 0 {
                let s = format!(
                    "{}, {}, in {}",
                    home::files(sum.files_copied),
                    human(sum.bytes_written),
                    took(sum.elapsed_secs)
                );
                ui.label(home::say(17.0, s, p.ink));
                ui.add_space(4.0);
            }
            let had = sum.files_skipped.saturating_sub(sum.kept_existing);
            if had > 0 {
                line(ui, format!("{} already there", plural(had, "file")));
            }
            if sum.files_verified > 0 {
                line(ui, format!("{} checked after writing", plural(sum.files_verified, "file")));
            }
            if sum.kept_existing > 0 {
                let were = if sum.kept_existing == 1 { "it was" } else { "they were" };
                line(ui, format!("{} left as {were}", plural(sum.kept_existing, "file")));
            }
            if sum.links_copied > 0 {
                line(ui, format!("{} recreated", plural(sum.links_copied, "link")));
            }
            if !sum.links_unsupported.is_empty() {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "{} couldn't be made — this drive's filesystem has no symbolic links",
                        plural(sum.links_unsupported.len(), "link")
                    ))
                    .font(FontId::new(14.0, FontFamily::Proportional))
                    .color(p.amber),
                );
                for path in sum.links_unsupported.iter().take(5) {
                    ui.label(
                        RichText::new(format!("  {}", shorten(path, 52)))
                            .font(FontId::new(12.0, FontFamily::Monospace))
                            .color(p.ink_3),
                    );
                }
            }
            // Entries the scan could not take are part of the outcome, not a footnote —
            // a clean "Copied" over silently omitted files is the kind of quiet lie the
            // rest of this app refuses to tell.
            let scan_skipped = st.shared.scan_skipped.lock().map(|s| s.clone()).unwrap_or_default();
            if !scan_skipped.is_empty() {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("{} left out", plural(scan_skipped.len(), "item")))
                    .font(FontId::new(14.0, FontFamily::Proportional))
                    .color(p.amber),
                );
                for (path, why) in scan_skipped.iter().take(5) {
                    ui.label(
                        RichText::new(format!("  {}: {why}", shorten(path, 52)))
                            .font(FontId::new(12.0, FontFamily::Monospace))
                            .color(p.ink_3),
                    );
                }
                if scan_skipped.len() > 5 {
                    ui.label(
                        RichText::new(format!("  …and {} more", scan_skipped.len() - 5))
                            .font(FontId::new(12.0, FontFamily::Monospace))
                            .color(p.ink_3),
                    );
                }
            }
            if sum.sources_deleted > 0 {
                line(ui, format!("{} removed", plural(sum.sources_deleted, "original")));
            }
            if sum.files_copied > 0 && sum.elapsed_secs >= 1.0 {
                line(ui, format!("{} on average", speed(rate)));
            }

            // Where it went — the actual folder, which for a folder copy is the one Kevat
            // created inside the destination.
            if let Some(landed) = st.landed.clone() {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("saved to {}", shorten(&landed, 58)))
                        .font(FontId::new(13.0, FontFamily::Monospace))
                        .color(p.ink_3),
                );
            }

            if has_errors {
                ui.add_space(12.0);
                for (path, err) in sum.errors.iter().take(6) {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    ui.label(
                        RichText::new(format!("  {name} — {}", humanize_error(err)))
                            .font(FontId::new(12.5, FontFamily::Proportional))
                            .color(p.ink_2),
                    );
                }
                if sum.errors.len() > 6 {
                    ui.label(
                        RichText::new(format!("  …and {} more", sum.errors.len() - 6))
                            .font(FontId::new(12.5, FontFamily::Proportional))
                            .color(p.ink_3),
                    );
                }
            }

            // The two things a person reaches for once a copy to a USB drive finishes:
            // look at what landed, and unplug it safely — only when it succeeded cleanly.
            if !can_continue {
                if let (Some(src), Some(dst), Some(landed)) =
                    (st.src.clone(), st.dst.clone(), st.landed.clone())
                {
                    // The drive to safely remove is whichever side is removable: the
                    // destination after a forward copy — the SOURCE after a reverse one,
                    // where the user just read (or moved) off the drive and wants it out.
                    let eject_target = if drives::is_external(&dst) {
                        Some(dst.clone())
                    } else if drives::is_external(&src) {
                        Some(src.clone())
                    } else {
                        None
                    };
                    ui.add_space(20.0);
                    ui.horizontal(|ui| {
                        // Collect a finished worker's verdict before drawing anything.
                        if let Some(busy) = &st.eject_busy {
                            let done = busy.lock().ok().and_then(|mut r| r.take());
                            if let Some(result) = done {
                                st.eject_status = Some(result);
                                st.eject_busy = None;
                            } else {
                                ui.ctx().request_repaint_after(Duration::from_millis(300));
                            }
                        }
                        // Only for a genuine removable drive — never the system disk.
                        // Hidden while the worker runs and after a success: a second
                        // click on an ejected drive could only produce a confusing
                        // error over a true "safe to unplug".
                        let ejected_ok = matches!(st.eject_status, Some(Ok(_)));
                        if let Some(eject_path) = eject_target.clone().filter(|_| {
                            st.eject_busy.is_none() && !ejected_ok
                        }) {
                            remove_next = true;
                            if ui
                                .add(
                                    egui::Button::new(
                                        home::say(15.0, "Remove the drive safely", theme::on_accent(p)).strong(),
                                    )
                                    .fill(p.teal_bright)
                                    .rounding(Rounding::same(8.0))
                                    .min_size(Vec2::new(220.0, 42.0)),
                                )
                                .clicked()
                        {
                            // Off the UI thread: ejecting flushes, and a frozen window
                            // mid-flush is an invitation to yank the cable.
                            let slot: Arc<Mutex<Option<Result<String, String>>>> =
                                Arc::new(Mutex::new(None));
                            let worker = slot.clone();
                            let target = eject_path;
                            std::thread::spawn(move || {
                                // A panic in the platform layer must not leave the UI
                                // stuck on "Removing the drive safely…" forever with
                                // every button disabled.
                                let result = std::panic::catch_unwind(
                                    std::panic::AssertUnwindSafe(|| eject(&target)),
                                )
                                .unwrap_or_else(|_| {
                                    Err("something went wrong while removing the drive".to_string())
                                });
                                if let Ok(mut r) = worker.lock() {
                                    *r = Some(result);
                                }
                                drives::refresh();
                                wake();
                            });
                            st.eject_busy = Some(slot);
                            st.eject_status = None;
                            ui.ctx().request_repaint_after(Duration::from_millis(300));
                        }
                        }
                        // Gone from this computer once it is ejected.
                        if !(ejected_ok && drives::is_external(&dst)) {
                            let open = egui::Button::new(home::say(14.0, "Open the folder", p.ink))
                                .fill(p.surface)
                                .stroke(Stroke::new(1.0_f32, p.line))
                                .rounding(Rounding::same(8.0))
                                .min_size(Vec2::new(140.0, 42.0));
                            if ui.add_enabled(st.eject_busy.is_none(), open).clicked() {
                                reveal(&landed);
                            }
                        }
                    });
                    if remove_next {
                        ui.add_space(4.0);
                        ui.label(home::say(13.0, "Do this before you unplug it.", p.ink_3));
                    }
                    if st.eject_busy.is_some() {
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("Removing the drive safely…")
                                .font(FontId::new(13.0, FontFamily::Proportional))
                                .color(p.ink_2),
                        );
                    }
                    match &st.eject_status {
                        Some(Ok(msg)) => {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(msg)
                                    .font(FontId::new(13.0, FontFamily::Proportional))
                                    .color(p.teal),
                            );
                        }
                        Some(Err(msg)) => {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(format!("Could not remove it: {msg}"))
                                    .font(FontId::new(13.0, FontFamily::Proportional))
                                    .color(p.amber),
                            );
                        }
                        None => {}
                    }
                }
            }
        }
        // The engine found none of the files it had already copied, and stopped rather than
        // fill whatever is at that path now.
        Some(Err(e)) if e.contains("--start-over") => {
            start_over = have_pair;
            ui.label(
                RichText::new("The earlier copies aren't there")
                    .font(FontId::new(27.0, FontFamily::Proportional))
                    .strong()
                    .color(p.ink),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "Part of this was copied before, but none of those files are in that \
                     folder now. Check that the right drive is connected. If you removed them \
                     yourself, everything can be copied again. Nothing was written this time.",
                )
                .font(FontId::new(14.0, FontFamily::Proportional))
                .color(p.amber),
            );
        }
        Some(Err(e)) => {
            can_continue = have_pair;
            ui.label(
                RichText::new("It stopped early")
                    .font(FontId::new(27.0, FontFamily::Proportional))
                    .strong()
                    .color(p.ink),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new(humanize_error(e))
                    .font(FontId::new(14.0, FontFamily::Proportional))
                    .color(p.amber),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new("Nothing already written was lost — Continue picks up from the last proven point.")
                    .font(FontId::new(13.5, FontFamily::Proportional))
                    .color(p.ink_2),
            );
        }
        None => {
            ui.label(RichText::new("Finishing…").color(p.ink_2));
        }
    }

    ui.add_space(22.0);
    ui.horizontal(|ui| {
        // Continue is the headline action after an interruption: it re-runs the same
        // transfer, which resumes from the journal, skipping what is already done.
        if can_continue
            && ui
                .add_sized(
                    [140.0, 40.0],
                    egui::Button::new(
                        RichText::new("Continue")
                            .size(14.0)
                            .strong()
                            .color(theme::on_accent(p)),
                    )
                    .fill(p.teal_bright)
                    .rounding(Rounding::same(8.0)),
                )
                .clicked()
        {
            st.start();
            return;
        }
        if start_over {
            let again = egui::Button::new(
                RichText::new("Copy everything again").size(14.0).color(p.ink),
            )
            .fill(p.surface)
            .stroke(Stroke::new(1.0_f32, p.line))
            .rounding(Rounding::same(8.0));
            if ui.add(again.min_size(Vec2::new(176.0, 40.0))).clicked() {
                st.start_over = true;
                st.start();
                return;
            }
        }
        // The way out when the failures are permanent (cloud placeholders from another
        // account, locked system files): re-run with exactly those files left out, so
        // the job can genuinely finish and say so. They are reported on the next Done
        // screen as "left out, as asked" — given up on, never hidden.
        if !finish_without.is_empty()
            && ui
                .add_sized(
                    [200.0, 40.0],
                    egui::Button::new(
                        RichText::new("Finish without those files").size(14.0).color(p.ink),
                    )
                    .fill(p.surface)
                    .stroke(Stroke::new(1.0_f32, p.line))
                    .rounding(Rounding::same(8.0)),
                )
                .clicked()
        {
            st.skip_rels = finish_without.clone();
            st.start();
            return;
        }
        let (label, fill, text) = if can_continue || remove_next {
            ("Copy something else", p.surface, p.ink)
        } else {
            ("Copy something else", p.teal_bright, theme::on_accent(p))
        };
        let mut btn = egui::Button::new(RichText::new(label).size(14.0).strong().color(text))
            .rounding(Rounding::same(8.0));
        btn = if can_continue || remove_next {
            btn.fill(fill).stroke(Stroke::new(1.0_f32, p.line))
        } else {
            btn.fill(fill)
        };
        // Never walk away from a running eject: leaving would orphan a worker that is
        // still unmounting and powering off, free to race a transfer started on the very
        // same drive moments later.
        let ejecting = st.eject_busy.is_some();
        if ui.add_enabled(!ejecting, btn.min_size(Vec2::new(176.0, 40.0))).clicked() {
            st.screen = Screen::Pick;
            st.shared = Arc::new(Shared::default());
            st.set_aside();
            st.started = None;
            st.eject_status = None;
            st.eject_busy = None;
            st.error = None;
        }
    });
    // Why Continue did nothing — the drive is still unplugged, most likely.
    if let Some(err) = &st.error {
        ui.add_space(10.0);
        ui.label(
            RichText::new(err.clone())
                .font(FontId::new(13.0, FontFamily::Proportional))
                .color(p.amber),
        );
    }
}

/// Turn an engine error string into something a non-technical person can act on.
fn humanize_error(e: &str) -> String {
    let low = e.to_lowercase();
    if low.contains("verify failed") {
        "didn't copy correctly — Continue will redo it".to_string()
    } else if low.contains("permission denied") {
        "permission denied".to_string()
    } else if low.contains("no space") || low.contains("won't fit") {
        e.to_string()
    } else if low.contains("no such file") {
        "the file went away before it could be copied".to_string()
    } else if low.contains("source not removed") {
        "copied, but the original couldn't be deleted".to_string()
    } else {
        e.to_string()
    }
}

/// "1 file" / "3 files" — proper singular/plural for the done-screen summary.
fn plural(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// `Summary` is not `Clone`, and the UI reads it every frame while the worker still
/// owns the mutex — so copy the fields out rather than holding the lock or cloning.
trait CloneSummary {
    fn clone_summary(&self) -> Option<Result<Summary, String>>;
}

impl CloneSummary for Option<Result<Summary, String>> {
    fn clone_summary(&self) -> Option<Result<Summary, String>> {
        match self {
            None => None,
            Some(Err(e)) => Some(Err(e.clone())),
            Some(Ok(s)) => Some(Ok(Summary {
                halted: s.halted,
                stopped: s.stopped,
                files_copied: s.files_copied,
                files_skipped: s.files_skipped,
                kept_existing: s.kept_existing,
                files_verified: s.files_verified,
                bytes_written: s.bytes_written,
                sources_deleted: s.sources_deleted,
                dirs_removed: s.dirs_removed,
                links_copied: s.links_copied,
                links_unsupported: s.links_unsupported.clone(),
                elapsed_secs: s.elapsed_secs,
                errors: s.errors.clone(),
            })),
        }
    }
}

// ── winit plumbing ───────────────────────────────────────────────────────────

struct App {
    window: Option<Rc<Window>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    egui_ctx: egui::Context,
    egui_state: Option<egui_winit::State>,
    canvas: canvas::Canvas,
    /// Send the whole picture next time even if nothing changed: the window system may
    /// have lost what it was showing (uncovered, restored, moved to another screen).
    resend: bool,
    /// Whether the next redraw is one we asked for. One we did not means the window
    /// system wants its picture back, all of it.
    asked: bool,
    ui: Ui,
    applied_dark: Option<bool>,
    /// When a frame asked to be repainted *after a delay* (the pick screen polls every
    /// couple of seconds for a hot-plugged drive), the deadline lands here and
    /// `about_to_wait` turns it into a `ControlFlow::WaitUntil`. Without this the delay
    /// was silently dropped and "plug it in and it will appear" needed a mouse wiggle.
    next_repaint: Option<Instant>,
}

impl App {
    fn new() -> Self {
        let egui_ctx = egui::Context::default();
        // egui bundles only a Latin face and, unlike a browser, does no system-font
        // fallback — so Devanagari renders as empty boxes. Register a system Devanagari
        // font (Noto, Lohit, Mangal, …) as a fallback if one is present; `deva` records
        // whether it worked, so the About text only shows केवट when it can be drawn.
        let deva = install_devanagari(&egui_ctx);
        // Half a second, as desktops allow. A quicker limit makes double-click a matter of
        // luck over a remote connection.
        egui_ctx.options_mut(|o| o.input_options.max_double_click_delay = 0.5);
        App {
            window: None,
            surface: None,
            egui_ctx,
            egui_state: None,
            canvas: canvas::Canvas::default(),
            resend: true,
            asked: false,
            ui: Ui::new(prefers_dark(), deva),
            applied_dark: None,
            next_repaint: None,
        }
    }

    fn redraw(&mut self) {
        let (Some(window), Some(state), Some(surface)) = (
            self.window.clone(),
            self.egui_state.as_mut(),
            self.surface.as_mut(),
        ) else {
            return;
        };

        // Re-apply the palette only when it actually changed; rebuilding Visuals every
        // frame would discard egui's style cache for no reason.
        if self.applied_dark != Some(self.ui.dark) {
            self.egui_ctx.set_visuals(theme::visuals(&self.ui.palette()));
            self.applied_dark = Some(self.ui.dark);
        }

        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return; // minimised
        };

        let raw_input = state.take_egui_input(&window);
        let screen_before = self.ui.screen;
        let ui_ref = &mut self.ui;
        let output = self.egui_ctx.run(raw_input, |ctx| draw(ctx, ui_ref));
        state.handle_platform_output(&window, output.platform_output);

        let area = self.canvas.render(
            &self.egui_ctx,
            (size.width as usize, size.height as usize),
            output.pixels_per_point,
            self.ui.palette().ground,
            output.shapes,
            &output.textures_delta,
        );
        if (area.is_some() || self.resend) && surface.resize(w, h).is_ok() {
            self.resend = !present(surface, &self.canvas, if self.resend { None } else { area });
        }

        // While a transfer runs, tick at 10 fps — by timer. Sleeping here instead held up
        // the thread that also reads the mouse, so every click and movement during a copy
        // waited its turn a tenth of a second at a time. Otherwise repaint when egui asks —
        // immediately for a zero delay, and via a scheduled wake-up for a timed one
        // (the pick screen's drive polling). A screen change discovered *during* this
        // frame (Running flips to Done inside draw()) also needs one more frame, or the
        // just-painted buffer — still showing "Copying" — would sit until the next
        // input event and read as a hang.
        self.next_repaint = None;
        let wanted = matches!(self.ui.screen, Screen::Pick | Screen::Done);
        drives::WANTED.store(wanted, Ordering::Relaxed);
        if matches!(self.ui.screen, Screen::Running) {
            self.next_repaint = Some(Instant::now() + TICK);
        } else if self.ui.screen != screen_before
            || output.viewport_output.values().any(|v| v.repaint_delay.is_zero())
        {
            self.asked = true;
            window.request_redraw();
        } else if let Some(delay) =
            output.viewport_output.values().map(|v| v.repaint_delay).min()
        {
            if delay != Duration::MAX {
                self.next_repaint = Instant::now().checked_add(delay);
            }
        }
    }
}

/// Hand the picture to the window system, sending only `area` when it can be trusted to
/// still hold the rest. That matters most over remote desktop, where every pixel sent is
/// a pixel transmitted. Returns whether it got there.
fn present(
    surface: &mut softbuffer::Surface<Rc<Window>, Rc<Window>>,
    canvas: &canvas::Canvas,
    area: Option<raster::PixelRect>,
) -> bool {
    let Ok(mut out) = surface.buffer_mut() else { return false };
    // Age 1 means "exactly what was shown last"; anything else needs the full picture.
    let partial = area.filter(|_| out.age() == 1);
    let w = canvas.size.0;
    match partial {
        Some(a) => {
            for y in a.y0..a.y1 {
                let row = y * w + a.x0..y * w + a.x1;
                out[row.clone()].copy_from_slice(&canvas.buf[row]);
            }
        }
        None => out.copy_from_slice(&canvas.buf),
    }
    let damage = partial.and_then(|a| {
        Some(softbuffer::Rect {
            x: a.x0 as u32,
            y: a.y0 as u32,
            width: NonZeroU32::new((a.x1 - a.x0) as u32)?,
            height: NonZeroU32::new((a.y1 - a.y0) as u32)?,
        })
    });
    match damage {
        Some(d) => out.present_with_damage(&[d]).is_ok(),
        None => out.present().is_ok(),
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let window_icon = icon::window().and_then(|img| {
            winit::window::Icon::from_rgba(img.rgba, img.width, img.height).ok()
        });
        let attrs = Window::default_attributes()
            .with_title(concat!("Kevat ", env!("CARGO_PKG_VERSION")))
            .with_window_icon(window_icon)
            // Tall enough that the picker — header, columns, list, and its action row —
            // fits without the bottom buttons being clipped, which the old 560 did.
            .with_inner_size(winit::dpi::LogicalSize::new(820.0, 720.0))
            .with_min_inner_size(winit::dpi::LogicalSize::new(640.0, 600.0));
        // Pin the X11 WM_CLASS and Wayland app_id to "kevat" explicitly. The desktop
        // entry installed by install.sh binds the running window to its launcher via
        // StartupWMClass (X11) and via the .desktop file name (Wayland); winit's
        // default is derived from the executable name, which would break the binding
        // if the binary were ever renamed or run through a wrapper. Both ext traits
        // define with_name, so the calls are fully qualified to disambiguate.
        #[cfg(all(unix, not(target_os = "macos")))]
        let attrs = {
            use winit::platform::{
                wayland::WindowAttributesExtWayland, x11::WindowAttributesExtX11,
            };
            let attrs = WindowAttributesExtX11::with_name(attrs, "kevat", "kevat");
            WindowAttributesExtWayland::with_name(attrs, "kevat", "kevat")
        };
        let Ok(window) = event_loop.create_window(attrs) else {
            event_loop.exit();
            return;
        };
        let window = Rc::new(window);

        let Ok(context) = softbuffer::Context::new(window.clone()) else {
            event_loop.exit();
            return;
        };
        let Ok(surface) = softbuffer::Surface::new(&context, window.clone()) else {
            event_loop.exit();
            return;
        };

        self.egui_state = Some(egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &*window,
            None,
            None,
            None,
        ));
        self.surface = Some(surface);
        self.window = Some(window);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(window) = self.window.clone() else {
            return;
        };
        // Before egui sees it: egui answers every event it is shown with "repaint", this
        // one included, so passing it on asked for the next frame from inside each frame.
        // The window repainted without end — a whole processor core while sitting idle,
        // with every click waiting its turn behind it.
        if matches!(event, WindowEvent::RedrawRequested) {
            self.resend |= !std::mem::take(&mut self.asked);
            self.redraw();
            return;
        }
        if let Some(state) = self.egui_state.as_mut() {
            let response = state.on_window_event(&window, &event);
            if response.repaint {
                self.asked = true;
                window.request_redraw();
            }
        }

        match event {
            WindowEvent::CloseRequested => {
                // A transfer in flight is told to stop rather than being killed with the
                // process: it will finish the file it is on and leave a clean journal.
                self.ui.shared.cancel.store(true, Ordering::Relaxed);
                event_loop.exit();
            }
            WindowEvent::Resized(_)
            | WindowEvent::ScaleFactorChanged { .. }
            | WindowEvent::Occluded(false)
            | WindowEvent::Focused(_)
            | WindowEvent::CursorEntered { .. } => {
                self.resend = true;
                self.asked = true;
                window.request_redraw();
            }
            _ => {}
        }
    }

    /// Another thread finished something worth showing.
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _: ()) {
        if let Some(window) = &self.window {
            self.asked = true;
            window.request_redraw();
        }
    }

    // Runs after each batch of events. This is where a frame's "repaint me in N
    // seconds" becomes a real OS timer: sleep until the deadline (WaitUntil), and once
    // it passes, request the redraw and drop back to plain Wait.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        match self.next_repaint {
            Some(at) if Instant::now() >= at => {
                self.next_repaint = None;
                self.user_event(event_loop, ());
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

/// A Devanagari font, bundled so केवट and राम render identically on every platform rather
/// than depending on whatever the system happens to ship — macOS in particular only offers
/// its Devanagari faces as `.ttc` collections egui cannot load. Registered as a fallback
/// (appended to each family), so it is consulted only for glyphs the Latin face lacks;
/// Latin text is untouched. Licensed separately under OFL 1.1 — see assets/fonts/OFL.txt.
const DEVANAGARI_FONT: &[u8] = include_bytes!("../../assets/fonts/NotoSansDevanagari-Regular.ttf");

/// Install the bundled Devanagari fallback. Always succeeds (the font ships in the binary),
/// so the About panel can show केवट/राम everywhere. Returns true for symmetry with callers.
fn install_devanagari(ctx: &egui::Context) -> bool {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "devanagari".to_owned(),
        egui::FontData::from_static(DEVANAGARI_FONT),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push("devanagari".to_owned());
    }
    ctx.set_fonts(fonts);
    true
}

fn prefers_dark() -> bool {
    // No portal round-trip and no zbus: honour an explicit override if the user
    // set one, otherwise default to light, which is the design system's primary theme.
    match std::env::var("KEVAT_THEME").as_deref() {
        Ok("dark") => true,
        Ok("light") => false,
        _ => false,
    }
}

pub fn launch() -> Result<(), String> {
    let event_loop = EventLoop::new().map_err(|e| format!("cannot start the window system: {e}"))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let _ = WAKE.set(Mutex::new(event_loop.create_proxy()));
    drives::watch();
    let mut app = App::new();
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("window loop failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eta_is_coarse_and_honest() {
        // No rate yet, or nothing left → nothing to promise.
        assert_eq!(eta(1_000_000, 0.0), None);
        assert_eq!(eta(0, 5_000_000.0), None);
        // Under a minute is never given false precision.
        assert_eq!(eta(1_000_000, 10_000_000.0).unwrap(), "less than a minute left");
        // Singular vs plural minutes, rounded.
        assert_eq!(eta(60_000_000, 1_000_000.0).unwrap(), "about 1 minute left");
        assert_eq!(eta(150_000_000, 1_000_000.0).unwrap(), "about 3 minutes left"); // 150s → 2.5 → 3
        // Hours for the long haul.
        assert!(eta(9_000_000_000, 1_000_000.0).unwrap().starts_with("about 2 h"));
    }

    #[test]
    fn human_uses_decimal_drive_units() {
        // Decimal, to match what a drive's label says — a "64 GB" stick, not 59.6 GiB.
        assert_eq!(human(512), "512 B");
        assert_eq!(human(1500), "1.5 kB");
        assert_eq!(human(5_000_000), "5.0 MB");
        assert_eq!(human(64_000_000_000), "64.0 GB");
    }

    #[test]
    fn speed_switches_to_gb_when_fast() {
        assert_eq!(speed(120_000_000.0), "120 MB/s");
        assert_eq!(speed(2_500_000_000.0), "2.5 GB/s");
    }

    #[test]
    fn plural_is_grammatical() {
        assert_eq!(plural(1, "file"), "1 file");
        assert_eq!(plural(3, "file"), "3 files");
    }
}
