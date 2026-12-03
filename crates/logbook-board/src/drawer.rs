//! The drawer: what is recording now (with its clock, level meter, Stop
//! and Mark), who else has the mic, the transcript being made, and the
//! recordings and transcripts on disk, and what voxtype kept of your
//! dictation. Four tabs: Now, Recordings, Transcripts, Dictations.

use crate::anim::{Motion, Spring};
use crate::meter::Meter;
use crate::stage::Stage;
use bar_anchor::outside::Outside;
use bar_anchor::Anchor;
use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk4_layer_shell::{Edge as LsEdge, Layer, LayerShell};
use logbook_core::config::Config;
use logbook_core::model::{
    Dictated, Dictation, Job, JobState, Kind, Lamp, Recording, Snapshot, Transcript,
};
use logbook_core::protocol::{Event, Request, What};
use logbook_core::time::{clock, length, when};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

pub enum Msg {
    /// Another app's drawer opened: close this one.
    OtherDrawerOpened,
    Event(Event),
    /// The daemon went away.
    Disconnected,
    /// Something the user asked for did not work.
    Problem(String),
    /// The program was replaced and its daemon went away.
    Quit,
    /// A watched stylesheet or the config changed.
    Restyle,
}

const MIC: &str = "\u{f036c}";
const PEOPLE: &str = "\u{f0849}";
const SCREEN: &str = "\u{f0379}";
const COPY: &str = "\u{f018f}";
const FOLDER: &str = "\u{f0770}";
const STOP: &str = "\u{f04db}";
const FLAG: &str = "\u{f023b}";
const PLAY: &str = "\u{f040a}";
const DOC: &str = "\u{f0219}";
const RETRY: &str = "\u{f0450}";
const CLOSE: &str = "\u{f0156}";
const KEYBOARD: &str = "\u{f030c}";
const PAUSE: &str = "\u{f03e4}";
const RESUME: &str = "\u{f040a}";
const SEARCH: &str = "\u{f0349}";

const TABS: [&str; 4] = ["Now", "Recordings", "Transcripts", "Dictations"];

fn label(text: &str, classes: &[&str]) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.0);
    for c in classes {
        l.add_css_class(c);
    }
    l
}

fn button(glyph: &str, text: &str, classes: &[&str]) -> gtk::Button {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    if !glyph.is_empty() {
        row.append(&label(glyph, &["glyph"]));
    }
    row.append(&label(text, &[]));
    let b = gtk::Button::new();
    b.set_child(Some(&row));
    b.set_focus_on_click(false);
    for c in classes {
        b.add_css_class(c);
    }
    b
}

/// A card's heading, with a word on its right. The one that may run long
/// gives way, so the panel keeps its width: the left one, or a right one
/// with a lot to say (what a transcript waits behind).
fn lab_row(left: &str, right: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let l = label(&left.to_uppercase(), &["t-label"]);
    let r = label(&right.to_uppercase(), &["t-label"]);
    let long = right.chars().count() > 24;
    let gives = if long { &r } else { &l };
    gives.set_hexpand(true);
    gives.set_ellipsize(gtk::pango::EllipsizeMode::End);
    row.append(&l);
    if !right.is_empty() {
        if long {
            r.set_xalign(1.0);
            r.set_tooltip_text(Some(right));
        }
        row.append(&r);
    }
    row
}

fn card(classes: &[&str]) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 7);
    b.add_css_class("card");
    for c in classes {
        b.add_css_class(c);
    }
    b
}

fn clear(b: &gtk::Box) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}

/// The `logbook` binary: next to the drawer, else on PATH.
fn logbook_bin() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("logbook")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("logbook"))
}

/// Starts a program and reaps it. The error is worth showing: what the user
/// pressed did nothing.
fn run(program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Result<(), String> {
    let name = program.as_ref().to_string_lossy().into_owned();
    let mut c = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run {name}: {e}"))?;
    std::thread::spawn(move || {
        let _ = c.wait();
    });
    Ok(())
}

/// Puts a file's text on the clipboard.
fn copy_file(path: &str) -> Result<(), String> {
    use std::io::Write;
    let text = std::fs::read(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let mut c = std::process::Command::new("wl-copy")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run wl-copy: {e}"))?;
    if let Some(mut i) = c.stdin.take() {
        let _ = i.write_all(&text);
    }
    match c.wait() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("nothing was copied: wl-copy exited with {s}")),
        Err(e) => Err(format!("wl-copy: {e}")),
    }
}

/// What the Now card is built from. A part missing here is a card that
/// keeps saying what was true before.
fn live_sig(s: &Snapshot) -> String {
    format!(
        "{:?}|{:?}|{:?}|{:?}|{}|{}|{}",
        s.meeting
            .as_ref()
            .map(|m| (&m.dir, m.chunk, &m.marks, &m.source, m.stopping)),
        s.screen.as_ref().map(|x| (&x.path, x.phase)),
        s.saving.iter().map(|x| &x.path).collect::<Vec<_>>(),
        s.dictation,
        s.dnd_held,
        s.others().next().is_some(),
        s.mic_known
    )
}

fn find_monitor(name: &str) -> Option<gdk::Monitor> {
    let display = gdk::Display::default()?;
    let list = display.monitors();
    (0..list.n_items())
        .filter_map(|i| list.item(i).and_downcast::<gdk::Monitor>())
        .find(|m| m.connector().is_some_and(|c| c == name))
}

fn set_state_class(w: &impl IsA<gtk::Widget>, state: &str) {
    for c in [
        "recording",
        "dictating",
        "processing",
        "transcribing",
        "mic",
        "off",
    ] {
        w.remove_css_class(c);
    }
    w.add_css_class(state);
}

