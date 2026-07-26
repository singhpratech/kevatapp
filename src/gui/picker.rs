//! Choosing what to copy, and where to.
//!
//! Three rules, each here because breaking it was a bug: the button always says exactly
//! what it will take; what is highlighted is what is taken; and no folder is read on the
//! drawing thread, because one listing of a sleeping disk there is a frozen window.

use std::cmp::Ordering as Order;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};

use egui::{pos2, vec2, Id, Key, Modifiers, Rect, Sense};

use super::*;

const ROW: f32 = 30.0;
const GAP: f32 = 2.0;
/// The parts of a row that do something other than select it: the tick box at the left
/// and, on a folder, the arrow at the right.
const TICK_ZONE: f32 = 34.0;
const OPEN_ZONE: f32 = 34.0;

struct Item {
    name: OsString,
    label: String,
    lower: String,
    is_dir: bool,
    hidden: bool,
    ticked: bool,
    /// Modification time, unix seconds; 0 if unknown.
    mtime: i64,
    /// 0 for folders: a folder's true size would mean walking it.
    size: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum SortKey {
    Name,
    Size,
    Modified,
}

/// What is ticked, added up when it changes rather than on every frame.
#[derive(Default, Clone, Copy)]
struct Tally {
    n: usize,
    folders: usize,
    bytes: u64,
    /// Ticked, but out of sight behind the search box or the hidden-files setting.
    unseen: usize,
}

type Listing = Result<Vec<Item>, String>;

pub struct Browser {
    pub open_for: Option<Field>,
    /// Which field is drive-locked: Dest when copying *to* a drive (the default),
    /// Source when copying *from* one. Kept in sync with `Ui::direction` by the toggle.
    pub locked: Field,
    /// In the locked field, the external drive being looked at; `None` until one is
    /// entered. That field never leaves the drive for the internal disk.
    pub drive_root: Option<PathBuf>,
    /// The name being typed for a new folder; `None` when that row is closed.
    new_folder: Option<String>,
    cwd: PathBuf,
    entries: Vec<Item>,
    /// Indices into `entries` that are on show, in order.
    shown: Vec<usize>,
    tally: Tally,
    loading: Option<Receiver<Listing>>,
    /// Names to tick, and one to put the cursor on, once the listing arrives.
    then_tick: BTreeSet<OsString>,
    then_find: Option<OsString>,
    error: Option<String>,
    sort_key: SortKey,
    sort_desc: bool,
    show_hidden: bool,
    search: String,
    /// Position in `shown`: where the keyboard is, and where a Shift range starts.
    cursor: Option<usize>,
    anchor: Option<usize>,
    history: Vec<PathBuf>,
    places: Vec<(String, PathBuf)>,
    scroll: f32,
    view: f32,
    jump: Option<f32>,
}

impl Browser {
    pub fn new() -> Self {
        Browser {
            open_for: None,
            locked: Field::Dest,
            drive_root: None,
            new_folder: None,
            cwd: dirs_home(),
            entries: Vec::new(),
            shown: Vec::new(),
            tally: Tally::default(),
            loading: None,
            then_tick: BTreeSet::new(),
            then_find: None,
            error: None,
            sort_key: SortKey::Name,
            sort_desc: false,
            show_hidden: true,
            search: String::new(),
            cursor: None,
            anchor: None,
            history: Vec::new(),
            places: Vec::new(),
            scroll: 0.0,
            view: 0.0,
            jump: None,
        }
    }

    /// Open the picker showing the current choice: the folder it is in, with it ticked.
    pub fn open(&mut self, which: Field, current: Option<&Path>, names: &[PathBuf]) {
        let is_drive = current.is_some_and(|c| removable_root_of(c).as_deref() == Some(c));
        let (dir, ticks) = match current {
            Some(c) if !names.is_empty() => {
                (c.to_path_buf(), names.iter().map(|n| n.as_os_str().to_owned()).collect())
            }
            Some(c) if is_drive => (c.to_path_buf(), BTreeSet::new()),
            Some(c) => match (c.parent(), c.file_name()) {
                (Some(dir), Some(name)) => (dir.to_path_buf(), BTreeSet::from([name.to_owned()])),
                _ => (c.to_path_buf(), BTreeSet::new()),
            },
            None => (self.cwd.clone(), BTreeSet::new()),
        };
        self.show(which, dir, ticks);
    }

    #[cfg(test)]
    pub fn reading(&self) -> bool {
        self.loading.is_some()
    }

    /// Open the picker inside `dir`, with `ticks` selected.
    pub fn show(&mut self, which: Field, dir: PathBuf, ticks: BTreeSet<OsString>) {
        self.begin(which);
        let drive = removable_root_of(&dir);
        if which == self.locked {
            self.drive_root = drive;
            if self.drive_root.is_none() {
                return; // `panel` asks for a drive first
            }
            self.load(dir);
        } else if drive.is_some() && ticks.is_empty() || !dir.is_dir() {
            // Not left inside a drive that the other field was looking at.
            self.load(dirs_home());
        } else {
            self.load(dir);
        }
        self.then_tick = ticks;
        self.poll(Duration::ZERO);
    }

    fn go(&mut self, dir: PathBuf) {
        if dir != self.cwd {
            self.history.push(self.cwd.clone());
        }
        self.load(dir);
    }

    /// Ask which drive first.
    pub fn choose_drive(&mut self, which: Field) {
        self.begin(which);
        self.drive_root = None;
    }

    fn begin(&mut self, which: Field) {
        self.open_for = Some(which);
        self.places = places();
        self.new_folder = None;
        self.history.clear();
        // Folders have no size to show, so a size sort carried over from choosing files
        // would order them by nothing visible, with no heading to change it.
        if which == Field::Dest && self.sort_key == SortKey::Size {
            self.sort_key = SortKey::Name;
            self.sort_desc = false;
        }
    }

    fn enter_drive(&mut self, root: PathBuf) {
        self.drive_root = Some(root.clone());
        self.history.clear();
        self.load(root);
    }

    /// The folder above, or `None` where going up is not allowed or not possible.
    fn above(&self) -> Option<PathBuf> {
        if self.open_for == Some(self.locked) && self.drive_root.as_deref() == Some(&*self.cwd) {
            return None;
        }
        self.cwd.parent().map(Path::to_path_buf)
    }

    fn up(&mut self) {
        if let Some(parent) = self.above() {
            let from = self.cwd.file_name().map(OsStr::to_owned);
            self.go(parent);
            // Land on the folder just left, not at the top of a long list.
            self.then_find = from;
            self.poll(Duration::ZERO);
        }
    }

    fn back(&mut self) {
        if let Some(dir) = self.history.pop() {
            self.load(dir);
        }
    }

