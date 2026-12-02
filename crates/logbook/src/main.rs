//! `logbook`: the Logbook daemon, CLI and waybar module.

mod bar;
mod capture;
mod cli;
mod daemon;
#[cfg(target_os = "macos")]
mod macmic;
mod micwatch;
#[cfg(not(target_os = "linux"))]
mod native;
mod proc;
#[cfg(target_os = "linux")]
mod pw;
mod transcribe;
#[cfg(target_os = "linux")]
mod voxwatch;
#[cfg(windows)]
mod winmic;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `logbook list | head` should end quietly. The daemon keeps Rust's
    // ignored SIGPIPE: a drawer or bar that goes away must not kill it.
    #[cfg(unix)]
    if !matches!(args.first().map(String::as_str), Some("daemon")) {
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    let code = match cli::run(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("logbook: {e:#}");
            1
        }
    };
    std::process::exit(code);
}
