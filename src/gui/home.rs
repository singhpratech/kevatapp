//! The main screen: what, where, and a button.
//!
//! It says what is about to happen before it happens — how much, whether it fits, what it
//! would replace — and it only says what is known. Anything that protects files stays in
//! view; anything most people never touch is folded under Options.

use egui::{pos2, vec2, Id, Rect, Sense, Shape};

use super::*;

/// An answer being worked out on a thread of its own, for one question at a time. Ask a
/// different question and a late answer to the old one is dropped, never shown.
pub struct Later<T> {
    key: String,
    slot: Arc<Mutex<Option<T>>>,
    got: Option<T>,
}

impl<T> Default for Later<T> {
    fn default() -> Self {
        Later { key: String::new(), slot: Arc::default(), got: None }
    }
}

impl<T: Send + 'static> Later<T> {
    /// The answer to `key` if it is in; starts finding out, once, if it has not been asked.
    pub fn ask<W>(&mut self, key: &str, work: impl FnOnce() -> W) -> Option<&T>
    where
        W: FnOnce() -> T + Send + 'static,
    {
        if self.key != key {
            *self = Later { key: key.to_string(), ..Later::default() };
            let slot = self.slot.clone();
            let work = work();
            std::thread::spawn(move || {
                let v = work();
                if let Ok(mut s) = slot.lock() {
                    *s = Some(v);
                }
                wake();
            });
        }
        if self.got.is_none() {
            self.got = self.slot.lock().ok().and_then(|mut s| s.take());
        }
        self.got.as_ref()
    }
}

/// Everything inside what was chosen, or why it could not be listed.
pub type Counted = Result<Arc<scan::Manifest>, String>;

/// What starting would mean for the place chosen.
#[derive(Clone, Copy)]
pub struct Outlook {
    /// Files already there under the same name, holding something different.
    pub conflicts: usize,
    /// The two places cannot be used together.
    clash: Option<engine::Clash>,
    /// What is left to write, and the space for it. `None` when the drive will not say.
    room: Option<engine::Room>,
    /// Seconds, from what this same drive did last time. `None` when it is not known.
    secs: Option<u64>,
}

impl Outlook {
    /// An unreadable figure never blocks: refuse only what is known not to fit.
    fn can_go(&self) -> bool {
        self.clash.is_none() && self.room.map_or(true, |r| r.fits())
    }
}

/// How long this drive should take, from the last real run onto it. Small files move at an
/// unrelated speed, so a time is only given when both that run and this one are mostly
/// large ones; otherwise it would be a guess, and it is not shown.
fn expected_secs(dst: &Path, need: u64, files: usize) -> Option<u64> {
    const MIB: u64 = 1 << 20;
    let root = removable_root_of(dst)?;
    if need / files.max(1) as u64 <= MIB {
        return None;
    }
    let runs = journal::history();
    let last = runs.iter().filter(|h| {
        Path::new(&h.dst).starts_with(&root)
            && h.secs > 5.0
            && h.bytes > 200 * MIB
            && h.bytes / h.copied.max(1) as u64 > MIB
    });
    let last = last.max_by_key(|h| h.at)?;
    Some((need as f64 / (last.bytes as f64 / last.secs)) as u64)
}

impl Ui {
    /// The chosen drive, when it is no longer plugged in.
    pub fn unplugged(&self) -> Option<&PathBuf> {
        let on_drive = match self.locked_field() {
            Field::Dest => self.dst.as_ref()?,
            Field::Source => self.src.as_ref()?,
        };
        let there = drives::now().iter().any(|d| d.external && on_drive.starts_with(&d.root))
            || drives::is_external(on_drive);
        (!there).then_some(on_drive)
    }

