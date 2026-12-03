//! Says when the config file may have changed, with inotify. The file is
//! often a symlink into a dot-files folder, and it or its folder may not
//! exist yet, so the folder of the link, the folder of the file it points
//! at, and the nearest folder above that exists are all watched.

use crate::voxwatch::{add_watch, read_events, Fd};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The folders to watch for `file`, each with the one name that matters in
/// it.
fn watched(file: &Path) -> Vec<(PathBuf, String)> {
    let mut out: Vec<(PathBuf, String)> = vec![];
    let mut add = |p: &Path| {
        // The nearest folder that exists, and the next name on the way down.
        let mut name = p.file_name();
        let mut up = p.parent();
        while let (Some(n), Some(d)) = (name, up) {
            if d.is_dir() {
                let e = (d.to_path_buf(), n.to_string_lossy().into_owned());
                if !out.contains(&e) {
                    out.push(e);
                }
                return;
            }
            name = d.file_name();
            up = d.parent();
        }
    };
    add(file);
    // The folder itself may be the link (stow folds whole folders).
    if let Some(dir) = file.parent() {
        add(dir);
    }
    if let Ok(real) = file.canonicalize() {
        add(&real);
    } else if let Ok(to) = std::fs::read_link(file) {
        // A link whose file is being replaced.
        add(&file.parent().unwrap_or(Path::new("/")).join(to));
    }
    out
}

/// Calls `send` at the start and whenever `file` may have changed, forever.
pub fn watch(file: &Path, send: impl Fn()) {
    loop {
        // SAFETY: plain syscall; the descriptor is closed by `Fd`.
        let ino = Fd(unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) });
        let mut wds: Vec<(i32, String)> = vec![];
        if ino.0 >= 0 {
            for (dir, name) in watched(file) {
                let wd = add_watch(
                    ino.0,
                    &dir,
                    libc::IN_CLOSE_WRITE
                        | libc::IN_CREATE
                        | libc::IN_MOVED_TO
                        | libc::IN_MOVED_FROM
                        | libc::IN_DELETE
                        | libc::IN_ATTRIB
                        | libc::IN_DELETE_SELF
                        | libc::IN_MOVE_SELF,
                );
                if wd >= 0 {
                    wds.push((wd, name));
                }
            }
        }
        // Whatever happened while no watch was up.
        send();
        if wds.is_empty() {
            log!(
                "cannot watch the config: {}",
                std::io::Error::last_os_error()
            );
            std::thread::sleep(Duration::from_secs(60));
            continue;
        }
        let gone = libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED;
        loop {
            let mut pfd = libc::pollfd {
                fd: ino.0,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one pollfd that outlives the call.
            let n = unsafe { libc::poll(&mut pfd, 1, -1) };
            if n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                break;
            }
            let hit = read_events(ino.0).into_iter().any(|(wd, mask, name)| {
                mask & gone != 0 || wds.iter().any(|(w, n)| *w == wd && *n == name)
            });
            if hit {
                // An editor's save is several events.
                std::thread::sleep(Duration::from_millis(100));
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn a_config_that_is_a_link_is_watched_where_it_is() {
        let root = std::env::temp_dir().join(format!("logbook-cfgw-{}", std::process::id()));
        let (dots, conf) = (root.join("dots"), root.join("conf"));
        std::fs::create_dir_all(&dots).unwrap();
        std::fs::create_dir_all(&conf).unwrap();
        std::fs::write(dots.join("config.toml"), "").unwrap();
        let file = conf.join("config.toml");
        std::os::unix::fs::symlink(dots.join("config.toml"), &file).unwrap();
        let (tx, rx) = channel();
        let watched = file.clone();
        std::thread::spawn(move || {
            watch(&watched, move || {
                let _ = tx.send(());
            })
        });
        let wait = Duration::from_secs(5);
        rx.recv_timeout(wait).unwrap();
        // Through the link's target.
        std::fs::write(dots.join("config.toml"), "[mic]\n").unwrap();
        rx.recv_timeout(wait).unwrap();
        // Another file there is not it.
        while rx.recv_timeout(Duration::from_millis(400)).is_ok() {}
        std::fs::write(dots.join("other.toml"), "").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(400)).is_err());
        // The link replaced by a file.
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, "").unwrap();
        rx.recv_timeout(wait).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
