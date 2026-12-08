//! Where Logbook keeps things. Every location can be moved with an
//! environment variable, which tests and development builds use to stay away
//! from an installed copy.

use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Expands a leading `~`.
pub fn expand(s: &str) -> PathBuf {
    let s = s.trim();
    if s == "~" {
        home()
    } else if let Some(rest) = s
        .strip_prefix("~/")
        .or_else(|| s.strip_prefix("~\\").filter(|_| cfg!(windows)))
    {
        home().join(rest)
    } else {
        PathBuf::from(s)
    }
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn xdg_config() -> PathBuf {
    env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config"))
}

/// Roaming app data on Windows.
#[cfg(windows)]
fn app_data() -> PathBuf {
    env_dir("APPDATA").unwrap_or_else(|| home().join("AppData").join("Roaming"))
}

/// Local app data on Windows.
#[cfg(windows)]
fn local_app_data() -> PathBuf {
    env_dir("LOCALAPPDATA").unwrap_or_else(|| home().join("AppData").join("Local"))
}

/// `~/.config/logbook`, also on macOS (where developers keep their
/// dot-files); `%APPDATA%\logbook` on Windows.
pub fn config_dir() -> PathBuf {
    if let Some(d) = env_dir("LOGBOOK_CONFIG_DIR") {
        return d;
    }
    #[cfg(windows)]
    {
        app_data().join("logbook")
    }
    #[cfg(not(windows))]
    {
        xdg_config().join("logbook")
    }
}

/// Logs and the transcription queue, which must survive a reboot.
pub fn state_dir() -> PathBuf {
    if let Some(d) = env_dir("LOGBOOK_STATE_DIR") {
        return d;
    }
    #[cfg(windows)]
    {
        local_app_data().join("logbook").join("state")
    }
    #[cfg(not(windows))]
    {
        env_dir("XDG_STATE_HOME")
            .unwrap_or_else(|| home().join(".local/state"))
            .join("logbook")
    }
}

/// The user's runtime directory, which logout and reboot clear.
pub fn xdg_runtime() -> Option<PathBuf> {
    env_dir("XDG_RUNTIME_DIR")
}

/// The socket, the daemon lock and the live recording record. It lives in
/// `$XDG_RUNTIME_DIR`, never `/tmp`: on a machine where `/tmp` is on disk a
/// crash would leave a record that outlives the reboot and lights the lamp
/// for a recording that is not there. macOS has no runtime dir but its
/// `$TMPDIR` is per user and cleared at boot; Windows keeps it in local app
/// data.
pub fn runtime_dir() -> PathBuf {
    if let Some(d) = env_dir("LOGBOOK_RUNTIME_DIR") {
        return d;
    }
    #[cfg(windows)]
    {
        local_app_data().join("logbook").join("run")
    }
    #[cfg(unix)]
    {
        if let Some(d) = xdg_runtime() {
            return d.join("logbook");
        }
        let base = env_dir("TMPDIR").unwrap_or_else(|| PathBuf::from("/tmp"));
        base.join(format!("logbook-{}", unsafe { libc::getuid() }))
    }
}

/// Why the runtime dir cannot be trusted, if it cannot. Without
/// `$XDG_RUNTIME_DIR` it sits under `/tmp`, where another user could have
/// made it first: they would own the socket clients talk to and the record
/// of process groups a new daemon ends. `None` also when it does not exist.
#[cfg(unix)]
pub fn runtime_dir_problem(dir: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = match std::fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(format!("{}: {e}", dir.display())),
    };
    // A link is only trouble in a folder others can write; systemd's and a
    // developer's own are fine, so what it points at decides.
    let m = if m.is_symlink() {
        if m.uid() != unsafe { libc::getuid() } {
            return Some(format!("{} is another user's link", dir.display()));
        }
        match std::fs::metadata(dir) {
            Ok(m) => m,
            Err(e) => return Some(format!("{}: {e}", dir.display())),
        }
    } else {
        m
    };
    if !m.is_dir() {
        return Some(format!("{} is not a folder", dir.display()));
    }
    if m.uid() != unsafe { libc::getuid() } {
        return Some(format!("{} belongs to another user", dir.display()));
    }
    None
}

