//! The daemon: owns the recorders, follows PipeWire and voxtype, keeps the
//! transcript queue, serves the socket, feeds the bar module, and starts the
//! drawer the first time it is asked for.
//!
//! Recorders are children in their own process groups (see `proc`), so a
//! stop ends everything they started, and a daemon that dies takes them
//! with it. On Windows and macOS the daemon records meetings itself (see
//! `capture`). What is recording lives in `$XDG_RUNTIME_DIR/logbook/live.json`,
//! which a reboot clears; a daemon that finds one from a crashed daemon ends
//! its groups and finishes its meeting.
//!
//! Nothing here polls for state. The clock ticks once a second only while
//! something records, Switchyard is asked how a transcript is doing only
//! while one is out with it, and the config is watched (on Windows and
//! macOS its time is looked at instead).
//!
//! A recording is over when its recorder is: until then it stays in the
//! state, the lamp and `live.json`, so nothing says the mic is closed while
//! it is open, and a crash while stopping is cleaned up like any other.

use crate::capture::Recorder;
use crate::proc::{self, Owned, Sig};
use crate::queue::{Ended, Queue, Saw};
use anyhow::{anyhow, Result};
use logbook_core::config::Config;
use logbook_core::model::{
    self, Dictation, History, Job, JobState, Kind, Meeting, MicUser, Recording, Screen,
    ScreenPhase, Snapshot, Transcript,
};
use logbook_core::protocol::{Event, Reply, Request, SubKind, What};
use logbook_core::transport::{Listener, Stream};
use logbook_core::{library, now, paths, time, yard};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How often the config file is looked at where it is not watched.
const CONFIG_EVERY: Duration = Duration::from_secs(2);
/// How often Switchyard is asked about a transcript it holds.
const YARD_EVERY: Duration = Duration::from_secs(3);
/// How soon a Switchyard that did not answer is asked again.
const YARD_SILENT: f64 = 30.0;
/// A recorder that dies sooner than this after starting has failed.
const QUICK_DEATH: Duration = Duration::from_secs(3);
/// How long to wait before each next try, after a recorder that failed. One
/// more failure than this stops the meeting: PipeWire restarting should not
/// end it, and a mic that is not there should not look recorded for long.
const RETRIES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// A recorder whose file has not grown for this long records nothing.
const SILENT: Duration = Duration::from_secs(5);
/// How long voxtype may hold the mic without saying it listens before it
/// counts as an app like any other: it opens the mic just before it says so.
const VOX_GRACE: Duration = Duration::from_secs(1);
/// How often, and how many times, to try to give back do not disturb when
/// swaync does not answer.
const DND_RETRY: Duration = Duration::from_secs(10);
const DND_TRIES: u32 = 6;
/// Less audio than this is no recording.
const HEARD: f64 = 0.5;
/// How long a shutdown waits for recorders other threads are stopping.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(12);

struct MeetingRun {
    info: Meeting,
    /// The input, as it was when the meeting started: a config saved since
    /// does not move a meeting to another mic.
    source: String,
    /// `None` while it is being stopped, and between one that died and the
    /// next.
    rec: Option<Box<dyn Recorder>>,
    /// The recorder's process, until it has ended.
    pid: Option<i32>,
    chunk_started: Instant,
    /// The next chunk's recorder is being started.
    rotating: bool,
    /// Recorders in a row that failed.
    deaths: u32,
    /// When to try again after one did.
    retry_at: Option<Instant>,
    /// The problem shown is about this meeting's recorder, and goes when a
    /// recorder works again.
    trouble: bool,
    growth: Growth,
}

/// Whether the chunk being written grows.
struct Growth {
    path: String,
    size: u64,
    since: Instant,
    /// It has not, and the user was told.
    silent: bool,
}

impl Growth {
    fn new(path: &str) -> Growth {
        Growth {
            path: path.into(),
            size: 0,
            since: Instant::now(),
            silent: false,
        }
    }

    /// Takes the chunk's size. True once, when it has not grown for long
    /// enough.
    fn went_silent(&mut self, path: &str, size: u64, now: Instant) -> bool {
        if self.path != path || self.size != size {
            self.path = path.into();
            self.size = size;
            self.since = now;
            self.silent = false;
            return false;
        }
        !std::mem::replace(&mut self.silent, now.duration_since(self.since) >= SILENT)
            && self.silent
    }
}

struct ScreenRun {
    info: Screen,
    /// `None` while it is being stopped.
    rec: Option<Owned>,
    pid: i32,
}

/// A capture in its loudness pass.
struct SaveRun {
    info: Screen,
    pgid: Option<i32>,
}

/// What `live.json` holds: enough for a new daemon to clean up after a
/// crashed one.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
struct Live {
    meeting: Option<String>,
    meeting_pgid: Option<i32>,
    screen: Option<String>,
    screen_pgid: Option<i32>,
    transcribe_pgid: Option<i32>,
    /// Chunk recorders being stopped, and loudness passes.
    other_pgids: Vec<i32>,
    /// Captures in their loudness pass.
    saving: Vec<String>,
    dnd_held: bool,
}

struct State {
    cfg: Config,
    cfg_error: Option<String>,
    meeting: Option<MeetingRun>,
    /// A meeting's first recorder is being started.
    starting: bool,
    screen: Option<ScreenRun>,
    saving: Vec<SaveRun>,
    /// The last chunks' recorders, while they close their files.
    retiring: Vec<i32>,
    /// Recorders being started or stopped off the lock; a shutdown waits
    /// for them.
    inflight: usize,
    /// The daemon is shutting down: nothing starts any more.
    closing: bool,
    dictation: Dictation,
    mic: Vec<MicUser>,
    mic_known: bool,
    /// Since when voxtype has had the mic without saying it listens.
    vox_since: Option<Instant>,
    queue: Queue,
    /// A transcript run without Switchyard, and which run it is.
    direct: Option<(u64, Owned)>,
    recordings: Vec<Recording>,
    /// voxtype's dictation history, as it last answered.
    history: History,
    dnd_held: bool,
    /// When to try again to give it back, and how often that failed.
    dnd_retry: Option<Instant>,
    dnd_tries: u32,
    problem: Option<String>,
    snap: Snapshot,
    boards: Vec<Stream>,
    bars: Vec<Stream>,
    bar_line: String,
    pending: Option<Event>,
    board_started: Option<Instant>,
    visible: bool,
    /// Our recorders' pids, for telling our streams from others'.
    our_pids: Vec<u32>,
    graph: Option<crate::micwatch::Seen>,
}

pub struct Daemon {
    state: Mutex<State>,
    cv: Condvar,
    /// Serializes do not disturb changes, which run outside the state lock.
    dnd: Mutex<()>,
    /// Serializes history reads, so a slow one never lands after a newer
    /// one, and scans of the recordings the same way.
    history_scan: Mutex<()>,
    library_scan: Mutex<()>,
    /// Held while Switchyard is asked about a transcript.
    looking: Mutex<()>,
}

type Shared = Arc<Daemon>;

