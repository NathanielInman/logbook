//! The daemon itself, with made-up recorders: what is recorded, what the
//! lamp says, and what is left after it stops or dies. No microphone, no
//! PipeWire, no desktop: every tool it runs is a script in a folder of its
//! own, and every folder it uses is too.
#![cfg(target_os = "linux")]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Writes a WAV header without sizes, then a tenth of a second of silence
/// ten times a second, until SIGINT. `ctl/slow` makes it slow to stop,
/// `ctl/die` makes it fail, `ctl/mute` makes it write nothing.
const PW_RECORD: &str = r#"#!/bin/sh
echo "$@" >> "$CTL/pw-record.log"
[ -e "$CTL/die" ] && exit 1
for out; do :; done
stop=0
trap 'stop=1' INT TERM
printf 'RIFF\000\000\000\000WAVEfmt \020\000\000\000\001\000\001\000\200>\000\000\000}\000\000\002\000\020\000data\000\000\000\000' > "$out"
while [ $stop = 0 ]; do
  [ -e "$CTL/mute" ] || head -c 3200 /dev/zero >> "$out"
  sleep 0.1
done
[ -e "$CTL/slow" ] && sleep 2
exit 0
"#;

const WF_RECORDER: &str = r#"#!/bin/sh
for out; do :; done
stop=0
trap 'stop=1' INT TERM
while [ $stop = 0 ]; do sleep 0.1; done
echo capture > "$out"
"#;

/// Takes two seconds over the loudness pass.
const FFMPEG: &str = r#"#!/bin/sh
for out; do :; done
echo part > "$out"
sleep 2
echo normalized > "$out"
"#;

const SWAYNC: &str = r#"#!/bin/sh
case $1 in
  -D) cat "$CTL/dnd" ;;
  -dn) echo true > "$CTL/dnd"; echo true ;;
  -df) [ -e "$CTL/dnd-stuck" ] && exit 1; echo false > "$CTL/dnd"; echo false ;;
esac
"#;

const TRANSCRIBER: &str = r#"#!/bin/sh
[ -e "$CTL/transcribe-slow" ] && sleep 2
[ -e "$CTL/transcribe-fail" ] && exit 3
echo "heard $(( ($(stat -c %s "$1") - 44) / 3200 )) tenths"
"#;

const NOTIFY: &str = "#!/bin/sh\nshift 4\necho \"$*\" >> \"$CTL/notify.log\"\n";

/// Puts a program in place through `install`. Were this process to write it,
/// a child another test forks meanwhile would hold it open for writing, and
/// running it would fail with "text file busy".
fn install(from: &Path, to: &Path) {
    let ok = Command::new("install")
        .arg("-m755")
        .args([from, to])
        .status()
        .unwrap()
        .success();
    assert!(ok, "install {}", to.display());
}

/// Installs a script.
fn script(to: &Path, body: &str) {
    let src = to.with_extension("src");
    std::fs::write(&src, body).unwrap();
    install(&src, to);
}

struct Rig {
    root: PathBuf,
    daemon: Option<Child>,
}

static RIGS: AtomicU32 = AtomicU32::new(0);