#[cfg(not(unix))]
pub fn runtime_dir_problem(_dir: &Path) -> Option<String> {
    None
}

/// The running program. Installing over it (`install` unlinks the old file
/// first) makes Linux call it `/path/logbook (deleted)`; the new file is
/// then at the path without that.
pub fn exe() -> std::io::Result<PathBuf> {
    std::env::current_exe().map(undeleted)
}

fn undeleted(p: PathBuf) -> PathBuf {
    match p.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(real) if cfg!(target_os = "linux") && !p.exists() => PathBuf::from(real),
        _ => p,
    }
}

/// Whether the running program's file was replaced or removed.
pub fn exe_replaced() -> bool {
    cfg!(target_os = "linux")
        && std::env::current_exe()
            .is_ok_and(|p| p.to_string_lossy().ends_with(" (deleted)") && !p.exists())
}

/// Whether two paths name the same place, through symlinks.
pub fn same(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// A meeting folder as the recordings list names it: one that is really in
/// `meetings` (through a symlink, or with Windows' `\\?\` prefix) becomes
/// `meetings/<name>`, so every part of the daemon compares equal strings.
pub fn under(meetings: &Path, dir: &Path) -> PathBuf {
    let Some(name) = dir.file_name() else {
        return dir.to_path_buf();
    };
    let listed = meetings.join(name);
    if same(&listed, dir) {
        listed
    } else {
        dir.to_path_buf()
    }
}

/// Where clients find the daemon: its socket, or on Windows a file with its
/// port and token.
pub fn socket_path() -> PathBuf {
    if cfg!(windows) {
        runtime_dir().join("logbook.port")
    } else {
        runtime_dir().join("logbook.sock")
    }
}

/// Held (flock) by the running daemon, so two daemons started at once by the
/// bar module and a key bind cannot both bind the socket.
pub fn lock_path() -> PathBuf {
    runtime_dir().join("daemon.lock")
}

/// What is recording right now, and the process groups that do it. A daemon
/// that starts and finds this file cleans up after one that crashed.
pub fn live_file() -> PathBuf {
    runtime_dir().join("live.json")
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.toml")
}

/// The user's stylesheet for the drawer, loaded over bar-anchor's look
/// and `~/.config/bar-anchor/style.css`.
pub fn style_file() -> PathBuf {
    config_dir().join("style.css")
}

/// Sessions waiting to be transcribed.
pub fn queue_file() -> PathBuf {
    state_dir().join("queue.json")
}

pub fn board_log() -> PathBuf {
    state_dir().join("board.log")
}

pub fn daemon_log() -> PathBuf {
    state_dir().join("daemon.log")
}

/// Waybar's config directory.
pub fn waybar_dir() -> PathBuf {
    xdg_config().join("waybar")
}

/// voxtype's runtime directory: its `state` and `pid` files.
pub fn voxtype_dir() -> Option<PathBuf> {
    if let Some(d) = env_dir("LOGBOOK_VOXTYPE_DIR") {
        return Some(d);
    }
    xdg_runtime().map(|d| d.join("voxtype"))
}

/// voxtype's dictation history, as voxtype finds it:
/// `$XDG_DATA_HOME/voxtype/history`. The daemon watches it to know when to
/// ask `voxtype history list` again; a dev build that sets `XDG_DATA_HOME`
/// moves voxtype's history and this together.
pub fn voxtype_history_dir() -> PathBuf {
    env_dir("XDG_DATA_HOME")
        .unwrap_or_else(|| home().join(".local/share"))
        .join("voxtype")
        .join("history")
}

/// Switchyard's socket (its `yard.port` file on Windows), as Switchyard
/// itself finds it.
pub fn switchyard_socket() -> PathBuf {
    let name = if cfg!(windows) {
        "yard.port"
    } else {
        "yard.sock"
    };
    if let Some(d) = env_dir("SWITCHYARD_RUNTIME_DIR") {
        return d.join(name);
    }
    #[cfg(windows)]
    {
        local_app_data().join("switchyard").join("run").join(name)
    }
    #[cfg(unix)]
    {
        if let Some(d) = xdg_runtime() {
            return d.join("switchyard").join(name);
        }
        let base = env_dir("TMPDIR").unwrap_or_else(|| PathBuf::from("/tmp"));
        base.join(format!("switchyard-{}", unsafe { libc::getuid() }))
            .join(name)
    }
}

/// Switchyard's task overlays, where `logbook setup` writes its task.
pub fn switchyard_tasks_dir() -> PathBuf {
    let config = env_dir("SWITCHYARD_CONFIG_DIR");
    #[cfg(windows)]
    let config = config.unwrap_or_else(|| app_data().join("switchyard"));
    #[cfg(not(windows))]
    let config = config.unwrap_or_else(|| xdg_config().join("switchyard"));
    config.join("tasks.d")
}

/// Shows a path under the home directory as `~/...`.
pub fn tilde(p: &Path) -> String {
    let home = home();
    match p.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        Err(_) => p.display().to_string(),
    }
}