fn file_name(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn plural(n: u32, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

/// A label that shows the time since `since`, kept current by the tick.
struct Clock {
    label: gtk::Label,
    since: f64,
}

pub struct Drawer {
    window: gtk::ApplicationWindow,
    /// Closes the drawer on an outside press, which still lands. Only a
    /// layer surface has one.
    outside: Option<Rc<Outside>>,
    panel: gtk::Box,
    stage: Stage,
    spring: Spring,
    visible: Cell<bool>,
    snap: RefCell<Option<Snapshot>>,
    cfg: RefCell<Config>,
    /// The daemon's clock minus ours, so clocks match the bar's.
    skew: Cell<f64>,

    lamp: gtk::Label,
    sub: gtk::Label,
    chip: gtk::Label,
    notice: gtk::Label,
    tabs: Vec<gtk::ToggleButton>,
    pages: gtk::Stack,
    tab: Cell<usize>,

    live: gtk::Box,
    others: gtk::Box,
    work: gtk::Box,
    recent: gtk::Box,
    recordings: gtk::Box,
    transcripts: gtk::Box,
    dictations: gtk::Box,
    /// What each part was last built from, so a snapshot that only moves
    /// the clock does not rebuild it.
    sigs: RefCell<[String; 7]>,
    clocks: RefCell<Vec<Clock>>,
    meter: Meter,
    meter_path: RefCell<Option<String>>,
    eta: RefCell<Option<(gtk::Label, Job)>>,
    /// The daemon answers.
    online: Cell<bool>,
    /// What the user last asked for that did not work, until the drawer
    /// closes.
    failed: RefCell<Option<String>>,
    /// The key held down, so its repeats do not start and stop recordings.
    held: Cell<Option<gdk::Key>>,
    /// The clocks' timer, while the drawer is open.
    ticking: RefCell<Option<glib::SourceId>>,
    app: gtk::Application,
    tx: async_channel::Sender<Msg>,
}

impl Drawer {
    pub fn new(app: &gtk::Application, tx: async_channel::Sender<Msg>, layer: bool) -> Rc<Drawer> {
        let (cfg, _) = Config::load();
        let window = gtk::ApplicationWindow::new(app);
        window.add_css_class("logbook");
        window.set_decorated(false);
        window.set_title(Some("Logbook"));
        // Without layer-shell (another backend, `--render`) it is a plain
        // window.
        if layer {
            window.init_layer_shell();
            window.set_layer(Layer::Overlay);
            window.set_namespace(Some("logbook"));
            for e in [LsEdge::Top, LsEdge::Bottom, LsEdge::Left, LsEdge::Right] {
                window.set_anchor(e, true);
            }
            window.set_exclusive_zone(0);
        } else {
            window.set_default_size(cfg.drawer.width as i32 + 80, 760);
        }

        // ---- header
        let lamp = label("\u{25cf}", &["lamp", "off"]);
        lamp.set_valign(gtk::Align::Center);
        let brand = label("LOGBOOK", &["brand"]);
        let sub = label("", &["sub"]);
        sub.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let who = gtk::Box::new(gtk::Orientation::Vertical, 0);
        who.append(&brand);
        who.append(&sub);
        who.set_hexpand(true);
        let chip = label("off air", &["chip", "off"]);
        chip.set_valign(gtk::Align::Center);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        header.append(&lamp);
        header.append(&who);
        header.append(&chip);

        let notice = label("", &["notice"]);
        notice.set_wrap(true);
        notice.set_visible(false);

        // ---- tabs
        let tabbar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        tabbar.add_css_class("tabs");
        let mut tabs: Vec<gtk::ToggleButton> = vec![];
        for (i, name) in TABS.iter().enumerate() {
            let t = gtk::ToggleButton::with_label(name);
            t.set_focus_on_click(false);
            if let Some(first) = tabs.first() {
                t.set_group(Some(first));
            }
            t.set_active(i == 0);
            tabbar.append(&t);
            tabs.push(t);
        }

        // ---- pages
        let live = gtk::Box::new(gtk::Orientation::Vertical, 10);
        let others = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let work = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let recent = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let now_page = gtk::Box::new(gtk::Orientation::Vertical, 10);
        now_page.append(&live);
        now_page.append(&others);
        now_page.append(&work);
        now_page.append(&recent);

        let recordings = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let transcripts = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let dictations = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let scroll = |child: &gtk::Box| {
            let s = gtk::ScrolledWindow::new();
            s.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
            s.set_propagate_natural_height(true);
            s.set_max_content_height(460);
            s.set_child(Some(child));
            s
        };
        let pages = gtk::Stack::new();
        pages.set_vhomogeneous(false);
        pages.set_interpolate_size(true);
        pages.set_transition_type(gtk::StackTransitionType::Crossfade);
        pages.set_transition_duration(140);
        pages.add_named(&scroll(&now_page), Some("0"));
        pages.add_named(&scroll(&recordings), Some("1"));
        pages.add_named(&scroll(&transcripts), Some("2"));
        pages.add_named(&scroll(&dictations), Some("3"));

        let foot = label(
            "1-4 tabs \u{b7} r record meeting \u{b7} m mark \u{b7} s screen \u{b7} Esc close",
            &["foot"],
        );

        let panel = gtk::Box::new(gtk::Orientation::Vertical, 12);
        panel.add_css_class("panel");
        panel.append(&header);
        panel.append(&notice);
        panel.append(&tabbar);
        panel.append(&pages);
        panel.append(&foot);

        let spring = Spring::new(&panel, Motion::PANEL);
        let stage = Stage::new(
            &spring,
            cfg.drawer.width,
            cfg.drawer.max_height,
            cfg.drawer.gap,
        );
        window.set_child(Some(&stage));

        let outside = layer.then(|| Outside::new(&window, "logbook"));
        let d = Rc::new(Drawer {
            window,
            outside,
            panel: panel.clone(),
            stage,
            spring,
            visible: Cell::new(false),
            snap: RefCell::new(None),
            cfg: RefCell::new(cfg),
            skew: Cell::new(0.0),
            lamp,
            sub,
            chip,
            notice,
            tabs,
            pages,
            tab: Cell::new(0),
            live,
            others,
            work,
            recent,
            recordings,
            transcripts,
            dictations,
            sigs: RefCell::new(Default::default()),
            clocks: RefCell::new(vec![]),
            meter: Meter::new(),
            meter_path: RefCell::new(None),
            eta: RefCell::new(None),
            online: Cell::new(false),
            failed: RefCell::new(None),
            held: Cell::new(None),
            ticking: RefCell::new(None),
            app: app.clone(),
            tx,
        });
        d.connect();
        d
    }

    fn connect(self: &Rc<Self>) {
        {
            let w = Rc::downgrade(self);
            self.stage.connect_outside(move || {
                if let Some(d) = w.upgrade() {
                    d.hide();
                }
            });
            if let Some(outside) = &self.outside {
                let w = Rc::downgrade(self);
                outside.connect(move || {
                    if let Some(d) = w.upgrade() {
                        d.hide();
                    }
                });
            }
            let w = Rc::downgrade(self);
            self.stage.connect_placed(move |(x, y)| {
                if let Some(d) = w.upgrade() {
                    d.spring.set_origin(x, y);
                    if let Some(o) = &d.outside {
                        o.placed(d.stage.rect());
                    }
                }
            });
        }
        for (i, t) in self.tabs.iter().enumerate() {
            let w = Rc::downgrade(self);
            t.connect_toggled(move |t| {
                if t.is_active() {
                    if let Some(d) = w.upgrade() {
                        d.select(i);
                    }
                }
            });
        }
        {
            let keys = gtk::EventControllerKey::new();
            let w = Rc::downgrade(self);
            keys.connect_key_pressed(move |_, key, _, _| {
                let Some(d) = w.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let repeat = d.held.replace(Some(key)) == Some(key);
                if repeat && matches!(key, gdk::Key::r | gdk::Key::m | gdk::Key::s) {
                    return glib::Propagation::Stop;
                }
                d.key(key)
            });
            let w = Rc::downgrade(self);
            keys.connect_key_released(move |_, _, _, _| {
                if let Some(d) = w.upgrade() {
                    d.held.set(None);
                }
            });
            self.window.add_controller(keys);
        }
    }

    /// Moves the clocks and the level meter between snapshots, while the
    /// drawer is open.
    fn start_ticking(self: &Rc<Self>) {
        if self.ticking.borrow().is_some() {
            return;
        }
        let w = Rc::downgrade(self);
        let id = glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(d) = w.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !d.visible.get() {
                d.ticking.borrow_mut().take();
                return glib::ControlFlow::Break;
            }
            d.tick();
            glib::ControlFlow::Continue
        });
        *self.ticking.borrow_mut() = Some(id);
    }

    /// Asks the daemon for something, and shows why it did not work.
    fn ask(&self, req: Request) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let said = match logbook_core::protocol::request(&req) {
                Ok(r) => r.error,
                Err(e) => Some(format!("{e:#}")),
            };
            if let Some(e) = said {
                let _ = tx.send_blocking(Msg::Problem(e));
            }
        });
    }

    /// Tells the daemon something it need not answer.
    fn tell(&self, req: Request) {
        std::thread::spawn(move || {
            let _ = logbook_core::protocol::request(&req);
        });
    }

    /// Starts a program, and shows why it did not start.
    fn launch(&self, program: impl AsRef<std::ffi::OsStr>, args: &[&str]) {
        if let Err(e) = run(program, args) {
            let _ = self.tx.send_blocking(Msg::Problem(e));
        }
    }

    /// Copies a transcript, off the main thread.
    fn copy(&self, path: &str) {
        let (tx, path) = (self.tx.clone(), path.to_string());
        std::thread::spawn(move || {
            if let Err(e) = copy_file(&path) {
                let _ = tx.send_blocking(Msg::Problem(e));
            }
        });
    }

    /// Runs a `voxtype history` command that changes whether or how history
    /// is kept, then asks the daemon to read voxtype's history again: those
    /// commands write voxtype's config, not the day files the daemon
    /// watches.
    fn history_then_rescan(&self, args: &[&str]) {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let r = std::process::Command::new("voxtype")
                .arg("history")
                .args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let said = match r {
                Ok(s) if s.success() => None,
                Ok(s) => Some(format!("voxtype history {}: {s}", args.join(" "))),
                Err(e) => Some(format!("cannot run voxtype: {e}")),
            };
            if let Some(e) = said {
                let _ = tx.send_blocking(Msg::Problem(e));
            }
            let _ = logbook_core::protocol::request(&Request::Rescan);
        });
    }

    /// Opens on the given tab, waits for the daemon's snapshot and the
    /// open animation, writes the panel to a PNG and quits. A development
    /// aid: run it under `GDK_BACKEND=broadway` to see the drawer without a
    /// compositor.
    pub fn render_to(self: &Rc<Self>, path: PathBuf, tab: usize, app: gtk::Application) {
        // Nothing draws a headless display, so its frame clock never ticks
        // and any animation would stay at its first frame.
        if let Some(s) = gtk::Settings::default() {
            s.set_gtk_enable_animations(false);
        }
        let w = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(600), move || {
            let Some(d) = w.upgrade() else { return };
            d.show(None);
            // Switching pages makes GTK produce the panel's first frame,
            // which a headless display would otherwise never ask for.
            d.select((tab + 1) % TABS.len());
            d.select(tab);
            let tries = Rc::new(Cell::new(0u32));
            let w = Rc::downgrade(&d);
            glib::timeout_add_local(Duration::from_millis(400), move || {
                let Some(d) = w.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                d.spring.settle();
                let p = gtk::WidgetPaintable::new(Some(&d.panel));
                let (pw, ph) = (d.panel.width() as f64, d.panel.height() as f64);
                let snap = gtk::Snapshot::new();
                p.snapshot(&snap, pw, ph);
                // The first frames of a headless display can come back
                // empty; try again for a few seconds.
                let Some(node) = snap.to_node() else {
                    tries.set(tries.get() + 1);
                    if tries.get() < 15 {
                        d.window.queue_draw();
                        return glib::ControlFlow::Continue;
                    }
                    eprintln!("logbook-board: could not render the panel: nothing to draw");
                    app.quit();
                    return glib::ControlFlow::Break;
                };
                // A Cairo renderer needs no surface, so this works on any
                // backend.
                let r = gtk::gsk::CairoRenderer::new();
                let saved = r
                    .realize(None::<&gdk::Surface>)
                    .map_err(|e| e.to_string())
                    .and_then(|_| {
                        let t = r.render_texture(node, None);
                        r.unrealize();
                        t.save_to_png(&path).map_err(|e| e.to_string())
                    });
                match saved {
                    Ok(()) => eprintln!("logbook-board: wrote {}", path.display()),
                    Err(e) => eprintln!("logbook-board: could not render the panel: {e}"),
                }
                app.quit();
                glib::ControlFlow::Break
            });
        });
    }

    fn select(&self, i: usize) {
        self.tab.set(i);
        if let Some(t) = self.tabs.get(i) {
            if !t.is_active() {
                t.set_active(true);
            }
        }
        self.pages.set_visible_child_name(&i.to_string());
    }

    pub fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::OtherDrawerOpened => self.hide(),
            Msg::Event(Event::Snapshot { snapshot }) => {
                self.skew.set(snapshot.now - logbook_core::now());
                *self.snap.borrow_mut() = Some(*snapshot);
                if !self.online.replace(true) && self.visible.get() {
                    // A daemon that came back has not scanned for us yet.
                    self.tell(Request::BoardVisible { visible: true });
                }
                if self.visible.get() {
                    self.render();
                }
            }
            Msg::Disconnected => {
                self.online.set(false);
                // Nothing it said still holds: its recorders went with it.
                *self.snap.borrow_mut() = None;
                if self.visible.get() {
                    self.render();
                }
            }
            Msg::Problem(e) => {
                *self.failed.borrow_mut() = Some(e);
                if self.visible.get() {
                    self.render();
                }
            }
            Msg::Quit => self.app.quit(),
            Msg::Event(Event::Show { anchor }) => self.show(anchor),
            Msg::Event(Event::Toggle { anchor }) => {
                if self.visible.get() {
                    self.hide();
                } else if !self.swallow_toggle() {
                    self.show(anchor);
                }
            }
            Msg::Event(Event::Hide) => self.hide(),
            Msg::Restyle => {
                crate::linux::apply_styles();
                let (cfg, _) = Config::load();
                self.stage
                    .set_geometry(cfg.drawer.width, cfg.drawer.max_height, cfg.drawer.gap);
                *self.cfg.borrow_mut() = cfg;
                *self.sigs.borrow_mut() = Default::default();
                if self.visible.get() {
                    self.render();
                }
            }
        }
    }

    fn key(self: &Rc<Self>, key: gdk::Key) -> glib::Propagation {
        let snap = self.snap.borrow().clone();
        match key {
            gdk::Key::Escape => self.hide(),
            gdk::Key::_1 | gdk::Key::KP_1 => self.select(0),
            gdk::Key::_2 | gdk::Key::KP_2 => self.select(1),
            gdk::Key::_3 | gdk::Key::KP_3 => self.select(2),
            gdk::Key::_4 | gdk::Key::KP_4 => self.select(3),
            gdk::Key::Tab => self.select((self.tab.get() + 1) % TABS.len()),
            gdk::Key::ISO_Left_Tab => self.select((self.tab.get() + TABS.len() - 1) % TABS.len()),
            gdk::Key::r => {
                if snap.as_ref().is_some_and(|s| s.meeting.is_some()) {
                    self.ask(Request::Stop {
                        what: Some(What::Meeting),
                    });
                } else {
                    self.ask(Request::Start {
                        what: What::Meeting,
                        geometry: None,
                    });
                }
            }
            gdk::Key::m => self.ask(Request::Mark),
            gdk::Key::s => {
                if snap.as_ref().is_some_and(|s| s.screen.is_some()) {
                    self.ask(Request::Stop {
                        what: Some(What::Screen),
                    });
                } else {
                    self.record_screen();
                }
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    fn show(self: &Rc<Self>, anchor: Option<Anchor>) {
        if let Some(o) = &self.outside {
            o.opened();
        }
        if let Some(name) = anchor.as_ref().and_then(|a| a.monitor.clone()) {
            if let Some(m) = find_monitor(&name) {
                self.window.set_monitor(Some(&m));
            }
        }
        self.stage.set_anchor(anchor);
        let was_visible = self.visible.replace(true);
        if !was_visible {
            self.held.set(None);
            self.failed.borrow_mut().take();
            self.start_ticking();
            bar_anchor::drawers::opened("logbook");
            self.select(0);
        }
        self.render();
        self.window.set_visible(true);
        self.window.present();
        if !was_visible {
            self.spring.play_in(0);
            self.tell(Request::BoardVisible { visible: true });
        }
    }

    /// Whether a toggle is the rest of the click on the bar icon that closed
    /// the drawer.
    fn swallow_toggle(&self) -> bool {
        self.outside.as_ref().is_some_and(|o| o.swallow_toggle())
    }

    fn hide(self: &Rc<Self>) {
        if !self.visible.replace(false) {
            return;
        }
        if let Some(o) = &self.outside {
            o.closing();
        }
        let w = Rc::downgrade(self);
        self.spring.play_out(move || {
            if let Some(d) = w.upgrade() {
                if !d.visible.get() {
                    d.window.set_visible(false);
                }
            }
        });
        self.tell(Request::BoardVisible { visible: false });
    }

    /// slurp needs the screen: close first, then let `logbook start
    /// screen` ask for the region.
    fn record_screen(self: &Rc<Self>) {
        self.hide();
        glib::timeout_add_local_once(Duration::from_millis(350), || {
            // It says itself, in a notification, why it did not start.
            let _ = run(logbook_bin(), &["start", "screen"]);
        });
    }

    fn dictate(self: &Rc<Self>) {
        self.hide();
        self.launch("voxtype", &["record", "toggle"]);
    }

    fn now(&self) -> f64 {
        logbook_core::now() + self.skew.get()
    }

    fn tick(&self) {
        let t = self.now();
        for c in self.clocks.borrow().iter() {
            c.label.set_label(&clock(t - c.since));
        }
        if let Some((l, j)) = self.eta.borrow().as_ref() {
            l.set_label(&match j.eta(t) {
                Some(s) if s >= 60.0 => format!("~{} min left", (s / 60.0).round() as u64),
                Some(_) => "under a minute left".into(),
                None => String::new(),
            });
        }
        let path = self.meter_path.borrow().clone();
        match path {
            Some(p) => self
                .meter
                .push(logbook_core::media::tail_level(Path::new(&p), 0.1).unwrap_or(0.0)),
            None => self.meter.clear(),
        }
    }

    fn bind(self: &Rc<Self>, b: &gtk::Button, f: impl Fn(&Rc<Drawer>) + 'static) {
        let w = Rc::downgrade(self);
        b.connect_clicked(move |_| {
            if let Some(d) = w.upgrade() {
                f(&d);
            }
        });
    }

    fn render(self: &Rc<Self>) {
        let snap = self.snap.borrow().clone();
        let Some(s) = snap else {
            self.render_offline();
            return;
        };
        let said = self
            .failed
            .borrow()
            .clone()
            .or_else(|| {
                s.config_error
                    .as_ref()
                    .map(|e| format!("Config problem, so it was not read: {e}"))
            })
            .or_else(|| s.problem.clone());
        self.notice.set_label(said.as_deref().unwrap_or(""));
        self.notice.set_visible(said.is_some());
        let state = s.lamp.as_str();
        set_state_class(&self.lamp, state);
        set_state_class(&self.chip, state);
        self.chip.set_label(match s.lamp {
            Lamp::Recording => "on air",
            Lamp::Dictating => "listening",
            Lamp::Processing => "saving",
            Lamp::Transcribing => "transcribing",
            Lamp::Mic => "mic in use",
            Lamp::Off => "off air",
        });
        let t = self.now();
        let today = s
            .recordings
            .iter()
            .filter(|r| when(r.started, t).starts_with("today"))
            .count() as u32;
        let cfg = self.cfg.borrow().clone();
        self.sub.set_label(&format!(
            "{} today \u{b7} {}",
            plural(today, "recording"),
            logbook_core::paths::tilde(&cfg.meeting_dir())
                .rsplit_once('/')
                .map(|(a, _)| a.to_string())
                .unwrap_or_else(|| "~".into())
        ));

        self.render_live(&s);
        self.render_others(&s);
        self.render_work(&s);
        self.render_recent(&s);
        self.render_recordings(&s);
        self.render_transcripts(&s);
        self.render_dictations(&s);
        self.tick();
    }

    /// No daemon: nothing records, and nothing here is known.
    fn render_offline(self: &Rc<Self>) {
        self.sub.set_label("waiting for the daemon");
        set_state_class(&self.lamp, "off");
        set_state_class(&self.chip, "off");
        self.chip.set_label("offline");
        self.notice.set_visible(false);
        // Every part is built again from the next snapshot.
        *self.sigs.borrow_mut() = Default::default();
        self.clocks.borrow_mut().clear();
        *self.meter_path.borrow_mut() = None;
        *self.eta.borrow_mut() = None;
        for b in [
            &self.live,
            &self.others,
            &self.work,
            &self.recent,
            &self.recordings,
            &self.transcripts,
            &self.dictations,
        ] {
            clear(b);
        }
        let c = card(&["live"]);
        c.append(&lab_row("Offline", ""));
        let t = label(
            "The Logbook daemon is not running, so nothing is being recorded and who has the mic is unknown.",
            &[],
        );
        t.set_wrap(true);
        c.append(&t);
        self.live.append(&c);
        self.tick();
    }

    fn render_live(self: &Rc<Self>, s: &Snapshot) {
        let sig = live_sig(s);
        if self.sigs.borrow()[0] == sig {
            return;
        }
        self.sigs.borrow_mut()[0] = sig;
        clear(&self.live);
        let mut clocks = vec![];
        *self.meter_path.borrow_mut() = None;

        if let Some(m) = &s.meeting {
            let c = card(&["live", "rec"]);
            c.append(&lab_row(
                &format!("Meeting \u{b7} chunk {} \u{b7} {}", m.chunk, m.source),
                if m.stopping {
                    "stopping"
                } else if s.dnd_held {
                    "dnd on"
                } else {
                    ""
                },
            ));
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            let big = label(&clock(self.now() - m.started), &["big", "rec"]);
            big.set_hexpand(true);
            clocks.push(Clock {
                label: big.clone(),
                since: m.started,
            });
            row.append(&big);
            if let Some(p) = self.meter.area.parent() {
                if let Ok(b) = p.downcast::<gtk::Box>() {
                    b.remove(&self.meter.area);
                }
            }
            row.append(&self.meter.area);
            *self.meter_path.borrow_mut() = Some(m.chunk_path.clone());
            c.append(&row);
            if let Some(last) = m.marks.last() {
                c.append(&label(
                    &format!(
                        "{} \u{b7} last at {}",
                        plural(m.marks.len() as u32, "mark"),
                        clock(*last)
                    ),
                    &["dim"],
                ));
            }
            let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            btns.add_css_class("btns");
            let stop = button(STOP, "Stop", &["danger"]);
            self.bind(&stop, |d| {
                d.ask(Request::Stop {
                    what: Some(What::Meeting),
                })
            });
            let mark = button(FLAG, "Mark", &[]);
            mark.set_tooltip_text(Some("A heading in the transcript at this moment (m)"));
            self.bind(&mark, |d| d.ask(Request::Mark));
            for b in [&stop, &mark] {
                b.set_sensitive(!m.stopping);
                btns.append(b);
            }
            c.append(&btns);
            self.live.append(&c);
        }
        if let Some(x) = &s.screen {
            let c = card(&["live", "rec"]);
            c.append(&lab_row(
                &format!("Screen \u{b7} {}", x.geometry),
                if s.dnd_held { "dnd on" } else { "" },
            ));
            let big = label(&clock(self.now() - x.started), &["big", "rec"]);
            clocks.push(Clock {
                label: big.clone(),
                since: x.started,
            });
            c.append(&big);
            let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            btns.add_css_class("btns");
            let stop = button(STOP, "Stop", &["danger"]);
            self.bind(&stop, |d| {
                d.ask(Request::Stop {
                    what: Some(What::Screen),
                })
            });
            btns.append(&stop);
            c.append(&btns);
            self.live.append(&c);
        }
        for x in &s.saving {
            let c = card(&["live", "busy"]);
            c.append(&lab_row("Screen \u{b7} saving", "loudness pass"));
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let sp = gtk::Spinner::new();
            sp.start();
            row.append(&sp);
            row.append(&label(&file_name(&x.path), &[]));
            c.append(&row);
            self.live.append(&c);
        }
        if matches!(s.dictation, Dictation::Recording | Dictation::Transcribing) {
            let c = card(&["live", "rec"]);
            let typing = s.dictation == Dictation::Transcribing;
            c.append(&lab_row(
                "Dictation \u{b7} voxtype",
                if typing { "typing" } else { "listening" },
            ));
            c.append(&label(
                if typing {
                    "Typing out what you said\u{2026}"
                } else {
                    "Release the key, or press Stop, to type it."
                },
                &["dim"],
            ));
            if !typing {
                let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                btns.add_css_class("btns");
                let stop = button(STOP, "Stop", &["danger"]);
                self.bind(&stop, |d| d.launch("voxtype", &["record", "stop"]));
                btns.append(&stop);
                c.append(&btns);
            }
            self.live.append(&c);
        }
        let idle = s.meeting.is_none()
            && s.screen.is_none()
            && !matches!(s.dictation, Dictation::Recording | Dictation::Transcribing);
        if idle {
            let c = card(&["live"]);
            c.append(&lab_row(
                "Mic",
                if s.others().next().is_some() {
                    "in use"
                } else {
                    "closed"
                },
            ));
            let text = if s.others().next().is_some() {
                "Logbook is not recording."
            } else if s.mic_known {
                "Nothing is listening. No app has the mic open."
            } else {
                "Logbook is not recording. (PipeWire is not answering, so other apps are unknown.)"
            };
            let t = label(text, &[]);
            t.set_wrap(true);
            c.append(&t);
            let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            btns.add_css_class("btns");
            let meet = button(PEOPLE, "Record meeting", &["primary"]);
            self.bind(&meet, |d| {
                d.ask(Request::Start {
                    what: What::Meeting,
                    geometry: None,
                })
            });
            let screen = button(SCREEN, "Record screen", &[]);
            self.bind(&screen, |d| d.record_screen());
            btns.append(&meet);
            btns.append(&screen);
            if s.dictation != Dictation::Stopped {
                let dict = button(MIC, "Dictate", &[]);
                self.bind(&dict, |d| d.dictate());
                btns.append(&dict);
            }
            c.append(&btns);
            self.live.append(&c);
        }
        *self.clocks.borrow_mut() = clocks;
    }

    fn render_others(&self, s: &Snapshot) {
        let others: Vec<_> = s.others().collect();
        let sig = format!("{others:?}");
        if self.sigs.borrow()[1] == sig {
            return;
        }
        self.sigs.borrow_mut()[1] = sig;
        clear(&self.others);
        self.others.set_visible(!others.is_empty());
        if others.is_empty() {
            return;
        }
        let c = card(&["others"]);
        let names: Vec<&str> = others.iter().map(|u| u.name.as_str()).collect();
        c.append(&lab_row("Also using the mic", &names.join(" \u{b7} ")));
        for u in others {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&label(MIC, &["glyph", "mic"]));
            let name = if u.app.is_empty() || u.app.eq_ignore_ascii_case(&u.name) {
                u.name.clone()
            } else {
                format!("{} ({})", u.name, u.app)
            };
            let l = label(&name, &[]);
            l.set_hexpand(true);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            row.append(&l);
            let src = label(&u.source, &["dim"]);
            src.set_ellipsize(gtk::pango::EllipsizeMode::End);
            row.append(&src);
            c.append(&row);
        }
        self.others.append(&c);
    }

    fn render_work(self: &Rc<Self>, s: &Snapshot) {
        let job = s.running_job().cloned();
        let queued = s
            .jobs
            .iter()
            .filter(|j| j.state == JobState::Queued)
            .count();
        let sig = format!("{job:?}|{queued}");
        if self.sigs.borrow()[2] == sig {
            return;
        }
        self.sigs.borrow_mut()[2] = sig;
        clear(&self.work);
        *self.eta.borrow_mut() = None;
        self.work.set_visible(job.is_some());
        let Some(j) = job else {
            return;
        };
        let c = card(&["busy"]);
        let runner = match j.runner.as_deref() {
            Some("switchyard") => "switchyard",
            Some(_) => "lowprio",
            None => "starting",
        };
        let name = s
            .recordings
            .iter()
            .find(|r| r.path == j.dir)
            .map(|r| when(r.started, self.now()))
            .unwrap_or_else(|| file_name(&j.dir));
        c.append(&lab_row(
            &format!("Transcribing \u{b7} meeting {name}"),
            runner,
        ));
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let what = if j.total > 0 {
            format!("Piece {} of {}", (j.done + 1).min(j.total), j.total)
        } else {
            "Starting".into()
        };
        let w = label(&what, &[]);
        w.set_hexpand(true);
        row.append(&w);
        let eta = label("", &["busy-text"]);
        row.append(&eta);
        c.append(&row);
        let bar = gtk::ProgressBar::new();
        bar.set_fraction(j.fraction());
        bar.add_css_class("prog");
        c.append(&bar);
        if let Some(b) = &j.behind {
            c.append(&lab_row("Queued behind", b));
        }
        if queued > 0 {
            c.append(&label(
                &format!("{} more waiting", plural(queued as u32, "meeting")),
                &["dim"],
            ));
        }
        *self.eta.borrow_mut() = Some((eta, j));
        self.work.append(&c);
    }

    /// One recording as a row with its buttons.
    fn row(self: &Rc<Self>, r: &Recording, now: f64) -> gtk::Box {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.add_css_class("item");
        let (glyph, kind) = match r.kind {
            Kind::Meeting => (PEOPLE, "Meeting"),
            Kind::Screen => (SCREEN, "Screen"),
        };
        row.append(&label(glyph, &["glyph", "kind"]));
        let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text.set_hexpand(true);
        let title = label(
            &format!("{kind} \u{b7} {}", when(r.started, now)),
            &["title"],
        );
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        text.append(&title);
        let mut sub = vec![length(r.length)];
        match r.kind {
            Kind::Meeting => {
                if r.marks > 0 {
                    sub.push(plural(r.marks, "mark"));
                }
                sub.push(
                    match r.transcript {
                        Transcript::Ready => "transcript ready",
                        Transcript::Queued => "transcript queued",
                        Transcript::Running => "transcribing",
                        Transcript::Failed => "transcript failed",
                        Transcript::Missing | Transcript::None => "no transcript",
                    }
                    .into(),
                );
            }
            Kind::Screen => sub.push(file_name(&r.path)),
        }
        let s = label(&sub.join(" \u{b7} "), &["dim", "small"]);
        s.set_ellipsize(gtk::pango::EllipsizeMode::End);
        text.append(&s);
        row.append(&text);

        let path = r.path.clone();
        match r.kind {
            Kind::Meeting => {
                if let Some(tp) = r.transcript_path.clone() {
                    let b = button(COPY, "Copy", &["small"]);
                    b.set_tooltip_text(Some("Copy the transcript"));
                    self.bind(&b, move |d| d.copy(&tp));
                    row.append(&b);
                } else if matches!(r.transcript, Transcript::Missing | Transcript::Failed) {
                    let b = button(DOC, "Transcribe", &["small"]);
                    let p = path.clone();
                    self.bind(&b, move |d| d.ask(Request::Queue { dir: p.clone() }));
                    row.append(&b);
                }
                let b = button(FOLDER, "", &["small", "icon"]);
                b.set_tooltip_text(Some("Open the folder"));
                self.bind(&b, move |d| d.launch("xdg-open", &[&path]));
                row.append(&b);
            }
            Kind::Screen => {
                let b = button(PLAY, "Open", &["small"]);
                let p = path.clone();
                self.bind(&b, move |d| d.launch("xdg-open", &[&p]));
                row.append(&b);
                let dir = Path::new(&path)
                    .parent()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default();
                let b = button(FOLDER, "", &["small", "icon"]);
                b.set_tooltip_text(Some("Open the folder"));
                self.bind(&b, move |d| d.launch("xdg-open", &[&dir]));
                row.append(&b);
            }
        }
        row
    }

    fn list_sig(s: &Snapshot, n: usize) -> String {
        let t = logbook_core::now();
        s.recordings
            .iter()
            .take(n)
            .map(|r| {
                format!(
                    "{}:{}:{:?}:{}:{}",
                    r.path,
                    r.length.round(),
                    r.transcript,
                    r.marks,
                    when(r.started, t)
                )
            })
            .collect::<Vec<_>>()
            .join("|")
    }

    fn render_recent(self: &Rc<Self>, s: &Snapshot) {
        let sig = Self::list_sig(s, 3);
        if self.sigs.borrow()[3] == sig {
            return;
        }
        self.sigs.borrow_mut()[3] = sig;
        clear(&self.recent);
        self.recent.set_visible(!s.recordings.is_empty());
        if s.recordings.is_empty() {
            return;
        }
        self.recent.append(&lab_row(
            "Recent",
            &format!("{} in all", s.recordings.len()),
        ));
        for r in s.recordings.iter().take(3) {
            self.recent.append(&self.row(r, self.now()));
        }
    }

    fn render_recordings(self: &Rc<Self>, s: &Snapshot) {
        let sig = Self::list_sig(s, usize::MAX);
        if self.sigs.borrow()[4] == sig {
            return;
        }
        self.sigs.borrow_mut()[4] = sig;
        clear(&self.recordings);
        if s.recordings.is_empty() {
            let c = card(&[]);
            let t = label(
                "No recordings yet. Meetings land in their own folder with 15 minute chunks; screen captures land beside your videos.",
                &[],
            );
            t.set_wrap(true);
            c.append(&t);
            self.recordings.append(&c);
            return;
        }
        let meetings = s
            .recordings
            .iter()
            .filter(|r| r.kind == Kind::Meeting)
            .count();
        self.recordings.append(&lab_row(
            &format!(
                "{} \u{b7} {}",
                plural(meetings as u32, "meeting"),
                plural((s.recordings.len() - meetings) as u32, "capture")
            ),
            "newest first",
        ));
        for r in &s.recordings {
            self.recordings.append(&self.row(r, self.now()));
        }
    }

    fn render_transcripts(self: &Rc<Self>, s: &Snapshot) {
        let sig = format!("{:?}|{}", s.jobs, Self::list_sig(s, usize::MAX));
        if self.sigs.borrow()[5] == sig {
            return;
        }
        self.sigs.borrow_mut()[5] = sig;
        clear(&self.transcripts);
        let failed: Vec<&Job> = s
            .jobs
            .iter()
            .filter(|j| j.state == JobState::Failed)
            .collect();
        let waiting: Vec<&Job> = s
            .jobs
            .iter()
            .filter(|j| j.state != JobState::Failed)
            .collect();
        if !waiting.is_empty() {
            self.transcripts.append(&lab_row(
                "In the works",
                &plural(waiting.len() as u32, "meeting"),
            ));
            for j in waiting {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                row.add_css_class("item");
                row.append(&label(DOC, &["glyph", "busy-text"]));
                let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
                text.set_hexpand(true);
                text.append(&label(
                    &format!("Meeting \u{b7} {}", file_name(&j.dir)),
                    &["title"],
                ));
                let what = match (j.state, &j.behind) {
                    (JobState::Running, Some(b)) => format!("queued behind {b}"),
                    (JobState::Running, None) if j.total > 0 => {
                        format!("piece {} of {}", (j.done + 1).min(j.total), j.total)
                    }
                    (JobState::Running, None) => "starting".into(),
                    _ => "queued".into(),
                };
                text.append(&label(&what, &["dim", "small"]));
                row.append(&text);
                if j.state == JobState::Queued {
                    let b = button(CLOSE, "", &["small", "icon"]);
                    b.set_tooltip_text(Some("Take it off the queue"));
                    let dir = j.dir.clone();
                    self.bind(&b, move |d| d.ask(Request::Forget { dir: dir.clone() }));
                    row.append(&b);
                }
                self.transcripts.append(&row);
            }
        }
        if !failed.is_empty() {
            self.transcripts.append(&lab_row("Failed", ""));
            for j in failed {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                row.add_css_class("item");
                row.append(&label(DOC, &["glyph", "bad"]));
                let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
                text.set_hexpand(true);
                text.append(&label(
                    &format!("Meeting \u{b7} {}", file_name(&j.dir)),
                    &["title"],
                ));
                let e = label(j.error.as_deref().unwrap_or("failed"), &["dim", "small"]);
                e.set_wrap(true);
                e.set_wrap_mode(gtk::pango::WrapMode::WordChar);
                text.append(&e);
                row.append(&text);
                let b = button(RETRY, "Retry", &["small"]);
                let dir = j.dir.clone();
                self.bind(&b, move |d| d.ask(Request::Queue { dir: dir.clone() }));
                row.append(&b);
                let b = button(CLOSE, "", &["small", "icon"]);
                b.set_tooltip_text(Some("Dismiss"));
                let dir = j.dir.clone();
                self.bind(&b, move |d| d.ask(Request::Forget { dir: dir.clone() }));
                row.append(&b);
                self.transcripts.append(&row);
            }
        }
        let ready: Vec<&Recording> = s
            .recordings
            .iter()
            .filter(|r| r.kind == Kind::Meeting)
            .filter(|r| matches!(r.transcript, Transcript::Ready | Transcript::Missing))
            .collect();
        if !ready.is_empty() {
            self.transcripts.append(&lab_row(
                "Meetings",
                &format!(
                    "{} ready",
                    ready
                        .iter()
                        .filter(|r| r.transcript == Transcript::Ready)
                        .count()
                ),
            ));
            for r in ready {
                self.transcripts.append(&self.row(r, self.now()));
            }
        }
        if self.transcripts.first_child().is_none() {
            let c = card(&[]);
            let t = label(
                "No meetings yet. When a meeting stops, its transcript is queued and shows up here.",
                &[],
            );
            t.set_wrap(true);
            c.append(&t);
            self.transcripts.append(&c);
        }
    }

    /// One dictation as a row: what was said, when, how long, where, and
    /// Copy and Type it again. voxtype does both, from its own history.
    fn dictation_row(self: &Rc<Self>, e: &Dictated, now: f64) -> gtk::Box {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.add_css_class("item");
        row.append(&label(
            MIC,
            &["glyph", if e.delivered() { "kind" } else { "bad" }],
        ));
        let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text.set_hexpand(true);
        let said = if e.text.is_empty() {
            label("nothing heard", &["dim"])
        } else {
            let l = label(&e.text, &["title"]);
            l.set_wrap(true);
            l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            l.set_lines(2);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            l.set_tooltip_text(Some(&e.text));
            l
        };
        text.append(&said);
        let mut sub = vec![when(e.started, now), length(e.length)];
        if let Some(app) = &e.app {
            sub.push(app.clone());
        }
        if e.corrected {
            sub.push("corrected".into());
        }
        let outcome = logbook_core::voxtype::outcome_words(&e.outcome);
        if !outcome.is_empty() {
            sub.push(outcome.into());
        }
        let sl = label(&sub.join(" \u{b7} "), &["dim", "small"]);
        sl.set_ellipsize(gtk::pango::EllipsizeMode::End);
        if let Some(err) = &e.error {
            sl.set_tooltip_text(Some(err));
        }
        text.append(&sl);
        row.append(&text);
        if !e.text.is_empty() {
            let b = button(COPY, "Copy", &["small"]);
            b.set_valign(gtk::Align::Center);
            let id = e.id.clone();
            self.bind(&b, move |d| d.launch("voxtype", &["history", "copy", &id]));
            row.append(&b);
            let b = button(KEYBOARD, "", &["small", "icon"]);
            b.set_valign(gtk::Align::Center);
            b.set_tooltip_text(Some("Type it again where you were"));
            let id = e.id.clone();
            self.bind(&b, move |d| {
                // The drawer holds the keyboard: close it, and let voxtype
                // wait for focus to go back before it types.
                d.hide();
                d.launch("voxtype", &["history", "paste", &id, "--delay-ms", "350"]);
            });
            row.append(&b);
        }
        row
    }

    fn render_dictations(self: &Rc<Self>, s: &Snapshot) {
        let h = &s.history;
        let t = logbook_core::now();
        let sig = format!(
            "{}:{}:{}:{}:{}|{}",
            h.known,
            h.enabled,
            h.paused,
            h.count,
            h.retention_days,
            h.entries
                .iter()
                .map(|e| format!("{}:{}:{}:{}", e.id, e.text, e.corrected, when(e.started, t)))
                .collect::<Vec<_>>()
                .join("|")
        );
        if self.sigs.borrow()[6] == sig {
            return;
        }
        self.sigs.borrow_mut()[6] = sig;
        clear(&self.dictations);

        if !h.known {
            let c = card(&[]);
            let l = label(
                "voxtype is not answering. Dictation history needs voxtype 1.3 or newer.",
                &[],
            );
            l.set_wrap(true);
            c.append(&l);
            self.dictations.append(&c);
            return;
        }
        let kept = if h.retention_days == 0 {
            "kept for good".to_string()
        } else {
            format!("kept {} days", h.retention_days)
        };
        if !h.enabled || h.paused {
            let c = card(&[]);
            c.append(&lab_row(
                "Dictation history",
                if h.enabled { "paused" } else { "off" },
            ));
            let l = label(
                &if h.enabled {
                    "Paused: nothing you dictate is kept until you resume.".to_string()
                } else {
                    format!(
                        "voxtype is not keeping what you dictate. Turned on, every dictation lands here, failed and cancelled ones too, {kept}."
                    )
                },
                &[],
            );
            l.set_wrap(true);
            c.append(&l);
            let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            btns.add_css_class("btns");
            let b = if h.enabled {
                let b = button(RESUME, "Resume", &["primary"]);
                self.bind(&b, |d| d.history_then_rescan(&["resume"]));
                b
            } else {
                let b = button(MIC, "Turn on", &["primary"]);
                self.bind(&b, |d| d.history_then_rescan(&["enable"]));
                b
            };
            btns.append(&b);
            c.append(&btns);
            self.dictations.append(&c);
        }

        if h.entries.is_empty() {
            if h.keeping() {
                let c = card(&[]);
                let l = label(
                    &format!(
                        "Nothing dictated yet. Each dictation lands here as voxtype types it, {kept}."
                    ),
                    &[],
                );
                l.set_wrap(true);
                c.append(&l);
                self.dictations.append(&c);
            }
        } else {
            let shown = h.entries.len() as u32;
            let right = if h.count > shown {
                format!("newest {shown}")
            } else {
                "newest first".into()
            };
            self.dictations.append(&lab_row(
                &format!("{} \u{b7} {kept}", plural(h.count.max(shown), "dictation")),
                &right,
            ));
            for e in &h.entries {
                self.dictations.append(&self.dictation_row(e, self.now()));
            }
        }

        if h.enabled {
            let btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            btns.add_css_class("btns");
            let b = button(SEARCH, "Search and correct", &["small"]);
            b.set_tooltip_text(Some("voxtype's history window"));
            self.bind(&b, |d| {
                d.hide();
                d.launch("voxtype", &["history", "view"]);
            });
            btns.append(&b);
            if !h.paused {
                let b = button(PAUSE, "Pause", &["small"]);
                b.set_tooltip_text(Some("Keep nothing you dictate until you resume"));
                self.bind(&b, |d| d.history_then_rescan(&["pause"]));
                btns.append(&b);
            }
            self.dictations.append(&btns);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logbook_core::model::{Meeting, MicUser, Screen};

    #[test]
    fn the_now_card_is_rebuilt_for_everything_it_shows() {
        let base = Snapshot {
            mic_known: true,
            ..Default::default()
        };
        let meeting = |m: Meeting| Snapshot {
            meeting: Some(m),
            ..base.clone()
        };
        let all = [
            base.clone(),
            Snapshot {
                mic_known: false,
                ..base.clone()
            },
            Snapshot {
                mic: vec![MicUser {
                    name: "chrome".into(),
                    ..Default::default()
                }],
                ..base.clone()
            },
            Snapshot {
                dictation: Dictation::Recording,
                ..base.clone()
            },
            Snapshot {
                screen: Some(Screen::default()),
                ..base.clone()
            },
            Snapshot {
                saving: vec![Screen::default()],
                ..base.clone()
            },
            meeting(Meeting::default()),
            meeting(Meeting {
                stopping: true,
                ..Default::default()
            }),
            meeting(Meeting {
                marks: vec![3.0],
                ..Default::default()
            }),
        ];
        let sigs: std::collections::HashSet<String> = all.iter().map(live_sig).collect();
        assert_eq!(sigs.len(), all.len(), "{sigs:#?}");
        // The clock alone does not rebuild it.
        let later = Snapshot {
            now: 9.0,
            ..base.clone()
        };
        assert_eq!(live_sig(&base), live_sig(&later));
    }
}