    fn load(&mut self, dir: PathBuf) {
        self.cwd = dir.clone();
        self.entries.clear();
        self.search.clear();
        self.error = None;
        self.then_tick.clear();
        self.then_find = None;
        self.jump = Some(0.0);
        self.filter();
        let files = self.open_for == Some(Field::Source);
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(list(&dir, files));
            wake();
        });
        self.loading = Some(rx);
        // Nearly every folder is ready within a frame or two; waiting that long spares it
        // a flash of "Reading…". A slow drive gets the message instead of a frozen window.
        self.poll(Duration::from_millis(40));
    }

    /// Take the listing if it has arrived.
    fn poll(&mut self, wait: Duration) {
        if let Some(rx) = &self.loading {
            let got = match rx.recv_timeout(wait) {
                Ok(got) => got,
                Err(RecvTimeoutError::Timeout) => return,
                Err(RecvTimeoutError::Disconnected) => Err("This folder can't be read.".into()),
            };
            self.loading = None;
            match got {
                Ok(items) => self.entries = items,
                Err(e) => self.error = Some(e),
            }
            self.sort();
        }
        if !self.then_tick.is_empty() {
            let want = std::mem::take(&mut self.then_tick);
            for it in &mut self.entries {
                it.ticked = want.contains(&it.name);
                // A hidden file chosen last time has to be visible to be un-chosen.
                self.show_hidden |= it.ticked && it.hidden;
            }
            self.filter();
            self.cursor = self.shown.iter().position(|&i| self.entries[i].ticked);
            self.reveal();
        }
        if let Some(name) = self.then_find.take() {
            self.cursor = self.shown.iter().position(|&i| self.entries[i].name == name);
            self.reveal();
        }
    }

    /// Folders first, as in every file manager, and hidden ones after the rest of their
    /// kind: in view, without pushing everyday folders off the screen.
    fn sort(&mut self) {
        let (key, desc) = (self.sort_key, self.sort_desc);
        self.entries.sort_by(|a, b| {
            let by_name = || natural(&a.lower, &b.lower);
            let ord = match key {
                SortKey::Name => by_name(),
                // Ties fall back to the name — folders all have size 0.
                SortKey::Size => a.size.cmp(&b.size).then_with(by_name),
                SortKey::Modified => a.mtime.cmp(&b.mtime).then_with(by_name),
            };
            let kind = b.is_dir.cmp(&a.is_dir).then(a.hidden.cmp(&b.hidden));
            kind.then(if desc { ord.reverse() } else { ord })
        });
        self.filter();
    }

    fn sort_by(&mut self, key: SortKey) {
        if self.sort_key == key {
            self.sort_desc = !self.sort_desc;
        } else {
            self.sort_key = key;
            // Size and date read most naturally largest and newest first.
            self.sort_desc = key != SortKey::Name;
        }
        self.sort();
    }

    /// Recompute what is on show, after anything that changes it.
    fn filter(&mut self) {
        let want = self.search.trim().to_lowercase();
        let hidden = self.show_hidden;
        self.shown = (0..self.entries.len())
            .filter(|&i| {
                let it = &self.entries[i];
                (hidden || !it.hidden) && (want.is_empty() || it.lower.contains(&want))
            })
            .collect();
        self.cursor = None;
        self.anchor = None;
        self.count();
    }

    fn count(&mut self) {
        let mut t = Tally::default();
        for it in self.entries.iter().filter(|it| it.ticked) {
            t.n += 1;
            t.folders += it.is_dir as usize;
            t.bytes += it.size;
        }
        t.unseen = t.n - self.shown.iter().filter(|&&i| self.entries[i].ticked).count();
        self.tally = t;
    }

    fn at(&self, row: usize) -> Option<&Item> {
        self.shown.get(row).map(|&i| &self.entries[i])
    }

    fn tick(&mut self, rows: std::ops::RangeInclusive<usize>, on: bool) {
        for row in rows {
            if let Some(&i) = self.shown.get(row) {
                self.entries[i].ticked = on;
            }
        }
        self.count();
    }

    fn clear_ticks(&mut self) {
        self.entries.iter_mut().for_each(|it| it.ticked = false);
        self.count();
    }

    fn toggle(&mut self, row: usize) {
        let on = !self.at(row).is_some_and(|it| it.ticked);
        if self.open_for == Some(Field::Dest) {
            self.clear_ticks(); // one place to copy into, never two
        }
        self.tick(row..=row, on);
        self.cursor = Some(row);
        self.anchor = Some(row);
    }

    /// A plain click takes this row alone, as in any file manager — except that it never
    /// throws away several ticks at once. With two or more it adds or removes this one.
    fn click(&mut self, row: usize) {
        if self.tally.n < 2 && !self.at(row).is_some_and(|it| it.ticked) {
            self.clear_ticks();
        }
        self.toggle(row);
    }

    fn extend(&mut self, row: usize) {
        if self.open_for == Some(Field::Dest) {
            return self.click(row);
        }
        let from = self.anchor.unwrap_or(row);
        self.tick(from.min(row)..=from.max(row), true);
        self.anchor = Some(from);
        self.cursor = Some(row);
    }

    fn open_row(&mut self, row: usize) {
        if let Some(it) = self.at(row).filter(|it| it.is_dir) {
            let dir = self.cwd.join(&it.name);
            self.go(dir);
        }
    }

    fn move_cursor(&mut self, to: isize, extend: bool) {
        if self.shown.is_empty() {
            return;
        }
        let to = to.clamp(0, self.shown.len() as isize - 1) as usize;
        if extend {
            self.anchor = self.anchor.or(self.cursor);
            self.extend(to);
        } else {
            self.cursor = Some(to);
            self.anchor = Some(to);
        }
        self.reveal();
    }

    /// Scroll just enough to bring the cursor into view.
    fn reveal(&mut self) {
        let Some(row) = self.cursor else { return };
        let (top, bottom) = (row as f32 * (ROW + GAP), row as f32 * (ROW + GAP) + ROW);
        let view = if self.view > 0.0 { self.view } else { ROW * 8.0 };
        let scroll = self.jump.unwrap_or(self.scroll);
        if top < scroll {
            self.jump = Some(top);
        } else if bottom > scroll + view {
            self.jump = Some(bottom - view);
        }
    }

    /// The ticked names, in a fixed order: they become part of the key an interrupted
    /// copy is found again by.
    fn names(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> =
            self.entries.iter().filter(|it| it.ticked).map(|it| PathBuf::from(&it.name)).collect();
        v.sort();
        v
    }
}