/// Finds a program on `PATH` (trying `PATHEXT`'s endings on Windows).
pub fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') || (cfg!(windows) && name.contains('\\')) {
        let p = expand(name);
        return p.is_file().then_some(p);
    }
    let exts: Vec<String> = if cfg!(windows) {
        std::iter::once(String::new())
            .chain(
                std::env::var("PATHEXT")
                    .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into())
                    .split(';')
                    .map(str::to_lowercase),
            )
            .collect()
    } else {
        vec![String::new()]
    };
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|d| exts.iter().map(move |e| d.join(format!("{name}{e}"))))
        .find(|p| p.is_file())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn a_replaced_program_is_found_at_its_path() {
        assert_eq!(
            undeleted("/no/such/bin/logbook (deleted)".into()),
            PathBuf::from("/no/such/bin/logbook")
        );
        assert_eq!(
            undeleted("/no/such/bin/logbook".into()),
            PathBuf::from("/no/such/bin/logbook")
        );
    }

    #[test]
    fn one_folder_has_one_name() {
        let root = std::env::temp_dir().join(format!("logbook-same-{}", std::process::id()));
        let real = root.join("real");
        std::fs::create_dir_all(real.join("2026-11-11_10-02-00")).unwrap();
        let link = root.join("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let listed = link.join("2026-11-11_10-02-00");
        assert_eq!(under(&link, &real.join("2026-11-11_10-02-00")), listed);
        assert_eq!(under(&link, &listed), listed);
        let other = root.join("elsewhere");
        assert_eq!(under(&link, &other), other);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_runtime_dir_must_be_ours() {
        assert_eq!(runtime_dir_problem(Path::new("/no/such/dir")), None);
        assert_eq!(runtime_dir_problem(&std::env::temp_dir().join(".")), {
            // The temp folder itself is root's on Linux, the user's on macOS.
            use std::os::unix::fs::MetadataExt;
            let m = std::fs::metadata(std::env::temp_dir()).unwrap();
            (m.uid() != unsafe { libc::getuid() }).then(|| {
                format!(
                    "{} belongs to another user",
                    std::env::temp_dir().join(".").display()
                )
            })
        });
        let f = std::env::temp_dir().join(format!("logbook-rt-{}", std::process::id()));
        std::fs::write(&f, "").unwrap();
        assert!(runtime_dir_problem(&f).is_some());
        let _ = std::fs::remove_file(&f);
    }
}