impl Daemon {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn send_line(s: &mut Stream, line: &str) -> bool {
    s.write_all(line.as_bytes())
        .and_then(|_| s.write_all(b"\n"))
        .and_then(|_| s.flush())
        .is_ok()
}

fn broadcast(subs: &mut Vec<Stream>, line: &str) -> usize {
    subs.retain_mut(|s| send_line(s, line));
    subs.len()
}

fn event_line(e: &Event) -> String {
    serde_json::to_string(e).unwrap_or_default()
}

/// When the config file was last changed, where it is not watched.
#[cfg(not(target_os = "linux"))]
fn config_mtime() -> Option<std::time::SystemTime> {
    std::fs::metadata(paths::config_file())
        .and_then(|m| m.modified())
        .ok()
}

#[cfg(target_os = "linux")]
pub fn notify(title: &str, body: &str, icon: &str) {
    proc::detach("notify-send", &["-a", "Logbook", "-i", icon, title, body]);
}

#[cfg(target_os = "macos")]
pub fn notify(title: &str, body: &str, _icon: &str) {
    let script = format!(
        "display notification {} with title {}",
        applescript(body),
        applescript(&format!("Logbook: {title}"))
    );
    proc::detach("osascript", &["-e", &script]);
}

/// A string literal for AppleScript.
#[cfg(target_os = "macos")]
fn applescript(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Windows notifications need an installed app identity; until Logbook has
/// one, `logbook status` and the log say what happened.
#[cfg(windows)]
pub fn notify(title: &str, body: &str, _icon: &str) {
    log!("{title}: {body}");
}

// ---------------------------------------------------------------- snapshot

fn transcript_state(jobs: &[Job], r: &Recording) -> Transcript {
    if r.kind != Kind::Meeting {
        return Transcript::None;
    }
    match jobs.iter().find(|j| j.dir == r.path) {
        Some(j) => match j.state {
            JobState::Queued => Transcript::Queued,
            JobState::Running => Transcript::Running,
            JobState::Failed => Transcript::Failed,
        },
        None => r.transcript,
    }
}

/// Recomputes the snapshot and pushes what changed. A clock that only moved
/// is not a change: the drawer keeps its own.
fn refresh(st: &mut State) {
    let t = now();
    let mut recordings = st.recordings.clone();
    for r in &mut recordings {
        r.transcript = transcript_state(st.queue.jobs(), r);
    }
    let mut snap = Snapshot {
        version: env!("CARGO_PKG_VERSION").into(),
        now: t,
        lamp: Default::default(),
        meeting: st.meeting.as_ref().map(|m| m.info.clone()),
        screen: st.screen.as_ref().map(|s| s.info.clone()),
        saving: st.saving.iter().map(|s| s.info.clone()).collect(),
        dictation: st.dictation,
        mic: st.mic.clone(),
        mic_known: st.mic_known,
        jobs: st.queue.jobs().to_vec(),
        recordings,
        history: st.history.clone(),
        dnd_held: st.dnd_held,
        config_error: st.cfg_error.clone(),
        problem: st.problem.clone(),
    };
    snap.lamp = model::lamp(&snap);
    let bar = serde_json::to_string(&crate::bar::line(&snap, &st.cfg)).unwrap_or_default();
    if bar != st.bar_line {
        st.bar_line = bar.clone();
        broadcast(&mut st.bars, &bar);
    }
    if !st.boards.is_empty() && !st.snap.same_but_for_now(&snap) {
        let ev = event_line(&Event::Snapshot {
            snapshot: Box::new(snap.clone()),
        });
        broadcast(&mut st.boards, &ev);
    }
    st.snap = snap;
}

fn write_live(st: &State) {
    let mut other = st.retiring.clone();
    other.extend(st.saving.iter().filter_map(|s| s.pgid));
    let live = Live {
        meeting: st.meeting.as_ref().map(|m| m.info.dir.clone()),
        meeting_pgid: st.meeting.as_ref().and_then(|m| m.pid),
        screen: st.screen.as_ref().map(|s| s.info.path.clone()),
        screen_pgid: st.screen.as_ref().map(|s| s.pid),
        transcribe_pgid: st.direct.as_ref().map(|(_, r)| r.pid()),
        other_pgids: other,
        saving: st.saving.iter().map(|s| s.info.path.clone()).collect(),
        dnd_held: st.dnd_held,
    };
    let path = paths::live_file();
    if live == Live::default() {
        let _ = std::fs::remove_file(path);
        return;
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, serde_json::to_string(&live).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}

fn update_pids(st: &mut State) {
    let mut v: Vec<u32> = st.retiring.iter().map(|p| *p as u32).collect();
    v.extend(
        st.meeting
            .as_ref()
            .and_then(|m| m.pid)
            .into_iter()
            .chain(st.screen.as_ref().map(|s| s.pid))
            .map(|p| p as u32),
    );
    st.our_pids = v;
    recompute_mic(st);
}

/// Works out who has the mic. A voxtype stream is dictation while voxtype
/// says it listens or types, and for a moment around that; held longer, it
/// is an app on the mic. The ticker comes back when that moment is over.
fn recompute_mic(st: &mut State) {
    let Some(g) = &st.graph else {
        st.mic.clear();
        st.mic_known = false;
        st.vox_since = None;
        return;
    };
    st.mic_known = true;
    if !st.cfg.mic.watch {
        st.mic.clear();
        st.vox_since = None;
        return;
    }
    let says = matches!(st.dictation, Dictation::Recording | Dictation::Transcribing);
    let users = |dictating: bool| {
        crate::micwatch::users(g, &st.our_pids, dictating, |b, a| st.cfg.ignored(b, a))
    };
    let mic = users(says);
    if says || !logbook_core::mic::has_voxtype(&mic) {
        st.vox_since = None;
        st.mic = mic;
        return;
    }
    let since = *st.vox_since.get_or_insert_with(Instant::now);
    st.mic = if since.elapsed() < VOX_GRACE {
        users(true)
    } else {
        mic
    };
}

/// When the ticker should work out the mic again.
fn vox_due(st: &State) -> Option<Instant> {
    let shown = st.mic.iter().any(|u| u.dictation);
    st.vox_since.filter(|_| shown).map(|t| t + VOX_GRACE)
}

/// Whether a job's transcript was written after it was queued.
fn made(j: &Job) -> bool {
    library::written_since(&Path::new(&j.dir).join(library::TRANSCRIPT), j.queued_at)
}

/// Lists the recordings on disk again, off the lock.
fn rescan(d: &Shared) {
    let d = d.clone();
    std::thread::spawn(move || {
        let _g = d.library_scan.lock().unwrap_or_else(|e| e.into_inner());
        let (meetings, screens, limit, skip) = {
            let st = d.lock();
            let mut skip = vec![];
            if let Some(m) = &st.meeting {
                skip.push(m.info.dir.clone());
            }
            if let Some(s) = &st.screen {
                skip.push(s.info.path.clone());
            }
            skip.extend(st.saving.iter().map(|s| s.info.path.clone()));
            (
                st.cfg.meeting_dir(),
                st.cfg.screen_dir(),
                st.cfg.drawer.recent.max(1),
                skip,
            )
        };
        let skip: Vec<&str> = skip.iter().map(String::as_str).collect();
        let list = library::scan(&meetings, &screens, limit, &skip);
        // Jobs whose transcript was made by a worker nobody heard from.
        let waiting: Vec<Job> = d.lock().queue.jobs().to_vec();
        let made: Vec<String> = waiting.into_iter().filter(made).map(|j| j.dir).collect();
        let mut st = d.lock();
        st.recordings = list;
        if st.queue.settle(|j| made.contains(&j.dir) && self::made(j)) {
            save_queue(&st);
        }
        refresh(&mut st);
    });
}

/// voxtype, the dictation backend, runs only on Linux.
const VOXTYPE: bool = cfg!(target_os = "linux");

/// How long `voxtype history list` may take; it reads a week of day files
/// and gunzips older ones only as far as it needs.
const HISTORY_WAIT: Duration = Duration::from_secs(10);

/// Asks voxtype for its dictation history again, off the lock. voxtype is
/// the backend: Logbook reads what `voxtype history list --json` prints and
/// never the day files. Without voxtype, or with one older than 1.3, the
/// history is unknown. One that fails to answer once keeps what it said
/// last.
fn rescan_history(d: &Shared) {
    if !VOXTYPE {
        return;
    }
    let d = d.clone();
    std::thread::spawn(move || {
        let _g = d.history_scan.lock().unwrap_or_else(|e| e.into_inner());
        let limit = d.lock().cfg.drawer.recent.max(1).to_string();
        let history = proc::output(
            "voxtype",
            &["history", "list", "--json", "-n", &limit],
            HISTORY_WAIT,
        )
        .and_then(|out| logbook_core::voxtype::history(&out));
        let history = match history {
            Some(h) => h,
            None if paths::which("voxtype").is_some() => return,
            None => History::default(),
        };
        let mut st = d.lock();
        if st.history != history {
            st.history = history;
            refresh(&mut st);
        }
    });
}

// ---------------------------------------------------------- do not disturb

fn swaync(arg: &str) -> Option<bool> {
    // swaync is a Linux notification center; elsewhere Logbook leaves the
    // system's focus modes alone.
    if !cfg!(target_os = "linux") {
        return None;
    }
    let out = proc::output("swaync-client", &[arg, "-sw"], Duration::from_secs(3))?;
    match out.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Holds do not disturb on while a recording that wants it runs, and gives
/// it back after. Do not disturb that was already on is left alone.
fn sync_dnd(d: &Shared) {
    let _g = d.dnd.lock().unwrap_or_else(|e| e.into_inner());
    let (want, held) = {
        let st = d.lock();
        let want = !st.closing
            && ((st.meeting.is_some() && st.cfg.meeting.dnd)
                || (st.screen.is_some() && st.cfg.screen.dnd));
        (want, st.dnd_held)
    };
    if want && !held {
        if swaync("-D") == Some(false) && swaync("-dn") == Some(true) {
            let mut st = d.lock();
            st.dnd_held = true;
            st.dnd_tries = 0;
            write_live(&st);
            refresh(&mut st);
        }
    } else if !want && held {
        let off = swaync("-df") == Some(false);
        let mut st = d.lock();
        st.dnd_tries += 1;
        if off || st.dnd_tries >= DND_TRIES {
            st.dnd_held = false;
            if !off {
                st.problem =
                    Some("swaync does not answer, so do not disturb may still be on".into());
            }
        } else {
            st.dnd_retry = Some(Instant::now() + DND_RETRY);
        }
        write_live(&st);
        refresh(&mut st);
        d.cv.notify_all();
    }
}

// ------------------------------------------------------------------ meeting

/// A new folder for a meeting starting at `t`, and the time its name says:
/// the next second when this one's is taken (a quick restart, or the hour
/// that comes twice).
fn meeting_folder(parent: &Path, t: f64) -> Result<(PathBuf, f64)> {
    std::fs::create_dir_all(parent)
        .map_err(|e| anyhow!("cannot create {}: {e}", parent.display()))?;
    for i in 0..60 {
        let t = t + f64::from(i);
        let dir = parent.join(time::meeting_name(t));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok((dir, t)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(anyhow!("cannot create {}: {e}", dir.display())),
        }
    }
    Err(anyhow!("cannot name a folder in {}", parent.display()))
}

fn start_meeting(d: &Shared) -> Result<String> {
    let cfg = {
        let mut st = d.lock();
        if st.closing {
            return Err(anyhow!("the daemon is stopping"));
        }
        if let Some(m) = &st.meeting {
            if m.info.stopping {
                return Err(anyhow!("the last meeting is still closing its file"));
            }
            return Ok("already recording a meeting".into());
        }
        if st.starting {
            return Ok("already starting a meeting".into());
        }
        st.starting = true;
        st.inflight += 1;
        st.cfg.clone()
    };
    let source = cfg.meeting.source.clone();
    let opened = meeting_folder(&cfg.meeting_dir(), now()).and_then(|(dir, t)| {
        let chunk = dir.join(time::chunk_name(1, t));
        match crate::capture::start(&source, &chunk) {
            Ok(rec) => Ok((dir, t, chunk, rec)),
            Err(e) => {
                // Only if nothing was written.
                let _ = std::fs::remove_dir(&dir);
                Err(e)
            }
        }
    });
    let started = {
        let mut st = d.lock();
        st.starting = false;
        let r = opened.map(|(dir, t, chunk, rec)| {
            let chunk = chunk.display().to_string();
            st.meeting = Some(MeetingRun {
                info: Meeting {
                    dir: dir.display().to_string(),
                    started: t,
                    chunk: 1,
                    chunk_path: chunk.clone(),
                    marks: vec![],
                    source: if source.is_empty() {
                        "default input".into()
                    } else {
                        source.clone()
                    },
                    stopping: false,
                },
                source,
                pid: rec.pid(),
                rec: Some(rec),
                chunk_started: Instant::now(),
                rotating: false,
                deaths: 0,
                retry_at: None,
                trouble: false,
                growth: Growth::new(&chunk),
            });
            st.problem = None;
        });
        // A shutdown that began meanwhile waits for this and stops it.
        st.inflight -= 1;
        update_pids(&mut st);
        write_live(&st);
        refresh(&mut st);
        d.cv.notify_all();
        r
    };
    started?;
    sync_dnd(d);
    Ok("recording a meeting".into())
}

/// Starts the next chunk, then stops the one before, so no audio falls in
/// between. Off the lock, on a thread of its own: opening a device can take
/// seconds.
fn rotate(d: &Shared, st: &mut State) {
    if st.closing {
        return;
    }
    let Some(m) = st
        .meeting
        .as_mut()
        .filter(|m| !m.rotating && !m.info.stopping)
    else {
        return;
    };
    m.rotating = true;
    m.retry_at = None;
    let n = m.info.chunk + 1;
    let dir = m.info.dir.clone();
    let source = m.source.clone();
    st.inflight += 1;
    let d = d.clone();
    std::thread::spawn(move || {
        let path = Path::new(&dir).join(time::chunk_name(n, now()));
        let next = crate::capture::start(&source, &path);
        let mut old = None;
        let mut unwanted = None;
        {
            let mut guard = d.lock();
            let st = &mut *guard;
            // The meeting cannot go away meanwhile: a stop waits for this.
            if let Some(m) = st.meeting.as_mut() {
                match next {
                    Ok(rec) if m.info.stopping || st.closing => unwanted = Some(rec),
                    Ok(rec) => {
                        let pid = std::mem::replace(&mut m.pid, rec.pid());
                        old = m.rec.replace(rec).map(|r| (r, pid));
                        st.retiring.extend(old.iter().filter_map(|(_, pid)| *pid));
                        m.info.chunk = n;
                        m.info.chunk_path = path.display().to_string();
                        m.chunk_started = Instant::now();
                    }
                    Err(e) => {
                        st.problem = Some(format!("{e:#}"));
                        m.trouble = true;
                        // The recorder it was to replace may be fine: then
                        // this is tried again, and counts for nothing.
                        if m.rec.is_none() {
                            m.deaths += 1;
                        }
                        m.retry_at = Some(Instant::now() + wait_after(m.deaths));
                    }
                }
            }
            if unwanted.is_none() {
                if let Some(m) = st.meeting.as_mut() {
                    m.rotating = false;
                }
            }
            update_pids(st);
            write_live(st);
            refresh(st);
            d.cv.notify_all();
        }
        let retired = old.as_ref().and_then(|(_, pid)| *pid);
        if let Some((mut rec, _)) = old {
            rec.stop();
        }
        if let Some(mut rec) = unwanted {
            rec.stop();
        }
        let mut st = d.lock();
        if let Some(m) = st.meeting.as_mut().filter(|m| m.info.dir == dir) {
            m.rotating = false;
        }
        st.retiring.retain(|p| Some(*p) != retired);
        st.inflight -= 1;
        update_pids(&mut st);
        write_live(&st);
        refresh(&mut st);
        d.cv.notify_all();
    });
}

/// How long to wait before the next try after `deaths` failures in a row.
fn wait_after(deaths: u32) -> Duration {
    match deaths {
        0 => Duration::ZERO,
        n => RETRIES[(n as usize - 1).min(RETRIES.len() - 1)],
    }
}

/// How a meeting ended.
struct Stopped {
    dir: String,
    chunks: u32,
    length: f64,
}

/// Stops the meeting's recorder and then, with its file closed, ends the
/// meeting and queues its transcript in one step: whenever the daemon dies,
/// either `live.json` or the queue has the meeting. `None` when none records
/// or another thread is stopping it.
fn end_meeting(d: &Shared) -> Option<Stopped> {
    let (dir, rec) = {
        let mut st = d.lock();
        let m = st.meeting.as_mut().filter(|m| !m.info.stopping)?;
        m.info.stopping = true;
        st.inflight += 1;
        refresh(&mut st);
        // A chunk being started sees the stop and gives its recorder up.
        while st.meeting.as_ref().is_some_and(|m| m.rotating) {
            st = d.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        let m = st.meeting.as_mut()?;
        (m.info.dir.clone(), m.rec.take())
    };
    if let Some(mut rec) = rec {
        rec.stop();
    }
    let (chunks, length) = library::meeting(Path::new(&dir))
        .map(|r| (r.chunks, r.length))
        .unwrap_or((0, 0.0));
    let mut st = d.lock();
    if st.cfg.meeting.transcribe && length >= HEARD {
        st.queue.enqueue(&dir, now());
        save_queue(&st);
    }
    st.meeting = None;
    st.inflight -= 1;
    update_pids(&mut st);
    write_live(&st);
    refresh(&mut st);
    d.cv.notify_all();
    Some(Stopped {
        dir,
        chunks,
        length,
    })
}

/// Stops the meeting, because the user said so or because of `why`.
fn stop_meeting(d: &Shared, why: Option<String>) -> Option<String> {
    {
        let mut st = d.lock();
        // One that is just starting is stopped once it has.
        while st.starting {
            st = d.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if st.meeting.as_ref()?.info.stopping {
            return Some("the meeting is already stopping".into());
        }
        if why.is_some() {
            st.problem = why.clone();
        }
    }
    let s = end_meeting(d)?;
    sync_dnd(d);
    let body = format!(
        "{} \u{b7} {} chunk{} \u{b7} {}",
        time::length(s.length),
        s.chunks,
        if s.chunks == 1 { "" } else { "s" },
        paths::tilde(Path::new(&s.dir))
    );
    match why {
        None if s.length >= HEARD => notify("Meeting saved", &body, "audio-input-microphone"),
        None => notify(
            "Nothing was recorded",
            &format!(
                "The meeting has no audio \u{b7} {}",
                paths::tilde(Path::new(&s.dir))
            ),
            "dialog-error",
        ),
        Some(why) => notify(
            "Meeting recording failed",
            &format!("{why} \u{b7} kept {body}"),
            "dialog-error",
        ),
    }
    rescan(d);
    pump(d);
    Some("meeting stopped".into())
}

/// Marks this moment, in seconds of the meeting's audio: that is what the
/// transcript is cut by, and unlike the clock it does not move on while the
/// machine sleeps or the mic is away.
fn mark(d: &Shared) -> Result<String> {
    let dir = match &d.lock().meeting {
        Some(m) if !m.info.stopping => m.info.dir.clone(),
        _ => return Err(anyhow!("no meeting is recording")),
    };
    let at = library::audio_secs(Path::new(&dir));
    let mut st = d.lock();
    let Some(m) = st.meeting.as_mut().filter(|m| m.info.dir == dir) else {
        return Err(anyhow!("no meeting is recording"));
    };
    let mut marks = m.info.marks.clone();
    marks.push(at);
    library::write_marks(Path::new(&dir), &marks)?;
    let n = marks.len();
    m.info.marks = marks;
    refresh(&mut st);
    Ok(format!("mark {n} at {}", time::clock(at)))
}

// ------------------------------------------------------------------- screen

fn audio_source(cfg: &Config) -> Option<String> {
    match cfg.screen.audio.trim() {
        "none" | "" => None,
        "monitor" => proc::output("pactl", &["get-default-sink"], Duration::from_secs(3))
            .map(|s| format!("{}.monitor", s.trim()))
            .filter(|s| s != ".monitor"),
        other => Some(other.to_string()),
    }
}

fn start_screen(d: &Shared, geometry: Option<String>) -> Result<String> {
    if !cfg!(target_os = "linux") {
        return Err(anyhow!(
            "recording the screen is not on this platform yet (Linux records with wf-recorder)"
        ));
    }
    let geometry = geometry.filter(|g| !g.trim().is_empty()).ok_or_else(|| {
        anyhow!("a screen recording needs a region (logbook start screen asks slurp)")
    })?;
    let cfg = d.lock().cfg.clone();
    let audio = audio_source(&cfg);
    {
        let mut st = d.lock();
        if st.closing {
            return Err(anyhow!("the daemon is stopping"));
        }
        if let Some(s) = &st.screen {
            if s.rec.is_none() {
                return Err(anyhow!("the last capture is still closing its file"));
            }
            return Ok("already recording the screen".into());
        }
        let dir = st.cfg.screen_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|e| anyhow!("cannot create {}: {e}", dir.display()))?;
        let t = now();
        let path = dir.join(time::screen_name(t));
        let mut cmd = Command::new("wf-recorder");
        cmd.args(["-y", "-g", geometry.trim()]);
        if let Some(a) = &audio {
            cmd.arg(format!("--audio={a}"));
        }
        cmd.arg("-f")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let rec = proc::spawn(cmd, Sig::Int)?;
        st.screen = Some(ScreenRun {
            info: Screen {
                path: path.display().to_string(),
                started: t,
                phase: ScreenPhase::Recording,
                geometry: geometry.trim().to_string(),
                processing_since: None,
            },
            pid: rec.pid(),
            rec: Some(rec),
        });
        st.problem = None;
        update_pids(&mut st);
        write_live(&st);
        refresh(&mut st);
        d.cv.notify_all();
    }
    sync_dnd(d);
    Ok("recording the screen".into())
}

/// Stops wf-recorder and moves the capture on to its loudness pass. `None`
/// when no capture records.
fn end_screen(d: &Shared, grace: Duration) -> Option<Result<Screen, String>> {
    let mut rec = {
        let mut st = d.lock();
        let s = st.screen.as_mut()?;
        let Some(rec) = s.rec.take() else {
            return Some(Err("the screen capture is already stopping".into()));
        };
        st.inflight += 1;
        rec
    };
    // wf-recorder writes the MP4 index on SIGINT; give it time.
    rec.stop(Sig::Int, grace);
    drop(rec);
    let mut st = d.lock();
    let ended = st.screen.take().map(|s| {
        let info = Screen {
            phase: ScreenPhase::Processing,
            processing_since: Some(now()),
            ..s.info
        };
        st.saving.push(SaveRun {
            info: info.clone(),
            pgid: None,
        });
        info
    });
    st.inflight -= 1;
    update_pids(&mut st);
    write_live(&st);
    refresh(&mut st);
    d.cv.notify_all();
    ended.map(Ok)
}

/// Stops wf-recorder, then runs the loudness pass with the lamp amber. The
/// next capture can start meanwhile.
fn stop_screen(d: &Shared) -> Option<String> {
    let info = match end_screen(d, Duration::from_secs(10))? {
        Ok(i) => i,
        Err(said) => return Some(said),
    };
    sync_dnd(d);
    let d2 = d.clone();
    std::thread::spawn(move || {
        let path = Path::new(&info.path);
        let there = path.exists();
        let loudnorm = d2.lock().cfg.screen.loudnorm;
        if loudnorm && there {
            if let Err(e) = normalize(&d2, path) {
                d2.lock().problem = Some(format!("loudness pass: {e:#}"));
            }
        }
        {
            let mut st = d2.lock();
            st.saving.retain(|s| s.info.path != info.path);
            if !there {
                st.problem = Some("wf-recorder wrote no file".into());
            }
            write_live(&st);
            refresh(&mut st);
        }
        if there {
            let len = logbook_core::media::read_mp4(path)
                .map(time::length)
                .unwrap_or_default();
            notify(
                "Screen recording saved",
                &format!("{len} \u{b7} {}", paths::tilde(path)),
                "video-x-generic",
            );
        } else {
            notify(
                "Screen recording failed",
                "wf-recorder wrote no file",
                "dialog-error",
            );
        }
        rescan(&d2);
    });
    Some("screen recording stopped".into())
}

/// Where the loudness pass writes, beside the capture.
fn normalized(path: &Path) -> PathBuf {
    path.with_extension("normalized.mp4")
}

/// `ffmpeg -af loudnorm -c:v copy`, written beside the capture and moved
/// over it when it worked.
fn normalize(d: &Shared, path: &Path) -> Result<()> {
    let tmp = normalized(path);
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-y", "-loglevel", "error", "-i"])
        .arg(path)
        .args(["-af", "loudnorm", "-c:v", "copy"])
        .arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut job = proc::spawn(cmd, Sig::Term)?;
    {
        let mut st = d.lock();
        if let Some(s) = st
            .saving
            .iter_mut()
            .find(|s| Path::new(&s.info.path) == path)
        {
            s.pgid = Some(job.pid());
        }
        write_live(&st);
    }
    // It runs many times faster than the capture did.
    let length = logbook_core::media::read_mp4(path).unwrap_or(0.0);
    let status = job.wait_within(Duration::from_secs(60 + length.clamp(0.0, 86_400.0) as u64));
    let result = match status {
        Some(s) if s.success() && tmp.exists() => {
            std::fs::rename(&tmp, path)?;
            return Ok(());
        }
        Some(s) => Err(anyhow!("ffmpeg exited with {s}")),
        None => {
            job.stop(Sig::Term, Duration::from_secs(2));
            Err(anyhow!("ffmpeg did not finish; the capture is as recorded"))
        }
    };
    let _ = std::fs::remove_file(&tmp);
    result
}

// -------------------------------------------------------------- transcripts

fn save_queue(st: &State) {
    let _ = std::fs::create_dir_all(paths::state_dir());
    let path = paths::queue_file();
    let tmp = path.with_extension("tmp");
    let text = serde_json::to_string_pretty(&st.queue.saved()).unwrap_or_default();
    // Synced, so a power cut right after a meeting does not leave an empty
    // file where the queue was.
    let written = std::fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()).and_then(|_| f.sync_all()))
        .and_then(|_| std::fs::rename(&tmp, &path));
    if let Err(e) = written {
        log!("cannot save the transcript queue: {e}");
    }
}

fn load_queue() -> Queue {
    let path = paths::queue_file();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Queue::default();
    };
    match serde_json::from_str::<Vec<Job>>(&text) {
        Ok(jobs) => {
            let mut q = Queue::load(jobs, |dir| Path::new(dir).is_dir());
            q.settle(made);
            q
        }
        Err(e) => {
            let aside = path.with_extension("json.bad");
            log!(
                "cannot read the transcript queue ({e}); it is now {}",
                aside.display()
            );
            let _ = std::fs::rename(&path, aside);
            Queue::default()
        }
    }
}

fn enqueue(d: &Shared, dir: &str) {
    let meetings = d.lock().cfg.meeting_dir();
    let dir = paths::under(&meetings, Path::new(dir))
        .display()
        .to_string();
    {
        let mut st = d.lock();
        if !st.queue.enqueue(&dir, now()) {
            return;
        }
        save_queue(&st);
        refresh(&mut st);
    }
    pump(d);
}

/// Starts the next queued transcript when none is running.
fn pump(d: &Shared) {
    let (id, dir, cfg) = {
        let mut st = d.lock();
        if st.closing {
            return;
        }
        let Some((id, dir)) = st.queue.next(now()) else {
            // Something may wait for a time; the ticker comes back then.
            d.cv.notify_all();
            return;
        };
        refresh(&mut st);
        (id, dir, st.cfg.clone())
    };
    let d = d.clone();
    std::thread::spawn(move || {
        let t = &cfg.transcribe;
        let use_yard = match t.runner.as_str() {
            "direct" => false,
            "switchyard" => true,
            _ => yard::snapshot().is_some_and(|s| s.task(&t.task).is_some()),
        };
        let mut failed = None;
        if use_yard {
            let params = BTreeMap::from([("dir".to_string(), yard::dir_param(&dir))]);
            let run = yard::run(&t.task, &params);
            let mut st = d.lock();
            match run {
                yard::Run::Started => st.queue.began(id, "switchyard"),
                // The last transcript's task ends a moment after its worker
                // reports, or a worker from before a restart still runs.
                yard::Run::Busy(_) => {
                    st.queue
                        .put_back(id, "Switchyard", now() + YARD_EVERY.as_secs_f64())
                }
                yard::Run::Silent => st.queue.put_back(
                    id,
                    "Switchyard, which is not answering",
                    now() + YARD_SILENT,
                ),
                yard::Run::Refused(e) => failed = Some(e),
            }
        } else if let Err(e) = start_direct(&d, id, &dir, &cfg) {
            failed = Some(format!("{e:#}"));
        }
        if let Some(e) = failed {
            let ended = d.lock().queue.end(id, false, Some(e));
            after(&d, ended);
            return;
        }
        refresh(&mut d.lock());
        d.cv.notify_all();
    });
}

/// Runs `logbook transcribe <dir>` under `transcribe.wrap` (lowprio), as a
/// child in its own group.
fn start_direct(d: &Shared, id: u64, dir: &str, cfg: &Config) -> Result<()> {
    let exe = paths::exe()?;
    let wrap: Vec<&String> = cfg
        .transcribe
        .wrap
        .iter()
        .filter(|w| !w.trim().is_empty())
        .collect();
    let usable = wrap.first().is_some_and(|w| paths::which(w).is_some());
    let mut cmd = if usable {
        let mut c = Command::new(wrap[0]);
        c.args(&wrap[1..]).arg(&exe);
        c
    } else if cfg!(unix) {
        // No lowprio: nice keeps it behind the desktop at least.
        let mut c = Command::new("nice");
        c.args(["-n", "19"]).arg(&exe);
        c
    } else {
        // Windows: its job runs at below normal priority.
        Command::new(&exe)
    };
    cmd.arg("transcribe").arg(dir).stdin(Stdio::null());
    let _ = std::fs::create_dir_all(paths::state_dir());
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths::state_dir().join("transcribe.log"))
    {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(f).stderr(f2);
        }
    }
    let owned = proc::spawn_low(cmd, Sig::Term)?;
    let mut st = d.lock();
    if !st.queue.is_out(id) {
        // It was quick, and has reported already.
        drop(st);
        std::thread::spawn(move || owned.reap(Duration::from_secs(5)));
        return Ok(());
    }
    st.queue.began(id, "direct");
    st.direct = Some((id, owned));
    write_live(&st);
    Ok(())
}

