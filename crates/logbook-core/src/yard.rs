//! Switchyard as a sibling: its socket answers `run` for the transcribe
//! task and `snapshot` for where that task stands. Only the fields Logbook
//! reads are modeled, so a newer Switchyard still parses.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Task {
    pub id: String,
    pub label: String,
    pub phase: String,
    pub message: Option<String>,
    pub queue_pos: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Mainline {
    pub current: Option<String>,
    pub queue: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Snapshot {
    pub tasks: Vec<Task>,
    pub mainline: Mainline,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(default)]
struct Reply {
    ok: bool,
    error: Option<String>,
    message: Option<String>,
    snapshot: Option<Snapshot>,
}

impl Snapshot {
    pub fn task(&self, id: &str) -> Option<&Task> {
        self.tasks.iter().find(|t| t.id == id)
    }

    fn label(&self, id: &str) -> String {
        self.task(id)
            .map(|t| {
                if t.label.is_empty() {
                    t.id.clone()
                } else {
                    t.label.clone()
                }
            })
            .unwrap_or_else(|| id.to_string())
    }

    /// What `id` waits for: the build on the main line and anything queued
    /// ahead, or the reason Switchyard holds it.
    pub fn behind(&self, id: &str) -> Option<String> {
        let t = self.task(id)?;
        match t.phase.as_str() {
            "queued" => {
                let mut ahead: Vec<String> = vec![];
                if let Some(c) = self.mainline.current.as_deref().filter(|c| *c != id) {
                    ahead.push(self.label(c));
                }
                for q in &self.mainline.queue {
                    if q == id {
                        break;
                    }
                    ahead.push(self.label(q));
                }
                (!ahead.is_empty()).then(|| ahead.join(", "))
            }
            "waiting" => Some(t.message.clone().unwrap_or_else(|| "free memory".into())),
            _ => None,
        }
    }
}

fn call(line: &str) -> anyhow::Result<Reply> {
    let path = crate::paths::switchyard_socket();
    let mut s = crate::transport::connect_to(&path, Some(Duration::from_secs(3)))?;
    s.write_all(line.as_bytes())?;
    s.write_all(b"\n")?;
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out)?;
    Ok(serde_json::from_str(&out)?)
}

/// Switchyard's snapshot, when it runs.
pub fn snapshot() -> Option<Snapshot> {
    call(r#"{"cmd":"snapshot"}"#).ok()?.snapshot
}

/// What asking Switchyard for a run came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Run {
    /// The run is on its way.
    Started,
    /// The task is out already ("already building"), with this folder or
    /// another: nothing started, ask again when it is done.
    Busy(String),
    /// Switchyard did not answer.
    Silent,
    /// Switchyard will not run it.
    Refused(String),
}

/// Asks Switchyard to run `id` with `params`.
pub fn run(id: &str, params: &BTreeMap<String, String>) -> Run {
    let line = serde_json::json!({"cmd": "run", "id": id, "params": params}).to_string();
    match call(&line) {
        Ok(r) => outcome(r),
        Err(_) => Run::Silent,
    }
}

fn outcome(r: Reply) -> Run {
    if !r.ok {
        return Run::Refused(r.error.unwrap_or_else(|| "Switchyard said no".into()));
    }
    match r.message {
        Some(m) if m.contains("already") => Run::Busy(m),
        _ => Run::Started,
    }
}

/// A folder as the transcribe task takes it. Switchyard puts parameters
/// into the step as they are, and the step has this one in single quotes,
/// so a quote in the folder's name must not end them.
pub fn dir_param(dir: &str) -> String {
    quoted(dir, cfg!(windows))
}

/// What goes between single quotes for PowerShell, or a POSIX shell.
fn quoted(s: &str, powershell: bool) -> String {
    s.replace('\'', if powershell { "''" } else { r"'\''" })
}

