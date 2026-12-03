//! Child processes the daemon owns. Each one gets its own process group,
//! so a stop takes down everything it started (the old meeting script
//! signalled a group that did not exist and left its loop recording), and a
//! parent-death signal, so a daemon that dies however it dies takes its
//! recorders with it.
//!
//! The kernel sends the parent-death signal when the *thread* that forked
//! the child exits, not the process. Every child is therefore forked on one
//! thread that lives as long as the daemon.
//!
//! macOS has process groups but no parent-death signal: a daemon that
//! crashes leaves its children to the next daemon, which ends their groups
//! from `live.json`. On Windows each child goes in a job object that kills
//! everything in it when the daemon's handle closes, which the kernel does
//! however the daemon ends.

use anyhow::{anyhow, Result};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

/// How a child is asked to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sig {
    /// SIGINT: a recorder closes its file.
    Int,
    /// SIGTERM.
    Term,
    /// SIGKILL.
    Kill,
}

#[cfg(unix)]
impl Sig {
    fn raw(self) -> i32 {
        match self {
            Sig::Int => libc::SIGINT,
            Sig::Term => libc::SIGTERM,
            Sig::Kill => libc::SIGKILL,
        }
    }
}

#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::sync::mpsc::{channel, Sender};
#[cfg(unix)]
use std::sync::{Mutex, OnceLock};

#[cfg(unix)]
type Job = (Command, i32, Sender<std::io::Result<Child>>);

#[cfg(unix)]
static OWNER: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();