impl Rig {
    fn new(config: &str) -> Rig {
        // Short: the socket's path must fit in 107 bytes.
        let root = PathBuf::from(format!(
            "/tmp/lbt-{}-{}",
            std::process::id(),
            RIGS.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "ctl", "run", "state", "cfg", "home", "yard", "vox"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for (name, body) in [
            ("pw-record", PW_RECORD),
            ("wf-recorder", WF_RECORDER),
            ("ffmpeg", FFMPEG),
            ("swaync-client", SWAYNC),
            ("transcriber", TRANSCRIBER),
            ("notify-send", NOTIFY),
            ("pactl", "#!/bin/sh\necho sink\n"),
            ("voxtype", "#!/bin/sh\nexit 1\n"),
            ("lowprio", "#!/bin/sh\nexec \"$@\"\n"),
            ("logbook-board", "#!/bin/sh\nexit 0\n"),
        ] {
            script(&root.join("bin").join(name), body);
        }
        std::fs::write(root.join("ctl/dnd"), "false\n").unwrap();
        let rig = Rig { root, daemon: None };
        rig.config(config);
        rig
    }

    /// Writes the config: the test's folders, and what it adds under
    /// `[meeting]`.
    fn config(&self, meeting: &str) {
        let r = self.root.display();
        std::fs::write(
            self.root.join("cfg/config.toml"),
            format!(
                "[meeting]\ndir = \"{r}/meetings\"\n{meeting}\n\
                 [screen]\ndir = \"{r}/videos\"\n\
                 [transcribe]\ncommand = [\"{r}/bin/transcriber\"]\nwrap = []\n\
                 [mic]\nwatch = false\n"
            ),
        )
        .unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_of(Path::new(env!("CARGO_BIN_EXE_logbook")), args)
    }

    fn command_of(&self, exe: &Path, args: &[&str]) -> Command {
        let r = &self.root;
        let mut c = Command::new(exe);
        c.args(args)
            .env_clear()
            .env("PATH", format!("{}/bin:/usr/bin:/bin", r.display()))
            .env("HOME", r.join("home"))
            .env("CTL", r.join("ctl"))
            .env("XDG_RUNTIME_DIR", r)
            .env("XDG_DATA_HOME", r.join("home/data"))
            .env("XDG_CONFIG_HOME", r.join("home/cfg"))
            .env("LOGBOOK_RUNTIME_DIR", r.join("run"))
            .env("LOGBOOK_STATE_DIR", r.join("state"))
            .env("LOGBOOK_CONFIG_DIR", r.join("cfg"))
            .env("LOGBOOK_VOXTYPE_DIR", r.join("vox"))
            .env("SWITCHYARD_RUNTIME_DIR", r.join("yard"))
            .env("PIPEWIRE_REMOTE", "/nonexistent/pipewire")
            .stdin(Stdio::null());
        c
    }

    fn up(&mut self) {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("daemon.log"))
            .unwrap();
        let mut c = self.command(&["daemon"]);
        c.stdout(Stdio::null()).stderr(log);
        self.start(c);
    }

    fn start(&mut self, mut c: Command) {
        self.daemon = Some(c.spawn().unwrap());
        self.until("the daemon answers", |r| {
            r.try_ask(json!({"cmd":"ping"})).is_some()
        });
    }

    fn signal(&self, sig: i32) {
        let pid = self.daemon.as_ref().unwrap().id() as i32;
        assert_eq!(unsafe { libc::kill(pid, sig) }, 0);
    }

    /// Signals the daemon and waits for it to go.
    fn down(&mut self, sig: i32) {
        self.signal(sig);
        let mut c = self.daemon.take().unwrap();
        let t = Instant::now();
        while c.try_wait().unwrap().is_none() {
            assert!(t.elapsed() < Duration::from_secs(15), "the daemon stays");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn try_ask(&self, req: Value) -> Option<Value> {
        let mut s = UnixStream::connect(self.root.join("run/logbook.sock")).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(20))).ok()?;
        s.write_all(format!("{req}\n").as_bytes()).ok()?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).ok()?;
        serde_json::from_str(&line).ok()
    }

    fn ask(&self, req: Value) -> Value {
        self.try_ask(req).expect("the daemon answers")
    }

    fn cmd(&self, cmd: &str, what: &str) -> Value {
        self.ask(json!({"cmd": cmd, "what": what, "geometry": "0,0 10x10"}))
    }

    fn snap(&self) -> Value {
        self.ask(json!({"cmd":"snapshot"}))["snapshot"].clone()
    }

