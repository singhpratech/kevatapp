//! A windowless driver for the real interface: the same `draw`, tessellator and
//! rasterizer the window uses, fed synthetic input. It is what lets the tests click
//! through the picker, time a frame, and save a picture of one.

use super::*;
use egui::{Event, Modifiers, PointerButton, Pos2, Rect, Vec2 as V};

pub struct Headless {
    pub ctx: egui::Context,
    pub ui: Ui,
    pub canvas: canvas::Canvas,
    /// What the last frame repainted.
    pub area: Option<raster::PixelRect>,
    pub size: (usize, usize),
    pub ppp: f32,
    t0: Instant,
    events: Vec<Event>,
    shapes: Vec<egui::epaint::ClippedShape>,
    pub mods: Modifiers,
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Cost {
    pub run: Duration,
    pub paint: Duration,
}

impl Cost {
    pub fn total(&self) -> Duration {
        self.run + self.paint
    }
}

impl Headless {
    pub fn new(points: (f32, f32), ppp: f32) -> Self {
        let ctx = egui::Context::default();
        let deva = install_devanagari(&ctx);
        ctx.set_visuals(theme::visuals(&theme::LIGHT));
        let size = ((points.0 * ppp) as usize, (points.1 * ppp) as usize);
        Headless {
            ctx,
            ui: Ui::new(false, deva),
            canvas: canvas::Canvas::default(),
            area: None,
            size,
            ppp,
            t0: Instant::now(),
            events: Vec::new(),
            shapes: Vec::new(),
            mods: Modifiers::NONE,
        }
    }

    pub fn push(&mut self, e: Event) {
        self.events.push(e);
    }

    pub fn move_to(&mut self, p: Pos2) {
        self.push(Event::PointerMoved(p));
    }

    pub fn frame(&mut self) -> Cost {
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                V::new(self.size.0 as f32 / self.ppp, self.size.1 as f32 / self.ppp),
            )),
            time: Some(self.t0.elapsed().as_secs_f64()),
            modifiers: self.mods,
            events: std::mem::take(&mut self.events),
            ..Default::default()
        };
        input.viewports.entry(egui::ViewportId::ROOT).or_default().native_pixels_per_point =
            Some(self.ppp);
        let a = Instant::now();
        let ui = &mut self.ui;
        let out = self.ctx.run(input, |ctx| draw(ctx, ui));
        let run = a.elapsed();
        let a = Instant::now();
        self.shapes = out.shapes.clone();
        let g = self.ui.palette().ground;
        self.area =
            self.canvas.render(&self.ctx, self.size, out.pixels_per_point, g, out.shapes, &out.textures_delta);
        Cost { run, paint: a.elapsed() }
    }

    pub fn click(&mut self, p: Pos2) {
        self.move_to(p);
        for pressed in [true, false] {
            let modifiers = self.mods;
            self.push(Event::PointerButton { pos: p, button: PointerButton::Primary, pressed, modifiers });
        }
        self.frame();
        self.frame();
        self.until("the folder being read", |h| !h.ui.browser.reading());
    }

    pub fn png(&self, path: &str) {
        let mut e = png::Encoder::new(
            std::io::BufWriter::new(std::fs::File::create(path).unwrap()),
            self.size.0 as u32,
            self.size.1 as u32,
        );
        e.set_color(png::ColorType::Rgb);
        e.set_depth(png::BitDepth::Eight);
        let rgb: Vec<u8> = self.canvas.buf.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect();
        e.write_header().unwrap().write_image_data(&rgb).unwrap();
    }
}

impl Headless {
    /// The current frame drawn whole, on a fresh canvas.
    fn whole(&mut self) -> Vec<u32> {
        let kept = std::mem::replace(&mut self.canvas.size, (0, 0));
        let before = self.canvas.buf.clone();
        let g = self.ui.palette().ground;
        self.canvas.render(&self.ctx, kept, self.ppp, g, self.shapes.clone(), &Default::default());
        std::mem::replace(&mut self.canvas.buf, before)
    }
}

impl Headless {
    /// Where a piece of text is on screen, by how it starts. Tests find controls the way
    /// a person does, by reading, so they survive the layout changing around them.
    pub fn find(&self, text: &str) -> Option<Pos2> {
        fn walk(s: &egui::Shape, text: &str) -> Option<Pos2> {
            match s {
                egui::Shape::Text(t) if t.galley.text().starts_with(text) => {
                    Some(t.pos + t.galley.rect.center().to_vec2())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, text)),
                _ => None,
            }
        }
        self.shapes.iter().find_map(|c| {
            walk(&c.shape, text).filter(|p| c.clip_rect.contains(*p))
        })
    }

    pub fn click_on(&mut self, text: &str) {
        // Let anything still sliding into place arrive first, as a person would.
        let mut last = self.find(text);
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(4));
            self.frame();
            let now = self.find(text);
            if now.is_some() && now == last {
                break;
            }
            last = now;
        }
        let at = self.find(text).unwrap_or_else(|| panic!("nothing on screen says “{text}”"));
        self.click(at);
        // Past the double-click window, so the next click is a click of its own.
        self.t0 -= Duration::from_secs(2);
    }

    /// Open the picker on a folder and wait for its listing.
    fn picking(which: Field, at: &Path) -> Self {
        let mut h = Headless::new((820.0, 720.0), 1.0);
        h.ui.pending.clear();
        // The side not tied to an external drive is the one a test machine can browse.
        h.ui.set_direction(match which {
            Field::Source => Direction::ToDrive,
            Field::Dest => Direction::FromDrive,
        });
        h.ui.browser.show(which, at.to_path_buf(), Default::default());
        h.frame();
        h.until("the folder being read", |h| !h.ui.browser.reading());
        h
    }
}