    /// Count what is chosen, and look at where it is going. Off the drawing thread: on a
    /// big folder both take a while.
    fn look_ahead(&mut self) -> (Option<Counted>, Option<Outlook>) {
        // Whatever was found out about a drive is void once it is gone: it may come back
        // holding something else.
        let gone = self.unplugged().is_some();
        if gone && self.locked_field() == Field::Source {
            self.look_again();
            return (None, None);
        }
        let Some(src) = self.src.clone() else { return (None, None) };
        let filter = self.scan_filter();
        let names = self.src_names.clone();
        let mut key = format!("{}\0{}{}", src.display(), self.skip_caches, self.skip_cloud);
        for n in &names {
            key.push('\0');
            key.push_str(&n.to_string_lossy());
        }
        let counted = self
            .counted
            .ask(&key, || {
                let src = src.clone();
                move || {
                    let m = if names.is_empty() {
                        scan::scan_with(&src, &filter)
                    } else {
                        scan::scan_selected_with(&src, &names, &filter)
                    };
                    m.map(Arc::new).map_err(|e| e.to_string())
                }
            })
            .cloned();
        if gone {
            self.outlook = Later::default();
            return (counted, None);
        }
        let (Some(Ok(m)), Some(landing)) = (&counted, self.landing()) else {
            return (counted, None);
        };
        key.push_str(&format!("\0{}\0{}", landing.display(), self.on_exists == engine::OnExists::Keep));
        let (m, on_exists, src) = (m.clone(), self.on_exists, src.clone());
        let outlook = self.outlook.ask(&key, || {
            move || {
                let room = engine::room(&landing, &m, on_exists);
                Outlook {
                    clash: engine::clash(&src, &landing),
                    // Counted as if replacing, or choosing "keep" would hide the question.
                    conflicts: engine::conflicts(&landing, &m).len(),
                    secs: room.and_then(|r| expected_secs(&landing, r.bytes, r.files)),
                    room,
                }
            }
        });
        if outlook.is_none() {
            return (counted, None);
        }
        (counted, self.outlook())
    }

    /// What starting would mean, with the drive's free space as it is at this moment.
    fn outlook(&self) -> Option<Outlook> {
        let mut o = *self.outlook.got.as_ref()?;
        let free = self.dst.as_deref().and_then(drive_at).and_then(|d| d.free);
        if let (Some(room), Some(free)) = (&mut o.room, free) {
            room.free = free;
        }
        Some(o)
    }

    /// How many files the person has been told would be replaced.
    pub fn told_of(&self) -> Option<usize> {
        self.outlook.got.as_ref().map(|o| o.conflicts)
    }

    /// Whether what is chosen is one file, once it has been looked at.
    pub fn one_file(&self) -> Option<bool> {
        self.counted.got.as_ref()?.as_ref().ok().map(|m| m.root_is_file)
    }

    /// Whether everything is known that has to be on screen before a copy may start.
    pub fn ready(&self) -> bool {
        self.src.is_some()
            && self.dst.is_some()
            && self.src != self.dst
            && self.unplugged().is_none()
            && matches!(self.counted.got, Some(Ok(_)))
            && self.outlook().is_some_and(|o| o.can_go())
    }

    /// Forget what was counted: a finished run has changed all of it.
    pub fn look_again(&mut self) {
        self.counted = Later::default();
        self.outlook = Later::default();
    }
}

/// Said on the main screen and while it runs, in the same words.
pub const ANY_TIME: &str = "You can stop, unplug the drive or switch off at any time. What has \
                            been copied is kept, and Kevat offers to carry on.";

/// The external drive a place is on.
fn drive_at(p: &Path) -> Option<drives::Drive> {
    let all = drives::now();
    let on = all.iter().filter(|d| d.external && p.starts_with(&d.root));
    on.max_by_key(|d| d.root.as_os_str().len()).cloned()
}

pub fn say(size: f32, s: impl Into<String>, c: Color32) -> RichText {
    RichText::new(s).font(FontId::new(size, FontFamily::Proportional)).color(c)
}

pub fn screen(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    auto_fill(st);
    let (counted, outlook) = st.look_ahead();
    // The button keeps its place whatever arrives above it, and anything about files being
    // replaced or deleted sits right over it, where scrolling cannot hide it. In the flow
    // of the page it moved as answers came in, under clicks meant for something else.
    let foot = egui::TopBottomPanel::bottom("start")
        .show_separator_line(false)
        .frame(egui::Frame::none())
        .show_inside(ui, |ui| {
            questions(ui, st, p, outlook);
            start_row(ui, st, p, &counted, outlook);
        });
    // A panel is placed by the height it had last time; when that changes, draw once more.
    let tall = foot.response.rect.height();
    if (tall - st.foot).abs() > 0.5 {
        st.foot = tall;
        ui.ctx().request_repaint();
    }
    scroll(ui, "home", |ui| {
        resume_card(ui, st, p);
        directions(ui, st, p);
        ui.add_space(13.0);
        boxes(ui, st, p, &counted);
        ui.add_space(13.0);
        verdict(ui, st, p, &counted, outlook);
        ui.add_space(14.0);
        options(ui, st, p);
    });
}

/// A page that scrolls if it must, with the bar in the window's margin and not over the page.
pub fn scroll(ui: &mut egui::Ui, id: &str, add: impl FnOnce(&mut egui::Ui)) {
    let page = ui.available_width();
    let mut rect = ui.available_rect_before_wrap();
    rect.max.x += 18.0;
    ui.allocate_new_ui(egui::UiBuilder::new().max_rect(rect), |ui| {
        egui::ScrollArea::vertical().id_salt(id).auto_shrink([false, false]).show(ui, |ui| {
            ui.set_max_width(page);
            add(ui);
        });
    });
}

