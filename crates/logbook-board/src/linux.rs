//! Startup: the daemon subscription, and a file watch that reloads the
//! drawer's settings when Logbook's config changes.

use crate::drawer::{Board, Msg};
use gtk::prelude::*;
use gtk::{gio, glib};
use logbook_core::protocol::SubKind;
use std::cell::RefCell;
use std::time::Duration;

thread_local! {
    static WATCHES: RefCell<Vec<gio::FileMonitor>> = const { RefCell::new(Vec::new()) };
}

fn watch(path: std::path::PathBuf, on_change: impl Fn() + 'static) {
    let file = gio::File::for_path(&path);
    if let Ok(m) = file.monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE) {
        m.connect_changed(move |_, _, _, ev| {
            if matches!(
                ev,
                gio::FileMonitorEvent::ChangesDoneHint
                    | gio::FileMonitorEvent::Created
                    | gio::FileMonitorEvent::Deleted
            ) {
                on_change();
            }
        });
        WATCHES.with(|w| w.borrow_mut().push(m));
    }
}

/// Keeps a subscription to the daemon open, reconnecting forever. A drawer
/// whose program was replaced quits when its daemon goes: the new daemon
/// starts the new drawer, and the two may not speak the same.
fn connection(tx: async_channel::Sender<Msg>) {
    loop {
        if let Ok(lines) = logbook_core::protocol::subscribe_raw(SubKind::Board) {
            for line in lines {
                let Ok(line) = line else { break };
                // An event from another version is skipped, not a reason to
                // hang up.
                let Ok(e) = serde_json::from_str(&line) else {
                    continue;
                };
                if tx.send_blocking(Msg::Event(e)).is_err() {
                    return;
                }
            }
            let gone = if logbook_core::paths::exe_replaced() {
                Msg::Quit
            } else {
                Msg::Disconnected
            };
            if tx.send_blocking(gone).is_err() {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(800));
    }
}

pub fn main() -> glib::ExitCode {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("logbook-board {}", env!("CARGO_PKG_VERSION"));
        return glib::ExitCode::SUCCESS;
    }
    // `--render out.png [tab]`: see `Drawer::render_to`.
    let args: Vec<String> = std::env::args().collect();
    let render = args
        .iter()
        .position(|a| a == "--render")
        .and_then(|i| args.get(i + 1).map(|p| (std::path::PathBuf::from(p), i)))
        .map(|(p, i)| {
            let tab = args.get(i + 2).and_then(|t| t.parse().ok()).unwrap_or(0);
            (p, tab)
        });
    let app = gtk::Application::builder()
        .application_id("io.github.nathanielinman.Logbook")
        // The daemon decides when a drawer starts; a second one (a dev build)
        // must not hand itself to the first over D-Bus.
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let built = std::rc::Rc::new(std::cell::Cell::new(false));
    app.connect_activate(move |app| {
        if built.replace(true) {
            return;
        }
        let layer_shell = bar_anchor::drawer::layer_shell_available();
        if !layer_shell {
            eprintln!("logbook-board: this compositor does not support wlr-layer-shell");
        }
        let (tx, rx) = async_channel::unbounded::<Msg>();
        // One drawer open at a time across the apps: another app's drawer
        // opening closes this one.
        let drawers = {
            let tx = tx.clone();
            bar_anchor::drawers::listen("logbook", move || {
                let _ = tx.send_blocking(Msg::OtherDrawerOpened);
            })
            .inspect_err(|e| eprintln!("logbook-board: {e}"))
            .ok()
        };
        let drawer = Board::new(
            app,
            tx.clone(),
            render.is_none() && layer_shell,
            render.is_none(),
        );
        {
            let tx = tx.clone();
            watch(logbook_core::paths::config_file(), move || {
                let _ = tx.send_blocking(Msg::Reload);
            });
        }
        std::mem::forget(app.hold());
        if let Some((path, tab)) = render.clone() {
            drawer.render_to(path, tab, app.clone());
        }
        std::thread::spawn(move || connection(tx));
        glib::spawn_future_local(async move {
            let _drawers = drawers;
            while let Ok(msg) = rx.recv().await {
                drawer.handle(msg);
            }
        });
    });
    app.run_with_args::<&str>(&[])
}