/// A folder of its own for one test, removed when the test ends.
struct Tree(PathBuf);

impl Tree {
    fn new(name: &str, dirs: &[&str], files: &[&str]) -> Self {
        // Numbered: two tests that chose the same name once deleted each other's files.
        static NTH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NTH.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("kevat-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for x in dirs {
            std::fs::create_dir_all(d.join(x)).unwrap();
        }
        for x in files {
            std::fs::write(d.join(x), x).unwrap();
        }
        Tree(d)
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn the_folder_clicked_is_the_folder_copied_into() {
    let t = Tree::new("into", &["Backup", "Other"], &[]);
    let mut h = Headless::picking(Field::Dest, &t.0);
    h.click_on("Backup");
    h.click_on("Copy into");
    assert_eq!(h.ui.dst, Some(t.0.join("Backup")));
}

#[test]
fn reopening_the_picker_keeps_what_was_chosen() {
    let t = Tree::new("reopen", &["Album"], &["a.txt", "b.txt"]);
    let mut h = Headless::picking(Field::Source, &t.0);
    h.click_on("a.txt");
    h.mods = Modifiers::COMMAND;
    h.click_on("b.txt");
    h.mods = Modifiers::NONE;
    h.click_on("Choose 2 items");
    assert_eq!(h.ui.src_names, [PathBuf::from("a.txt"), PathBuf::from("b.txt")]);

    h.click_on("WHAT");
    h.frame();
    h.click_on("Choose 2 items");
    assert_eq!(h.ui.src_names, [PathBuf::from("a.txt"), PathBuf::from("b.txt")]);
}

impl Headless {
    fn key(&mut self, key: egui::Key) {
        let modifiers = self.mods;
        self.push(Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers });
        self.frame();
        self.frame();
        self.until("the folder being read", |h| !h.ui.browser.reading());
    }

    fn type_text(&mut self, s: &str) {
        for c in s.chars() {
            self.push(Event::Text(c.to_string()));
            self.frame();
        }
        self.frame();
    }

    fn sees(&self, text: &str) -> bool {
        self.find(text).is_some()
    }
}

#[test]
fn ticking_the_boxes_chooses_several_and_a_stray_click_keeps_them() {
    let t = Tree::new("boxes", &["Album"], &["a.txt", "b.txt", "c.txt"]);
    let mut h = Headless::picking(Field::Source, &t.0);
    let boxes = |h: &Headless, name: &str| h.find(name).unwrap().y;
    for name in ["a.txt", "b.txt"] {
        let y = boxes(&h, name);
        // The tick box is at the start of the row, left of the name.
        let x = h.find("NAME").unwrap().x - 60.0;
        h.click(egui::pos2(x, y));
        h.t0 -= Duration::from_secs(2);
    }
    assert!(h.sees("Choose 2 items"));
    h.click_on("Album");
    h.click_on("Choose 3 items");
    assert_eq!(h.ui.src, Some(t.0.clone()));
    assert_eq!(h.ui.src_names, ["Album", "a.txt", "b.txt"].map(PathBuf::from));
}

#[test]
fn double_click_looks_inside_and_up_comes_back_to_the_same_place() {
    let t = Tree::new("inside", &["Album/Summer"], &["a.txt"]);
    let mut h = Headless::picking(Field::Source, &t.0);
    let at = h.find("Album").unwrap();
    h.click(at);
    h.click(at);
    assert!(h.sees("Summer") && !h.sees("a.txt"));
    assert!(h.sees("Choose “Album”"), "with nothing ticked the button names the open folder");
    h.click_on("Up");
    assert!(h.sees("a.txt"));
    h.key(egui::Key::Enter); // the keyboard is on the folder just left
    assert!(h.sees("Summer"));
}

#[test]
fn the_keyboard_alone_can_find_and_choose_a_file() {
    let t = Tree::new("keys", &["Album"], &["holiday 2.jpg", "holiday 10.jpg", "notes.txt"]);
    let mut h = Headless::picking(Field::Source, &t.0);
    assert!(h.find("holiday 2").unwrap().y < h.find("holiday 10").unwrap().y);
    h.type_text("not");
    assert!(h.sees("notes.txt") && !h.sees("holiday 2.jpg"));
    h.key(egui::Key::ArrowDown);
    h.key(egui::Key::Space);
    h.key(egui::Key::Escape); // ends the search, keeps the tick
    assert!(h.sees("holiday 2.jpg"));
    assert!(h.sees("Choose “notes.txt”"));
    h.mods = Modifiers::COMMAND;
    h.key(egui::Key::Enter);
    assert_eq!(h.ui.src, Some(t.0.join("notes.txt")));
}

#[test]
fn a_new_folder_becomes_the_place_to_copy_into() {
    let t = Tree::new("newdir", &[], &[]);
    let mut h = Headless::picking(Field::Dest, &t.0);
    h.click_on("New folder");
    h.type_text("Backups");
    h.key(egui::Key::Enter);
    h.click_on("Copy into “Backups”");
    assert_eq!(h.ui.dst, Some(t.0.join("Backups")));
    assert!(t.0.join("Backups").is_dir());
}

#[test]
fn a_folder_that_cannot_be_read_cannot_be_chosen() {
    let t = Tree::new("gone", &[], &["a.txt"]);
    std::fs::remove_dir_all(&t.0).unwrap();
    let mut h = Headless::picking(Field::Source, &t.0);
    h.ui.browser.show(Field::Source, t.0.join("a.txt"), Default::default());
    h.frame();
    assert_ne!(h.ui.src, Some(t.0.join("a.txt")));
    assert!(h.sees("Home"));
}

/// Partial repainting must be invisible: after any sequence of small changes the kept
/// picture has to equal the same frame drawn whole, pixel for pixel.
#[test]
fn partial_repaint_matches_a_full_one() {
    let d = std::env::temp_dir().join(format!("kevat-paint-{}", std::process::id()));
    for i in 0..30 {
        std::fs::create_dir_all(d.join(format!("Folder {i:02}"))).unwrap();
    }
    for ppp in [1.0f32, 1.25, 2.0] {
        let mut h = Headless::new((820.0, 720.0), ppp);
        h.ui.pending.clear();
        for step in 0..24 {
            match step {
                3 => h.ui.browser.show(Field::Source, d.clone(), Default::default()),
                9 => h.click(egui::pos2(300.0, 420.0)),
                15 => h.ui.dark = true,
                16 => h.ctx.set_visuals(theme::visuals(&theme::DARK)),
                19 => h.ui.browser.open_for = None,
                _ => {}
            }
            h.move_to(egui::pos2(120.0 + step as f32 * 9.0, 180.0 + step as f32 * 21.0));
            h.frame();
            let whole = h.whole();
            let wrong = h.canvas.buf.iter().zip(&whole).filter(|(a, b)| a != b).count();
            assert_eq!(wrong, 0, "step {step} at {ppp}x: pixels left stale by a partial repaint");
        }
    }
    let _ = std::fs::remove_dir_all(&d);
}

/// Moving the pointer without changing anything must not repaint anything.
#[test]
fn an_unchanged_frame_paints_nothing() {
    let mut h = Headless::new((820.0, 720.0), 1.0);
    h.ui.pending.clear();
    for _ in 0..5 {
        h.move_to(egui::pos2(400.0, 700.0));
        h.frame();
    }
    h.move_to(egui::pos2(404.0, 702.0));
    h.frame();
    assert_eq!(h.area, None);
}

impl Headless {
    /// The main screen with `from` chosen and one stand-in drive plugged in.
    fn home(from: &Path, drive: &Path) -> Self {
        drives::PRETEND.with(|p| *p.borrow_mut() = Some(vec![drive.to_path_buf()]));
        let mut h = Headless::new((820.0, 720.0), 1.0);
        h.ui.pending.clear();
        picker::set_source(&mut h.ui, from.to_path_buf(), Vec::new());
        h.settle();
        h
    }