    fn until(&self, what: &str, f: impl Fn(&Rig) -> bool) {
        let t = Instant::now();
        while !f(self) {
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "never: {what}\n{:#}\n{}",
                self.try_ask(json!({"cmd":"snapshot"})).unwrap_or_default(),
                std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Starts a meeting and lets it record a while.
    fn meeting(&self) -> PathBuf {
        let r = self.cmd("start", "meeting");
        assert_eq!(r["ok"], true, "{r}");
        let dir = PathBuf::from(self.snap()["meeting"]["dir"].as_str().unwrap());
        self.until("a second of audio", |_| bytes(&dir) > 32_000);
        dir
    }

    fn ctl(&self, name: &str) {
        std::fs::write(self.root.join("ctl").join(name), "").unwrap();
    }

    fn unctl(&self, name: &str) {
        let _ = std::fs::remove_file(self.root.join("ctl").join(name));
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.root.join(path)).unwrap_or_default()
    }

    fn queued(&self) -> Vec<String> {
        serde_json::from_str::<Vec<Value>>(&self.read("state/queue.json"))
            .unwrap_or_default()
            .iter()
            .map(|j| j["dir"].as_str().unwrap().to_string())
            .collect()
    }

    /// Recorders of this rig still running.
    fn recorders(&self) -> usize {
        let mine = format!("{}/bin/", self.root.display());
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| std::fs::read(e.path().join("cmdline")).ok())
            .map(|c| String::from_utf8_lossy(&c).into_owned())
            .filter(|c| c.contains(&mine) && c.contains("-record"))
            .count()
    }

    /// The recording's row in the list.
    fn row(&self, dir: &Path) -> Value {
        self.snap()["recordings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["path"] == dir.to_str().unwrap())
            .cloned()
            .unwrap_or_default()
    }

    fn transcribed(&self, dir: &Path) -> String {
        self.until("the transcript is ready", |r| {
            r.row(dir)["transcript"] == "ready"
        });
        std::fs::read_to_string(dir.join("transcript.md")).unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(mut c) = self.daemon.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

/// Bytes of audio in a meeting's chunks.
fn bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "wav"))
        .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
        .sum()
}

/// Seconds between two looks.
fn nap(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

#[test]
fn a_meeting_records_marks_rotates_stops_and_transcribes() {
    let mut r = Rig::new("chunk = 10");
    r.up();
    let dir = r.meeting();
    assert_eq!(r.snap()["lamp"], "recording");
    assert!(r
        .read("ctl/pw-record.log")
        .contains("--rate 16000 --channels 1 --format s16"));
    // Private: folder, chunk and all.
    for p in [dir.clone(), dir.join("marks.json")] {
        assert_eq!(r.ask(json!({"cmd":"mark"}))["ok"], true);
        let mode = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{} {mode:o}", p.display());
    }
    r.until("the second chunk", |r| r.snap()["meeting"]["chunk"] == 2);
    r.until("one recorder", |r| r.recorders() == 1);
    let said = r.cmd("stop", "meeting");
    assert_eq!(said["message"], "meeting stopped");
    assert_eq!(r.snap()["meeting"], Value::Null);
    assert_eq!(r.recorders(), 0);
    let md = r.transcribed(&dir);
    assert!(md.contains("2 chunks"), "{md}");
    assert!(md.contains("## Mark 1"), "{md}");
    assert!(md.contains("heard"), "{md}");
    assert!(!dir.join(".cut.wav").exists());
    assert!(r.queued().is_empty());
    let notes = r.read("ctl/notify.log");
    assert!(
        notes.contains("Meeting saved") && notes.contains("Transcript ready"),
        "{notes}"
    );
}

#[test]
fn do_not_disturb_is_given_back_even_late() {
    let mut r = Rig::new("");
    r.up();
    r.meeting();
    r.until("dnd on", |r| r.read("ctl/dnd") == "true\n");
    r.ctl("dnd-stuck");
    r.cmd("stop", "meeting");
    nap(500);
    assert_eq!(r.snap()["dnd_held"], true, "it is still on");
    r.unctl("dnd-stuck");
    r.until("dnd off", |r| {
        r.read("ctl/dnd") == "false\n" && r.snap()["dnd_held"] == false
    });
    // On already: not Logbook's to turn off.
    std::fs::write(r.root.join("ctl/dnd"), "true\n").unwrap();
    r.meeting();
    r.cmd("stop", "meeting");
    nap(300);
    assert_eq!(r.read("ctl/dnd"), "true\n");
}

#[test]
fn a_clean_stop_mid_meeting_keeps_the_transcript() {
    for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        let mut r = Rig::new("dnd = false");
        r.up();
        let dir = r.meeting();
        r.down(sig);
        assert_eq!(r.recorders(), 0);
        assert_eq!(r.queued(), [dir.to_str().unwrap()]);
        assert!(!r.root.join("run/live.json").exists());
        r.up();
        r.transcribed(&dir);
    }
}