/// Read a folder. A link to a folder counts as a folder: it opens, and copies, as one.
fn list(dir: &Path, files: bool) -> Listing {
    let rd = std::fs::read_dir(dir).map_err(|e| match e.kind() {
        std::io::ErrorKind::PermissionDenied => {
            "This folder can't be opened — your account isn't allowed to read it.".to_string()
        }
        std::io::ErrorKind::NotFound => "This folder isn't there any more.".to_string(),
        _ => format!("This folder can't be read: {e}"),
    })?;
    let mut out = Vec::new();
    for ent in rd.flatten() {
        // What the entry itself is; free on Windows, where the listing already carries it.
        let own = ent.metadata().ok();
        let linked = own.as_ref().is_some_and(|m| m.file_type().is_symlink());
        let md = if linked { std::fs::metadata(ent.path()).ok().or(own) } else { own };
        let is_dir = md.as_ref().is_some_and(|m| m.is_dir());
        if !is_dir && !files {
            continue;
        }
        let name = ent.file_name();
        let label = name.to_string_lossy().into_owned();
        #[cfg(windows)]
        let flagged = {
            use std::os::windows::fs::MetadataExt;
            md.as_ref().is_some_and(|m| m.file_attributes() & 0x2 != 0) // HIDDEN
        };
        #[cfg(target_os = "macos")]
        let flagged = {
            use std::os::macos::fs::MetadataExt;
            md.as_ref().is_some_and(|m| m.st_flags() & 0x8000 != 0) // UF_HIDDEN, as on ~/Library
        };
        #[cfg(not(any(windows, target_os = "macos")))]
        let flagged = false;
        out.push(Item {
            lower: label.to_lowercase(),
            hidden: flagged || label.starts_with('.'),
            label,
            is_dir,
            ticked: false,
            mtime: md.as_ref().map_or(0, scan::mtime_of),
            size: md.as_ref().filter(|_| !is_dir).map_or(0, |m| m.len()),
            name,
        });
    }
    Ok(out)
}

/// Name order with numbers read as numbers: "photo 2" before "photo 10".
fn natural(a: &str, b: &str) -> Order {
    let (mut x, mut y) = (a, b);
    loop {
        let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let (m, n) = (digits(x), digits(y));
        if m > 0 && n > 0 {
            let (p, q) = (x[..m].trim_start_matches('0'), y[..n].trim_start_matches('0'));
            let ord = p.len().cmp(&q.len()).then_with(|| p.cmp(q));
            if ord != Order::Equal {
                return ord;
            }
            (x, y) = (&x[m..], &y[n..]);
            continue;
        }
        match (x.chars().next(), y.chars().next()) {
            (Some(p), Some(q)) if p == q => (x, y) = (&x[p.len_utf8()..], &y[q.len_utf8()..]),
            (p, q) => return p.cmp(&q).then_with(|| a.cmp(b)),
        }
    }
}

/// Home and the folders people keep things in, whatever they are called here.
fn places() -> Vec<(String, PathBuf)> {
    let home = dirs_home();
    let mut dirs: Vec<PathBuf> = Vec::new();
    // Linux names them in the user's own language and records which is which.
    #[cfg(target_os = "linux")]
    if let Ok(conf) = std::fs::read_to_string(home.join(".config/user-dirs.dirs")) {
        for key in ["DESKTOP", "DOCUMENTS", "DOWNLOAD", "PICTURES", "MUSIC", "VIDEOS"] {
            let prefix = format!("XDG_{key}_DIR=\"");
            if let Some(v) = conf.lines().find_map(|l| l.trim().strip_prefix(&prefix)) {
                let v = v.trim_end_matches('"');
                dirs.push(match v.strip_prefix("$HOME/") {
                    Some(rest) => home.join(rest),
                    None => PathBuf::from(v),
                });
            }
        }
    }
    if dirs.is_empty() {
        for name in ["Desktop", "Documents", "Downloads", "Pictures", "Music", "Videos", "Movies"] {
            // OneDrive moves some of these under itself on Windows.
            let moved = home.join("OneDrive").join(name);
            dirs.push(if moved.is_dir() { moved } else { home.join(name) });
        }
    }
    dirs.retain(|d| *d != home && d.is_dir());
    let mut out = vec![("Home".to_string(), home)];
    out.extend(dirs.into_iter().filter_map(|d| {
        Some((d.file_name()?.to_string_lossy().into_owned(), d))
    }));
    #[cfg(not(target_os = "windows"))]
    out.push(("Computer".to_string(), PathBuf::from("/")));
    out
}

/// What to call a folder in a sentence.
fn name_of(dir: &Path) -> String {
    if dir == Path::new("/") {
        return "Computer".into();
    }
    drive_label(dir)
}

/// Make `names` inside `base` the thing to copy; no names means `base` itself.
pub fn set_source(st: &mut Ui, base: PathBuf, names: Vec<PathBuf>) {
    match &names[..] {
        [one] => {
            st.src = Some(base.join(one));
            st.src_names.clear();
        }
        _ => {
            st.src = Some(base);
            st.src_names = names;
        }
    }
    changed(st);
}

/// A different choice voids what was said about the old one: a resumed job's exact
/// destination, an armed Move, a complaint.
fn changed(st: &mut Ui) {
    st.exact_dst = false;
    st.move_armed = false;
    st.error = None;
    st.browser.open_for = None;
    // Choosing the same thing again is how people ask for a fresh look at it.
    st.look_again();
}

/// A drive was clicked. `take`: it is the answer, when the question is where things go.
pub fn use_drive(st: &mut Ui, field: Field, root: PathBuf, take: bool) {
    if take && field == Field::Dest {
        st.dst = Some(root);
        st.auto_dst = None;
        changed(st);
    } else if field == st.browser.locked {
        st.browser.enter_drive(root);
    } else {
        st.browser.go(root);
    }
}

fn commit(st: &mut Ui) {
    let b = &st.browser;
    // Until the folder has been read, its ticks are not known.
    if b.loading.is_some() || b.error.is_some() {
        return;
    }
    let (base, names) = (b.cwd.clone(), b.names());
    match b.open_for {
        Some(Field::Source) => set_source(st, base, names),
        Some(Field::Dest) => {
            st.dst = Some(names.first().map_or(base.clone(), |n| base.join(n)));
            // Chosen by hand, so the automatic fill must not replace it.
            st.auto_dst = None;
            changed(st);
        }
        None => {}
    }
}

fn search_id() -> Id {
    Id::new("picker-search")
}