    /// Draw until nothing is still being worked out on another thread.
    fn until(&mut self, what: &str, ok: impl Fn(&Self) -> bool) {
        let t = Instant::now();
        while !ok(self) {
            assert!(t.elapsed() < Duration::from_secs(20), "never happened: {what}");
            std::thread::sleep(Duration::from_millis(2));
            self.frame();
        }
        self.frame();
    }

    fn settle(&mut self) {
        self.frame();
        self.until("counting", |h| !h.sees("Counting") && !h.sees("Checking what"));
    }

    fn finish(&mut self) {
        self.until("the end", |h| matches!(h.ui.screen, Screen::Done));
    }
}

#[test]
fn two_boxes_and_a_button_copy_a_folder() {
    let t = Tree::new("copy", &["Photos/Summer", "Stick"], &["Photos/a.jpg", "Photos/Summer/b.jpg", "Photos/.hidden"]);
    let mut h = Headless::home(&t.0.join("Photos"), &t.0.join("Stick"));
    assert!(h.sees("Photos") && h.sees("Stick") && h.sees("3 files"));
    h.click_on("Copy now");
    h.finish();
    assert!(h.sees("Copied") && h.sees("Remove the drive safely"));
    for f in ["a.jpg", "Summer/b.jpg", ".hidden"] {
        let (a, b) = (t.0.join("Photos").join(f), t.0.join("Stick/Photos").join(f));
        assert_eq!(std::fs::read(a).unwrap(), std::fs::read(b).unwrap(), "{f}");
    }
}

#[test]
fn files_that_differ_are_asked_about_before_anything_is_replaced() {
    let t = Tree::new("differ", &["Docs", "Stick/Docs"], &["Docs/a.txt", "Docs/b.txt"]);
    std::fs::write(t.0.join("Stick/Docs/a.txt"), "the one on the drive").unwrap();
    let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("Stick"));
    assert!(h.sees("1 file is already there and is different."));
    h.click_on("Keep the one there");
    h.settle();
    h.click_on("Copy now");
    h.finish();
    assert_eq!(std::fs::read_to_string(t.0.join("Stick/Docs/a.txt")).unwrap(), "the one on the drive");
    assert_eq!(std::fs::read_to_string(t.0.join("Stick/Docs/b.txt")).unwrap(), "Docs/b.txt");
}

