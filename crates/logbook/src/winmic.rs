//! Who has a microphone open on Windows: the privacy settings' consent
//! store, where Windows notes when each app starts and stops using the mic
//! (Settings, Privacy, Microphone shows the same list). A record whose stop
//! time is zero is an app recording now. `RegNotifyChangeKeyValue` wakes
//! the watch when any record changes, so nothing polls.

use logbook_core::mic::{windows_holder, windows_in_use, Holder};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegGetValueW, RegNotifyChangeKeyValue, RegOpenKeyExW, HKEY,
    HKEY_CURRENT_USER, KEY_NOTIFY, KEY_READ, REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME,
    RRF_RT_REG_QWORD,
};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};

const STORE: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\microphone";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// An open registry key, closed on drop.
struct Key(HKEY);

impl Key {
    fn open(parent: HKEY, path: &str) -> Option<Key> {
        let mut h: HKEY = std::ptr::null_mut();
        let p = wide(path);
        // SAFETY: p is NUL-terminated and h is written only on success.
        let r = unsafe { RegOpenKeyExW(parent, p.as_ptr(), 0, KEY_READ | KEY_NOTIFY, &mut h) };
        (r == ERROR_SUCCESS).then_some(Key(h))
    }

    /// The names of its subkeys.
    fn children(&self) -> Vec<String> {
        let mut out = vec![];
        let mut buf = [0u16; 512];
        for i in 0.. {
            let mut len = buf.len() as u32;
            // SAFETY: buf holds len characters.
            let r = unsafe {
                RegEnumKeyExW(
                    self.0,
                    i,
                    buf.as_mut_ptr(),
                    &mut len,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if r != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
        out
    }

    /// A QWORD value of a subkey, zero when it is missing.
    fn qword(&self, sub: &str, value: &str) -> u64 {
        let (s, v) = (wide(sub), wide(value));
        let mut out: u64 = 0;
        let mut size = std::mem::size_of::<u64>() as u32;
        // SAFETY: out holds size bytes.
        let r = unsafe {
            RegGetValueW(
                self.0,
                s.as_ptr(),
                v.as_ptr(),
                RRF_RT_REG_QWORD,
                std::ptr::null_mut(),
                (&mut out as *mut u64).cast(),
                &mut size,
            )
        };
        if r == ERROR_SUCCESS {
            out
        } else {
            0
        }
    }

    /// Asks for `event` to be set when anything under the key changes.
    fn arm(&self, event: HANDLE) -> bool {
        // SAFETY: an open key and an open event.
        let r = unsafe {
            RegNotifyChangeKeyValue(
                self.0,
                1,
                REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET,
                event,
                1,
            )
        };
        r == ERROR_SUCCESS
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: we own the key.
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

/// The apps recording now. Logbook itself has no pid in the store, so its
/// own record gets the daemon's.
fn read(store: &Key) -> Vec<Holder> {
    let me = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let mut out = vec![];
    let mut take = |key: &Key, sub: &str, packaged: bool| {
        if windows_in_use(
            key.qword(sub, "LastUsedTimeStart"),
            key.qword(sub, "LastUsedTimeStop"),
        ) {
            let mut h = windows_holder(sub, packaged);
            if !packaged && h.app.eq_ignore_ascii_case(&me) {
                h.pid = Some(std::process::id());
            }
            out.push(h);
        }
    };
    for sub in store.children() {
        if sub != "NonPackaged" {
            take(store, &sub, true);
        }
    }
    if let Some(np) = Key::open(store.0, "NonPackaged") {
        for sub in np.children() {
            take(&np, &sub, false);
        }
    }
    out
}

/// Follows the consent store forever. Without one (Windows before 10
/// version 1903, or Wine) who has the mic stays unknown.
pub fn watch(send: impl Fn(Option<Vec<Holder>>)) {
    let Some(store) = Key::open(HKEY_CURRENT_USER, STORE) else {
        eprintln!("logbook: no microphone consent store; who has the mic stays unknown");
        send(None);
        return;
    };
    // SAFETY: an unnamed auto-reset event, closed below.
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    if event.is_null() {
        send(None);
        return;
    }
    // Armed before each read, so a change while reading wakes the next wait.
    while store.arm(event) {
        send(Some(read(&store)));
        // SAFETY: the event is open.
        unsafe {
            WaitForSingleObject(event, INFINITE);
        }
    }
    send(None);
    // SAFETY: we own the event.
    unsafe {
        CloseHandle(event);
    }
}