/// A worker reported that it is done.
fn finish(d: &Shared, dir: &str, ok: bool, error: Option<String>) {
    let ended = d.lock().queue.report(dir, ok, error);
    if ended.is_none() {
        // A run from a terminal: the list shows its transcript.
        rescan(d);
        return;
    }
    after(d, ended);
}

/// What follows a job that ended, by the worker's report or because its
/// process or Switchyard task did.
fn after(d: &Shared, ended: Option<Ended>) {
    let Some(e) = ended else {
        return;
    };
    {
        let mut st = d.lock();
        // The worker reports just before it exits.
        if st.direct.as_ref().is_some_and(|(id, _)| Some(*id) == e.run) {
            if let Some((_, o)) = st.direct.take() {
                std::thread::spawn(move || o.reap(Duration::from_secs(5)));
            }
        }
        write_live(&st);
        save_queue(&st);
        refresh(&mut st);
    }
    let name = Path::new(&e.dir)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if e.ok {
        notify("Transcript ready", &name, "text-x-generic");
    } else {
        notify("Transcript failed", &name, "dialog-error");
    }
    rescan(d);
    pump(d);
}

/// Checks on a transcript held by Switchyard or run directly.
fn watch_job(d: &Shared) {
    // A slow answer does not pile up questions.
    let Ok(_g) = d.looking.try_lock() else {
        return;
    };
    let (id, job, task) = {
        let mut st = d.lock();
        let Some((id, job)) = st.queue.out().map(|(id, j)| (id, j.clone())) else {
            return;
        };
        // A direct run that ended without reporting.
        if job.runner.as_deref() == Some("direct") {
            let status = st
                .direct
                .as_mut()
                .filter(|(i, _)| *i == id)
                .and_then(|(_, o)| o.try_wait());
            if let Some(s) = status {
                st.direct = None;
                let ended = st.queue.end(
                    id,
                    s.success() && made(&job),
                    Some(format!(
                        "logbook transcribe exited with {s}; see ~/.local/state/logbook/transcribe.log"
                    )),
                );
                drop(st);
                after(d, ended);
            }
            return;
        }
        (id, job, st.cfg.transcribe.task.clone())
    };
    if job.runner.as_deref() != Some("switchyard") {
        return;
    }
    let saw = match yard::snapshot() {
        None => Saw::Nothing("Switchyard stopped before the transcript was done".into()),
        Some(snap) => match snap.task(&task) {
            None => Saw::Nothing(format!("Switchyard has no task {task}")),
            Some(t) if matches!(t.phase.as_str(), "queued" | "waiting" | "building") => {
                Saw::Busy(snap.behind(&task))
            }
            Some(t) => Saw::Idle(t.message.clone()),
        },
    };
    let made = made(&job);
    let ended = {
        let mut st = d.lock();
        let ended = st.queue.look(id, saw, made);
        refresh(&mut st);
        ended
    };
    after(d, ended);
}