#[test]
fn a_move_takes_two_clicks_and_is_not_remembered() {
    let t = Tree::new("move", &["Old", "Stick"], &["Old/a.txt"]);
    let mut h = Headless::home(&t.0.join("Old"), &t.0.join("Stick"));
    h.click_on("Options");
    h.click_on("Move instead of copy");
    h.settle();
    h.click_on("Move now");
    assert!(matches!(h.ui.screen, Screen::Pick) && t.0.join("Old/a.txt").exists());
    h.click_on("Move, and delete the originals");
    h.finish();
    assert!(h.sees("Moved"));
    assert!(!t.0.join("Old/a.txt").exists());
    assert_eq!(std::fs::read_to_string(t.0.join("Stick/Old/a.txt")).unwrap(), "Old/a.txt");
    h.click_on("Copy something else");
    assert!(h.ui.mode == Mode::Copy && h.ui.src.is_none());
}

#[test]
fn a_double_click_on_move_does_not_also_confirm_it() {
    let t = Tree::new("double", &["Old", "Stick"], &["Old/a.txt"]);
    let mut h = Headless::home(&t.0.join("Old"), &t.0.join("Stick"));
    h.click_on("Options");
    h.click_on("Move instead of copy");
    h.settle();
    let at = h.find("Move now").unwrap();
    h.click(at);
    h.click(at);
    assert!(matches!(h.ui.screen, Screen::Pick), "the originals were one slip away from going");
    assert!(t.0.join("Old/a.txt").exists());
}

/// A button that moves as answers arrive puts itself under a click meant for something else.
#[test]
fn the_start_button_stays_put_and_warnings_stay_in_view() {
    let t = Tree::new("still", &["Docs", "Stick/Docs"], &["Docs/a.txt"]);
    for size in [(820.0, 720.0), (640.0, 600.0)] {
        let _ = std::fs::remove_file(t.0.join("Stick/Docs/a.txt"));
        let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("Stick"));
        h.size = (size.0 as usize, size.1 as usize);
        h.settle();
        let at = h.find("Copy now").unwrap();
        std::fs::write(t.0.join("Stick/Docs/a.txt"), "different").unwrap();
        h.ui.look_again();
        h.settle();
        assert!(h.sees("1 file is already there and is different."));
        assert_eq!(h.find("Copy now"), Some(at));
        h.click_on("Options");
        assert!(h.sees("1 file is already there and is different."), "with the options open too");
        assert_eq!(h.find("Copy now"), Some(at));
    }
}

#[test]
fn what_does_not_fit_cannot_be_started() {
    let t = Tree::new("big", &["Films", "Stick"], &["Films/a.txt"]);
    // Takes no room itself: a file that is all hole.
    std::fs::File::create(t.0.join("Films/huge.mkv")).unwrap().set_len(10 << 40).unwrap();
    let mut h = Headless::home(&t.0.join("Films"), &t.0.join("Stick"));
    assert!(h.sees("This won't fit."));
    h.click_on("Copy now");
    h.key(egui::Key::Enter);
    assert!(matches!(h.ui.screen, Screen::Pick));
    assert!(!t.0.join("Stick/Films").exists());
}

#[test]
fn a_place_inside_what_is_being_copied_is_refused_before_starting() {
    let t = Tree::new("inside", &["Everything/Stick"], &["Everything/a.txt"]);
    let mut h = Headless::home(&t.0.join("Everything"), &t.0.join("Everything/Stick"));
    assert!(h.sees("That place is inside the folder you are copying from."));
    assert!(!h.sees("1 file, 16 B. It fits") && !h.ui.ready());
    h.click_on("Copy now");
    assert!(matches!(h.ui.screen, Screen::Pick));
}

#[test]
fn a_drive_pulled_before_starting_is_named_and_waited_for() {
    let t = Tree::new("pulled", &["Docs", "Stick"], &["Docs/a.txt"]);
    let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("Stick"));
    assert!(h.ui.ready());
    drives::PRETEND.with(|p| *p.borrow_mut() = Some(Vec::new()));
    h.settle();
    assert!(h.sees("“Stick” isn't connected.") && !h.ui.ready());
    drives::PRETEND.with(|p| *p.borrow_mut() = Some(vec![t.0.join("Stick")]));
    h.settle();
    assert!(h.ui.ready() && !h.sees("“Stick” isn't connected."));
}

#[test]
fn a_file_that_appeared_after_the_check_is_asked_about_not_replaced() {
    let t = Tree::new("late", &["Docs", "Stick/Docs"], &["Docs/a.txt"]);
    let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("Stick"));
    std::fs::write(t.0.join("Stick/Docs/a.txt"), "theirs").unwrap();
    h.click_on("Copy now");
    h.until("it stopping", |h| !matches!(h.ui.screen, Screen::Running));
    h.settle();
    assert_eq!(std::fs::read_to_string(t.0.join("Stick/Docs/a.txt")).unwrap(), "theirs");
    assert!(matches!(h.ui.screen, Screen::Pick) && h.sees("1 file is already there and is different."));
    h.click_on("Copy now"); // now it is a decision
    h.finish();
    assert_eq!(std::fs::read_to_string(t.0.join("Stick/Docs/a.txt")).unwrap(), "Docs/a.txt");
}

/// A resumed job goes to the exact place it was going to. Left behind, that place would
/// receive the next thing copied, over the top of what was just finished.
#[test]
fn where_a_resumed_job_went_is_not_where_the_next_one_goes() {
    let t = Tree::new("exact", &["Docs", "Stick/Docs"], &["Docs/a.txt"]);
    let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("Stick"));
    h.ui.dst = Some(t.0.join("Stick/Docs"));
    h.ui.exact_dst = true;
    h.settle();
    h.click_on("Copy now");
    h.finish();
    h.click_on("Copy something else");
    h.settle();
    assert_eq!(h.ui.dst, Some(t.0.join("Stick")), "the drive itself, as for any new copy");
}