#[test]
fn a_crash_mid_meeting_keeps_the_transcript() {
    let mut r = Rig::new("dnd = false");
    r.up();
    let dir = r.meeting();
    r.down(libc::SIGKILL);
    r.until("the recorder is gone", |r| r.recorders() == 0);
    r.up();
    r.transcribed(&dir);
}

#[test]
fn a_signal_while_a_meeting_stops_loses_nothing() {
    let mut r = Rig::new("dnd = false");
    r.ctl("slow");
    r.up();
    let dir = r.meeting();
    let mut stop = r.command(&["stop"]);
    let mut stop = stop
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The lamp stays lit for as long as the recorder runs.
    r.until("stopping", |r| r.snap()["meeting"]["stopping"] == true);
    assert_eq!(r.snap()["lamp"], "recording");
    assert_eq!(r.recorders(), 1);
    assert!(r.read("run/live.json").contains(dir.to_str().unwrap()));
    assert_eq!(r.cmd("start", "meeting")["ok"], false);
    r.down(libc::SIGTERM);
    let _ = stop.wait();
    assert_eq!(r.recorders(), 0);
    assert_eq!(r.queued(), [dir.to_str().unwrap()]);
}

#[test]
fn a_crash_while_a_meeting_stops_loses_nothing() {
    let mut r = Rig::new("dnd = false");
    r.ctl("slow");
    r.up();
    let dir = r.meeting();
    let mut stop = r.command(&["stop"]);
    let mut stop = stop
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    r.until("stopping", |r| r.snap()["meeting"]["stopping"] == true);
    r.down(libc::SIGKILL);
    let _ = stop.wait();
    r.up();
    r.transcribed(&dir);
}

#[test]
fn it_stops_with_nobody_to_tell() {
    let mut r = Rig::new("dnd = false");
    let mut c = r.command(&["daemon"]);
    c.stdout(Stdio::null()).stderr(Stdio::piped());
    r.start(c);
    let dir = r.meeting();
    // Its terminal closed.
    drop(r.daemon.as_mut().unwrap().stderr.take());
    r.down(libc::SIGTERM);
    assert_eq!(r.recorders(), 0);
    assert_eq!(r.queued(), [dir.to_str().unwrap()]);
}

#[test]
fn a_broken_config_changes_nothing_mid_meeting() {
    let mut r = Rig::new("dnd = false\ntranscribe = false\nsource = \"usb_mic\"\nchunk = 10");
    r.up();
    let dir = r.meeting();
    let good = r.read("cfg/config.toml");
    std::fs::write(r.root.join("cfg/config.toml"), "[meeting\n").unwrap();
    r.until("the error shows", |r| r.snap()["config_error"].is_string());
    r.until("the second chunk", |r| r.snap()["meeting"]["chunk"] == 2);
    // The recorder logs its arguments once it runs, a moment after it starts.
    r.until("its recorder runs", |r| {
        r.read("ctl/pw-record.log").lines().count() == 2
    });
    let log = r.read("ctl/pw-record.log");
    assert_eq!(log.matches("--target usb_mic").count(), 2, "{log}");
    r.cmd("stop", "meeting");
    assert!(r.queued().is_empty());
    r.until("it is listed", |r| r.row(&dir)["transcript"] == "missing");
    std::fs::write(r.root.join("cfg/config.toml"), good).unwrap();
    r.until("the error goes", |r| r.snap()["config_error"].is_null());
}