/// The keyboard, as every file manager has it. Runs before anything is drawn.
pub fn keys(ctx: &egui::Context, st: &mut Ui) {
    if st.browser.open_for.is_none() || st.browser.new_folder.is_some() {
        return;
    }
    let focus = ctx.memory(|m| m.focused());
    let b = &mut st.browser;
    if focus == Some(search_id()) {
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
            ctx.memory_mut(|m| m.surrender_focus(search_id()));
            b.move_cursor(0, false);
        }
        return;
    }
    if focus.is_some() {
        return; // some other control has the keyboard
    }
    let here = b.cursor.map_or(-1, |c| c as isize);
    let page = (b.view / (ROW + GAP)).max(1.0) as isize;
    let (keys, mods, typed) = ctx.input(|i| {
        let pressed: Vec<Key> = i
            .events
            .iter()
            .filter_map(|e| match e {
                egui::Event::Key { key, pressed: true, .. } => Some(*key),
                _ => None,
            })
            .collect();
        let typed = i.events.iter().any(
            |e| matches!(e, egui::Event::Text(t) | egui::Event::Paste(t) if !t.trim().is_empty()),
        );
        (pressed, i.modifiers, typed)
    });
    if typed && !mods.alt {
        // Start typing and it searches. The box takes this same keystroke when drawn.
        ctx.memory_mut(|m| m.request_focus(search_id()));
        return;
    }
    for key in keys {
        let b = &mut st.browser;
        match key {
            Key::ArrowLeft if mods.alt => b.back(),
            Key::ArrowUp if mods.alt => b.up(),
            Key::ArrowUp => b.move_cursor((here - 1).max(0), mods.shift),
            Key::ArrowDown => b.move_cursor(here + 1, mods.shift),
            Key::PageUp => b.move_cursor(here - page, mods.shift),
            Key::PageDown => b.move_cursor(here + page, mods.shift),
            Key::Home => b.move_cursor(0, mods.shift),
            Key::End => b.move_cursor(isize::MAX, mods.shift),
            Key::Backspace | Key::ArrowLeft => b.up(),
            Key::ArrowRight => {
                if let Some(row) = b.cursor {
                    b.open_row(row);
                }
            }
            Key::Space => {
                if let Some(row) = b.cursor {
                    b.toggle(row);
                }
            }
            Key::A if mods.command && b.open_for == Some(Field::Source) => {
                b.tick(0..=b.shown.len(), true);
            }
            Key::F if mods.command => ctx.memory_mut(|m| m.request_focus(search_id())),
            Key::Enter if mods.command => return commit(st),
            Key::Enter => match b.cursor {
                Some(row) if b.at(row).is_some_and(|it| it.is_dir) => b.open_row(row),
                Some(row) => {
                    if b.tally.n == 0 {
                        b.toggle(row);
                    }
                    return commit(st);
                }
                None if b.tally.n > 0 => return commit(st),
                None => {}
            },
            _ => {}
        }
    }
}

/// Escape undoes one step, not two: the name being typed, the search, the ticks, and only
/// then the picker itself. Returns whether there was anything to undo.
pub fn escape(b: &mut Browser) -> bool {
    if b.open_for.is_none() {
        return false;
    }
    if b.new_folder.take().is_some() {
    } else if !b.search.is_empty() {
        b.search.clear();
        b.filter();
    } else if b.tally.n > 0 {
        b.clear_ticks();
    } else {
        b.open_for = None;
    }
    true
}

fn text(size: f32, s: impl Into<String>, c: Color32) -> RichText {
    RichText::new(s).font(FontId::new(size, FontFamily::Proportional)).color(c)
}

fn eyebrow(s: &str, c: Color32) -> RichText {
    RichText::new(s).font(FontId::new(11.0, FontFamily::Monospace)).strong().color(c)
}

fn plain_button(p: &Palette, label: &str) -> egui::Button<'static> {
    egui::Button::new(text(13.0, label, p.ink))
        .fill(p.surface)
        .stroke(Stroke::new(1.0_f32, p.line))
        .rounding(Rounding::same(8.0))
}

/// One line of text, cut with an ellipsis where it would run out of room.
fn one_line(ui: &egui::Ui, s: &str, font: FontId, c: Color32, max: f32) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(s.to_string(), font, c);
    job.wrap = egui::text::TextWrapping {
        max_width: max.max(10.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    ui.fonts(|f| f.layout_job(job))
}

pub fn panel(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    let Some(which) = st.browser.open_for else { return };
    let locked = which == st.browser.locked;
    st.browser.poll(Duration::ZERO);

    if locked {
        let drives = removable_drives();
        // The drive was unplugged while it was being looked at.
        if st.browser.drive_root.as_ref().is_some_and(|r| !drives.contains(r)) {
            st.browser.drive_root = None;
        }
        if st.browser.drive_root.is_none() {
            if let ([only], 1) = (&drives[..], drives::connected()) {
                st.browser.enter_drive(only.clone());
            } else {
                let title = match which {
                    Field::Source => "Choose the drive to copy from",
                    Field::Dest => "Choose the drive to copy to",
                };
                ui.label(text(26.0, title, p.ink).strong());
                ui.add_space(13.0);
                return home::scroll(ui, "drives", |ui| drive_chooser(ui, st, p));
            }
        }
    }
    let (title, hint) = match (which, locked) {
        (Field::Source, false) => ("Choose what to copy", "Tick files and folders. Double-click a folder to look inside."),
        (Field::Source, true) => ("Choose what to copy from the drive", "Tick files and folders. Double-click a folder to look inside."),
        (Field::Dest, true) => ("Choose where on the drive it goes", "Click a folder to use it. Double-click to look inside."),
        (Field::Dest, false) => ("Choose where on this computer it goes", "Click a folder to use it. Double-click to look inside."),
    };
    ui.label(text(26.0, title, p.ink).strong());
    ui.label(text(13.0, hint, p.ink_3));
    ui.add_space(13.0);

    nav_row(ui, st, p, locked);
    ui.add_space(8.0);

    // Everything below the list has a fixed height, so the buttons never leave the window.
    let footer = if st.browser.new_folder.is_some() { 150.0 } else { 112.0 };
    let h = (ui.available_height() - footer).max(140.0);
    let w = ui.available_width();
    let side = 172.0;
    let (body, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let left = Rect::from_min_size(body.min, vec2(side, h));
    let right = Rect::from_min_max(pos2(body.min.x + side + 13.0, body.min.y), body.max);
    ui.allocate_new_ui(egui::UiBuilder::new().max_rect(left), |ui| sidebar(ui, st, p, locked));
    ui.allocate_new_ui(egui::UiBuilder::new().max_rect(right), |ui| list_card(ui, st, p, which));
    ui.add_space(8.0);

    options_row(ui, st, p, which);
    ui.add_space(8.0);
    action_row(ui, st, p, which);
}

/// Back, up, where you are — each part of the path a way back to it — and search.
fn nav_row(ui: &mut egui::Ui, st: &mut Ui, p: &Palette, locked: bool) {
    let b = &mut st.browser;
    ui.horizontal(|ui| {
        ui.set_min_height(30.0);
        let size = vec2(52.0, 28.0);
        if ui.add_enabled(!b.history.is_empty(), plain_button(p, "Back").min_size(size)).clicked() {
            b.back();
        }
        if ui.add_enabled(b.above().is_some(), plain_button(p, "Up").min_size(size)).clicked() {
            b.up();
        }
        ui.add_space(4.0);

        let mut crumbs: Vec<(String, PathBuf)> = Vec::new();
        for dir in b.cwd.ancestors().filter(|d| !d.as_os_str().is_empty()) {
            crumbs.push((name_of(dir), dir.to_path_buf()));
            if locked && b.drive_root.as_deref() == Some(dir) {
                break;
            }
        }
        let font = FontId::new(13.5, FontFamily::Proportional);
        let search_w = 170.0;
        let room = ui.available_width() - search_w - 40.0;
        // Nearest folder first, for as many as fit; the rest fold into one "…".
        let mut used = 0.0;
        let mut fits = 0;
        for (name, _) in &crumbs {
            used += one_line(ui, name, font.clone(), p.ink, 180.0).size().x + 22.0;
            if used > room && fits > 0 {
                break;
            }
            fits += 1;
        }
        let mut to = None;
        ui.spacing_mut().item_spacing.x = 5.0;
        for (i, (name, dir)) in crumbs.iter().enumerate().take(fits + 1).rev() {
            let last = i == 0;
            let name = if i == fits { "…" } else { name };
            let c = if last { p.ink } else { p.ink_2 };
            let g = one_line(ui, name, font.clone(), c, 180.0);
            let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x + 6.0, 24.0), Sense::click());
            if resp.hovered() && !last {
                ui.painter().rect_filled(rect, Rounding::same(5.0), p.sunk);
            }
            ui.painter().galley(pos2(rect.left() + 3.0, rect.center().y - g.size().y / 2.0), g, c);
            if !last {
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    to = Some(dir.clone());
                }
                let (gap, _) = ui.allocate_exact_size(vec2(6.0, 24.0), Sense::hover());
                chevron(ui, gap.center(), p.ink_3);
            }
        }
        if let Some(dir) = to {
            b.go(dir);
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let before = b.search.clone();
            let edit = ui.add(
                egui::TextEdit::singleline(&mut b.search)
                    .id(search_id())
                    .hint_text("Find, or paste a path")
                    .margin(egui::Margin::symmetric(8.0, 5.0))
                    .desired_width(search_w - 16.0),
            );
            if b.search != before {
                b.filter();
                b.jump = Some(0.0);
            }
            if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                let typed = PathBuf::from(b.search.trim());
                let inside = !locked || b.drive_root.as_ref().is_some_and(|r| typed.starts_with(r));
                if typed.is_absolute() && inside && typed.is_dir() {
                    b.go(typed);
                } else if b.shown.len() == 1 && b.at(0).is_some_and(|it| it.is_dir) {
                    b.open_row(0);
                } else {
                    b.move_cursor(0, false);
                }
            }
        });
    });
}

