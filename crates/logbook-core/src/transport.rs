//! The daemon's local socket. A Unix socket only the user can open on Linux
//! and macOS; on Windows a localhost TCP port guarded by a random token, both
//! written to a file in the user's own runtime folder. Switchyard's daemon
//! speaks the same way on each platform, so [`connect_to`] reaches it too.

use anyhow::{anyhow, Context, Result};
use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
pub type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
pub type Stream = std::net::TcpStream;

/// Connects to the daemon whose endpoint is `path`: a socket on Unix, a
/// `port token` file on Windows.
#[cfg(unix)]
pub fn connect_to(path: &Path, timeout: Option<Duration>) -> Result<Stream> {
    let s = Stream::connect(path).with_context(|| format!("cannot reach {}", path.display()))?;
    s.set_read_timeout(timeout)?;
    s.set_write_timeout(timeout)?;
    Ok(s)
}

#[cfg(windows)]
pub fn connect_to(path: &Path, timeout: Option<Duration>) -> Result<Stream> {
    use std::io::Write;
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot reach {}", path.display()))?;
    let (port, token) = parse_endpoint(&text).ok_or_else(|| anyhow!("bad {}", path.display()))?;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut s = match timeout {
        Some(t) => Stream::connect_timeout(&addr, t),
        None => Stream::connect(addr),
    }
    .with_context(|| format!("cannot reach {}", path.display()))?;
    s.set_read_timeout(timeout)?;
    s.set_write_timeout(timeout)?;
    s.write_all(format!("AUTH {token}\n").as_bytes())?;
    Ok(s)
}

/// Reads a Windows endpoint file: the port, then the token.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_endpoint(text: &str) -> Option<(u16, String)> {
    let mut it = text.split_whitespace();
    let port = it.next()?.parse().ok()?;
    let token = it.next()?.to_string();
    Some((port, token))
}

/// Connects to the Logbook daemon.
pub fn connect() -> Result<Stream> {
    if let Some(p) = crate::paths::runtime_dir_problem(&crate::paths::runtime_dir()) {
        return Err(anyhow!("not talking to a daemon there: {p}"));
    }
    let path = crate::paths::socket_path();
    connect_to(&path, None).map_err(|_| {
        anyhow!(
            "cannot reach the Logbook daemon at {} (start it with `logbook daemon`)",
            path.display()
        )
    })
}

pub fn daemon_alive() -> bool {
    connect().is_ok()
}

/// More than `AUTH ` and the token need.
#[cfg(windows)]
const AUTH_MAX: u64 = 200;

pub struct Listener {
    #[cfg(unix)]
    inner: std::os::unix::net::UnixListener,
    #[cfg(windows)]
    inner: std::net::TcpListener,
    #[cfg(windows)]
    token: String,
    /// Held for the daemon's lifetime; the kernel drops the lock if it dies.
    _lock: std::fs::File,
}

impl Listener {
    pub fn bind() -> Result<Listener> {
        let dir = crate::paths::runtime_dir();
        std::fs::create_dir_all(&dir)?;
        if let Some(p) = crate::paths::runtime_dir_problem(&dir) {
            return Err(anyhow!(
                "{p}; set XDG_RUNTIME_DIR, or LOGBOOK_RUNTIME_DIR to a folder of your own"
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .with_context(|| format!("making {} private", dir.display()))?;
        }
        let path = crate::paths::socket_path();
        // Two daemons started at once (the bar module and a key bind) must
        // not both bind: the second would unlink the first one's socket.
        let lock = match lock(&crate::paths::lock_path()) {
            Ok(f) => f,
            Err(e) if held(&e) => {
                return Err(anyhow!(
                    "a Logbook daemon is already running ({})",
                    path.display()
                ))
            }
            Err(e) => return Err(e.into()),
        };
        let _ = std::fs::remove_file(&path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let inner = std::os::unix::net::UnixListener::bind(&path)
                .with_context(|| format!("binding {}", path.display()))?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(Listener { inner, _lock: lock })
        }
        #[cfg(windows)]
        {
            let inner = std::net::TcpListener::bind(("127.0.0.1", 0))?;
            let port = inner.local_addr()?.port();
            let token = random_token();
            std::fs::write(&path, format!("{port} {token}\n"))
                .with_context(|| format!("writing {}", path.display()))?;
            Ok(Listener {
                inner,
                token,
                _lock: lock,
            })
        }
    }

    /// Blocks for the next client.
    pub fn accept(&self) -> std::io::Result<Stream> {
        self.inner.accept().map(|(s, _)| s)
    }

    /// Checks a new connection's credentials. On Unix the socket's file mode
    /// already did; on Windows the first line must carry the token.
    pub fn authorize(&self, reader: &mut impl std::io::BufRead) -> bool {
        #[cfg(unix)]
        {
            let _ = reader;
            true
        }
        #[cfg(windows)]
        {
            use std::io::{BufRead, Read};
            let mut line = String::new();
            // Any local program can reach the port, so one that never ends
            // its first line gets no further than this.
            if reader.take(AUTH_MAX).read_line(&mut line).is_err() {
                return false;
            }
            line.trim_end()
                .strip_prefix("AUTH ")
                .is_some_and(|t| t == self.token)
        }
    }
}

/// Takes the daemon lock: `flock` on Unix, a file opened with no sharing on
/// Windows. Either way the kernel lets go when the process ends.
#[cfg(unix)]
fn lock(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    // SAFETY: flock on a file descriptor we own.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(f)
}

#[cfg(windows)]
fn lock(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .share_mode(0)
        .open(path)
}

/// Whether taking the lock failed because another process holds it.
fn held(e: &std::io::Error) -> bool {
    // ERROR_SHARING_VIOLATION on Windows.
    e.kind() == std::io::ErrorKind::WouldBlock || (cfg!(windows) && e.raw_os_error() == Some(32))
}

#[cfg(windows)]
fn random_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..4u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i ^ std::process::id() as u64);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_files() {
        assert_eq!(
            parse_endpoint("51234 abcdef\n"),
            Some((51234, "abcdef".into()))
        );
        assert_eq!(parse_endpoint("51234"), None);
        assert_eq!(parse_endpoint("port abc"), None);
    }
}