#[test]
fn a_saved_config_does_not_move_a_meeting_to_another_mic() {
    let mut r = Rig::new("dnd = false\nsource = \"usb_mic\"\nchunk = 10");
    r.up();
    r.meeting();
    r.config("dnd = false\nsource = \"webcam\"\nchunk = 10");
    r.until("the second chunk", |r| r.snap()["meeting"]["chunk"] == 2);
    // The recorder logs its arguments once it runs, a moment after it starts.
    r.until("its recorder runs", |r| {
        r.read("ctl/pw-record.log").lines().count() == 2
    });
    let log = r.read("ctl/pw-record.log");
    assert_eq!(log.matches("--target usb_mic").count(), 2, "{log}");
}

#[test]
fn a_recorder_that_comes_back_does_not_end_the_meeting() {
    let mut r = Rig::new("dnd = false");
    r.up();
    let dir = r.meeting();
    r.ctl("die");
    let pid = r.read("run/live.json");
    let pid: Value = serde_json::from_str(&pid).unwrap();
    unsafe {
        libc::kill(
            -(pid["meeting_pgid"].as_i64().unwrap() as i32),
            libc::SIGKILL,
        )
    };
    r.until("it says so", |r| {
        r.snap()["problem"]
            .as_str()
            .is_some_and(|p| p.contains("keeps exiting"))
    });
    r.unctl("die");
    r.until("it records again", |r| {
        r.recorders() == 1 && r.snap()["problem"].is_null()
    });
    assert_eq!(r.snap()["meeting"]["dir"], dir.to_str().unwrap());
    r.cmd("stop", "meeting");
    r.transcribed(&dir);
}

#[test]
fn a_mic_that_cannot_be_recorded_is_not_a_saved_meeting() {
    let mut r = Rig::new("dnd = false");
    r.ctl("die");
    r.up();
    r.cmd("start", "meeting");
    r.until("it gives up", |r| r.snap()["meeting"].is_null());
    let notes = r.read("ctl/notify.log");
    assert!(notes.contains("Meeting recording failed"), "{notes}");
    assert!(!notes.contains("Meeting saved"), "{notes}");
    assert!(r.queued().is_empty());
    assert!(r.snap()["problem"].is_string());
}

#[test]
fn a_recorder_that_writes_nothing_is_noticed() {
    let mut r = Rig::new("dnd = false");
    r.ctl("mute");
    r.up();
    r.cmd("start", "meeting");
    r.until("it says so", |r| {
        r.snap()["problem"]
            .as_str()
            .is_some_and(|p| p.contains("records nothing"))
    });
    r.until("the notification", |r| {
        r.read("ctl/notify.log")
            .contains("Nothing is being recorded")
    });
    r.unctl("mute");
    r.until("it is over", |r| r.snap()["problem"].is_null());
}

#[test]
fn a_mark_is_where_the_audio_is() {
    let mut r = Rig::new("dnd = false");
    r.up();
    let dir = r.meeting();
    // The recorder stands still for three seconds, as in a suspend.
    r.ctl("mute");
    nap(3000);
    r.unctl("mute");
    nap(300);
    r.ask(json!({"cmd":"mark"}));
    nap(2000);
    r.cmd("stop", "meeting");
    let marks: Value = serde_json::from_str(
        &r.read(
            dir.join("marks.json")
                .strip_prefix(&r.root)
                .unwrap()
                .to_str()
                .unwrap(),
        ),
    )
    .unwrap();
    let at = marks[0]["at"].as_f64().unwrap();
    let audio = bytes(&dir) as f64 / 32_000.0;
    assert!(at < audio - 1.0, "mark at {at} of {audio} s");
    let md = r.transcribed(&dir);
    let after = md.split("## Mark 1").nth(1).unwrap();
    assert!(after.contains("heard"), "{md}");
}