/// Asks Switchyard to read its manifests again.
pub fn reload() -> bool {
    call(r#"{"cmd":"reload"}"#).is_ok_and(|r| r.ok)
}

/// The step that runs the worker. Switchyard runs it with bash, or with
/// PowerShell on Windows, where a quoted program needs `&`.
fn step(logbook: &str, powershell: bool) -> String {
    let exe = quoted(logbook, powershell);
    let call = if powershell { "& " } else { "" };
    format!("{call}'{exe}' transcribe '{{dir}}'")
}

/// The task `logbook setup` writes to Switchyard's `tasks.d`.
pub fn manifest(task: &str, logbook: &str) -> String {
    // As TOML strings, quotes and all: a Windows path is full of escapes.
    let step = toml::Value::from(step(logbook, cfg!(windows)));
    let key = toml::Value::from(task);
    format!(
        "# Written by `logbook setup`. Logbook queues each finished meeting here,\n\
         # so a transcript waits for the main line like any heavy build.\n\
         \n\
         [task.{key}]\n\
         label = \"logbook transcribe\"\n\
         description = \"a meeting into transcript.md\"\n\
         dir = \"~\"\n\
         tags = [\"logbook\"]\n\
         heavy = true\n\
         shelf = true\n\
         notify = \"failure\"\n\
         steps = [{step}]\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SNAP: &str = r#"{"tasks":[
        {"id":"det33","label":"det33 build","phase":"building","extra":1},
        {"id":"forge","label":"","phase":"queued"},
        {"id":"logbook-transcribe","label":"logbook transcribe","phase":"queued"},
        {"id":"held","phase":"waiting","message":"held: Roundhouse says /data is 96% full"}
    ],"mainline":{"current":"det33","queue":["forge","logbook-transcribe"]},"now":1.0}"#;

    #[test]
    fn what_a_transcript_waits_for() {
        let s: Snapshot = serde_json::from_str(SNAP).unwrap();
        assert_eq!(
            s.behind("logbook-transcribe").as_deref(),
            Some("det33 build, forge")
        );
        assert_eq!(
            s.behind("held").as_deref(),
            Some("held: Roundhouse says /data is 96% full")
        );
        assert_eq!(s.behind("det33"), None);
        assert_eq!(s.behind("missing"), None);
    }

    #[test]
    fn manifest_is_valid_toml() {
        let m = manifest("logbook-transcribe", "/home/n/.local/bin/logbook");
        let v: toml::Value = toml::from_str(&m).unwrap();
        let t = &v["task"]["logbook-transcribe"];
        assert_eq!(t["heavy"].as_bool(), Some(true));
        let step = t["steps"][0].as_str().unwrap();
        assert!(
            step.ends_with("'/home/n/.local/bin/logbook' transcribe '{dir}'"),
            "{step}"
        );
    }

    #[test]
    fn manifest_takes_any_path() {
        for exe in [
            r"C:\Users\n\bin\logbook.exe",
            "/home/n/my bin/log\"book",
            "/home/o'neil/logbook",
        ] {
            let m = manifest("logbook transcribe", exe);
            let v: toml::Value = toml::from_str(&m).unwrap_or_else(|e| panic!("{e}: {m}"));
            assert!(v["task"]["logbook transcribe"]["steps"][0].is_str());
        }
        assert_eq!(
            step("/home/o'neil/logbook", false),
            r"'/home/o'\''neil/logbook' transcribe '{dir}'"
        );
        assert_eq!(
            step(r"C:\bin\logbook.exe", true),
            r"& 'C:\bin\logbook.exe' transcribe '{dir}'"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_folder_name_cannot_leave_its_quotes() {
        let dir = "/tmp/it's $(touch /tmp/no) `no`";
        let cmd = step("printf", false)
            .replace(" transcribe", " %s")
            .replace("{dir}", &dir_param(dir));
        let out = std::process::Command::new("sh")
            .args(["-c", &cmd])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), dir);
    }

    #[test]
    fn what_a_run_came_to() {
        let r = |s: &str| outcome(serde_json::from_str(s).unwrap());
        assert_eq!(r(r#"{"ok":true,"message":"queued"}"#), Run::Started);
        assert_eq!(
            r(r#"{"ok":true,"message":"logbook transcribe is already building"}"#),
            Run::Busy("logbook transcribe is already building".into())
        );
        assert_eq!(
            r(r#"{"ok":false,"error":"no task x"}"#),
            Run::Refused("no task x".into())
        );
    }
}
