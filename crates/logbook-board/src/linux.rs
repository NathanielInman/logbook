//! Startup, through bar-anchor's `boot`: the daemon subscription, joining
//! the one-drawer-at-a-time group, leaving cleanly on SIGTERM, and a watch
//! that reloads the drawer's settings when Logbook's config changes.

use crate::drawer::{Board, Msg};
use bar_anchor::boot;
use bar_anchor::link::{self, Link};
use gtk::glib;
use gtk::prelude::*;
use logbook_core::paths;
use logbook_core::protocol::{Event, Request, SubKind};

/// Follows the daemon, reconnecting forever. A drawer whose program was
/// replaced quits when its daemon goes: the new daemon starts the new
/// drawer, and the two may not speak the same.
fn follow(tx: async_channel::Sender<Msg>) {
    link::follow(
        "logbook-board",
        || {
            // As `transport::connect`: never talk to a daemon in a runtime
            // folder someone else could have made.
            if let Some(p) = paths::runtime_dir_problem(&paths::runtime_dir()) {
                return Err(std::io::Error::other(p));
            }
            let hello = serde_json::to_string(&Request::Subscribe {
                kind: SubKind::Board,
            })
            .map_err(std::io::Error::other)?;
            link::connect_unix(&paths::socket_path(), &hello)
        },
        |line| serde_json::from_str::<Event>(line).ok(),
        move |l| {
            let msg = match l {
                Link::Up => Msg::Connected,
                Link::Event(e) => Msg::Event(e),
                Link::Down if paths::exe_replaced() => Msg::Quit,
                Link::Down => Msg::Disconnected,
            };
            tx.send_blocking(msg).is_ok()
        },
    );
}

pub fn main() -> glib::ExitCode {
    if boot::version_flag("logbook-board", env!("CARGO_PKG_VERSION")) {
        return glib::ExitCode::SUCCESS;
    }
    // `--render out.png [tab]`: see `Board::shoot`.
    let args: Vec<String> = std::env::args().collect();
    let render = args
        .iter()
        .position(|a| a == "--render")
        .and_then(|i| args.get(i + 1).map(|p| (std::path::PathBuf::from(p), i)))
        .map(|(p, i)| {
            let tab = args.get(i + 2).and_then(|t| t.parse().ok()).unwrap_or(0);
            (p, tab)
        });
    let app = boot::application("io.github.nathanielinman.Logbook");
    boot::on_activate_once(&app, move |app| {
        let layer_shell = bar_anchor::drawer::layer_shell_available();
        if !layer_shell {
            eprintln!("logbook-board: this compositor does not support wlr-layer-shell");
        }
        let (tx, rx) = async_channel::unbounded::<Msg>();
        // One drawer open at a time across the apps: another app's drawer
        // opening closes this one. A render stays out of it.
        let drawers = if render.is_none() {
            boot::join_drawers("logbook", &tx, || Msg::OtherDrawerOpened)
        } else {
            None
        };
        let board = Board::new(
            app,
            tx.clone(),
            render.is_none() && layer_shell,
            render.is_none(),
        );
        {
            let board = board.clone();
            boot::on_terminate(move || board.quit());
        }
        let watches = {
            let tx = tx.clone();
            boot::watch_files([paths::config_file()], move || {
                let _ = tx.send_blocking(Msg::Reload);
            })
        };
        if let Some((path, tab)) = render.clone() {
            board.shoot(path, tab, app.clone());
        }
        follow(tx);
        boot::run_loop(rx, (drawers, watches), move |msg| board.handle(msg));
    });
    app.run_with_args::<&str>(&[])
}