#[test]
fn a_start_that_fails_says_so_everywhere() {
    let mut r = Rig::new("dnd = false");
    std::fs::write(r.root.join("meetings"), "a file").unwrap();
    r.up();
    let said = r.cmd("start", "meeting");
    assert_eq!(said["ok"], false);
    assert!(r.snap()["problem"].as_str().unwrap().contains("meetings"));
    assert!(r.snap()["meeting"].is_null());
    r.until("the notification", |r| {
        r.read("ctl/notify.log").contains("Recording did not start")
    });
}

#[test]
fn the_meeting_being_recorded_is_not_queued() {
    let mut r = Rig::new("dnd = false");
    r.up();
    let dir = r.meeting();
    let said = r.ask(json!({"cmd":"queue","dir":dir}));
    assert_eq!(said["ok"], false, "{said}");
    r.cmd("stop", "meeting");
    r.transcribed(&dir);
}

#[test]
fn the_next_capture_starts_while_the_last_is_saved() {
    let mut r = Rig::new("dnd = false");
    r.up();
    assert_eq!(r.cmd("start", "screen")["message"], "recording the screen");
    assert_eq!(r.snap()["lamp"], "recording");
    nap(1100);
    r.cmd("stop", "screen");
    assert_eq!(r.snap()["lamp"], "processing");
    assert_eq!(r.cmd("start", "screen")["message"], "recording the screen");
    let s = r.snap();
    assert_eq!(s["lamp"], "recording");
    assert_eq!(s["saving"].as_array().unwrap().len(), 1);
    nap(300);
    r.cmd("stop", "screen");
    r.until("both are saved", |r| {
        r.snap()["saving"].as_array().unwrap().is_empty()
    });
    let files: Vec<String> = std::fs::read_dir(r.root.join("videos"))
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect();
    assert_eq!(files, ["normalized\n", "normalized\n"]);
}

#[test]
fn a_stop_during_the_loudness_pass_keeps_the_capture() {
    let mut r = Rig::new("dnd = false");
    r.up();
    r.cmd("start", "screen");
    nap(300);
    r.cmd("stop", "screen");
    nap(300);
    r.down(libc::SIGTERM);
    let files: Vec<String> = std::fs::read_dir(r.root.join("videos"))
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect();
    assert_eq!(files, ["capture\n"]);
}

#[test]
fn a_meeting_folder_through_a_symlink_is_one_meeting() {
    let mut r = Rig::new("dnd = false");
    std::fs::create_dir_all(r.root.join("real")).unwrap();
    std::os::unix::fs::symlink(r.root.join("real"), r.root.join("meetings")).unwrap();
    r.up();
    let dir = r.meeting();
    r.ctl("transcribe-fail");
    r.cmd("stop", "meeting");
    r.until("it failed", |r| r.row(&dir)["transcript"] == "failed");
    let job = r.snap()["jobs"][0].clone();
    assert!(
        job["error"].as_str().unwrap().contains("exit status: 3"),
        "{job}"
    );
    // Queued by its real path, it is the same job.
    r.unctl("transcribe-fail");
    let real = dir.canonicalize().unwrap();
    assert_eq!(r.ask(json!({"cmd":"queue","dir":real}))["ok"], true);
    r.transcribed(&dir);
    assert!(r.snap()["jobs"].as_array().unwrap().is_empty());
}

#[test]
fn a_program_installed_over_still_transcribes() {
    let mut r = Rig::new("dnd = false");
    let exe = r.root.join("bin/logbook");
    install(Path::new(env!("CARGO_BIN_EXE_logbook")), &exe);
    let mut c = r.command_of(&exe, &["daemon"]);
    c.stdout(Stdio::null()).stderr(Stdio::null());
    r.start(c);
    let dir = r.meeting();
    // `install` unlinks the old file.
    std::fs::remove_file(&exe).unwrap();
    install(Path::new(env!("CARGO_BIN_EXE_logbook")), &exe);
    r.cmd("stop", "meeting");
    r.transcribed(&dir);
}