/// Takes a config that may have changed. A broken one changes nothing.
fn config_changed(d: &Shared) {
    let last = d.lock().cfg.clone();
    let (cfg, err) = Config::reload(&last);
    let mut st = d.lock();
    if st.cfg == cfg && st.cfg_error == err {
        return;
    }
    let lists = (
        &st.cfg.meeting.dir,
        &st.cfg.screen.dir,
        st.cfg.drawer.recent,
    ) != (&cfg.meeting.dir, &cfg.screen.dir, cfg.drawer.recent);
    st.cfg = cfg;
    st.cfg_error = err;
    recompute_mic(&mut st);
    refresh(&mut st);
    drop(st);
    if lists {
        rescan(d);
    }
}

// ------------------------------------------------------------------- ticker

/// What a look at the meeting's recorder calls for.
enum Next {
    Nothing,
    Rotate,
    /// Nothing is being recorded: tell the user.
    Say(String),
    Fail(String),
}

/// Looks at the meeting's recorder: the next chunk, one that died, one that
/// records nothing.
fn look_at_meeting(st: &mut State) -> Next {
    let chunk = Duration::from_secs(st.cfg.meeting.chunk.max(10));
    let Some(m) = st.meeting.as_mut() else {
        return Next::Nothing;
    };
    if m.info.stopping || m.rotating {
        return Next::Nothing;
    }
    let now = Instant::now();
    if let Some(rec) = m.rec.as_mut() {
        let Some(status) = rec.ended() else {
            if m.trouble
                && m.retry_at.is_none()
                && !m.growth.silent
                && m.chunk_started.elapsed() >= QUICK_DEATH
            {
                // The retry took.
                m.deaths = 0;
                m.trouble = false;
                st.problem = None;
            }
            let size = std::fs::metadata(&m.info.chunk_path)
                .map(|f| f.len())
                .unwrap_or(0);
            if m.growth.went_silent(&m.info.chunk_path, size, now) {
                let e = format!("{} is running but records nothing", rec.name());
                m.trouble = true;
                st.problem = Some(e.clone());
                return Next::Say(e);
            }
            let due = m.retry_at.unwrap_or(m.chunk_started + chunk);
            return if now >= due {
                Next::Rotate
            } else {
                Next::Nothing
            };
        };
        let quick = m.chunk_started.elapsed() < QUICK_DEATH;
        m.deaths = if quick { m.deaths + 1 } else { 0 };
        let name = rec.name();
        m.rec = None;
        m.pid = None;
        m.retry_at = Some(now + wait_after(m.deaths));
        if quick {
            m.trouble = true;
            st.problem = Some(format!("{name} keeps exiting ({status}); trying again"));
        }
        if m.deaths as usize > RETRIES.len() {
            return Next::Fail(format!("{name} keeps exiting ({status})"));
        }
        update_pids(st);
        write_live(st);
    } else if m.deaths as usize > RETRIES.len() {
        // The last tries could not even start one.
        return Next::Fail(
            st.problem
                .clone()
                .unwrap_or_else(|| "the recorder keeps failing".into()),
        );
    }
    let due = st.meeting.as_ref().and_then(|m| m.retry_at);
    if due.is_none_or(|t| now >= t) {
        Next::Rotate
    } else {
        Next::Nothing
    }
}

