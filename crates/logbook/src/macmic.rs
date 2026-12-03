//! Who has a microphone open on macOS: Core Audio's process objects
//! (macOS 14 and newer) say which processes are running audio input. A
//! listener on the process list and on each process's input flag wakes the
//! watch, so nothing polls. On an older macOS who has the mic stays
//! unknown.

use logbook_core::mic::{macos_holder, Holder};
use objc2_core_audio::{
    kAudioHardwarePropertyProcessObjectList, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioProcessPropertyIsRunningInput,
    kAudioProcessPropertyPID, AudioObjectAddPropertyListener, AudioObjectGetPropertyData,
    AudioObjectGetPropertyDataSize, AudioObjectID, AudioObjectPropertyAddress,
};
use std::collections::HashSet;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::mpsc::{channel, Sender};

fn address(selector: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

/// A property that is a list of 32-bit values.
fn list(object: AudioObjectID, selector: u32) -> Option<Vec<u32>> {
    let a = address(selector);
    let mut size: u32 = 0;
    // SAFETY: a and size outlive the call.
    let r = unsafe {
        AudioObjectGetPropertyDataSize(
            object,
            NonNull::from(&a),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
        )
    };
    if r != 0 {
        return None;
    }
    let mut v = vec![0u32; size as usize / 4];
    let mut size = (v.len() * 4) as u32;
    // SAFETY: v holds size bytes.
    let r = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&a),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new(v.as_mut_ptr().cast::<c_void>())?,
        )
    };
    if r != 0 {
        return None;
    }
    v.truncate(size as usize / 4);
    Some(v)
}

/// A property that is one 32-bit value.
fn value(object: AudioObjectID, selector: u32) -> Option<u32> {
    let a = address(selector);
    let mut out: u32 = 0;
    let mut size = 4u32;
    // SAFETY: out holds size bytes.
    let r = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&a),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut out).cast(),
        )
    };
    (r == 0).then_some(out)
}

/// A process's executable path.
fn path_of(pid: i32) -> Option<String> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: buf holds its length.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    String::from_utf8(buf).ok()
}

/// Core Audio calls this on its own thread; it only wakes the watch.
unsafe extern "C-unwind" fn changed(
    _object: AudioObjectID,
    _count: u32,
    _addresses: NonNull<AudioObjectPropertyAddress>,
    data: *mut c_void,
) -> i32 {
    // SAFETY: data is the leaked sender `watch` registered.
    let tx = unsafe { &*(data as *const Sender<()>) };
    let _ = tx.send(());
    0
}

fn listen(object: AudioObjectID, selector: u32, data: *mut c_void) -> bool {
    let a = address(selector);
    // SAFETY: the callback and its data live for the whole program.
    unsafe { AudioObjectAddPropertyListener(object, NonNull::from(&a), Some(changed), data) == 0 }
}

/// Follows Core Audio forever.
pub fn watch(send: impl Fn(Option<Vec<Holder>>)) {
    let (tx, rx) = channel::<()>();
    // Core Audio keeps the pointer for as long as the listeners last, which
    // is the daemon's life.
    let data = Box::into_raw(Box::new(tx)) as *mut c_void;
    let system = kAudioObjectSystemObject as AudioObjectID;
    if !listen(system, kAudioHardwarePropertyProcessObjectList, data) {
        log!(
            "Core Audio has no process list (macOS 14 or newer has); who has the mic stays unknown"
        );
        send(None);
        return;
    }
    let mut watched: HashSet<AudioObjectID> = HashSet::new();
    loop {
        let procs = list(system, kAudioHardwarePropertyProcessObjectList).unwrap_or_default();
        let mut holders = vec![];
        for p in &procs {
            if watched.insert(*p) {
                listen(*p, kAudioProcessPropertyIsRunningInput, data);
            }
            if value(*p, kAudioProcessPropertyIsRunningInput) != Some(1) {
                continue;
            }
            let Some(pid) = value(*p, kAudioProcessPropertyPID).map(|v| v as i32) else {
                continue;
            };
            let path = path_of(pid).unwrap_or_else(|| format!("pid {pid}"));
            holders.push(macos_holder(pid as u32, &path));
        }
        // Objects that went away took their listeners with them.
        watched.retain(|p| procs.contains(p));
        send(Some(holders));
        if rx.recv().is_err() {
            return;
        }
        // One look covers a burst of changes.
        while rx.try_recv().is_ok() {}
    }
}