#[cfg(unix)]
fn owner() -> Sender<Job> {
    OWNER
        .get_or_init(|| {
            let (tx, rx) = channel::<Job>();
            std::thread::Builder::new()
                .name("logbook-owner".into())
                .spawn(move || {
                    for (mut cmd, sig, back) in rx {
                        unsafe {
                            cmd.pre_exec(move || {
                                reset_signals();
                                if libc::setpgid(0, 0) != 0 {
                                    return Err(std::io::Error::last_os_error());
                                }
                                death_signal(sig);
                                Ok(())
                            });
                        }
                        let _ = back.send(cmd.spawn());
                    }
                })
                .expect("owner thread");
            Mutex::new(tx)
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Asks the kernel to send `sig` when the daemon goes away. Runs between
/// fork and exec.
#[cfg(target_os = "linux")]
unsafe fn death_signal(sig: i32) {
    libc::prctl(libc::PR_SET_PDEATHSIG, sig as libc::c_ulong);
    // The daemon may have died between fork and prctl; then nobody will
    // send the signal.
    if libc::getppid() == 1 {
        libc::_exit(1);
    }
}

/// macOS has no parent-death signal; the next daemon ends the group.
#[cfg(all(unix, not(target_os = "linux")))]
unsafe fn death_signal(_sig: i32) {}

/// Gives a child a clean signal state. The daemon blocks SIGTERM, SIGINT
/// and SIGHUP in every thread so one thread can `sigwait` for them, and a
/// blocked mask survives exec: a recorder would then ignore the SIGINT that
/// asks it to close its file. A daemon started in the background by a
/// shell also inherits SIGINT ignored.
///
/// Only async-signal-safe calls: this runs between fork and exec.
#[cfg(unix)]
fn reset_signals() {
    unsafe {
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        libc::pthread_sigmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
        for s in [
            libc::SIGINT,
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGQUIT,
            libc::SIGPIPE,
        ] {
            libc::signal(s, libc::SIG_DFL);
        }
    }
}

/// The umask from before [`private_files`], to give back to helpers.
#[cfg(unix)]
static UMASK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// Makes what this process and its recorders write readable by the user
/// alone: it is what was said in a meeting. The helpers [`command`] starts
/// (the drawer, and what the user opens from it) get the old umask back.
pub fn private_files() {
    #[cfg(unix)]
    {
        // SAFETY: umask cannot fail.
        let old = unsafe { libc::umask(0o077) };
        UMASK.store(old as u32, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A command whose child starts with a clean signal state and the user's
/// umask (and, on Windows, without a console window).
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(program);
    #[cfg(unix)]
    unsafe {
        c.pre_exec(|| {
            reset_signals();
            let m = UMASK.load(std::sync::atomic::Ordering::Relaxed);
            if m != u32::MAX {
                libc::umask(m as libc::mode_t);
            }
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    c
}

/// A child in its own process group (a job object on Windows).
pub struct Owned {
    pub child: Child,
    #[cfg(windows)]
    job: win::Job,
}

impl Owned {
    pub fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    /// Signals the whole group.
    #[cfg(unix)]
    pub fn signal(&self, sig: Sig) {
        unsafe {
            libc::kill(-self.pid(), sig.raw());
        }
    }

    /// Windows has no signal a windowless child can catch: every one ends
    /// the job.
    #[cfg(windows)]
    pub fn signal(&self, _sig: Sig) {
        self.job.terminate();
    }

    pub fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Waits up to `timeout` for the child to exit on its own.
    pub fn wait_within(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let until = Instant::now() + timeout;
        loop {
            if let Some(s) = self.try_wait() {
                return Some(s);
            }
            if Instant::now() >= until {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Asks the group to end with `sig`, waits up to `grace`, then kills
    /// it. Returns the leader's exit status when it had one.
    pub fn stop(&mut self, sig: Sig, grace: Duration) -> Option<ExitStatus> {
        self.signal(sig);
        let status = self.wait_within(grace);
        // Anything the leader started that is still in the group.
        self.signal(Sig::Kill);
        match status {
            Some(s) => Some(s),
            None => self.child.wait().ok(),
        }
    }
}

impl Owned {
    /// Waits up to `grace` for a child that is about to exit on its own,
    /// then ends the group.
    pub fn reap(mut self, grace: Duration) {
        self.wait_within(grace);
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if self.try_wait().is_none() {
            self.signal(Sig::Kill);
            let _ = self.child.wait();
        }
    }
}

/// Starts `cmd` in its own group. `death` is the signal it gets if the
/// daemon goes away: SIGINT for recorders, so they close their files.
#[cfg(unix)]
pub fn spawn(cmd: Command, death: Sig) -> Result<Owned> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let (tx, rx) = channel();
    owner()
        .send((cmd, death.raw(), tx))
        .map_err(|_| anyhow!("the owner thread is gone"))?;
    let child = rx
        .recv()
        .map_err(|_| anyhow!("the owner thread is gone"))?
        .map_err(|e| anyhow!("cannot start {name}: {e}"))?;
    Ok(Owned { child })
}

/// Like [`spawn`], for work that must stay behind the desktop. On Unix the
/// command itself says how (`lowprio`, `nice`); on Windows its job runs at
/// below normal priority.
#[cfg(unix)]
pub fn spawn_low(cmd: Command, death: Sig) -> Result<Owned> {
    spawn(cmd, death)
}

#[cfg(windows)]
pub fn spawn_low(cmd: Command, death: Sig) -> Result<Owned> {
    spawn_in(cmd, death, true)
}

/// Starts `cmd` in a job object of its own, which ends with the daemon.
#[cfg(windows)]
pub fn spawn(cmd: Command, death: Sig) -> Result<Owned> {
    spawn_in(cmd, death, false)
}

#[cfg(windows)]
fn spawn_in(mut cmd: Command, _death: Sig, low: bool) -> Result<Owned> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
    let name = cmd.get_program().to_string_lossy().into_owned();
    let job = win::Job::new(low).map_err(|e| anyhow!("cannot start {name}: {e}"))?;
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    let child = cmd
        .spawn()
        .map_err(|e| anyhow!("cannot start {name}: {e}"))?;
    job.assign(&child);
    Ok(Owned { child, job })
}

/// Whether any process is left in group `pgid`.
#[cfg(unix)]
pub fn group_alive(pgid: i32) -> bool {
    pgid > 1 && unsafe { libc::kill(-pgid, 0) } == 0
}

/// A job dies with the daemon that held it, so nothing is ever left over.
#[cfg(windows)]
pub fn end_group(_pgid: i32) {}

/// Ends a group left behind by a daemon that crashed, if it is still
/// there: SIGINT first so a recorder can close its file.
#[cfg(unix)]
pub fn end_group(pgid: i32) {
    if !group_alive(pgid) {
        return;
    }
    unsafe {
        libc::kill(-pgid, libc::SIGINT);
    }
    for _ in 0..40 {
        if !group_alive(pgid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

#[cfg(windows)]
mod win {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PRIORITY_CLASS,
    };
    use windows_sys::Win32::System::Threading::BELOW_NORMAL_PRIORITY_CLASS;

    /// A job object that kills everything in it when its last handle
    /// closes: on drop, or when the daemon ends however it ends.
    pub struct Job(HANDLE);

    // SAFETY: a job handle may be used and closed from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        /// `low` runs everything in it at below normal priority.
        pub fn new(low: bool) -> std::io::Result<Job> {
            // SAFETY: no name and no security attributes.
            let h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if h.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let job = Job(h);
            // SAFETY: plain data, zeroed is its empty value.
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if low {
                limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PRIORITY_CLASS;
                limits.BasicLimitInformation.PriorityClass = BELOW_NORMAL_PRIORITY_CLASS;
            }
            // SAFETY: the pointer and size describe `limits`.
            let ok = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    &limits as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(job)
        }

        /// Puts a just-started child in the job; what it starts joins too.
        pub fn assign(&self, child: &std::process::Child) {
            // SAFETY: both handles are open.
            unsafe {
                AssignProcessToJobObject(self.0, child.as_raw_handle() as HANDLE);
            }
        }

        pub fn terminate(&self) {
            // SAFETY: the handle is open.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: we own the handle; closing it ends what is left.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// The most [`output`] reads from a command.
const OUTPUT_MAX: u64 = 16 << 20;

/// Runs a short command to completion and returns its stdout, or `None` if
/// it failed or took longer than `timeout`. Its output is read as it comes,
/// so one that prints more than a pipe holds does not block on it, and one
/// that leaves a child behind with the pipe open does not hold this up.
pub fn output(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = command(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let until = Instant::now() + timeout;
    let (tx, rx) = std::sync::mpsc::channel();
    let pipe = child.stdout.take()?;
    std::thread::spawn(move || {
        use std::io::Read;
        let mut out = vec![];
        let r = pipe.take(OUTPUT_MAX).read_to_end(&mut out);
        let _ = tx.send(r.map(|_| out));
    });
    loop {
        match child.try_wait() {
            Ok(Some(s)) => {
                let left = until
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(200));
                let out = rx.recv_timeout(left).ok()?.ok()?;
                return s.success().then(|| String::from_utf8(out).ok()).flatten();
            }
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Starts a fire-and-forget helper (notify-send, xdg-open) and reaps it.
#[cfg(unix)]
pub fn detach(program: &str, args: &[&str]) {
    let child = command(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(mut c) = child {
        std::thread::spawn(move || {
            let _ = c.wait();
        });
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn stop_takes_the_whole_group() {
        // A shell that starts a grandchild, like the old chunk loop did.
        let out = std::env::temp_dir().join(format!("logbook-proc-{}", std::process::id()));
        let mut c = Command::new("sh");
        c.args([
            "-c",
            &format!("sleep 30 & echo $! > {}; wait", out.display()),
        ]);
        let mut o = spawn(c, Sig::Term).unwrap();
        let pgid = o.pid();
        let mut grandchild = 0;
        for _ in 0..100 {
            if let Ok(s) = std::fs::read_to_string(&out) {
                if let Ok(p) = s.trim().parse::<i32>() {
                    grandchild = p;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(grandchild > 0);
        assert!(group_alive(pgid));
        o.stop(Sig::Term, Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!group_alive(pgid), "the group outlived stop");
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn children_start_with_signals_unblocked() {
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGINT);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        }
        let out = output(
            "grep",
            &["SigBlk", "/proc/self/status"],
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(out.trim().ends_with("0000000000000000"), "{out}");
        let mut c = Command::new("sh");
        c.args(["-c", "grep SigBlk /proc/self/status"]);
        c.stdout(std::process::Stdio::piped());
        let mut o = spawn(c, Sig::Term).unwrap();
        let mut text = String::new();
        use std::io::Read;
        o.child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert!(text.trim().ends_with("0000000000000000"), "{text}");
    }

    #[test]
    fn short_commands() {
        assert_eq!(
            output("echo", &["hi"], Duration::from_secs(2)).as_deref(),
            Some("hi\n")
        );
        assert_eq!(output("false", &[], Duration::from_secs(2)), None);
        assert_eq!(output("sleep", &["5"], Duration::from_millis(100)), None);
    }

    #[test]
    fn output_longer_than_a_pipe_holds() {
        let out = output(
            "sh",
            &["-c", "head -c 300000 /dev/zero | tr '\\0' x"],
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(out.len(), 300_000);
    }

    #[test]
    fn a_child_left_behind_does_not_hold_the_timeout() {
        let t = Instant::now();
        output("sh", &["-c", "sleep 6 & echo hi"], Duration::from_secs(1));
        assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    }
}
