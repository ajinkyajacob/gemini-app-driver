use std::env;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::Serialize;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::core::BOOL;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, OpenProcess, PROCESS_TERMINATE,
    TerminateProcess,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
};

use crate::error::{DriverError, Result};
use crate::guard::{GuardState, GuardStatus, restore_guard_for};
use crate::paths::InstallInfo;

pub const DEFAULT_PORT: u16 = 9333;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Uia,
    Cdp,
}

impl Transport {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Uia => "uia",
            Self::Cdp => "cdp",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuitResult {
    pub stopped: bool,
    pub forced: bool,
}

pub fn default_port() -> u16 {
    env::var("GEMINI_DRIVER_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(DEFAULT_PORT)
}

pub fn resolve_transport(guard: &GuardStatus) -> Transport {
    let forced = env::var("GEMINI_DRIVER_MODE")
        .unwrap_or_else(|_| "auto".to_string())
        .trim()
        .to_ascii_lowercase();
    match forced.as_str() {
        "cdp" => Transport::Cdp,
        "uia" => Transport::Uia,
        _ => {
            if guard.integrity_protected {
                Transport::Uia
            } else {
                Transport::Cdp
            }
        }
    }
}

fn find_pids_by_exe(exe_name: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return pids;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if name.eq_ignore_ascii_case(exe_name) {
                    pids.push(entry.th32ProcessID);
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    pids
}

pub fn find_gemini_pids() -> Vec<u32> {
    find_pids_by_exe("Gemini.exe")
}

pub fn is_screen_locked() -> bool {
    !find_pids_by_exe("LogonUI.exe").is_empty()
}

pub fn is_running() -> bool {
    !find_gemini_pids().is_empty()
}

struct EnumCloseCtx {
    pids: Vec<u32>,
}

unsafe extern "system" fn enum_close_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = unsafe { &*(lparam.0 as *const EnumCloseCtx) };
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if ctx.pids.contains(&pid) {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
    BOOL(1)
}

fn post_wm_close(pids: &[u32]) {
    if pids.is_empty() {
        return;
    }
    let ctx = EnumCloseCtx {
        pids: pids.to_vec(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_close_cb), LPARAM(&ctx as *const EnumCloseCtx as isize));
    }
}

fn terminate_pids(pids: &[u32]) {
    for &pid in pids {
        unsafe {
            if let Ok(handle) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                let _ = TerminateProcess(handle, 1);
                let _ = CloseHandle(handle);
            }
        }
    }
}

pub async fn quit_app(timeout: Duration) -> Result<QuitResult> {
    let pids = find_gemini_pids();
    if pids.is_empty() {
        return Ok(QuitResult {
            stopped: true,
            forced: false,
        });
    }

    post_wm_close(&pids);
    let graceful_deadline = tokio::time::Instant::now() + Duration::from_millis(4000);
    while tokio::time::Instant::now() < graceful_deadline {
        if !is_running() {
            return Ok(QuitResult {
                stopped: true,
                forced: false,
            });
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    let force_deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < force_deadline {
        let remaining = find_gemini_pids();
        if remaining.is_empty() {
            return Ok(QuitResult {
                stopped: true,
                forced: true,
            });
        }
        terminate_pids(&remaining);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    Err(DriverError::Process(
        "Gemini did not exit. Close it manually and retry.".to_string(),
    ))
}

fn spawn_detached(install: &InstallInfo, args: &[String]) -> Result<u32> {
    let spawn_with = |flags: u32| {
        Command::new(&install.launcher_exe)
            .args(args)
            .current_dir(&install.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags)
            .spawn()
    };
    let child = match spawn_with(CREATE_NEW_PROCESS_GROUP.0 | CREATE_BREAKAWAY_FROM_JOB.0) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            spawn_with(CREATE_NEW_PROCESS_GROUP.0).map_err(|err| {
                DriverError::Process(format!(
                    "Failed to launch {}: {err}",
                    install.launcher_exe.display()
                ))
            })?
        }
        Err(e) => {
            return Err(DriverError::Process(format!(
                "Failed to launch {}: {e}",
                install.launcher_exe.display()
            )));
        }
    };
    Ok(child.id())
}

pub fn launch_cdp(port: u16, install: &InstallInfo) -> Result<u32> {
    spawn_detached(install, &[format!("--remote-debugging-port={port}")])
}

pub fn launch_uia(install: &InstallInfo) -> Result<u32> {
    spawn_detached(install, &["--force-renderer-accessibility".to_string()])
}

pub fn launch_normal(install: &InstallInfo) -> Result<u32> {
    spawn_detached(install, &[])
}

pub async fn ensure_clean_asar_for_integrity<F>(
    install: &InstallInfo,
    guard: &GuardStatus,
    mut log: F,
) -> Result<()>
where
    F: FnMut(&str),
{
    if !guard.integrity_protected || guard.state != GuardState::Patched {
        return Ok(());
    }
    if is_running() {
        quit_app(Duration::from_secs(15)).await?;
    }
    let restored = restore_guard_for(install)?;
    if restored.changed {
        log(&format!(
            "restored clean app.asar for integrity-protected v{}",
            install.version
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::InstallInfo;
    use std::path::PathBuf;

    fn fake_guard(integrity_protected: bool) -> GuardStatus {
        GuardStatus {
            state: GuardState::Unpatched,
            integrity_protected,
            integrity_manifest: None,
            install: InstallInfo {
                root: PathBuf::from("C:\\Gemini"),
                version: "1.21.1".to_string(),
                version_dir: PathBuf::from("C:\\Gemini\\app-1.21.1"),
                asar_path: PathBuf::from("C:\\Gemini\\app-1.21.1\\resources\\app.asar"),
                launcher_exe: PathBuf::from("C:\\Gemini\\Gemini.exe"),
                app_exe: PathBuf::from("C:\\Gemini\\app-1.21.1\\Gemini.exe"),
                user_data_dir: PathBuf::from("C:\\Users\\test\\AppData\\Roaming\\Gemini"),
            },
        }
    }

    #[test]
    fn auto_transport_selects_uia_for_integrity_protected_builds() {
        // Test only when env override is absent
        if env::var_os("GEMINI_DRIVER_MODE").is_none() {
            assert_eq!(resolve_transport(&fake_guard(true)), Transport::Uia);
            assert_eq!(resolve_transport(&fake_guard(false)), Transport::Cdp);
        }
    }
}