#[test]
fn an_idle_daemon_tells_the_drawer_nothing() {
    let mut r = Rig::new("dnd = false");
    r.up();
    nap(1000);
    let mut s = UnixStream::connect(r.root.join("run/logbook.sock")).unwrap();
    s.write_all(b"{\"cmd\":\"subscribe\",\"kind\":\"board\"}\n")
        .unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut lines = BufReader::new(s).lines();
    assert!(lines.next().unwrap().unwrap().contains("snapshot"));
    // Looking again finds only the clock moved.
    for _ in 0..3 {
        r.snap();
        r.ask(json!({"cmd":"rescan"}));
        nap(200);
    }
    assert!(lines.next().unwrap().is_err(), "nothing changed");
}

/// A Switchyard with the transcribe task: it stays busy a moment after the
/// worker is done, as the real one does, and can be told not to answer.
struct Yard {
    busy: Arc<AtomicBool>,
    silent: Arc<AtomicBool>,
    runs: Arc<Mutex<Vec<String>>>,
}

fn yard(r: &Rig) -> Yard {
    let y = Yard {
        busy: Arc::default(),
        silent: Arc::default(),
        runs: Arc::default(),
    };
    let l = UnixListener::bind(r.root.join("yard/yard.sock")).unwrap();
    let (busy, silent, runs) = (y.busy.clone(), y.silent.clone(), y.runs.clone());
    let template: Vec<(String, std::ffi::OsString)> = r
        .command(&[])
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_owned())))
        .collect();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut line = String::new();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            if reader.read_line(&mut line).is_err() || silent.load(Ordering::Relaxed) {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = if req["cmd"] == "snapshot" {
                let phase = if busy.load(Ordering::Relaxed) {
                    "building"
                } else {
                    "ok"
                };
                json!({"ok":true,"snapshot":{"tasks":[
                    {"id":"logbook-transcribe","label":"logbook transcribe","phase":phase}],
                    "mainline":{}}})
            } else if busy.swap(true, Ordering::Relaxed) {
                json!({"ok":true,"message":"logbook transcribe is already building"})
            } else {
                let dir = req["params"]["dir"].as_str().unwrap().to_string();
                runs.lock().unwrap().push(dir.clone());
                let (busy, template) = (busy.clone(), template.clone());
                std::thread::spawn(move || {
                    let _ = Command::new(env!("CARGO_BIN_EXE_logbook"))
                        .args(["transcribe", &dir])
                        .env_clear()
                        .envs(template)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    nap(300);
                    busy.store(false, Ordering::Relaxed);
                });
                json!({"ok":true,"message":"building logbook transcribe"})
            };
            let _ = (&s).write_all(format!("{reply}\n").as_bytes());
        }
    });
    y
}

/// A meeting folder with one closed chunk.
fn old_meeting(r: &Rig, name: &str) -> PathBuf {
    let dir = r.root.join("meetings").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let mut wav =
        b"RIFF\x24\x7d\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80>\0\0\0}\0\0\x02\0\x10\0data\0}\0\0"
            .to_vec();
    wav.extend([0u8; 32_000]);
    std::fs::write(dir.join("chunk-001-100000.wav"), wav).unwrap();
    dir
}

#[test]
fn switchyard_takes_one_after_another() {
    let mut r = Rig::new("dnd = false");
    let y = yard(&r);
    let dirs = [
        old_meeting(&r, "2026-11-11_10-01-00"),
        old_meeting(&r, "2026-11-11_10-02-00"),
    ];
    r.up();
    for d in &dirs {
        assert_eq!(r.ask(json!({"cmd":"queue","dir":d}))["ok"], true);
    }
    for d in &dirs {
        r.transcribed(d);
    }
    assert!(r.snap()["jobs"].as_array().unwrap().is_empty());
    assert_eq!(y.runs.lock().unwrap().len(), 2);
}

