//! Who has a microphone open, followed without polling. Linux follows
//! PipeWire's graph (`pw`); the other platforms report the apps that hold
//! a microphone.

use logbook_core::model::MicUser;

/// The backend, as `logbook doctor` names it.
#[cfg(target_os = "linux")]
pub const NAME: &str = "pipewire";
#[cfg(not(target_os = "linux"))]
pub const NAME: &str = "mic watch";

/// Why the backend cannot tell who has the mic.
#[cfg(target_os = "linux")]
pub const SILENT: &str = "PipeWire is not answering";
#[cfg(not(target_os = "linux"))]
pub const SILENT: &str = "not on this platform yet";

/// What the platform last reported.
#[cfg(target_os = "linux")]
pub type Seen = crate::pw::Graph;
#[cfg(not(target_os = "linux"))]
pub type Seen = Vec<logbook_core::mic::Holder>;

/// Follows the platform's audio system forever on the calling thread.
/// `send` gets what it sees after each change, and `None` while it cannot
/// tell.
#[cfg(target_os = "linux")]
pub fn watch(send: impl Fn(Option<Seen>) + 'static) {
    crate::pw::watch(send)
}

#[cfg(not(target_os = "linux"))]
pub fn watch(send: impl Fn(Option<Seen>) + 'static) {
    eprintln!("logbook: who has the mic is not on this platform yet");
    send(None);
}

/// The apps holding a microphone. `ours` are Logbook's recorders' pids.
#[cfg(target_os = "linux")]
pub fn users(seen: &Seen, ours: &[u32], ignored: impl Fn(&str, &str) -> bool) -> Vec<MicUser> {
    logbook_core::mic::users(&seen.nodes, &seen.links, &seen.client_pids, ours, ignored)
}

/// The daemon records in its own process here, so it counts as ours.
#[cfg(not(target_os = "linux"))]
pub fn users(seen: &Seen, ours: &[u32], ignored: impl Fn(&str, &str) -> bool) -> Vec<MicUser> {
    let mut ours = ours.to_vec();
    ours.push(std::process::id());
    logbook_core::mic::holders(seen, &ours, ignored)
}
