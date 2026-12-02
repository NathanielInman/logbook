//! Meeting capture on Windows and macOS: not on this platform yet.

use crate::capture::Recorder;
use anyhow::{anyhow, Result};
use logbook_core::config::Config;
use std::path::Path;

pub fn start(_cfg: &Config, _path: &Path) -> Result<Box<dyn Recorder>> {
    Err(anyhow!(
        "recording a meeting is not on this platform yet (Linux records with pw-record)"
    ))
}
