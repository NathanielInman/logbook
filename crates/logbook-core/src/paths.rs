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

/// The user's stylesheet for the drawer, loaded over the theme.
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