fn chevron(ui: &egui::Ui, at: egui::Pos2, c: Color32) {
    let pts = vec![at + vec2(-2.0, -4.0), at + vec2(2.0, 0.0), at + vec2(-2.0, 4.0)];
    ui.painter().add(egui::Shape::line(pts, Stroke::new(1.5_f32, c)));
}

/// Places and drives. In the locked field only external drives: there is nowhere else
/// that field may go.
fn sidebar(ui: &mut egui::Ui, st: &mut Ui, p: &Palette, locked: bool) {
    let b = &mut st.browser;
    let drives = drives::now();
    let waiting = drives::waiting();
    enum To {
        Place(PathBuf),
        Drive(PathBuf),
        Open(usize),
    }
    let mut to = None;
    // Highlight the closest place that contains the folder on show.
    let current = b
        .places
        .iter()
        .filter(|_| !locked)
        .map(|(_, path)| path)
        .chain(drives.iter().map(|d| &d.root))
        .filter(|path| b.cwd.starts_with(path))
        .max_by_key(|path| path.components().count())
        .cloned();
    let row = |ui: &mut egui::Ui, name: &str, detail: Option<&str>, on: bool, dim: bool, drive: bool| {
        let h = if detail.is_some() { 40.0 } else { 25.0 };
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        if on || resp.hovered() {
            let fill = if on { p.teal_wash } else { p.sunk };
            ui.painter().rect_filled(rect, Rounding::same(8.0), fill);
        }
        let c = if on { p.teal } else if dim { p.ink_2 } else { p.ink };
        let mut x = rect.left() + 8.0;
        if drive {
            let c = if dim { p.ink_3 } else { p.teal };
            home::icon(ui.painter(), pos2(x + 10.0, rect.center().y), 20.0, home::Place::Drive, c);
            x += 28.0;
        }
        let max = rect.right() - x - 6.0;
        let g = one_line(ui, name, FontId::new(13.5, FontFamily::Proportional), c, max);
        let y = if detail.is_some() { rect.top() + 4.0 } else { rect.center().y - g.size().y / 2.0 };
        ui.painter().galley(pos2(x, y), g, c);
        if let Some(d) = detail {
            let g = one_line(ui, d, FontId::new(11.0, FontFamily::Monospace), p.ink_3, max);
            ui.painter().galley(pos2(x, rect.top() + 22.0), g, p.ink_3);
        }
        resp.clicked()
    };
    let is_here = |path: &Path| current.as_deref() == Some(path);
    let opening = st.opening.as_ref().map(|o| o.dev.clone());
    ui.spacing_mut().item_spacing.y = 1.0;
    // The folders give way and scroll; the drives stay in sight however small the window.
    let external = drives.iter().filter(|d| d.external).count() + waiting.len();
    let note = if st.open_note.is_some() { 70.0 } else { 0.0 };
    let wanted = if external > 0 { 28.0 + external as f32 * 41.0 + note } else { 0.0 };
    let h = ui.available_height();
    if !locked {
        let room = (h - wanted).max(h * 0.4);
        let folders = egui::ScrollArea::vertical().id_salt("places").auto_shrink([false, true]);
        folders.max_height(room).show(ui, |ui| {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(26.0, 18.0), Sense::hover());
                home::icon(ui.painter(), r.center(), 18.0, home::Place::Computer, p.ink_3);
                ui.label(eyebrow("THIS COMPUTER", p.ink_3));
            });
            for (name, path) in &b.places {
                if row(ui, name, None, is_here(path), false, false) {
                    to = Some(To::Place(path.clone()));
                }
            }
            for d in drives.iter().filter(|d| !d.external) {
                if row(ui, &d.label, None, is_here(&d.root), false, false) {
                    to = Some(To::Place(d.root.clone()));
                }
            }
        });
        ui.add_space(8.0);
    }
    egui::ScrollArea::vertical().id_salt("drives").auto_shrink([false, false]).show(ui, |ui| {
        if external > 0 {
            ui.label(eyebrow("EXTERNAL DRIVES", p.ink_3));
            ui.add_space(2.0);
        }
        for d in drives.iter().filter(|d| d.external) {
            let free = d.free.map(|f| format!("{} free", human(f)));
            if row(ui, &d.label, free.as_deref(), is_here(&d.root), false, true) {
                to = Some(To::Drive(d.root.clone()));
            }
        }
        for (i, w) in waiting.iter().enumerate() {
            let words = if opening.as_ref() == Some(&w.dev) {
                "opening…"
            } else if w.locked {
                "locked"
            } else {
                "click to open"
            };
            if row(ui, &w.label, Some(words), false, true, true) {
                to = Some(To::Open(i));
            }
        }
        if let Some((_, why)) = &st.open_note {
            ui.add_space(4.0);
            ui.label(text(12.0, why.clone(), p.amber));
        }
    });
    match to {
        Some(To::Drive(path)) if locked => b.enter_drive(path),
        Some(To::Drive(path) | To::Place(path)) => b.go(path),
        Some(To::Open(i)) => st.open_waiting(&waiting[i], false),
        None => {}
    }
}