/// Where something is.
#[derive(Clone, Copy, PartialEq)]
pub enum Place {
    Computer,
    Drive,
}

impl Place {
    fn of(p: &Path) -> Self {
        if drives::is_external(p) { Place::Drive } else { Place::Computer }
    }
}

/// A laptop, or an external drive on its cable. Drawn, because no typeface has the pair.
pub fn icon(paint: &egui::Painter, at: egui::Pos2, size: f32, what: Place, c: Color32) {
    let u = size / 24.0;
    let line = Stroke::new((1.7 * u).max(1.2), c);
    let r = |x0: f32, y0: f32, x1: f32, y1: f32| {
        Rect::from_min_max(at + vec2(x0, y0) * u, at + vec2(x1, y1) * u)
    };
    match what {
        Place::Computer => {
            paint.rect_stroke(r(-8.0, -8.0, 8.0, 3.5), Rounding::same(2.0 * u), line);
            paint.rect_filled(r(-11.5, 5.5, 11.5, 8.3), Rounding::same(1.4 * u), c);
        }
        Place::Drive => {
            // A portable drive lying flat, its light at one corner and its cable leaving
            // the side and ending in a plug.
            paint.rect_stroke(r(-11.0, -8.5, 5.0, 8.5), Rounding::same(2.6 * u), line);
            paint.rect_filled(r(-7.6, 3.4, -3.4, 5.2), Rounding::same(0.9 * u), c);
            let cable = [(5.0, -4.0), (8.6, -4.0), (8.6, 2.0)].map(|(x, y)| at + vec2(x, y) * u);
            paint.add(Shape::line(cable.to_vec(), line));
            paint.rect_filled(r(6.2, 1.5, 11.0, 8.6), Rounding::same(1.0 * u), c);
        }
    }
}

fn arrow(paint: &egui::Painter, c: egui::Pos2, half: f32, line: Stroke) {
    paint.line_segment([c - vec2(half, 0.0), c + vec2(half, 0.0)], line);
    let (tip, barb) = (c + vec2(half, 0.0), half * 0.6);
    paint.add(Shape::line(vec![tip + vec2(-barb, -barb), tip, tip + vec2(-barb, barb)], line));
}

