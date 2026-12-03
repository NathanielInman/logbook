//! Who has a microphone open, followed without polling. Linux follows
//! PipeWire's graph (`pw`); Windows reads the microphone privacy records
//! (`winmic`) and macOS Core Audio's process list (`macmic`), which name
//! the apps that hold a microphone.

use logbook_core::model::MicUser;

/// The backend, as `logbook doctor` names it.
#[cfg(target_os = "linux")]
pub const NAME: &str = "pipewire";
#[cfg(windows)]
pub const NAME: &str = "mic privacy";
#[cfg(target_os = "macos")]
pub const NAME: &str = "core audio";

/// Why the backend cannot tell who has the mic.
#[cfg(target_os = "linux")]
pub const SILENT: &str = "PipeWire is not answering";
#[cfg(windows)]
pub const SILENT: &str = "Windows has no microphone consent store to read";
#[cfg(target_os = "macos")]
pub const SILENT: &str = "Core Audio has no process list (macOS 14 or newer has)";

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

#[cfg(windows)]
pub fn watch(send: impl Fn(Option<Seen>) + 'static) {
    crate::winmic::watch(send)
}

#[cfg(target_os = "macos")]
pub fn watch(send: impl Fn(Option<Seen>) + 'static) {
    crate::macmic::watch(send)
}

/// The apps holding a microphone. `ours` are Logbook's recorders' pids;
/// `dictating` is whether voxtype says it listens or types.
#[cfg(target_os = "linux")]
pub fn users(
    seen: &Seen,
    ours: &[u32],
    dictating: bool,
    ignored: impl Fn(&str, &str) -> bool,
) -> Vec<MicUser> {
    logbook_core::mic::users(
        &seen.nodes,
        &seen.links,
        &seen.client_pids,
        ours,
        dictating,
        ignored,
    )
}

/// The daemon records in its own process here, so it counts as ours.
#[cfg(not(target_os = "linux"))]
pub fn users(
    seen: &Seen,
    ours: &[u32],
    _dictating: bool,
    ignored: impl Fn(&str, &str) -> bool,
) -> Vec<MicUser> {
    let mut ours = ours.to_vec();
    ours.push(std::process::id());
    logbook_core::mic::holders(seen, &ours, ignored)
}