#[test]
fn an_unfinished_job_is_offered_again_and_nothing_of_it_carries_over() {
    let t = Tree::new("aside", &["Films", "Stick"], &[]);
    std::fs::File::create(t.0.join("Films/long.mkv")).unwrap().set_len(3 << 30).unwrap();
    let mut h = Headless::home(&t.0.join("Films"), &t.0.join("Stick"));
    h.click_on("Options");
    h.click_on("Move instead of copy");
    h.settle();
    h.click_on("Move now");
    let at = h.find("Move, and delete").unwrap();
    h.click(at);
    h.ui.shared.cancel.store(true, Ordering::Relaxed);
    h.finish();
    assert!(h.sees("Stopped") && t.0.join("Films/long.mkv").exists());
    h.click_on("Copy something else");
    h.settle();
    assert!(h.ui.src.is_none() && h.ui.mode == Mode::Copy);
    assert!(h.sees("Unfinished move"));
}

#[test]
fn making_room_is_noticed_when_asked_to_look_again() {
    let t = Tree::new("room", &["Films", "Stick"], &[]);
    let film = std::fs::File::create(t.0.join("Films/huge.mkv")).unwrap();
    film.set_len(10 << 40).unwrap();
    let mut h = Headless::home(&t.0.join("Films"), &t.0.join("Stick"));
    assert!(h.sees("This won't fit."));
    film.set_len(1000).unwrap();
    h.click_on("Check again");
    h.settle();
    assert!(!h.sees("This won't fit.") && h.ui.ready());
}

#[test]
fn the_second_half_of_a_double_click_never_starts_anything() {
    let t = Tree::new("slip", &["Docs", "Stick"], &["Docs/a.txt"]);
    let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("Stick"));
    let at = h.find("Copy now").unwrap();
    h.click(egui::pos2(6.0, 700.0)); // where the picker's own button was a moment ago
    h.click(at);
    assert!(matches!(h.ui.screen, Screen::Pick));
}

#[test]
fn keeping_a_file_is_not_called_having_it_already() {
    let t = Tree::new("kept", &["Docs", "Stick/Docs"], &["Docs/a.txt"]);
    std::fs::write(t.0.join("Stick/Docs/a.txt"), "the one on the drive").unwrap();
    let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("Stick"));
    h.click_on("Keep the one there");
    h.settle();
    h.click_on("Copy now");
    h.finish();
    assert!(!h.sees("It was all there already"));
    assert!(h.sees("1 file left as they were") || h.sees("1 file left as it was"));
}

#[cfg(windows)]
#[test]
fn a_whole_drive_arrives_as_a_folder_of_its_own() {
    assert_eq!(effective_dst(Path::new("D:\\"), Path::new("C:\\Safe"), false), Path::new("C:\\Safe\\Drive D"));
}

/// Plugged in, but not opened by the system yet.
fn waiting(dir: &Path, locked: bool) -> drives::Waiting {
    let label = dir.file_name().unwrap().to_string_lossy().into_owned();
    drives::Waiting { label, dev: dir.to_path_buf(), size: 3_000_000_000_000, locked }
}

#[test]
fn every_connected_drive_is_offered_and_none_is_chosen_for_you() {
    let t = Tree::new("many", &["Docs", "BACKUP", "Laptop", "Elements"], &["Docs/a.txt"]);
    drives::PRETEND_WAITING.with(|w| {
        *w.borrow_mut() = vec![waiting(&t.0.join("Laptop"), false), waiting(&t.0.join("Elements"), false)]
    });
    let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("BACKUP"));
    assert_eq!(h.ui.dst, None, "with three to choose from, the choice is the person's");
    assert!(h.sees("Choose a drive") && h.sees("3 connected"));
    h.click_on("WHERE");
    assert!(h.sees("BACKUP") && h.sees("Laptop") && h.sees("Elements"));
    h.click_on("Elements"); // opens it, and that is where it goes
    h.until("the drive opening", |h| h.ui.dst.is_some());
    h.settle();
    assert_eq!(h.ui.dst, Some(t.0.join("Elements")));
    assert!(h.sees("2 more drives connected") && h.ui.ready());
    h.click_on("WHERE"); // and changing your mind starts from all of them
    assert!(h.sees("BACKUP") && h.sees("Laptop") && h.sees("Elements"));
}

#[test]
fn drives_stay_in_sight_beside_the_list_in_the_smallest_window() {
    let t = Tree::new("sight", &["Docs", "BACKUP", "Laptop", "Elements"], &["Docs/a.txt"]);
    drives::PRETEND_WAITING.with(|w| {
        *w.borrow_mut() = vec![waiting(&t.0.join("Laptop"), false), waiting(&t.0.join("Elements"), false)]
    });
    let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("BACKUP"));
    h.size = (640, 600);
    h.settle();
    h.click_on("WHAT");
    h.settle();
    assert!(h.sees("THIS COMPUTER") && h.sees("Home") && h.sees("EXTERNAL DRIVES"));
    for words in ["click to open", "Laptop", "Elements"] {
        assert!(h.sees(words), "{words}");
    }
}

