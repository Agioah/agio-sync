//! One Agio Sync at a time across both channels. The prod and dev builds install side by side, but a named Windows
//! mutex shared by both marks the running app: a second build that finds it set shows a notice and stops. The
//! single-instance plugin covers a second launch of the same build; this covers the other channel.

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    /// The mutex name, in the session namespace (`Local\`). Both channels use the same name.
    pub const MUTEX_NAME: &str = "Local\\AgioSync.Running";

    /// Holds the mutex for the life of the process. The handle is stored as an integer so the guard is `Send + Sync`.
    pub struct RunningGuard {
        handle: isize,
    }

    impl Drop for RunningGuard {
        fn drop(&mut self) {
            // SAFETY: the handle was returned by CreateMutexW and is closed once, here.
            unsafe {
                CloseHandle(self.handle as HANDLE);
            }
        }
    }

    /// Creates the named mutex. `Err` when Windows refuses to create it.
    pub fn acquire_named(name: &str) -> Result<super::Start, String> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: default security attributes, not initially owned, and a NUL-terminated name that lives for the call.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
        // SAFETY: GetLastError is read straight after CreateMutexW, as the API documents.
        let last_error = unsafe { GetLastError() };
        if handle.is_null() {
            return Err(format!("CreateMutexW failed with error {last_error}"));
        }
        if last_error == ERROR_ALREADY_EXISTS {
            // SAFETY: a handle we opened and will not use.
            unsafe {
                CloseHandle(handle);
            }
            return Ok(super::Start::AlreadyOpen);
        }
        Ok(super::Start::First(RunningGuard {
            handle: handle as isize,
        }))
    }
}

/// Whether this process is the first Agio Sync running, or the other channel already is.
pub enum Start {
    First(RunningGuard),
    AlreadyOpen,
}

#[cfg(windows)]
pub use imp::RunningGuard;

#[cfg(not(windows))]
pub struct RunningGuard;

/// What a launch does when the other channel holds the mutex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlreadyOpenAction {
    /// A manual launch: the player is told why nothing opens.
    Notify,
    /// A sign-in (autostart) launch: exit without a word, the player did not ask for a window.
    Silent,
}

/// The decision for a launch that found the other channel open. Pure, so the rule is testable.
pub fn already_open_action(autostart: bool) -> AlreadyOpenAction {
    if autostart {
        AlreadyOpenAction::Silent
    } else {
        AlreadyOpenAction::Notify
    }
}

/// Whether this process was started by the autostart entry (Windows sign-in).
pub fn launched_by_autostart() -> bool {
    std::env::args().any(|arg| arg == crate::channel::AUTOSTART_ARG)
}

/// Whether this process was launched with an explicit `--show` flag.
pub fn launched_with_show() -> bool {
    std::env::args().any(|arg| arg == crate::channel::SHOW_ARG)
}

/// Whether the main window stays hidden in the tray at startup. Pure, so the rule is testable.
pub fn should_start_in_tray(
    start_minimized: bool,
    autostart: bool,
    show_flag: bool,
    post_update_tray: bool,
) -> bool {
    !show_flag && (start_minimized || autostart || post_update_tray)
}

/// Takes the shared mutex. Returns [`Start::AlreadyOpen`] when another Agio Sync (either channel) holds it.
#[cfg(windows)]
pub fn acquire() -> Result<Start, String> {
    imp::acquire_named(imp::MUTEX_NAME)
}

/// Other platforms have no second channel to guard against.
#[cfg(not(windows))]
pub fn acquire() -> Result<Start, String> {
    Ok(Start::First(RunningGuard))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_of_the_same_name_is_reported_as_already_open() {
        let name = format!("Local\\AgioSync.Test.{}", std::process::id());
        let first = imp::acquire_named(&name).expect("first");
        assert!(matches!(first, Start::First(_)));
        let second = imp::acquire_named(&name).expect("second");
        assert!(matches!(second, Start::AlreadyOpen));
        drop(first);
        let third = imp::acquire_named(&name).expect("after release");
        assert!(matches!(third, Start::First(_)));
    }
}

#[cfg(test)]
mod decision_tests {
    use super::*;

    #[test]
    fn a_sign_in_launch_exits_silently_when_the_other_channel_is_open() {
        assert_eq!(already_open_action(true), AlreadyOpenAction::Silent);
    }

    #[test]
    fn a_manual_launch_keeps_the_notice_when_the_other_channel_is_open() {
        assert_eq!(already_open_action(false), AlreadyOpenAction::Notify);
    }

    #[test]
    fn start_in_tray_respects_start_minimized_autostart_update_and_show_override() {
        assert!(!should_start_in_tray(false, false, false, false));
        assert!(should_start_in_tray(true, false, false, false));
        assert!(should_start_in_tray(false, true, false, false));
        assert!(should_start_in_tray(false, false, false, true));
        assert!(!should_start_in_tray(true, true, true, true));
    }
}