/// What the pointer asked for, acted on once the list is drawn.
enum Act {
    Click(usize),
    Toggle(usize),
    Extend(usize),
    Open(usize),
    Take(usize),
    Sort(SortKey),
    All(bool),
}

fn list_card(ui: &mut egui::Ui, st: &mut Ui, p: &Palette, which: Field) {
    let b = &st.browser;
    let ticks = which == Field::Source;
    let mut act: Option<Act> = None;
    let mut seen = None;
    egui::Frame::none()
        .fill(p.surface)
        .stroke(Stroke::new(1.0_f32, p.line))
        .rounding(Rounding::same(10.0))
        .inner_margin(6.0)
        .show(ui, |ui| {
            let cols = Columns::new(ui.available_width(), ticks);
            headings(ui, b, p, &cols, &mut act);
            ui.spacing_mut().item_spacing.y = GAP;

            let note = if b.loading.is_some() {
                Some(("Reading this folder…".to_string(), p.ink_3))
            } else if let Some(e) = &b.error {
                Some((e.clone(), p.amber))
            } else if !b.shown.is_empty() {
                None
            } else if !b.search.trim().is_empty() {
                Some((format!("Nothing here matches “{}”.", b.search.trim()), p.ink_3))
            } else if ticks {
                Some(("Nothing in here.".to_string(), p.ink_3))
            } else {
                Some(("No folders in here. It can still go here, or into a new folder.".into(), p.ink_3))
            };
            let mut area = egui::ScrollArea::vertical().id_salt("files").auto_shrink([false, false]);
            if let Some(y) = b.jump {
                area = area.vertical_scroll_offset(y);
            }
            // Only the rows in view are laid out: a folder of fifty thousand photos costs
            // the same to draw as a folder of ten.
            let out = area.show_rows(ui, ROW, b.shown.len(), |ui, rows| {
                if let Some((note, c)) = &note {
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.add_space(8.0);
                        ui.label(text(13.5, note.clone(), *c));
                    });
                }
                for row in rows {
                    if let Some(item) = b.at(row) {
                        file_row(ui, b, p, &cols, row, item, &mut act);
                    }
                }
            });
            seen = Some((out.state.offset.y, out.inner_rect.height()));
        });

    let b = &mut st.browser;
    b.jump = None;
    if let Some((scroll, view)) = seen {
        (b.scroll, b.view) = (scroll, view);
    }
    match act {
        Some(Act::Click(row)) => b.click(row),
        Some(Act::Toggle(row)) => b.toggle(row),
        Some(Act::Extend(row)) => b.extend(row),
        Some(Act::Open(row)) => b.open_row(row),
        Some(Act::Take(row)) => {
            b.clear_ticks();
            b.toggle(row);
            return commit(st);
        }
        Some(Act::Sort(key)) => b.sort_by(key),
        Some(Act::All(on)) => b.tick(0..=b.shown.len(), on),
        None => return,
    }
    ui.ctx().request_repaint();
}

/// Where each column sits in a row, measured from the row's edges.
struct Columns {
    ticks: bool,
    date: f32,
    size: f32,
}

impl Columns {
    fn new(width: f32, ticks: bool) -> Self {
        // A narrow window gives up the date before it gives up the name.
        let date = if width > 470.0 { 132.0 } else { 0.0 };
        Columns { ticks, date, size: if ticks { 78.0 } else { 0.0 } }
    }

    fn icon_x(&self, r: &Rect) -> f32 {
        r.left() + if self.ticks { TICK_ZONE } else { 10.0 }
    }

    fn date_right(&self, r: &Rect) -> f32 {
        r.right() - OPEN_ZONE
    }

    fn size_right(&self, r: &Rect) -> f32 {
        self.date_right(r) - self.date
    }
}

