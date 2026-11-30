//! EXPERIMENTAL probe: can Gemini be driven on a hidden Windows desktop?
//!
//! Run with: cargo run --bin desktopprobe
//!
//! Order of operations (your Gemini is always put back):
//!   1. note whether Gemini is running
//!   2. close it (the app holds a single-instance lock, so only one copy may exist)
//!   3. create a hidden desktop and launch Gemini onto it
//!   4. report whether the window landed on that desktop or on yours
//!   5. kill the hidden instance and relaunch Gemini on your desktop

#[cfg(not(windows))]
fn main() {
    eprintln!("desktopprobe is Windows-only");
}

#[cfg(windows)]
fn main() {
    std::process::exit(probe::run());
}

#[cfg(windows)]
mod probe {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    use gemini_app_driver::paths;
    use gemini_app_driver::process;
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, CreateDesktopW, EnumDesktopWindows, HDESK, DESKTOP_CONTROL_FLAGS,
    };
    use windows::Win32::System::Threading::{
        CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW, CREATE_BREAKAWAY_FROM_JOB,
        CREATE_NEW_PROCESS_GROUP, CREATE_UNICODE_ENVIRONMENT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, WNDENUMPROC,
    };
    use windows::core::{BOOL, PCWSTR, PWSTR};

    // DESKTOP_ALL_ACCESS: STANDARD_RIGHTS_REQUIRED (0x000F0000) | DESKTOP_* bits (0x01FF)
    const DESKTOP_ACCESS: u32 = 0x000F_01FF;

    const DIGEST: &str = "v2";

    struct Ctx {
        pid: u32,
        visible: usize,
        hidden: usize,
        rects: Vec<String>,
    }

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid != ctx.pid {
            return BOOL(1);
        }
        let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
        let mut r = RECT::default();
        let _ = unsafe { GetWindowRect(hwnd, &mut r) };
        if visible {
            ctx.visible += 1;
        } else {
            ctx.hidden += 1;
        }
        if ctx.rects.len() < 6 {
            ctx.rects.push(format!(
                "hwnd={:#x} visible={visible} rect={}x{}",
                hwnd.0 as usize,
                r.right - r.left,
                r.bottom - r.top
            ));
        }
        BOOL(1)
    }

    fn scan_default(pid: u32) -> Ctx {
        let mut ctx = Ctx { pid, visible: 0, hidden: 0, rects: Vec::new() };
        let lp = LPARAM(&mut ctx as *mut Ctx as isize);
        unsafe {
            let _ = EnumWindows(Some(cb), lp);
        }
        ctx
    }

    fn scan_hidden(desktop: HDESK, pid: u32) -> Ctx {
        let mut ctx = Ctx { pid, visible: 0, hidden: 0, rects: Vec::new() };
        let lp = LPARAM(&mut ctx as *mut Ctx as isize);
        let f: WNDENUMPROC = Some(cb);
        unsafe {
            let _ = EnumDesktopWindows(Some(desktop), f, lp);
        }
        ctx
    }

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    fn block_quit() {
        let _ = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map(|rt| rt.block_on(process::quit_app(Duration::from_secs(20))));
    }

    fn wait_gone(timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if process::find_gemini_pids().is_empty() {
                return true;
            }
            thread::sleep(Duration::from_millis(300));
        }
        process::find_gemini_pids().is_empty()
    }

    pub fn run() -> i32 {
        println!("== hidden-desktop Gemini probe ({DIGEST}) ==");

        let install = match paths::resolve_install() {
            Ok(i) => i,
            Err(e) => {
                println!("FAIL: could not resolve the Gemini install: {e}");
                return 1;
            }
        };
        println!("launcher: {}", install.launcher_exe.display());

        let was_running = !process::find_gemini_pids().is_empty();
        println!("gemini running before: {was_running}");

        if was_running {
            println!("closing Gemini (single-instance lock allows only one copy)...");
            block_quit();
            if !wait_gone(Duration::from_secs(25)) {
                println!("FAIL: Gemini would not close; aborting");
                return 1;
            }
            println!("gemini closed");
        }

        let desktop = {
            let name = wide("GeminiDriverHeadless");
            match unsafe {
                CreateDesktopW(
                    PCWSTR(name.as_ptr()),
                    None,
                    None,
                    DESKTOP_CONTROL_FLAGS(0),
                    DESKTOP_ACCESS,
                    None,
                )
            } {
                Ok(d) => d,
                Err(e) => {
                    println!("FAIL: CreateDesktopW: {e}");
                    if was_running { restore(&install.launcher_exe); }
                    return 1;
                }
            }
        };
        println!("hidden desktop created");

        let mut desktop_path = wide("winsta0\\GeminiDriverHeadless");
        let app_path = wide(&install.launcher_exe.to_string_lossy());
        let mut cmdline = wide(&format!(
            "\"{}\" --force-renderer-accessibility",
            install.launcher_exe.display()
        ));

        let mut si = STARTUPINFOW::default();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = PWSTR(desktop_path.as_mut_ptr());
        let mut pi = PROCESS_INFORMATION::default();

        // CREATE_BREAKAWAY_FROM_JOB is refused when our own process sits in a job that
        // forbids breakaway, so retry without it exactly like spawn_detached does.
        let mut spawn = |flags| unsafe {
            CreateProcessW(
                PCWSTR(app_path.as_ptr()),
                Some(PWSTR(cmdline.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                None,
                PCWSTR::null(),
                &si,
                &mut pi,
            )
        };
        let base = CREATE_NEW_PROCESS_GROUP | CREATE_UNICODE_ENVIRONMENT;
        let created = spawn(base | CREATE_BREAKAWAY_FROM_JOB)
            .or_else(|_| spawn(base));
        if let Err(e) = created {
            println!("FAIL: CreateProcessW: {e}");
            unsafe { let _ = CloseDesktop(desktop); }
            if was_running { restore(&install.launcher_exe); }
            return 1;
        }
        unsafe {
            let _ = CloseHandle(pi.hThread);
            let _ = CloseHandle(pi.hProcess);
        }
        println!("launched launcher pid {}", pi.dwProcessId);

        let deadline = Instant::now() + Duration::from_secs(45);
        let mut last_pids: Vec<u32> = Vec::new();
        let mut total_hidden = 0usize;
        let mut total_default = 0usize;
        let mut pass = false;
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(500));
            last_pids = process::find_gemini_pids();
            if last_pids.is_empty() {
                continue;
            }
            let pid = *last_pids.iter().min().unwrap();
            let hidden = scan_hidden(desktop, pid);
            let mine = scan_default(pid);
            total_hidden = hidden.visible + hidden.hidden;
            total_default = mine.visible + mine.hidden;
            if total_hidden > 0 || total_default > 0 {
                println!("gemini pid {pid}");
                println!(
                    "windows on HIDDEN desktop: visible={} hidden={}",
                    hidden.visible, hidden.hidden
                );
                for r in &hidden.rects {
                    println!("   {r}");
                }
                println!(
                    "windows on YOUR desktop:   visible={} hidden={}  (want visible=0)",
                    mine.visible, mine.hidden
                );
                for r in &mine.rects {
                    println!("   {r}");
                }
                pass = mine.visible == 0 && total_hidden > 0;
                break;
            }
        }
        if total_hidden == 0 && total_default == 0 {
            println!(
                "FAIL: no Gemini window appeared. Gemini processes seen: {:?}",
                last_pids
            );
            if last_pids.is_empty() {
                println!("      -> the app never started on the hidden desktop");
            } else {
                println!("      -> the app is running but created no enumerable window");
            }
        }

        println!("closing the hidden instance...");
        block_quit();
        let _ = wait_gone(Duration::from_secs(20));
        unsafe { let _ = CloseDesktop(desktop); }

        if was_running {
            restore(&install.launcher_exe);
        } else {
            println!("note: Gemini was not running before; leaving it closed");
        }

        if pass {
            println!("RESULT: PASS - Gemini ran with no window on your desktop");
            0
        } else {
            println!("RESULT: FAIL - see above");
            1
        }
    }

    fn restore(launcher: &std::path::Path) {
        println!("relaunching Gemini on your normal desktop...");
        let _ = Command::new(launcher)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NEW_PROCESS_GROUP.0)
            .spawn();
        let deadline = Instant::now() + Duration::from_secs(45);
        while Instant::now() < deadline {
            if !process::find_gemini_pids().is_empty() {
                println!("Gemini is back up");
                return;
            }
            thread::sleep(Duration::from_millis(500));
        }
        println!("WARN: Gemini did not come back in 45s - start it manually");
    }
}