#[test]
fn a_restart_and_a_silent_switchyard_fail_nothing() {
    let mut r = Rig::new("dnd = false");
    r.ctl("transcribe-slow");
    let y = yard(&r);
    let dir = old_meeting(&r, "2026-11-11_10-01-00");
    r.up();
    r.ask(json!({"cmd":"queue","dir":dir}));
    r.until("it runs", |_| y.busy.load(Ordering::Relaxed));
    // The daemon restarts while Switchyard transcribes.
    r.down(libc::SIGTERM);
    r.up();
    nap(200);
    assert_ne!(r.snap()["jobs"][0]["state"], "failed");
    r.transcribed(&dir);
    r.until("the queue is empty", |r| {
        r.snap()["jobs"].as_array().unwrap().is_empty()
    });

    // Switchyard does not answer for a while.
    let next = old_meeting(&r, "2026-11-11_10-02-00");
    r.until("idle", |_| !y.busy.load(Ordering::Relaxed));
    r.ask(json!({"cmd":"queue","dir":next}));
    r.until("it runs", |_| y.busy.load(Ordering::Relaxed));
    y.silent.store(true, Ordering::Relaxed);
    nap(4000);
    y.silent.store(false, Ordering::Relaxed);
    r.transcribed(&next);
    assert!(!r.read("ctl/notify.log").contains("Transcript failed"));
}

#[test]
fn a_transcript_from_a_terminal_beside_the_queues() {
    let mut r = Rig::new("dnd = false");
    r.ctl("transcribe-slow");
    let dir = old_meeting(&r, "2026-11-11_10-01-00");
    r.up();
    r.ask(json!({"cmd":"queue","dir":dir}));
    r.until("it runs", |r| r.snap()["jobs"][0]["runner"] == "direct");
    let out = r
        .command(&["transcribe", dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    r.transcribed(&dir);
    assert!(r.snap()["jobs"].as_array().unwrap().is_empty());
    assert!(!r.read("ctl/notify.log").contains("Transcript failed"));
}

#[test]
fn the_cli_says_what_it_does_not_take() {
    let mut r = Rig::new("dnd = false");
    let code = |c: &mut Command| {
        let o = c.output().unwrap();
        (
            o.status.code(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    assert_eq!(code(&mut r.command(&["list", "--jsn"])).0, Some(1));
    // wl-copy that fails copied nothing.
    let dir = old_meeting(&r, "2026-11-11_10-01-00");
    std::fs::write(dir.join("transcript.md"), "# x\n").unwrap();
    let wl = r.root.join("bin/wl-copy");
    script(&wl, "#!/bin/sh\ncat >/dev/null\nexit 1\n");
    let (c, said) = code(&mut r.command(&["copy", dir.to_str().unwrap()]));
    assert_eq!(c, Some(1), "{said}");
    // slurp that broke is not an Escape.
    let slurp = r.root.join("bin/slurp");
    let put = |s: &str| script(&slurp, &format!("#!/bin/sh\necho '{s}' >&2\nexit 1\n"));
    r.up();
    put("selection cancelled");
    assert_eq!(code(&mut r.command(&["start", "screen"])).0, Some(0));
    put("compositor does not support wlr-layer-shell");
    let (c, said) = code(&mut r.command(&["start", "screen"]));
    assert_eq!(c, Some(1));
    assert!(said.contains("wlr-layer-shell"), "{said}");
    // No window opens: the drawer's program is a stand-in.
    assert_eq!(
        code(&mut r.command(&["toggle", "--center"])),
        (Some(0), String::new())
    );
    // PipeWire does not answer here, which doctor calls a failure.
    let o = r.command(&["doctor"]).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
}