/// Ticks the clock and rotates chunks while recording, watches the
/// recorders, checks on transcripts, and comes back for whatever waits for a
/// time. With nothing of that, it sleeps.
fn ticker(d: Shared) {
    let mut yard_at = Instant::now();
    #[cfg(not(target_os = "linux"))]
    let mut config = (Instant::now(), config_mtime());
    loop {
        let mut st = d.lock();
        let recording = st.meeting.is_some() || st.screen.is_some();
        let job = st.queue.running().is_some();
        let mut wait = Duration::from_secs(3600);
        if recording {
            wait = Duration::from_secs(1);
        }
        if job {
            wait = wait.min(YARD_EVERY);
        }
        if !cfg!(target_os = "linux") {
            wait = wait.min(CONFIG_EVERY);
        }
        if let Some(t) = st.queue.waits_until().filter(|_| !st.closing) {
            wait = wait.min(Duration::from_secs_f64((t - now()).clamp(0.0, YARD_SILENT)));
        }
        for t in [vox_due(&st), st.dnd_retry].into_iter().flatten() {
            wait = wait.min(t.saturating_duration_since(Instant::now()));
        }
        st =
            d.cv.wait_timeout(st, wait)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);

        let mut fail_meeting = None;
        let mut say = None;
        match look_at_meeting(&mut st) {
            Next::Nothing => {}
            Next::Say(e) => say = Some(e),
            Next::Rotate => rotate(&d, &mut st),
            Next::Fail(e) => fail_meeting = Some(e),
        }
        // wf-recorder that ended on its own (the output went away).
        let screen_died = st
            .screen
            .as_mut()
            .and_then(|s| s.rec.as_mut())
            .and_then(|r| r.try_wait())
            .is_some();
        if vox_due(&st).is_some_and(|t| Instant::now() >= t) {
            recompute_mic(&mut st);
        }
        let dnd = st.dnd_retry.is_some_and(|t| Instant::now() >= t);
        if dnd {
            st.dnd_retry = None;
        }
        let start_job = st.queue.waits_until().is_some_and(|t| now() >= t);
        let check_job = st.queue.running().is_some() && yard_at.elapsed() >= YARD_EVERY;
        refresh(&mut st);
        drop(st);

        if let Some(e) = say {
            notify("Nothing is being recorded", &e, "dialog-error");
        }
        if let Some(e) = fail_meeting {
            stop_meeting(&d, Some(e));
        }
        if screen_died {
            stop_screen(&d);
        }
        if dnd {
            let d = d.clone();
            std::thread::spawn(move || sync_dnd(&d));
        }
        if start_job {
            pump(&d);
        }
        if check_job {
            yard_at = Instant::now();
            let d = d.clone();
            std::thread::spawn(move || watch_job(&d));
        }
        #[cfg(not(target_os = "linux"))]
        if config.0.elapsed() >= CONFIG_EVERY {
            let m = config_mtime();
            if m != config.1 {
                config_changed(&d);
            }
            config = (Instant::now(), m);
        }
    }
}

