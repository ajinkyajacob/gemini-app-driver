//! Keeps the Gemini app from holding keyboard/window focus while the driver runs.
//!
//! Chromium's renderer focuses the page itself after a navigation or a programmatic
//! click, which activates the Gemini window. That cannot be switched off from outside a
//! protected build, so we remember which window the user had in front and take it back:
//! a watcher runs for the whole command and restores focus as soon as Gemini appears,
//! then a final check covers the moment after the command returns.

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetForegroundWindow, GetWindowThreadProcessId, IsWindow, SetForegroundWindow,
    };
    use windows::core::BOOL;

    use crate::process::find_gemini_pids;

    fn gemini_hwnds() -> Vec<usize> {
        struct Ctx {
            pids: Vec<u32>,
            hwnds: Vec<usize>,
        }

        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
            let mut pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            if ctx.pids.contains(&pid) {
                ctx.hwnds.push(hwnd.0 as usize);
            }
            BOOL(1)
        }

        let mut ctx = Ctx {
            pids: find_gemini_pids(),
            hwnds: Vec::new(),
        };
        if ctx.pids.is_empty() {
            return Vec::new();
        }
        unsafe {
            let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
        }
        ctx.hwnds
    }

    /// Bring `target` to the front even though we do not own the foreground window.
    fn force_foreground(target: HWND) {
        unsafe {
            let fg_thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
            let this_thread = GetCurrentThreadId();
            let attached = fg_thread != 0
                && fg_thread != this_thread
                && AttachThreadInput(fg_thread, this_thread, true).as_bool();
            let _ = SetForegroundWindow(target);
            if attached {
                let _ = AttachThreadInput(fg_thread, this_thread, false);
            }
        }
    }

    /// If Gemini holds the foreground, hand it back to `original`. Returns true if it did.
    fn reclaim(original_raw: usize) -> bool {
        let original = HWND(original_raw as *mut core::ffi::c_void);
        unsafe {
            if !IsWindow(Some(original)).as_bool() {
                return false;
            }
            let fg = GetForegroundWindow();
            if fg.0 == original.0 || fg.0.is_null() {
                return false;
            }
            // Only pull focus back when the driver is the reason it moved.
            if gemini_hwnds().contains(&(fg.0 as usize)) {
                force_foreground(original);
                return true;
            }
            false
        }
    }

    pub struct FocusGuard {
        original: Option<usize>,
        stop: Arc<AtomicBool>,
        watcher: Option<thread::JoinHandle<()>>,
    }

    impl FocusGuard {
        /// Remember the current foreground window and keep an eye on it for the life of
        /// the command. Opt out with `GEMINI_DRIVER_RESTORE_FOCUS=0`.
        pub fn capture(restore: bool) -> Self {
            let restore = restore
                && std::env::var("GEMINI_DRIVER_RESTORE_FOCUS")
                    .map(|v| v != "0")
                    .unwrap_or(true);
            if !restore {
                return Self {
                    original: None,
                    stop: Arc::new(AtomicBool::new(true)),
                    watcher: None,
                };
            }

            let original = unsafe {
                let fg = GetForegroundWindow();
                if fg.0.is_null() || gemini_hwnds().contains(&(fg.0 as usize)) {
                    None
                } else {
                    Some(fg.0 as usize)
                }
            };
            let Some(original) = original else {
                return Self {
                    original: None,
                    stop: Arc::new(AtomicBool::new(true)),
                    watcher: None,
                };
            };

            let stop = Arc::new(AtomicBool::new(false));
            let stop_thread = Arc::clone(&stop);
            let watcher = thread::spawn(move || {
                while !stop_thread.load(Ordering::Relaxed) {
                    reclaim(original);
                    thread::sleep(Duration::from_millis(60));
                }
            });

            Self {
                original: Some(original),
                stop,
                watcher: Some(watcher),
            }
        }

        /// Stop the watcher and do a last check for a focus grab that landed just after
        /// the command returned.
        pub fn restore(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.watcher.take() {
                let _ = handle.join();
            }
            let Some(original) = self.original else {
                return;
            };
            for attempt in 0..6 {
                if attempt > 0 {
                    thread::sleep(Duration::from_millis(250));
                }
                if !reclaim(original) && attempt > 0 {
                    break;
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub struct FocusGuard;

    impl FocusGuard {
        pub fn capture(_restore: bool) -> Self {
            Self
        }

        pub fn restore(&mut self) {}
    }
}

pub use imp::FocusGuard;