#[test]
fn a_drive_that_cannot_be_opened_is_named_and_nothing_is_chosen() {
    let t = Tree::new("stuck", &["Docs", "Stick", "Vault"], &["Docs/a.txt"]);
    let broken = t.0.join("Broken"); // nothing there to open
    drives::PRETEND_WAITING.with(|w| *w.borrow_mut() = vec![waiting(&broken, false), waiting(&t.0.join("Vault"), true)]);
    let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("Stick"));
    h.click_on("WHERE");
    h.click_on("Broken");
    h.until("the answer", |h| h.sees("“Broken” couldn't be opened"));
    h.click_on("Vault");
    assert!(h.sees("Locked. Unlock it"));
    assert_eq!(h.ui.dst, None);
    h.click_on("Cancel");
    h.click_on("WHERE"); // asked afresh, without the last try's answer
    assert!(h.sees("Vault") && !h.sees("Locked. Unlock it"));
}

#[test]
fn the_computer_and_external_drives_are_told_apart() {
    let t = Tree::new("apart", &["Docs", "Stick"], &["Docs/a.txt"]);
    let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("Stick"));
    assert!(h.sees("WHAT · THIS COMPUTER") && h.sees("WHERE · EXTERNAL DRIVE"));
    h.click_on("WHAT");
    assert!(h.sees("THIS COMPUTER") && h.sees("EXTERNAL DRIVES") && h.sees("Stick"));
}

#[test]
fn the_direction_is_two_pictures_and_clicking_one_turns_it_round() {
    let t = Tree::new("round", &["Docs", "Stick"], &["Docs/a.txt"]);
    let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("Stick"));
    assert!(h.sees("Copy to an external drive") && h.sees("Copy from an external drive"));
    h.click_on("Copy from an external drive");
    h.settle();
    assert!(h.ui.direction == Direction::FromDrive);
    assert!(h.sees("WHAT · EXTERNAL DRIVE") && h.sees("WHERE · THIS COMPUTER"));
    h.click_on("Copy to an external drive");
    assert!(h.ui.direction == Direction::ToDrive);
}

#[cfg(target_os = "linux")]
#[test]
fn what_the_system_noted_about_a_volume_is_read_right() {
    let ok = "E:ID_FS_LABEL=My_Files\nE:ID_FS_LABEL_ENC=My\\x20Files\nE:ID_FS_USAGE=filesystem\n";
    assert_eq!(volume_noted(ok), Some((Some("My Files".into()), false)));
    assert_eq!(volume_noted("E:ID_FS_USAGE=crypto\n"), Some((None, true)));
    assert_eq!(volume_noted("E:ID_FS_USAGE=other\nE:ID_FS_TYPE=swap\n"), None);
    assert_eq!(volume_noted("E:ID_BUS=usb\n"), None);
    let efi = "E:ID_FS_USAGE=filesystem\nE:ID_PART_ENTRY_TYPE=c12a7328-f81f-11d2-ba4b-00a0c93ec93b\n";
    assert_eq!(volume_noted(efi), None);
}

/// Opening a volume for real, on a disk image: `KEVAT_OPEN=/dev/loopN`.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a volume that is connected and not mounted"]
fn a_real_volume_opens() {
    let Some(dev) = std::env::var_os("KEVAT_OPEN").map(PathBuf::from) else { return };
    let at = open_drive(&dev).expect("it opens");
    assert!(at.is_dir());
    assert_eq!(open_drive(&dev), Ok(at.clone()), "already open is not a failure");
    println!("opened at {}", at.display());
    assert!(open_drive(Path::new("/dev/kevat-no-such-drive")).is_err());
}

/// The screens for choosing among several drives: `KEVAT_SHOTS=dir`.
#[test]
#[ignore = "writes pictures, asserts nothing"]
fn drive_shots() {
    let Some(out) = std::env::var_os("KEVAT_SHOTS").map(PathBuf::from) else { return };
    let t = Tree::new("drives", &["Holiday photos", "BACKUP", "LaptopBackup", "Vault"], &["Holiday photos/a.jpg"]);
    for (name, dark, size) in [("light", false, (820.0, 720.0)), ("dark", true, (820.0, 720.0)), ("small", false, (640.0, 600.0))] {
        drives::PRETEND_WAITING.with(|w| {
            *w.borrow_mut() = vec![waiting(&t.0.join("LaptopBackup"), false), waiting(&t.0.join("Vault"), true)]
        });
        let mut h = Headless::home(&t.0.join("Holiday photos"), &t.0.join("BACKUP"));
        h.size = (size.0 as usize, size.1 as usize);
        h.ui.dark = dark;
        h.ctx.set_visuals(theme::visuals(&h.ui.palette()));
        h.settle();
        let shot = |h: &Headless, n: &str| h.png(&out.join(format!("{name}-{n}.png")).to_string_lossy());
        shot(&h, "a-choose");
        h.click_on("WHERE");
        shot(&h, "b-drives");
        h.click_on("BACKUP");
        h.settle();
        shot(&h, "c-chosen");
        h.click_on("WHAT");
        shot(&h, "d-what");
        h.click_on("Cancel");
        h.click_on("Copy from an external drive");
        h.settle();
        shot(&h, "e-from");
    }
}

