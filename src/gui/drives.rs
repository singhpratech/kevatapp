//! Which drives are connected, known without asking the system on every frame.
//!
//! Drawing used to read the mount table and walk /sys for every drive, several times per
//! frame. On a drive that has gone to sleep, or one that is failing, any of those can
//! block for seconds, and the window froze with it. A watcher thread asks instead, and
//! wakes the window only when the answer changes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::engine;

#[derive(Clone, PartialEq, Debug)]
pub struct Drive {
    pub label: String,
    pub root: PathBuf,
    /// Portable, and not the disk this computer runs from.
    pub external: bool,
    pub free: Option<u64>,
    /// Size of the whole drive; 0 when it will not say.
    pub total: u64,
}

/// Plugged in, but not opened by the system yet, so it has no folder to look in. Leaving
/// these out made one drive of three look like the only one.
#[derive(Clone, PartialEq, Debug)]
pub struct Waiting {
    pub label: String,
    /// What the system calls it, to open it by.
    pub dev: PathBuf,
    pub size: u64,
    /// Encrypted. Its password is the file manager's business, not Kevat's.
    pub locked: bool,
}

static NOW: Mutex<Option<Arc<Vec<Drive>>>> = Mutex::new(None);
static WAITING: Mutex<Vec<Waiting>> = Mutex::new(Vec::new());
/// Answers to `is_external`, good until the drives change.
static EXTERNAL: Mutex<Option<HashMap<PathBuf, bool>>> = Mutex::new(None);
/// Whether the screen on show has any use for drives; the watcher rests otherwise.
pub static WANTED: AtomicBool = AtomicBool::new(true);

/// Poison-proof: a panic while probing must not turn every later frame into a panic.
fn lock<T>(m: &'static Mutex<T>) -> MutexGuard<'static, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
thread_local! {
    /// Stand-in drives for this test's thread: a test machine has none plugged in.
    pub static PRETEND: std::cell::RefCell<Option<Vec<PathBuf>>> = const { std::cell::RefCell::new(None) };
    pub static PRETEND_WAITING: std::cell::RefCell<Vec<Waiting>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn pretend() -> Option<Vec<Drive>> {
    PRETEND.with(|p| p.borrow().clone()).map(|roots| {
        let of = |root: PathBuf| Drive {
            label: root.file_name().unwrap().to_string_lossy().into_owned(),
            external: true,
            free: engine::free_space(&root),
            total: super::drive_total(&root),
            root,
        };
        roots.into_iter().map(of).collect()
    })
}

/// The drives as last seen. Asks the system only the first time.
pub fn now() -> Arc<Vec<Drive>> {
    #[cfg(test)]
    if let Some(d) = pretend() {
        return Arc::new(d);
    }
    if let Some(d) = lock(&NOW).as_ref() {
        return d.clone();
    }
    refresh();
    lock(&NOW).clone().unwrap_or_default()
}

/// Drives that are connected and still have to be opened, as last seen.
pub fn waiting() -> Vec<Waiting> {
    #[cfg(test)]
    if pretend().is_some() {
        return PRETEND_WAITING.with(|w| w.borrow().clone());
    }
    now();
    lock(&WAITING).clone()
}

/// How many external drives are connected, opened or not.
pub fn connected() -> usize {
    now().iter().filter(|d| d.external).count() + waiting().len()
}

/// Open one that is waiting; the answer is the folder it is at. Takes as long as the drive
/// takes to spin up, so never on the drawing thread.
pub fn open(dev: &Path) -> Result<PathBuf, String> {
    #[cfg(test)]
    if dev.starts_with(std::env::temp_dir()) {
        return if dev.is_dir() { Ok(dev.to_path_buf()) } else { Err("nothing there".into()) };
    }
    let at = super::open_drive(dev);
    refresh();
    at
}

/// The stand-in drive opened a moment ago is an ordinary one from now on.
#[cfg(test)]
pub fn pretend_opened(dev: &Path) {
    PRETEND_WAITING.with(|w| w.borrow_mut().retain(|w| w.dev != dev));
    PRETEND.with(|p| p.borrow_mut().get_or_insert_with(Vec::new).push(dev.to_path_buf()));
}

fn refresh_waiting() -> bool {
    let seen = super::waiting_drives();
    let mut now = lock(&WAITING);
    let changed = *now != seen;
    *now = seen;
    changed
}

/// Look again, right now. For the moments a stale answer would matter — starting a
/// transfer above all — and for the watcher. Returns whether anything changed.
pub fn refresh() -> bool {
    #[cfg(target_os = "windows")]
    super::forget_win_drives();
    let seen: Vec<Drive> = super::mounted_drives()
        .into_iter()
        .map(|(label, root)| {
            let external = super::dest_is_removable(&root);
            let free = external.then(|| engine::free_space(&root)).flatten();
            let total = if external { super::drive_total(&root) } else { 0 };
            Drive { label, root, external, free, total }
        })
        .collect();
    *lock(&EXTERNAL) = None;
    let more = refresh_waiting();
    let mut now = lock(&NOW);
    let changed = now.as_deref() != Some(&seen);
    *now = Some(Arc::new(seen));
    changed || more
}

/// Whether `path` is on an external drive.
pub fn is_external(path: &Path) -> bool {
    #[cfg(test)]
    if let Some(d) = pretend() {
        return d.iter().any(|d| path.starts_with(&d.root));
    }
    if let Some(v) = lock(&EXTERNAL).as_ref().and_then(|m| m.get(path)) {
        return *v;
    }
    let v = super::dest_is_removable(path);
    lock(&EXTERNAL).get_or_insert_with(HashMap::new).insert(path.to_path_buf(), v);
    v
}

/// Something cheap to read that differs whenever a drive comes or goes. `None` where
/// there is no such thing: a Windows card reader keeps its letter with no card in it.
fn fingerprint() -> Option<Vec<u8>> {
    #[cfg(target_os = "linux")]
    return std::fs::read("/proc/self/mountinfo").ok();
    #[cfg(target_os = "macos")]
    return std::fs::read_dir("/Volumes").ok().map(|rd| {
        let mut names: Vec<_> = rd.flatten().map(|e| e.file_name()).collect();
        names.sort();
        names.iter().flat_map(|n| [n.as_encoded_bytes(), b"/"].concat()).collect()
    });
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    None
}

pub fn watch() {
    std::thread::spawn(|| {
        let mut last = None;
        loop {
            std::thread::sleep(Duration::from_millis(1500));
            if !WANTED.load(Ordering::Relaxed) {
                continue;
            }
            let print = fingerprint();
            let changed = if print.is_none() || print != last {
                last = print;
                refresh()
            } else {
                refresh_free()
            };
            if changed {
                super::wake();
            }
        }
    });
}

fn refresh_free() -> bool {
    let mut seen = now().as_ref().clone();
    for d in seen.iter_mut().filter(|d| d.external) {
        d.free = engine::free_space(&d.root);
    }
    let more = refresh_waiting();
    let mut now = lock(&NOW);
    let changed = now.as_deref() != Some(&seen);
    *now = Some(Arc::new(seen));
    changed || more
}