/// Which way it is going, as two pictures to choose from. Always on show: the drive-only
/// rule sits on one side of the arrow, and this is what says which.
fn directions(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    const GAP: f32 = 13.0;
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 58.0), Sense::hover());
    let w = (rect.width() - GAP) / 2.0;
    for (i, (dir, from, to, label)) in [
        (Direction::ToDrive, Place::Computer, Place::Drive, "Copy to an external drive"),
        (Direction::FromDrive, Place::Drive, Place::Computer, "Copy from an external drive"),
    ]
    .into_iter()
    .enumerate()
    {
        let r = Rect::from_min_size(rect.min + vec2(i as f32 * (w + GAP), 0.0), vec2(w, rect.height()));
        let resp = ui
            .interact(r, Id::new(("direction", i)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let on = st.direction == dir;
        let lit = resp.hovered() || resp.has_focus();
        let edge = if on || lit { p.teal_bright } else { p.line };
        let paint = ui.painter();
        let fill = if on { p.teal_wash } else { p.surface };
        paint.rect(r.shrink(1.0), Rounding::same(10.0), fill, Stroke::new(if on { 2.0_f32 } else { 1.0 }, edge));
        let c = if on { p.teal } else { p.ink_3 };
        let y = r.center().y;
        icon(paint, pos2(r.left() + 32.0, y), 28.0, from, c);
        arrow(paint, pos2(r.left() + 61.0, y), 8.0, Stroke::new(2.0_f32, c));
        icon(paint, pos2(r.left() + 90.0, y), 28.0, to, c);
        let ink = if on { p.ink } else { p.ink_2 };
        let g = ui.fonts(|f| {
            f.layout(label.into(), FontId::new(15.0, FontFamily::Proportional), ink, w - 130.0)
        });
        ui.painter().galley(pos2(r.left() + 116.0, y - g.size().y / 2.0), g, ink);
        if resp.clicked() {
            st.set_direction(dir);
        }
    }
}

/// One external drive connected and nothing chosen: fill it in. Choosing writes nothing, and it is
/// done once per drive, so clearing it does not bring it straight back.
fn auto_fill(st: &mut Ui) {
    let locked = st.locked_field();
    let empty = if locked == Field::Dest { st.dst.is_none() } else { st.src.is_none() };
    let drives = removable_drives();
    if let ([only], true) = (&drives[..], empty && drives::connected() == 1) {
        if st.auto_dst.as_ref() != Some(only) {
            match locked {
                Field::Dest => {
                    st.dst = Some(only.clone());
                    st.exact_dst = false;
                }
                Field::Source => st.src = Some(only.clone()),
            }
            st.auto_dst = Some(only.clone());
            st.move_armed = false;
        }
    }
}

/// What one of the two boxes says.
struct Side {
    eyebrow: &'static str,
    place: Place,
    title: String,
    detail: String,
    path: String,
    /// Said when there is no path to give.
    note: String,
    /// How full the drive is, 0 to 1.
    gauge: Option<f32>,
    chosen: bool,
}

fn what(st: &Ui, counted: &Option<Counted>) -> Side {
    let place = match (&st.src, st.direction) {
        (Some(src), _) => Place::of(src),
        (None, Direction::ToDrive) => Place::Computer,
        (None, Direction::FromDrive) => Place::Drive,
    };
    let eyebrow = match place {
        Place::Computer => "WHAT · THIS COMPUTER",
        Place::Drive => "WHAT · EXTERNAL DRIVE",
    };
    let Some(src) = &st.src else {
        let (title, detail) = match st.direction {
            Direction::ToDrive => ("Choose files or folders", "Click here, or drop them on this window."),
            Direction::FromDrive if drives::connected() == 0 => {
                ("Connect a drive", "Plug a USB drive in and it appears here.")
            }
            Direction::FromDrive if drives::connected() > 1 => {
                ("Choose files or folders", "Several drives are connected. Click here to choose one.")
            }
            Direction::FromDrive => ("Choose files or folders", "Click here to look on the drive."),
        };
        return Side {
            eyebrow,
            place,
            title: title.into(),
            detail: detail.into(),
            path: String::new(),
            note: String::new(),
            gauge: None,
            chosen: false,
        };
    };
    let title = match &st.src_names[..] {
        [] => drive_label(src),
        names => {
            let shown: Vec<_> = names.iter().take(3).map(|n| n.to_string_lossy()).collect();
            let more = names.len() - shown.len();
            let tail = if more > 0 { format!(" and {more} more") } else { String::new() };
            format!("{}{tail}", shown.join(", "))
        }
    };
    let detail = match counted {
        None if st.unplugged() == Some(src) => "Not connected".to_string(),
        None => "Counting…".to_string(),
        Some(Err(_)) => "This can't be read right now.".to_string(),
        Some(Ok(m)) => format!("{}, {}", files(m.file_count()), human(m.total_bytes)),
    };
    let within = if st.src_names.is_empty() { src.parent().unwrap_or(src) } else { src };
    // A whole drive is where it is; the folder the system keeps it in helps nobody.
    let whole = st.src_names.is_empty() && drives::now().iter().any(|d| d.external && d.root == *src);
    let path = if whole { String::new() } else { format!("in {}", within.display()) };
    let note = if whole { others() } else { String::new() };
    Side { eyebrow, place, title, detail, path, note, gauge: None, chosen: true }
}

/// That there are other drives than the one on show, when there are.
fn others() -> String {
    match drives::connected().saturating_sub(1) {
        0 => String::new(),
        n => format!("{} connected", plural(n, "more drive")),
    }
}

pub fn files(n: usize) -> String {
    format!("{} {}", thousands(n as u64), if n == 1 { "file" } else { "files" })
}

fn whither(st: &Ui) -> Side {
    let place = match (&st.dst, st.direction) {
        (Some(dst), _) => Place::of(dst),
        (None, Direction::ToDrive) => Place::Drive,
        (None, Direction::FromDrive) => Place::Computer,
    };
    let eyebrow = match place {
        Place::Computer => "WHERE · THIS COMPUTER",
        Place::Drive => "WHERE · EXTERNAL DRIVE",
    };
    let Some(dst) = &st.dst else {
        let n = drives::connected();
        let (title, detail) = match (st.direction, n) {
            (Direction::FromDrive, _) => ("Choose a folder", "Somewhere on this computer.".to_string()),
            (_, 0) => ("Connect a drive", "Plug a USB drive in and it appears here.".to_string()),
            (_, n) => ("Choose a drive", format!("{n} connected.")),
        };
        let (path, note) = (String::new(), String::new());
        return Side { eyebrow, place, title: title.into(), detail, path, note, gauge: None, chosen: false };
    };
    let drive = drive_at(dst);
    let free = drive.as_ref().and_then(|d| d.free);
    let gauge = drive.as_ref().and_then(|d| match (d.free, d.total) {
        (Some(f), t) if t > 0 => Some(1.0 - f as f32 / t as f32),
        _ => None,
    });
    let auto = st.auto_dst.as_ref() == Some(dst);
    let detail = match free {
        Some(f) if auto => format!("{} free. Found automatically.", human(f)),
        Some(f) => format!("{} free", human(f)),
        None if st.unplugged() == Some(dst) => "Not connected".to_string(),
        None => String::new(),
    };
    // On the drive itself the name says it all; inside it, say which drive.
    let path = match &drive {
        Some(d) if d.root == *dst => String::new(),
        Some(d) => format!("on {}", d.label),
        None => format!("in {}", dst.parent().unwrap_or(dst).display()),
    };
    let note = if drive.is_some() { others() } else { String::new() };
    Side { eyebrow, place, title: drive_label(dst), detail, path, note, gauge, chosen: true }
}

fn boxes(ui: &mut egui::Ui, st: &mut Ui, p: &Palette, counted: &Option<Counted>) {
    const GAP: f32 = 48.0;
    // Shorter in a small window, so Options is still in sight. By the window's height and
    // not the room left, or the boxes would jump as answers arrive.
    let tall = if ui.ctx().screen_rect().height() < 680.0 { 124.0 } else { 164.0 };
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), tall), Sense::hover());
    let w = (rect.width() - GAP) / 2.0;
    let left = Rect::from_min_size(rect.min, vec2(w, rect.height()));
    let right = Rect::from_min_size(pos2(rect.max.x - w, rect.min.y), left.size());
    let dropping = ui.input(|i| !i.raw.hovered_files.is_empty());

    if card(ui, "what", left, &what(st, counted), dropping, p).clicked() {
        st.open_note = None;
        let (src, names) = (st.src.clone(), st.src_names.clone());
        if names.is_empty() && any_drive(st, Field::Source, src.as_deref()) {
            st.browser.choose_drive(Field::Source);
        } else {
            st.browser.open(Field::Source, src.as_deref(), &names);
        }
    }
    if card(ui, "where", right, &whither(st), false, p).clicked() {
        st.open_note = None;
        let dst = st.dst.clone();
        if any_drive(st, Field::Dest, dst.as_deref()) {
            st.browser.choose_drive(Field::Dest);
        } else {
            st.browser.open(Field::Dest, dst.as_deref(), &[]);
        }
    }

    arrow(ui.painter(), rect.center(), 10.0, Stroke::new(2.0_f32, p.teal));
}