/// What is really connected to this machine: `cargo test ... connected -- --ignored --nocapture`.
#[test]
#[ignore = "prints what is plugged in, asserts nothing"]
fn connected() {
    for d in drives::now().iter() {
        println!("open     {:<16} external={} {}", d.label, d.external, d.root.display());
    }
    for w in drives::waiting() {
        println!("waiting  {:<16} {} {} locked={}", w.label, human(w.size), w.dev.display(), w.locked);
    }
}

#[test]
fn hidden_files_and_folders_are_shown_from_the_start() {
    let t = Tree::new("hidden", &[".config", "Zebra"], &[".profile", "z.txt"]);
    let h = Headless::picking(Field::Source, &t.0);
    assert!(h.sees(".config") && h.sees(".profile"));
    // In view, but after the everyday ones.
    assert!(h.find("Zebra").unwrap().y < h.find(".config").unwrap().y);
    assert!(h.find("z.txt").unwrap().y < h.find(".profile").unwrap().y);
}

#[test]
fn erasing_a_drive_is_not_among_the_everyday_buttons() {
    let t = Tree::new("menu", &["Docs", "Stick"], &["Docs/a.txt"]);
    let mut h = Headless::home(&t.0.join("Docs"), &t.0.join("Stick"));
    assert!(!h.sees("Erase"));
    h.click_on("More");
    assert!(h.sees("Erase a drive…") && h.sees("History"));
}

/// Pictures of the screens a person sees, for looking at: `KEVAT_SHOTS=dir`.
#[test]
#[ignore = "writes pictures, asserts nothing"]
fn shots() {
    let Ok(dir) = std::env::var("KEVAT_SHOTS") else { return };
    let t = Tree::new(
        "Holiday photos",
        &["Album/Summer", "Family", "Scans", "A folder with a really long name that will not fit in the column at all"],
        &["budget 2026.xlsx", "holiday 2.jpg", "holiday 10.jpg", "letter.pdf", "notes.txt"],
    );
    for (name, dark, size, ppp) in
        [("light", false, (820.0, 720.0), 1.0), ("dark", true, (820.0, 720.0), 1.5), ("small", false, (640.0, 600.0), 1.0)]
    {
        for which in [Field::Source, Field::Dest] {
            let mut h = Headless::new(size, ppp);
            h.ui.pending.clear();
            h.ui.dark = dark;
            h.ctx.set_visuals(theme::visuals(&h.ui.palette()));
            h.ui.set_direction(if which == Field::Source { Direction::ToDrive } else { Direction::FromDrive });
            h.ui.browser.show(which, t.0.clone(), Default::default());
            h.frame();
            let side = if which == Field::Source { "from" } else { "to" };
            h.png(&format!("{dir}/{name}-{side}-0.png"));
            h.click_on("Family");
            if which == Field::Source {
                h.mods = Modifiers::COMMAND;
                h.click_on("holiday 2.jpg");
                h.mods = Modifiers::NONE;
            }
            let over = h.find("Scans").unwrap();
            h.move_to(over);
            h.frame();
            h.png(&format!("{dir}/{name}-{side}-1.png"));
            h.click_on(if which == Field::Source { "Choose 2 items" } else { "Copy into" });
            h.png(&format!("{dir}/{name}-{side}-2.png"));
        }
    }
}

/// The main, progress and finish screens, in the states people meet them in.
#[test]
#[ignore = "writes pictures, asserts nothing"]
fn home_shots() {
    let Ok(dir) = std::env::var("KEVAT_SHOTS") else { return };
    let t = Tree::new("shots", &["Holiday photos", "Seagate Backup/Holiday photos"], &[]);
    let from = t.0.join("Holiday photos");
    for i in 0..240 {
        std::fs::write(from.join(format!("IMG_{i:04}.jpg")), vec![i as u8; 400_000]).unwrap();
    }
    for (name, dark, size) in [("light", false, (820.0, 720.0)), ("dark", true, (820.0, 720.0)), ("small", false, (640.0, 600.0))] {
        let to = t.0.join("Seagate Backup");
        let _ = std::fs::remove_dir_all(to.join("Holiday photos"));
        let mut h = Headless::home(&from, &to);
        h.size = (size.0 as usize, size.1 as usize);
        h.ui.dark = dark;
        h.ctx.set_visuals(theme::visuals(&h.ui.palette()));
        h.settle();
        h.png(&format!("{dir}/{name}-1-ready.png"));
        std::fs::create_dir_all(to.join("Holiday photos")).unwrap();
        std::fs::write(to.join("Holiday photos/IMG_0001.jpg"), "older").unwrap();
        h.ui.look_again();
        h.settle();
        h.click_on("Options");
        h.click_on("Move instead of copy");
        h.settle();
        h.png(&format!("{dir}/{name}-2-asked.png"));
        h.ui.mode = Mode::Copy;
        h.ui.verify = false;
        h.ui.options_open = false;
        h.settle();
        h.click_on("WHERE");
        h.png(&format!("{dir}/{name}-3-drives.png"));
        h.key(egui::Key::Escape);
        h.click_on("More");
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(10)); // it fades in
            h.frame();
        }
        h.png(&format!("{dir}/{name}-4-more.png"));
        h.key(egui::Key::Escape);
        h.ui.start();
        h.finish();
        h.png(&format!("{dir}/{name}-6-done.png"));
        // Mid-copy, held still: the figures of a run a third of the way through.
        let s = Arc::new(Shared::default());
        s.files_total.store(8412, Ordering::Relaxed);
        s.files_done.store(2904, Ordering::Relaxed);
        s.bytes_total.store(152_000_000_000, Ordering::Relaxed);
        s.bytes_done.store(53_000_000_000, Ordering::Relaxed);
        s.bytes_fresh.store(53_000_000_000, Ordering::Relaxed);
        *s.current.lock().unwrap() = "IMG_2904.jpg".into();
        h.ui.shared = s;
        h.ui.started = Some(Instant::now() - Duration::from_secs(450));
        h.ui.screen = Screen::Running;
        h.frame();
        h.png(&format!("{dir}/{name}-5-running.png"));
    }
}