// -------------------------------------------------------------------- board

/// The drawer is the Linux layer-shell panel; elsewhere `logbook status`
/// stands in for it.
const DRAWER: bool = cfg!(target_os = "linux");

fn spawn_board() {
    let exe = paths::exe().ok();
    let local = exe
        .as_ref()
        .and_then(|e| e.parent())
        .map(|dir| dir.join("logbook-board"))
        .filter(|p| p.exists());
    let bin = local
        .map(|p| p.into_os_string())
        .unwrap_or_else(|| "logbook-board".into());
    let log = paths::board_log();
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut cmd = proc::command(&bin);
    cmd.stdin(Stdio::null());
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
    {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(f).stderr(f2);
        }
    }
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => log!("cannot start {}: {e}", bin.to_string_lossy()),
    }
}

fn to_board(st: &mut State, ev: Event) {
    if broadcast(&mut st.boards, &event_line(&ev)) > 0 {
        return;
    }
    let show = match ev {
        Event::Toggle { anchor } | Event::Show { anchor } => Event::Show { anchor },
        other => other,
    };
    if matches!(show, Event::Hide) {
        return;
    }
    if !DRAWER {
        return;
    }
    st.pending = Some(show);
    if st
        .board_started
        .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
    {
        st.board_started = Some(Instant::now());
        spawn_board();
    }
}