fn headings(ui: &mut egui::Ui, b: &Browser, p: &Palette, cols: &Columns, act: &mut Option<Act>) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let all = b.tally.n > b.tally.unseen && b.tally.n - b.tally.unseen == b.shown.len();
    if cols.ticks {
        let zone = Rect::from_min_size(rect.min, vec2(TICK_ZONE, rect.height()));
        let resp = ui.interact(zone, Id::new("picker-all"), Sense::click());
        if resp.on_hover_text(if all { "Untick everything" } else { "Tick everything" }).clicked() {
            *act = Some(Act::All(!all));
        }
        tick_box(ui, pos2(rect.left() + 17.0, rect.center().y), all, p);
    }
    let mut head = |s: &str, key: SortKey, x: f32, right: bool| {
        let on = b.sort_key == key;
        let c = if on { p.teal } else { p.ink_3 };
        let g = one_line(ui, s, FontId::new(11.0, FontFamily::Monospace), c, 200.0);
        let w = g.size().x;
        let left = if right { x - w } else { x };
        let zone = Rect::from_min_max(
            pos2(left - 14.0, rect.top()),
            pos2(left + w + if right { 0.0 } else { 14.0 }, rect.bottom()),
        );
        let resp = ui
            .interact(zone, Id::new(("picker-sort", s)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.clicked() {
            *act = Some(Act::Sort(key));
        }
        ui.painter().galley(pos2(left, rect.center().y - g.size().y / 2.0), g, c);
        if on {
            // On whichever side has the free space.
            let at = pos2(if right { left - 8.0 } else { left + w + 8.0 }, rect.center().y);
            let d = if b.sort_desc { 1.0 } else { -1.0 };
            let tip = vec![at + vec2(-3.5, -2.0 * d), at + vec2(3.5, -2.0 * d), at + vec2(0.0, 2.5 * d)];
            ui.painter().add(egui::Shape::convex_polygon(tip, c, Stroke::NONE));
        }
    };
    head("NAME", SortKey::Name, cols.icon_x(&rect) + 26.0, false);
    if cols.size > 0.0 {
        head("SIZE", SortKey::Size, cols.size_right(&rect), true);
    }
    if cols.date > 0.0 {
        head("CHANGED", SortKey::Modified, cols.date_right(&rect), true);
    }
    ui.painter().hline(rect.x_range(), rect.bottom(), Stroke::new(1.0_f32, p.line_soft));
}

fn tick_box(ui: &egui::Ui, at: egui::Pos2, on: bool, p: &Palette) {
    let r = Rect::from_center_size(at, vec2(16.0, 16.0));
    if on {
        ui.painter().rect_filled(r, Rounding::same(4.0), p.teal_bright);
        let pts = vec![at + vec2(-4.0, 0.0), at + vec2(-1.0, 3.5), at + vec2(4.5, -3.5)];
        ui.painter().add(egui::Shape::line(pts, Stroke::new(2.0_f32, theme::on_accent(p))));
    } else {
        ui.painter().rect(r, Rounding::same(4.0), p.surface, Stroke::new(1.0_f32, p.ink_3));
    }
}

fn file_row(
    ui: &mut egui::Ui,
    b: &Browser,
    p: &Palette,
    cols: &Columns,
    row: usize,
    item: &Item,
    act: &mut Option<Act>,
) {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let x = resp.hover_pos().map(|at| at.x);
    let on_tick = cols.ticks && x.is_some_and(|x| x < rect.left() + TICK_ZONE);
    let on_open = item.is_dir && x.is_some_and(|x| x > rect.right() - OPEN_ZONE);

    let paint = ui.painter();
    if item.ticked || resp.hovered() {
        let fill = if item.ticked { p.teal_wash } else { p.sunk };
        paint.rect_filled(rect, Rounding::same(6.0), fill);
    }
    if b.cursor == Some(row) || item.ticked {
        paint.rect_stroke(rect.shrink(0.5), Rounding::same(6.0), Stroke::new(1.0_f32, p.teal_bright));
    }
    if cols.ticks {
        tick_box(ui, pos2(rect.left() + 17.0, rect.center().y), item.ticked, p);
    }

    let ix = cols.icon_x(&rect);
    let iy = rect.center().y;
    if item.is_dir {
        let tab = Rect::from_min_size(pos2(ix, iy - 6.5), vec2(7.0, 4.0));
        let body = Rect::from_min_size(pos2(ix, iy - 4.5), vec2(16.0, 11.0));
        paint.rect_filled(tab, Rounding::same(1.5), p.teal_bright);
        paint.rect_filled(body, Rounding::same(2.0), p.teal_bright);
    } else {
        let page = Rect::from_min_size(pos2(ix + 2.0, iy - 7.0), vec2(12.0, 14.0));
        paint.rect_stroke(page, Rounding::same(2.0), Stroke::new(1.0_f32, p.ink_3));
        for dy in [-2.5, 0.5, 3.5] {
            paint.hline(ix + 5.0..=ix + 11.0, iy + dy, Stroke::new(1.0_f32, p.line));
        }
    }

    let nx = ix + 26.0;
    let max = cols.size_right(&rect) - cols.size - nx - 6.0;
    let c = if item.hidden { p.ink_3 } else { p.ink };
    let g = one_line(ui, &item.label, FontId::new(14.0, FontFamily::Proportional), c, max);
    paint.galley(pos2(nx, iy - g.size().y / 2.0), g, c);
    let mono = FontId::new(12.0, FontFamily::Monospace);
    if cols.size > 0.0 && !item.is_dir {
        let at = pos2(cols.size_right(&rect), iy);
        paint.text(at, egui::Align2::RIGHT_CENTER, human(item.size), mono.clone(), p.ink_3);
    }
    if cols.date > 0.0 {
        let at = pos2(cols.date_right(&rect), iy);
        paint.text(at, egui::Align2::RIGHT_CENTER, fmt_mtime(item.mtime), mono, p.ink_3);
    }
    if item.is_dir {
        let c = if on_open { p.teal } else { p.ink_3 };
        chevron(ui, pos2(rect.right() - OPEN_ZONE / 2.0, iy), c);
    }

    if resp.clicked() {
        let mods = ui.input(|i| i.modifiers);
        *act = Some(if on_tick {
            Act::Toggle(row)
        } else if on_open {
            Act::Open(row)
        } else if resp.double_clicked() {
            if item.is_dir { Act::Open(row) } else { Act::Take(row) }
        } else if mods.shift {
            Act::Extend(row)
        } else if mods.command {
            Act::Toggle(row)
        } else {
            Act::Click(row)
        });
    }
}

fn options_row(ui: &mut egui::Ui, st: &mut Ui, p: &Palette, which: Field) {
    let b = &mut st.browser;
    ui.horizontal(|ui| {
        ui.set_min_height(26.0);
        let mut hidden = b.show_hidden;
        if ui.checkbox(&mut hidden, text(13.0, "Show hidden files and folders", p.ink_2)).changed() {
            b.show_hidden = hidden;
            b.filter();
        }
        if which == Field::Dest && b.new_folder.is_none() {
            ui.add_space(8.0);
            if ui.add(plain_button(p, "New folder").min_size(vec2(0.0, 26.0))).clicked() {
                b.new_folder = Some(String::new());
            }
        }
    });
    let Some(mut name) = b.new_folder.take() else { return };
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let edit = ui.add(
            egui::TextEdit::singleline(&mut name)
                .id(Id::new("picker-new-folder"))
                .hint_text("Folder name")
                .margin(egui::Margin::symmetric(8.0, 5.0))
                .desired_width(220.0),
        );
        let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        // Ready to type into without another click. Asked for here, not on the button: the
        // click that opens this row counts as a click outside it, and would undo it.
        if ui.memory(|m| m.focused().is_none()) {
            edit.request_focus();
        }
        let create = ui.add(plain_button(p, "Create").min_size(vec2(64.0, 28.0))).clicked() || entered;
        if ui.add(plain_button(p, "Cancel").min_size(vec2(64.0, 28.0))).clicked() {
            return;
        }
        let trimmed = name.trim().to_string();
        if !create || trimmed.is_empty() {
            b.new_folder = Some(name);
            return;
        }
        // A name, not a path: "../x" would make a folder somewhere else entirely.
        if trimmed.contains(['/', '\\']) || trimmed == "." || trimmed == ".." {
            b.error = Some("A folder name can't contain a slash.".into());
            return;
        }
        let target = b.cwd.join(&trimmed);
        match std::fs::create_dir(&target) {
            Ok(()) => b.go(target),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && target.is_dir() => b.go(target),
            Err(e) => b.error = Some(format!("That folder couldn't be created: {e}")),
        }
    });
}