/// Whether the question is which of several drives, and not which folder on one of them.
fn any_drive(st: &Ui, field: Field, chosen: Option<&Path>) -> bool {
    st.locked_field() == field
        && drives::connected() > 1
        && chosen.map_or(true, |c| drives::now().iter().any(|d| d.root == c))
}

/// One big button. The whole box is the target, not a small "Choose…" beside it.
fn card(ui: &mut egui::Ui, id: &str, rect: Rect, s: &Side, dropping: bool, p: &Palette) -> egui::Response {
    let resp = ui
        .interact(rect, Id::new(("home-card", id)), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let paint = ui.painter();
    let lit = resp.hovered() || resp.has_focus() || dropping;
    paint.rect_filled(rect, Rounding::same(10.0), if dropping { p.teal_wash } else { p.surface });
    let edge = rect.shrink(1.0);
    if s.chosen || lit {
        let c = if lit || s.chosen { p.teal_bright } else { p.line };
        paint.rect_stroke(edge, Rounding::same(10.0), Stroke::new(if lit { 2.0_f32 } else { 1.5 }, c));
    } else {
        // Dashed: an empty place, waiting for something.
        let mut path = Vec::new();
        for (corner, from) in [
            (edge.left_top(), 180.0_f32),
            (edge.right_top(), 270.0),
            (edge.right_bottom(), 0.0),
            (edge.left_bottom(), 90.0),
        ] {
            let inward = edge.center() - corner;
            let c = corner + vec2(inward.x.signum(), inward.y.signum()) * 10.0;
            for i in 0..=6 {
                let a = (from + i as f32 * 15.0).to_radians();
                path.push(c + vec2(a.cos(), a.sin()) * 10.0);
            }
        }
        path.push(path[0]);
        paint.extend(Shape::dashed_line(&path, Stroke::new(1.5_f32, p.ink_3), 6.0, 5.0));
    }

    let c = if s.chosen { p.teal } else { p.ink_3 };
    icon(paint, pos2(rect.left() + 36.0, rect.center().y), 36.0, s.place, c);
    let x = rect.left() + 68.0;
    let room = rect.width() - 84.0;
    let wrap = |ui: &egui::Ui, t: &str, font: FontId, c: Color32, rows: usize| {
        let mut job = egui::text::LayoutJob::single_section(
            t.to_string(),
            egui::TextFormat { font_id: font, color: c, ..Default::default() },
        );
        job.wrap = egui::text::TextWrapping {
            max_width: room,
            max_rows: rows,
            break_anywhere: rows == 1,
            overflow_character: Some('…'),
        };
        ui.fonts(|f| f.layout_job(job))
    };
    let body = |size| FontId::new(size, FontFamily::Proportional);
    let mut parts = vec![
        (wrap(ui, s.eyebrow, FontId::new(11.5, FontFamily::Monospace), p.ink_3, 1), 6.0),
        (wrap(ui, &s.title, body(19.0), p.ink, 2), 6.0),
    ];
    if !s.detail.is_empty() {
        parts.push((wrap(ui, &s.detail, body(13.5), p.ink_2, 2), 4.0));
    }
    if !s.path.is_empty() {
        parts.push((wrap(ui, &s.path, FontId::new(12.0, FontFamily::Monospace), p.ink_3, 1), 0.0));
    }
    if s.path.is_empty() && !s.note.is_empty() {
        parts.push((wrap(ui, &s.note, body(12.5), p.ink_3, 1), 0.0));
    }
    let bar = if s.gauge.is_some() { 19.0 } else { 0.0 };
    let tall: f32 = parts.iter().map(|(g, gap)| g.size().y + gap).sum::<f32>() + bar;
    let mut y = rect.center().y - tall / 2.0;
    for (i, (g, gap)) in parts.into_iter().enumerate() {
        if let (2, Some(full)) = (i, s.gauge) {
            gauge(ui, Rect::from_min_size(pos2(x, y + 2.0), vec2(room, 9.0)), full, p);
            y += bar;
        }
        let h = g.size().y;
        ui.painter().galley(pos2(x, y), g, p.ink);
        y += h + gap;
    }
    resp
}

/// How full a drive is.
pub fn gauge(ui: &egui::Ui, rect: Rect, full: f32, p: &Palette) {
    let r = Rounding::same(rect.height() / 2.0);
    ui.painter().rect(rect, r, p.sunk, Stroke::new(1.0_f32, p.line_soft));
    if full > 0.0 {
        let mut fill = rect;
        fill.set_width((rect.width() * full.min(1.0)).max(rect.height()));
        ui.painter().rect_filled(fill, r, p.teal_bright);
    }
}

/// A tinted band with one thing to say: teal for "all is well", amber for "look at this".
pub fn band(ui: &mut egui::Ui, p: &Palette, calm: bool, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::none()
        .fill(if calm { p.teal_wash } else { p.amber_wash })
        .rounding(Rounding::same(10.0))
        .inner_margin(egui::Margin::symmetric(16.0, 12.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

fn verdict(ui: &mut egui::Ui, st: &mut Ui, p: &Palette, counted: &Option<Counted>, outlook: Option<Outlook>) {
    if st.src.is_none() || st.dst.is_none() {
        return;
    }
    if st.src == st.dst {
        return band(ui, p, false, |ui| {
            ui.label(say(14.5, "Those are the same folder. Choose a different place for it to go.", p.amber));
        });
    }
    if let Some(d) = st.unplugged() {
        let s = format!("“{}” isn't connected. Plug it back in, or choose another drive.", drive_label(d));
        return band(ui, p, false, |ui| {
            ui.label(say(14.5, s, p.amber));
        });
    }
    let m = match counted {
        None => {
            return band(ui, p, true, |ui| {
                ui.label(say(14.5, "Counting the files. A big folder can take a moment.", p.ink_2));
            })
        }
        Some(Err(e)) => {
            return band(ui, p, false, |ui| {
                ui.label(say(14.5, format!("What you chose can't be read: {e}"), p.amber));
            })
        }
        Some(Ok(m)) => m,
    };
    let Some(o) = outlook else {
        return band(ui, p, true, |ui| {
            ui.label(say(14.5, "Checking what is already there.", p.ink_2));
        });
    };
    if let Some(clash) = o.clash {
        let s = match clash {
            engine::Clash::Same => "That is where it already is. Choose a different place for it to go.",
            engine::Clash::Inside => {
                "That place is inside the folder you are copying from. Choose a different place for it to go."
            }
        };
        return band(ui, p, false, |ui| {
            ui.label(say(14.5, s, p.amber));
        });
    }
    if let Some(engine::Room { need, free, .. }) = o.room.filter(|r| !r.fits()) {
        let s = format!("It needs {}, and there is {} free. Choose less, or another drive.", human(need), human(free));
        return band(ui, p, false, |ui| {
            ui.label(say(15.0, "This won't fit.", p.amber).strong());
            ui.label(say(14.0, s, p.amber));
            // What to copy may have been thinned out in the meantime.
            if ui.link(say(13.5, "Check again", p.teal)).clicked() {
                st.look_again();
            }
        });
    }
    band(ui, p, true, |ui| {
        let mut s = format!("{}, {}.", files(m.file_count()), human(m.total_bytes));
        match o.room {
            Some(r) if r.files == 0 && m.file_count() > 0 && o.conflicts == 0 => {
                s.push_str(" All of it is already there.");
            }
            Some(r) => {
                if r.bytes < m.total_bytes - m.total_bytes / 50 {
                    s.push_str(&format!(" Some is already there, so {} is left to copy.", human(r.bytes)));
                }
                s.push_str(&format!(" It fits, with {} to spare.", human(r.free - r.need)));
            }
            None => {}
        }
        if let Some(secs) = o.secs {
            // From a measurement, and says so.
            s.push_str(&format!(" At the speed this drive managed last time: {}.", eta_words(secs)));
        }
        ui.label(say(14.5, s, p.ink));
        if st.src_names.is_empty() && !st.exact_dst && !m.root_is_file {
            if let Some(name) = st.landing().as_deref().and_then(Path::file_name) {
                let s = format!("It arrives as a folder called “{}”.", name.to_string_lossy());
                ui.label(say(13.0, s, p.ink_2));
            }
        }
        if !m.skipped.is_empty() {
            let s = format!("{} can't be copied and will be left out. They are listed at the end.", plural(m.skipped.len(), "item"));
            ui.label(say(13.0, s, p.amber));
        }
    });
}

/// Things that need an answer or a second look. Never folded away: each is about files
/// that would be replaced or deleted.
fn questions(ui: &mut egui::Ui, st: &mut Ui, p: &Palette, outlook: Option<Outlook>) {
    let conflicts = outlook.filter(|o| o.clash.is_none()).map_or(0, |o| o.conflicts);
    if conflicts > 0 {
        ui.add_space(8.0);
        band(ui, p, false, |ui| {
            let s = if conflicts == 1 {
                "1 file is already there and is different.".to_string()
            } else {
                format!("{} are already there and are different.", files(conflicts))
            };
            ui.label(say(14.5, s, p.amber));
            ui.horizontal(|ui| {
                for (on, label) in [
                    (engine::OnExists::Replace, if conflicts == 1 { "Replace it with mine" } else { "Replace them with mine" }),
                    (engine::OnExists::Keep, if conflicts == 1 { "Keep the one there" } else { "Keep the ones there" }),
                ] {
                    if ui.radio(st.on_exists == on, say(13.5, label, p.ink)).clicked() {
                        st.on_exists = on;
                        st.move_armed = false;
                    }
                    ui.add_space(8.0);
                }
            });
        });
    }

    if st.mode == Mode::Move {
        ui.add_space(8.0);
        let how = match (st.direction, st.verify) {
            (Direction::ToDrive, true) => {
                "Move is on. The originals are deleted at the end, each one only after its copy \
                 on the drive has been checked."
            }
            (Direction::ToDrive, false) => {
                "Move is on. The originals are deleted at the end, once every copy is finished. \
                 With checking off, the copies are not read back first."
            }
            (Direction::FromDrive, true) => {
                "Move is on. The originals are deleted from the drive at the end, each one only \
                 after its copy has been checked. The drive will no longer have them."
            }
            (Direction::FromDrive, false) => {
                "Move is on. The originals are deleted from the drive at the end, once every copy \
                 is finished. With checking off, the copies are not read back first. The drive \
                 will no longer have them."
            }
        };
        band(ui, p, false, |ui| {
            ui.label(say(13.5, how, p.amber));
        });
    }

    // A hint, never a block: copying from one drive to another is a fine thing to do.
    if st.direction == Direction::ToDrive && (st.dst.is_none() || st.dst == st.auto_dst) {
        if let Some(src) = st.src.clone().filter(|s| removable_root_of(s).is_some()) {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(say(13.0, "That is already on a drive. Copying it back to this computer?", p.ink_2));
                if ui.link(say(13.0, "Yes, copy it back", p.teal)).clicked() {
                    let names = st.src_names.clone();
                    st.set_direction(Direction::FromDrive);
                    st.src = Some(src);
                    st.src_names = names;
                }
            });
        }
    }
}

fn start_row(ui: &mut egui::Ui, st: &mut Ui, p: &Palette, counted: &Option<Counted>, outlook: Option<Outlook>) {
    ui.add_space(8.0);
    let ready = st.ready();
    let big = |label: &str, fill: Color32, c: Color32| {
        egui::Button::new(say(17.0, label, c).strong())
            .fill(fill)
            .rounding(Rounding::same(8.0))
            .min_size(vec2(240.0, 50.0))
    };
    let armed = st.mode == Mode::Move && st.move_armed && ready;
    ui.horizontal(|ui| {
        let (label, fill, c) = if armed {
            ("Move, and delete the originals", p.amber, if p.dark { p.ground } else { Color32::WHITE })
        } else if st.mode == Mode::Move {
            ("Move now", p.teal_bright, theme::on_accent(p))
        } else {
            ("Copy now", p.teal_bright, theme::on_accent(p))
        };
        let go = ui.add_enabled(ready, big(label, fill, c));
        // The second half of a double-click is not a decision. It may have been aimed at
        // something that sat in this place a moment ago.
        if go.clicked() && !go.double_clicked() && !go.triple_clicked() {
            if st.mode == Mode::Move && !st.move_armed {
                st.move_armed = true; // the second click is the one that starts it
            } else {
                st.move_armed = false;
                st.start();
            }
        }
        if armed {
            let cancel = egui::Button::new(say(14.0, "Cancel", p.ink))
                .fill(p.surface)
                .stroke(Stroke::new(1.0_f32, p.line))
                .rounding(Rounding::same(8.0))
                .min_size(vec2(96.0, 50.0));
            if ui.add(cancel).clicked() {
                st.move_armed = false;
            }
        }
        // A greyed-out button with no reason given is a dead end.
        let why = match (&st.src, &st.dst) {
            (None, None) => "Choose what to copy and where it goes.",
            (None, _) => "Choose what to copy first.",
            (_, None) if st.direction == Direction::ToDrive && drives::connected() == 0 => {
                "Connect a drive to copy to."
            }
            (_, None) => "Choose where it goes.",
            _ if ready || st.src == st.dst || st.unplugged().is_some() => "",
            _ if matches!(counted, Some(Err(_))) => "Choose something else to copy.",
            _ if outlook.is_some() => "",
            _ => "Nearly ready…",
        };
        ui.add_space(6.0);
        ui.label(say(13.5, why, p.ink_3));
    });
    if let Some(err) = &st.error {
        ui.add_space(8.0);
        ui.label(say(13.5, err.clone(), p.amber));
    }
    ui.add_space(8.0);
    ui.label(say(13.0, ANY_TIME, p.ink_3));
}

fn options(ui: &mut egui::Ui, st: &mut Ui, p: &Palette) {
    // Closed, it still says what is switched on.
    let mut on = Vec::new();
    if st.mode == Mode::Move {
        on.push("move");
    }
    if st.verify {
        on.push("check every file");
    }
    if st.skip_caches {
        on.push("leave out app caches");
    }
    if st.skip_cloud {
        on.push("leave out cloud folders");
    }
    let label = match (st.options_open, on.is_empty()) {
        (true, _) => "Hide options".to_string(),
        (false, true) => "Options".to_string(),
        (false, false) => format!("Options: {}", on.join(", ")),
    };
    let toggled = ui.link(say(14.0, label, p.teal)).clicked();
    if toggled {
        st.options_open = !st.options_open;
    }
    if !st.options_open {
        return;
    }
    ui.add_space(6.0);
    let shown = egui::Frame::none()
        .fill(p.surface)
        .stroke(Stroke::new(1.0_f32, p.line))
        .rounding(Rounding::same(10.0))
        .inner_margin(egui::Margin::symmetric(16.0, 12.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 5.0;
            let before = (st.mode, st.verify, st.skip_caches, st.skip_cloud);
            let mut row = |on: &mut bool, title: &str, detail: &str| {
                let hit = ui.checkbox(on, say(14.0, title, p.ink)).changed();
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    ui.label(say(12.5, detail, p.ink_3));
                });
                ui.add_space(4.0);
                hit
            };
            let mut moving = st.mode == Mode::Move;
            if row(&mut moving, "Move instead of copy", "Deletes the originals once their copies are finished.") {
                st.mode = if moving { Mode::Move } else { Mode::Copy };
                // The safe default for a move; unticking it is allowed, and warned about.
                st.verify = moving;
            }
            row(&mut st.verify, "Check every file after copying", "Reads each copy back and compares it. Takes longer.");
            row(
                &mut st.skip_caches,
                "Leave out app caches",
                "AppData, node_modules, .cache and similar. Apps rebuild these on their own.",
            );
            row(
                &mut st.skip_cloud,
                "Leave out cloud folders",
                "OneDrive, Dropbox, Google Drive and iCloud. They are already on their own servers.",
            );
            if before != (st.mode, st.verify, st.skip_caches, st.skip_cloud) {
                st.move_armed = false;
            }
        });
    if toggled {
        // Opened below the fold it would look as if nothing had happened.
        shown.response.scroll_to_me(Some(Align::Max));
    }
}