/// The website's animation: a real transfer, start to finish, through the real screens.
/// `KEVAT_DEMO=dir` gets the pictures, and `times` with how long each is shown, in ms.
/// The "drive" is a folder, and the website says so.
#[test]
#[ignore = "copies 1.9 GB and writes pictures, asserts nothing"]
fn walkthrough() {
    let Ok(dir) = std::env::var("KEVAT_DEMO") else { return };
    let demo = std::env::temp_dir().join("kevat-demo");
    assert!(!demo.exists(), "{} is in the way", demo.display());
    let t = Tree(demo);
    let mine = t.0.join("My files");
    std::fs::create_dir_all(t.0.join("Backup Drive")).unwrap();
    for d in ["Family Videos", "Holiday Photos", "Recipes"] {
        std::fs::create_dir_all(mine.join(d)).unwrap();
    }
    let mut data = vec![0u8; 7_900_000];
    for i in 0..240usize {
        data.iter_mut().step_by(97).enumerate().for_each(|(k, b)| *b = (k * 31 + i) as u8);
        std::fs::write(mine.join(format!("Holiday Photos/IMG_{:04}.jpg", 2600 + i)), &data).unwrap();
    }
    std::fs::write(mine.join("Budget 2026.xlsx"), &data[..48_000]).unwrap();
    std::fs::write(mine.join("Letter to the bank.pdf"), &data[..210_000]).unwrap();

    let mut times = String::new();
    let mut shot = |h: &Headless, ms: u128| {
        h.png(&format!("{dir}/{:03}.png", times.lines().count()));
        times.push_str(&format!("{ms}\n"));
    };
    drives::PRETEND.with(|p| *p.borrow_mut() = Some(vec![t.0.join("Backup Drive")]));
    let mut h = Headless::new((760.0, 600.0), 2.0);
    h.ui.pending.clear();
    h.settle();
    shot(&h, 1800);
    h.ui.browser.show(Field::Source, mine.clone(), Default::default());
    h.settle();
    shot(&h, 1300);
    h.click_on("Holiday Photos");
    shot(&h, 800);
    h.mods = Modifiers::COMMAND;
    h.click_on("Budget 2026.xlsx");
    shot(&h, 700);
    h.click_on("Letter to the bank.pdf");
    h.mods = Modifiers::NONE;
    shot(&h, 1300);
    h.click_on("Choose 3 items");
    h.settle();
    h.move_to(Pos2::ZERO);
    h.frame();
    shot(&h, 2600);
    h.click_on("Copy now");
    h.move_to(Pos2::ZERO);
    let mut last = Instant::now();
    while !matches!(h.ui.screen, Screen::Done) {
        std::thread::sleep(Duration::from_millis(100));
        h.frame();
        if matches!(h.ui.screen, Screen::Running) {
            shot(&h, last.elapsed().as_millis());
            last = Instant::now();
        }
    }
    h.frame();
    h.frame();
    assert!(h.sees("Copied"));
    shot(&h, 4000);
    std::fs::write(format!("{dir}/times"), times).unwrap();
}

/// `KEVAT_SHOTS=dir cargo test --release --features gui -- --ignored frame_cost --nocapture`
#[test]
#[ignore = "a measurement, not an assertion"]
fn frame_cost() {
    let base = std::env::temp_dir().join(format!("kevat-frames-{}", std::process::id()));
    for n in [50usize, 5000] {
        let d = base.join(format!("n{n}"));
        std::fs::create_dir_all(&d).unwrap();
        for i in 0..n {
            if i % 25 == 0 {
                std::fs::create_dir_all(d.join(format!("Folder number {i:05}"))).unwrap();
            } else {
                std::fs::write(d.join(format!("IMG_{i:05} holiday picture.jpg")), b"x").unwrap();
            }
        }
        for ppp in [1.0f32, 2.0] {
            let mut h = Headless::new((820.0, 720.0), ppp);
            h.ui.pending.clear();
            h.ui.browser.show(Field::Source, d.clone(), Default::default());
            for _ in 0..5 {
                h.frame();
            }
            let mut c = Vec::new();
            for i in 0..40 {
                h.move_to(egui::pos2(300.0 + (i % 7) as f32, 330.0 + i as f32 * 6.0));
                c.push(h.frame());
            }
            c.sort_by_key(|c| c.total());
            let (m, w) = (c[c.len() / 2], c[c.len() - 1]);
            println!(
                "picker {n:>5} entries @{ppp}x: median {:6.2} ms (ui {:5.2}, paint {:5.2}) worst {:6.2} ms",
                m.total().as_secs_f64() * 1e3, m.run.as_secs_f64() * 1e3,
                m.paint.as_secs_f64() * 1e3, w.total().as_secs_f64() * 1e3
            );
            if let Ok(dir) = std::env::var("KEVAT_SHOTS") {
                h.png(&format!("{dir}/picker-{n}-{ppp}x.png"));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&base);
}