// ------------------------------------------------------------------- socket

fn reply_of(r: Result<String>) -> Reply {
    match r {
        Ok(m) => Reply::msg(m),
        Err(e) => Reply::err(format!("{e:#}")),
    }
}

/// Replies to a start. One that failed also shows in the drawer and as a
/// notification: a key bind has no terminal to say it in.
fn reply_of_start(d: &Shared, r: Result<String>) -> Reply {
    if let Err(e) = &r {
        let e = format!("{e:#}");
        let mut st = d.lock();
        st.problem = Some(e.clone());
        refresh(&mut st);
        drop(st);
        notify("Recording did not start", &e, "dialog-error");
    }
    reply_of(r)
}

fn stop(d: &Shared, what: Option<What>) -> Reply {
    let mut said = vec![];
    if matches!(what, None | Some(What::Meeting)) {
        if let Some(m) = stop_meeting(d, None) {
            said.push(m);
        }
    }
    if matches!(what, None | Some(What::Screen)) {
        if let Some(m) = stop_screen(d) {
            said.push(m);
        }
    }
    if said.is_empty() {
        Reply::msg(match what {
            Some(What::Meeting) => "no meeting is recording",
            Some(What::Screen) => "the screen is not recording",
            None => "nothing is recording",
        })
    } else {
        Reply::msg(said.join(", "))
    }
}

fn handle(d: Shared, listener: &Listener, stream: Stream) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut writer = stream;
    let mut reader = BufReader::new(read_half);
    let _ = writer.set_read_timeout(Some(Duration::from_secs(2)));
    if !listener.authorize(&mut reader) {
        return;
    }
    let _ = writer.set_read_timeout(None);
    for line in reader.lines() {
        let Ok(line) = line else { return };
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::err(format!("bad request: {e}")))
                        .unwrap_or_default(),
                );
                continue;
            }
        };
        let reply = match req {
            Request::Ping => Reply {
                version: Some(env!("CARGO_PKG_VERSION").into()),
                ..Reply::ok()
            },
            Request::Snapshot => {
                let mut st = d.lock();
                refresh(&mut st);
                Reply {
                    snapshot: Some(Box::new(st.snap.clone())),
                    ..Reply::ok()
                }
            }
            Request::Subscribe { kind } => {
                let _ = writer.set_write_timeout(Some(Duration::from_secs(2)));
                let mut st = d.lock();
                match kind {
                    SubKind::Board => {
                        let mut ok = send_line(
                            &mut writer,
                            &event_line(&Event::Snapshot {
                                snapshot: Box::new(st.snap.clone()),
                            }),
                        );
                        if let Some(p) = st.pending.take() {
                            ok &= send_line(&mut writer, &event_line(&p));
                        }
                        if ok {
                            st.boards.push(writer);
                        }
                    }
                    SubKind::Bar => {
                        let line = st.bar_line.clone();
                        if line.is_empty() || send_line(&mut writer, &line) {
                            st.bars.push(writer);
                        }
                    }
                }
                return;
            }
            Request::Toggle { .. } | Request::Show { .. } if !DRAWER => Reply::err(
                "the drawer is not on this platform yet; `logbook status` shows the same",
            ),
            Request::Toggle { anchor } => {
                to_board(&mut d.lock(), Event::Toggle { anchor });
                Reply::ok()
            }
            Request::Show { anchor } => {
                to_board(&mut d.lock(), Event::Show { anchor });
                Reply::ok()
            }
            Request::Hide => {
                let mut st = d.lock();
                st.pending = None;
                broadcast(&mut st.boards, &event_line(&Event::Hide));
                Reply::ok()
            }
            Request::BoardVisible { visible } => {
                let mut st = d.lock();
                st.visible = visible;
                drop(st);
                if visible {
                    rescan(&d);
                    rescan_history(&d);
                }
                Reply::ok()
            }
            Request::Start { what, geometry } => {
                let r = match what {
                    What::Meeting => start_meeting(&d),
                    What::Screen => start_screen(&d, geometry),
                };
                reply_of_start(&d, r)
            }
            Request::Stop { what } => stop(&d, what),
            Request::Mark => reply_of(mark(&d)),
            Request::Queue { dir } => {
                let p = paths::expand(&dir);
                let live = d.lock().meeting.as_ref().map(|m| m.info.dir.clone());
                if live.is_some_and(|l| paths::same(Path::new(&l), &p)) {
                    Reply::err("that meeting is still recording; it is queued when it stops")
                } else if library::chunks(&p).is_empty() {
                    Reply::err(format!("{} has no chunk-*.wav files", paths::tilde(&p)))
                } else {
                    enqueue(&d, &p.display().to_string());
                    Reply::msg("queued for a transcript")
                }
            }
            Request::Forget { dir } => {
                let mut st = d.lock();
                let dropped = st.queue.forget(&dir);
                save_queue(&st);
                refresh(&mut st);
                if dropped {
                    Reply::ok()
                } else {
                    Reply::err("nothing to forget (a running transcript cannot be dropped)")
                }
            }
            Request::Rescan => {
                rescan(&d);
                rescan_history(&d);
                Reply::ok()
            }
            Request::Progress {
                dir,
                done,
                total,
                done_secs,
                total_secs,
            } => {
                let mut st = d.lock();
                if st
                    .queue
                    .progress(&dir, (done, total), (done_secs, total_secs), now())
                {
                    refresh(&mut st);
                }
                Reply::ok()
            }
            Request::Finished { dir, ok, error } => {
                let d2 = d.clone();
                std::thread::spawn(move || finish(&d2, &dir, ok, error));
                Reply::ok()
            }
        };
        if !send_line(
            &mut writer,
            &serde_json::to_string(&reply).unwrap_or_default(),
        ) {
            return;
        }
    }
}

// --------------------------------------------------------------- lifecycle

/// Cleans up after a daemon that crashed: ends its recorders' groups,
/// gives back do not disturb, and queues the meeting it was recording.
fn recover(d: &Shared) {
    let Some(live) = std::fs::read_to_string(paths::live_file())
        .ok()
        .and_then(|t| serde_json::from_str::<Live>(&t).ok())
    else {
        return;
    };
    log!("cleaning up after a daemon that did not stop cleanly");
    for pgid in [live.meeting_pgid, live.screen_pgid, live.transcribe_pgid]
        .into_iter()
        .flatten()
        .chain(live.other_pgids)
    {
        proc::end_group(pgid);
    }
    for path in &live.saving {
        let _ = std::fs::remove_file(normalized(Path::new(path)));
    }
    if live.dnd_held {
        swaync("-df");
    }
    if let Some(dir) = live.meeting {
        let transcribe = d.lock().cfg.meeting.transcribe;
        if transcribe && library::audio_secs(Path::new(&dir)) >= HEARD {
            enqueue(d, &dir);
        }
    }
    // Last: until the queue has the meeting, this does.
    let _ = std::fs::remove_file(paths::live_file());
}

