//! One window per data folder.
//!
//! **Two windows on one `TelegramToolsData/` share everything that must not be
//! shared:** the session database grammers writes authorisation keys into,
//! `settings.json` (the last window to close wins), `tgx.log` — which a second
//! launch *rotates*, pushing the first window's session into `tgx.prev.log`
//! while it is still being written — and, in Database mode, the one
//! `.sqlite` per chat that two syncs would both be merging into.
//!
//! So a second launch raises the first window and leaves, and a command that
//! writes ([`hold`]) takes the same claim for as long as it runs: a nightly
//! sync and the window, or two syncs, never run together. Keyed on the data
//! folder, not on the program: two copies in two folders have two of
//! everything and are free to run side by side.

/// Claim this data folder for a window. `false` means somebody already has
/// it: their window has been brought to the front, or, when it is a command
/// with no window, that has been said.
///
/// Called before the log opens, so the second launch rotates nothing.
pub fn claim(data_dir: &std::path::Path) -> bool {
    let claimed = hold(data_dir);
    #[cfg(windows)]
    if !claimed {
        imp::raise_or_say();
    }
    claimed
}

/// Claim this data folder until the process ends. `false` means a window or
/// another command already has it. For a command that writes.
pub fn hold(data_dir: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        imp::hold(&name(data_dir))
    }
    #[cfg(not(windows))]
    {
        let _ = data_dir;
        true
    }
}

/// The mutex's name: `Local\` (this sign-in session only) and a hash of the
/// folder, lowercased because Windows paths are case-insensitive and two
/// spellings of one folder are one folder.
fn name(data_dir: &std::path::Path) -> String {
    let path = data_dir.to_string_lossy().to_lowercase();
    // FNV-1a: stable across builds and Rust versions, which `DefaultHasher`
    // does not promise — two builds of this app must agree on the name.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in path.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("Local\\TelegramTools-{h:016x}")
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, GetWindowThreadProcessId, IsIconic, MessageBoxW, SetForegroundWindow,
        ShowWindow, MB_ICONINFORMATION, SW_RESTORE,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn hold(name: &str) -> bool {
        let name = wide(name);
        // SAFETY: a null security descriptor and a NUL-terminated name. The
        // handle is deliberately never closed: the mutex is the claim, and it
        // has to last as long as the process does.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        // SAFETY: read straight after the call it describes.
        let taken = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if handle.is_null() {
            // Could not ask at all. Running is better than refusing over a
            // guard.
            return true;
        }
        !taken
    }

    /// Bring the window that has the folder to the front. With no window to
    /// bring, a command has it, and a launch that did nothing at all would
    /// read as the app being broken.
    pub fn raise_or_say() {
        // A window that is only just starting is not there to raise yet.
        for _ in 0..10 {
            if raise() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        let title = wide(crate::TITLE);
        let text = wide(
            "A TelegramTools command, such as a sync, is running on this data folder.\n\n\
             Open the window again when it has finished.",
        );
        // SAFETY: no owner window, and two NUL-terminated strings.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_ICONINFORMATION,
            );
        }
    }

    /// Bring the window that is already open to the front, and say whether
    /// there was one.
    ///
    /// **By title and by whose window it is.** The title alone is the app's
    /// name, and so is this repository's folder: with it open in Explorer, a
    /// second launch raised Explorer and left the app behind it. So every
    /// top-level window with the title is asked which program owns it, and
    /// the one this program owns wins — see [`super::rank`].
    fn raise() -> bool {
        let Ok(ours) = std::env::current_exe() else {
            return false;
        };
        let title = wide(crate::TITLE);
        let mut best: Option<(u8, HWND)> = None;
        let mut after: HWND = std::ptr::null_mut();
        // SAFETY: a null parent (top-level windows only), a null class and a
        // NUL-terminated title; every handle is checked before use. Bounded,
        // because a window list that changes under the walk must not loop.
        unsafe {
            for _ in 0..64 {
                after = FindWindowExW(
                    std::ptr::null_mut(),
                    after,
                    std::ptr::null(),
                    title.as_ptr(),
                );
                if after.is_null() {
                    break;
                }
                let mut pid = 0u32;
                GetWindowThreadProcessId(after, &mut pid);
                let rank =
                    crate::holder::image(pid).map_or(0, |theirs| super::rank(&ours, &theirs));
                if rank > best.map_or(0, |(r, _)| r) {
                    best = Some((rank, after));
                }
            }
            if let Some((_, hwnd)) = best {
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                SetForegroundWindow(hwnd);
            }
        }
        best.is_some()
    }
}

/// How surely a window owned by the program at `theirs` is this app's, given
/// that this program is `ours`: 2 for the same executable, 1 for one of the same
/// name elsewhere, 0 for anything else — Explorer showing a folder called
/// TelegramTools, say.
///
/// A copy elsewhere still counts, below the exact one, because the claim is
/// per data folder and not per file: a debug and a release build under
/// `target\` share the workspace's.
#[cfg_attr(not(windows), allow(dead_code))]
fn rank(ours: &std::path::Path, theirs: &std::path::Path) -> u8 {
    let fold = |p: &std::path::Path| p.to_string_lossy().to_lowercase();
    let name = |p: &std::path::Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
    if fold(ours) == fold(theirs) {
        2
    } else if name(ours).is_some() && name(ours) == name(theirs) {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn one_folder_is_one_name_whatever_its_case() {
        assert_eq!(
            name(Path::new(r"C:\Tools\TelegramToolsData")),
            name(Path::new(r"c:\tools\telegramtoolsdata"))
        );
    }

    #[test]
    fn two_folders_are_two_windows() {
        assert_ne!(
            name(Path::new(r"C:\A\TelegramToolsData")),
            name(Path::new(r"D:\A\TelegramToolsData"))
        );
    }

    #[test]
    #[cfg(windows)]
    fn a_folder_is_held_by_one_at_a_time() {
        // A folder no real window uses, so the test cannot collide with one.
        let dir = Path::new(r"Z:\tt-app-test\hold-probe");
        assert!(hold(dir));
        assert!(!hold(dir), "the second is refused while the first runs");
    }

    #[test]
    fn a_window_titled_like_the_app_is_raised_only_if_the_app_owns_it() {
        let ours = Path::new(r"C:\Tools\TelegramTools.exe");
        // Explorer showing a folder named TelegramTools has the same title.
        assert_eq!(rank(ours, Path::new(r"C:\Windows\explorer.exe")), 0);
        assert_eq!(rank(ours, Path::new(r"c:\tools\telegramtools.EXE")), 2);
        // A debug and a release build share the workspace's data folder.
        assert_eq!(rank(ours, Path::new(r"C:\Other\TelegramTools.exe")), 1);
    }

    #[test]
    fn the_name_stays_in_this_sign_in_session() {
        assert!(name(Path::new("x")).starts_with("Local\\"));
    }
}
