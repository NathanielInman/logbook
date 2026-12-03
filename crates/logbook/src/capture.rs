//! Meeting audio: one recorder per chunk file, 16 kHz mono 16-bit WAV.
//!
//! Linux records with `pw-record`, a child in its own process group (see
//! `proc`). Windows and macOS have no such tool, so the daemon records
//! there itself (see `native`). Either way a recorder starts only from an
//! explicit start, a meeting or the next chunk of one, and writes only to the
//! file it was given.

use anyhow::Result;
use std::path::Path;

/// A recorder writing one chunk.
pub trait Recorder: Send {
    /// The recorder's process (and group) when it is a child, for
    /// `live.json` and for telling Logbook's own stream from other apps'.
    fn pid(&self) -> Option<i32>;
    /// Why the recorder stopped on its own, once it has.
    fn ended(&mut self) -> Option<String>;
    /// Stops it and waits until the chunk file is complete.
    fn stop(&mut self);
    /// What to call it in a problem: `pw-record`.
    fn name(&self) -> &'static str;
}

/// Starts recording `source` (empty is the default input) into `path`. May
/// take seconds where the daemon opens the device itself, so never call it
/// with the state locked.
#[cfg(target_os = "linux")]
pub fn start(source: &str, path: &Path) -> Result<Box<dyn Recorder>> {
    pipewire::start(source, path)
}

#[cfg(not(target_os = "linux"))]
pub fn start(source: &str, path: &Path) -> Result<Box<dyn Recorder>> {
    crate::native::start(source, path)
}

#[cfg(target_os = "linux")]
mod pipewire {
    use super::Recorder;
    use crate::proc::{self, Owned, Sig};
    use anyhow::Result;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    struct PwRecord(Owned);

    impl Recorder for PwRecord {
        fn pid(&self) -> Option<i32> {
            Some(self.0.pid())
        }

        fn ended(&mut self) -> Option<String> {
            self.0.try_wait().map(|s| s.to_string())
        }

        fn stop(&mut self) {
            self.0.stop(Sig::Int, Duration::from_secs(3));
        }

        fn name(&self) -> &'static str {
            "pw-record"
        }
    }

    pub fn start(source: &str, path: &Path) -> Result<Box<dyn Recorder>> {
        let mut cmd = Command::new("pw-record");
        cmd.args(["--rate", "16000", "--channels", "1", "--format", "s16"]);
        if !source.trim().is_empty() {
            cmd.args(["--target", source.trim()]);
        }
        cmd.arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Ok(Box::new(PwRecord(proc::spawn(cmd, Sig::Int)?)))
    }
}