/// Stops everything on SIGTERM, SIGINT or SIGHUP (on Windows a console
/// close, logoff or shutdown) and exits, so a stopped service or a logout
/// never leaves a recorder running or do not disturb on.
fn shutdown(d: &Shared, sig: i32) -> ! {
    // Whatever goes wrong in here, the daemon does not stay behind deaf to
    // the next signal, still recording.
    let clean = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| wind_down(d, sig)));
    std::process::exit(if clean.is_ok() { 0 } else { 1 });
}

fn wind_down(d: &Shared, sig: i32) {
    d.lock().closing = true;
    log!("stopping on signal {sig}");
    // Both at once: systemd gives the whole thing 20 seconds.
    std::thread::scope(|s| {
        s.spawn(|| end_meeting(d));
        s.spawn(|| end_screen(d, Duration::from_secs(5)));
    });
    // Recorders that other threads are starting or stopping.
    let until = Instant::now() + SHUTDOWN_WAIT;
    let mut st = d.lock();
    while st.inflight > 0 && Instant::now() < until {
        st =
            d.cv.wait_timeout(st, Duration::from_millis(200))
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
    }
    let late = st.meeting.is_some();
    let direct = st.direct.take();
    let saving: Vec<(PathBuf, Option<i32>)> = st
        .saving
        .iter()
        .map(|s| (PathBuf::from(&s.info.path), s.pgid))
        .collect();
    drop(st);
    if late {
        // One that was starting when the signal came.
        end_meeting(d);
    }
    if let Some((_, mut t)) = direct {
        t.stop(Sig::Term, Duration::from_secs(2));
    }
    for (path, pgid) in saving {
        if let Some(pgid) = pgid {
            proc::end_group(pgid);
        }
        let _ = std::fs::remove_file(normalized(&path));
    }
    {
        let _g = d.dnd.lock().unwrap_or_else(|e| e.into_inner());
        if d.lock().dnd_held {
            swaync("-df");
        }
    }
    save_queue(&d.lock());
    let _ = std::fs::remove_file(paths::live_file());
    let _ = std::fs::remove_file(paths::socket_path());
}

#[cfg(unix)]
fn block_signals() -> libc::sigset_t {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    }
}

/// Calls [`shutdown`] when the daemon is told to stop: one thread waits
/// for the signals every other thread blocks.
#[cfg(unix)]
fn on_stop(d: &Shared, set: libc::sigset_t) {
    let d = d.clone();
    std::thread::spawn(move || loop {
        let mut sig: libc::c_int = 0;
        if unsafe { libc::sigwait(&set, &mut sig) } == 0 {
            shutdown(&d, sig);
        }
    });
}

/// Windows tells a console program to stop with a control event, on a
/// thread of its own.
#[cfg(windows)]
fn on_stop(d: &Shared) {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    static DAEMON: std::sync::OnceLock<Shared> = std::sync::OnceLock::new();
    unsafe extern "system" fn handler(event: u32) -> i32 {
        match DAEMON.get() {
            Some(d) => shutdown(d, event as i32),
            None => 0,
        }
    }
    if DAEMON.set(d.clone()).is_ok() {
        // SAFETY: the handler lives for the whole program.
        unsafe {
            SetConsoleCtrlHandler(Some(handler), 1);
        }
    }
}

pub fn run() -> Result<i32> {
    // Blocked before any thread starts, so only the signal thread takes
    // them. std's process spawn empties the mask in each child.
    #[cfg(unix)]
    let set = block_signals();
    proc::private_files();
    let listener = Arc::new(Listener::bind()?);
    let (cfg, cfg_error) = Config::load();
    if let Some(e) = &cfg_error {
        log!("{e}");
    }
    let queue = load_queue();
    let d: Shared = Arc::new(Daemon {
        state: Mutex::new(State {
            cfg,
            cfg_error,
            meeting: None,
            starting: false,
            screen: None,
            saving: vec![],
            retiring: vec![],
            inflight: 0,
            closing: false,
            dictation: Dictation::Stopped,
            mic: vec![],
            mic_known: false,
            vox_since: None,
            queue,
            direct: None,
            recordings: vec![],
            history: History::default(),
            dnd_held: false,
            dnd_retry: None,
            dnd_tries: 0,
            problem: None,
            snap: Snapshot::default(),
            boards: vec![],
            bars: vec![],
            bar_line: String::new(),
            pending: None,
            board_started: None,
            visible: false,
            our_pids: vec![],
            graph: None,
        }),
        cv: Condvar::new(),
        dnd: Mutex::new(()),
        history_scan: Mutex::new(()),
        library_scan: Mutex::new(()),
        looking: Mutex::new(()),
    });
    #[cfg(unix)]
    on_stop(&d, set);
    #[cfg(windows)]
    on_stop(&d);
    recover(&d);
    {
        let mut st = d.lock();
        refresh(&mut st);
    }
    rescan(&d);
    rescan_history(&d);
    {
        let d = d.clone();
        std::thread::Builder::new()
            .name("logbook-mic".into())
            .spawn(move || {
                crate::micwatch::watch(move |g| {
                    let mut st = d.lock();
                    if st.graph == g {
                        return;
                    }
                    st.graph = g;
                    let before = st.mic.clone();
                    let known = st.mic_known;
                    recompute_mic(&mut st);
                    if st.mic != before || st.mic_known != known {
                        refresh(&mut st);
                    }
                    if vox_due(&st).is_some() {
                        d.cv.notify_all();
                    }
                })
            })?;
    }
    #[cfg(target_os = "linux")]
    {
        let d = d.clone();
        std::thread::spawn(move || {
            crate::voxwatch::watch(|state| {
                let mut st = d.lock();
                if st.dictation != state {
                    st.dictation = state;
                    recompute_mic(&mut st);
                    refresh(&mut st);
                    if vox_due(&st).is_some() {
                        d.cv.notify_all();
                    }
                }
            })
        });
    }
    #[cfg(target_os = "linux")]
    {
        let d = d.clone();
        std::thread::spawn(move || crate::voxwatch::watch_history(|| rescan_history(&d)));
    }
    #[cfg(target_os = "linux")]
    {
        let d = d.clone();
        std::thread::spawn(move || {
            crate::cfgwatch::watch(&paths::config_file(), || config_changed(&d))
        });
    }
    {
        let d = d.clone();
        std::thread::spawn(move || ticker(d));
    }
    pump(&d);
    log!("listening on {}", paths::socket_path().display());
    loop {
        match listener.accept() {
            Ok(stream) => {
                let d = d.clone();
                let l = listener.clone();
                std::thread::spawn(move || handle(d, &l, stream));
            }
            Err(e) => {
                log!("accept failed: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_stops_growing_is_noticed_once() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut g = Growth::new("a");
        assert!(!g.went_silent("a", 100, at(1)));
        assert!(!g.went_silent("a", 100, at(3)));
        assert!(g.went_silent("a", 100, at(6)));
        assert!(!g.went_silent("a", 100, at(9)));
        assert!(!g.went_silent("a", 200, at(10)));
        // The next chunk starts over.
        assert!(!g.went_silent("a", 200, at(14)));
        assert!(!g.went_silent("b", 200, at(15)));
        assert!(!g.went_silent("b", 200, at(19)));
        assert!(g.went_silent("b", 200, at(20)));
    }

    #[test]
    fn meetings_in_the_same_second_get_folders_of_their_own() {
        let root = std::env::temp_dir().join(format!("logbook-mf-{}", std::process::id()));
        let (a, _) = meeting_folder(&root, 1_790_000_000.0).unwrap();
        let (b, t) = meeting_folder(&root, 1_790_000_000.0).unwrap();
        assert_ne!(a, b);
        assert_eq!(t, 1_790_000_001.0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_crashed_daemons_record_from_before_still_reads() {
        let l: Live =
            serde_json::from_str(r#"{"meeting":"/m","meeting_pgid":7,"dnd_held":true}"#).unwrap();
        assert_eq!(l.meeting_pgid, Some(7));
        assert!(l.dnd_held && l.other_pgids.is_empty());
    }
}