/// What will be taken, in words, and the button that takes it.
fn action_row(ui: &mut egui::Ui, st: &mut Ui, p: &Palette, which: Field) {
    let b = &mut st.browser;
    let here = name_of(&b.cwd);
    let t = b.tally;
    let one = b.names().into_iter().next().filter(|_| t.n == 1);
    let short = |s: &str| {
        if s.chars().count() > 28 {
            format!("{}…", s.chars().take(27).collect::<String>())
        } else {
            s.to_string()
        }
    };
    let named = one.as_ref().map_or(here.clone(), |n| n.to_string_lossy().into_owned());

    ui.horizontal(|ui| {
        ui.set_min_height(20.0);
        let words = match which {
            Field::Source if t.n == 0 => format!("Nothing ticked, so this takes all of “{}”.", short(&here)),
            Field::Source => {
                let files = t.n - t.folders;
                let mut parts = Vec::new();
                if t.folders > 0 {
                    parts.push(plural(t.folders, "folder"));
                }
                if files > 0 {
                    parts.push(plural(files, "file"));
                }
                let mut s = format!("Ticked: {}", parts.join(" and "));
                if t.folders == 0 {
                    // What is in a folder is not counted yet, and a total without it misleads.
                    s.push_str(&format!(" ({})", human(t.bytes)));
                }
                if t.unseen > 0 {
                    s.push_str(&format!(" — {} not shown right now", t.unseen));
                }
                s
            }
            Field::Dest => {
                let target = one.as_ref().map_or(b.cwd.clone(), |n| b.cwd.join(n));
                format!("It will go into {}", shorten(&target, 64))
            }
        };
        ui.label(text(13.0, words, p.ink_2));
        if which == Field::Source && t.n > 0 && ui.link(text(13.0, "Clear", p.teal)).clicked() {
            b.clear_ticks();
        }
    });
    ui.add_space(6.0);

    let label = match which {
        Field::Source if t.n > 1 => format!("Choose {} items", t.n),
        Field::Source => format!("Choose “{}”", short(&named)),
        Field::Dest if st.mode == Mode::Move => format!("Move into “{}”", short(&named)),
        Field::Dest => format!("Copy into “{}”", short(&named)),
    };
    let ready = st.browser.loading.is_none() && st.browser.error.is_none();
    ui.horizontal(|ui| {
        let go = egui::Button::new(text(14.0, label, theme::on_accent(p)).strong())
            .fill(p.teal_bright)
            .rounding(Rounding::same(8.0))
            .min_size(vec2(230.0, 38.0));
        if ui.add_enabled(ready, go).clicked() {
            commit(st);
        }
        if ui.add(plain_button(p, "Cancel").min_size(vec2(96.0, 38.0))).clicked() {
            st.browser.open_for = None;
        }
    });
}

/// One drive to choose. `dim`: it still has to be opened. Returns whether it was clicked.
fn drive_card(ui: &mut egui::Ui, p: &Palette, name: &str, words: &str, full: Option<f32>, dim: bool) -> bool {
    let w = ui.available_width().min(540.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 74.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let lit = resp.hovered() || resp.has_focus();
    let edge = Stroke::new(1.5_f32, if lit { p.teal_bright } else { p.line });
    ui.painter().rect(rect, Rounding::same(10.0), if lit { p.teal_wash } else { p.surface }, edge);
    let c = if dim { p.ink_3 } else { p.teal };
    home::icon(ui.painter(), rect.left_center() + vec2(34.0, 0.0), 34.0, home::Place::Drive, c);
    let (x, room) = (rect.left() + 66.0, w - 82.0);
    let g = one_line(ui, name, FontId::new(16.0, FontFamily::Proportional), p.ink, room);
    let top = if full.is_some() { 9.0 } else { 17.0 };
    ui.painter().galley(pos2(x, rect.top() + top), g, p.ink);
    if let Some(full) = full {
        home::gauge(ui, Rect::from_min_size(pos2(x, rect.top() + 34.0), vec2(room, 9.0)), full, p);
    }
    let y = if full.is_some() { 50.0 } else { 41.0 };
    let g = one_line(ui, words, FontId::new(12.0, FontFamily::Monospace), p.ink_3, room);
    ui.painter().galley(pos2(x, rect.top() + y), g, p.ink_3);
    resp.clicked()
}

/// For the locked field with no drive to show yet: ask for one, or offer the several
/// there are. The watcher repaints when one is plugged in.
fn drive_chooser(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    let list: Vec<_> = drives::now().iter().filter(|d| d.external).cloned().collect();
    let waiting = drives::waiting();
    if list.is_empty() && waiting.is_empty() {
        let (title, body) = match st.direction {
            Direction::ToDrive => (
                "Please connect a USB drive",
                "Kevat copies onto external drives. Plug one in and it will appear here.",
            ),
            Direction::FromDrive => (
                "Please connect the drive",
                "Kevat copies from an external drive back to this computer. Plug it in and it \
                 will appear here.",
            ),
        };
        egui::Frame::none()
            .fill(p.surface)
            .stroke(Stroke::new(1.0_f32, p.line_soft))
            .rounding(Rounding::same(10.0))
            .inner_margin(22.0)
            .show(ui, |ui| {
                ui.label(text(17.0, title, p.ink).strong());
                ui.add_space(6.0);
                ui.label(text(13.0, body, p.ink_3));
            });
    }
    let Some(field) = st.browser.open_for else { return };
    for d in list {
        let words = match (d.free, d.total) {
            (Some(free), 0) => format!("{} free", human(free)),
            (Some(free), total) => format!("{} free of {}", human(free), human(total)),
            (None, _) => String::new(),
        };
        let full = d.free.filter(|_| d.total > 0).map(|free| 1.0 - free as f32 / d.total as f32);
        if drive_card(ui, p, &d.label, &words, full, false) {
            // The drive itself is the usual answer to "where"; one click gives it.
            use_drive(st, field, d.root.clone(), true);
        }
        ui.add_space(2.0);
        if field == Field::Dest && ui.link(text(13.0, format!("Choose a folder on {}", d.label), p.teal)).clicked() {
            st.browser.enter_drive(d.root);
        }
        ui.add_space(8.0);
    }
    for w in waiting {
        let words = if st.opening.as_ref().is_some_and(|o| o.dev == w.dev) {
            "Opening it…".to_string()
        } else if w.locked {
            format!("{}, connected and locked", human(w.size))
        } else {
            format!("{}, connected. Click to open it", human(w.size))
        };
        if drive_card(ui, p, &w.label, &words, None, true) {
            st.open_waiting(&w, true);
        }
        if let Some((_, why)) = st.open_note.as_ref().filter(|(dev, _)| *dev == w.dev) {
            ui.label(text(13.0, why.clone(), p.amber));
        }
        ui.add_space(8.0);
    }
    ui.add_space(13.0);
    ui.horizontal(|ui| {
        if ui.add(plain_button(p, "Cancel").min_size(vec2(96.0, 38.0))).clicked() {
            st.browser.open_for = None;
        }
    });
}
