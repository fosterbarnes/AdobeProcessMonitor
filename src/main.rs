#![windows_subsystem = "windows"]

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::mem;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::ptr;
use std::thread::{sleep, spawn};
use std::time::Duration;

use systray::Application;
use winapi::shared::minwindef::DWORD;
use winapi::shared::ntdef::LONG;
use winapi::shared::windef::{HWINEVENTHOOK, HWND};
use winapi::um::handleapi::{CloseHandle, INVALID_HANDLE_VALUE};
use winapi::um::processthreadsapi::{GetCurrentThreadId, OpenProcess};
use winapi::um::synchapi::WaitForSingleObject;
use winapi::um::tlhelp32::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
    TH32CS_SNAPPROCESS,
};
use winapi::um::winbase::{QueryFullProcessImageNameW, INFINITE, WAIT_OBJECT_0};
use winapi::um::winnt::{HANDLE, PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZE};
use winapi::um::winuser::{
    GetMessageW, GetWindowThreadProcessId, PostThreadMessageW, SetWinEventHook, UnhookWinEvent,
    EVENT_SYSTEM_FOREGROUND, MSG, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP,
};

const CREATE_NO_WINDOW: u32 = 0x08000000;
const TRAY_ICO: &[u8] = include_bytes!("../res/tray.ico");

/// Posted to the watcher thread when an Adobe app's window comes to the front.
const WM_ADOBE_APP_IN_FRONT: u32 = WM_APP;
/// Only used when Windows refuses a window hook or a process handle.
const FALLBACK_INTERVAL: Duration = Duration::from_secs(5);

const ADOBE_PROCESSES: [&str; 4] = [
    "Photoshop.exe",
    "Adobe Premiere Pro.exe",
    "Acrobat.exe",
    "Illustrator.exe",
];
const PROCESSES_TO_STOP: [&str; 7] = [
    "AdobeIPCBroker.exe",
    "Creative.UWPRPCService.exe",
    "CCXProcess.exe",
    "CCLibrary.exe",
    "dynamiclinkmanager.exe",
    "acrotray.exe",
    "AdobeCollabSync.exe",
];

/// Lowercased names, for case-insensitive lookups.
fn lowercase_set(names: &[&str]) -> HashSet<String> {
    names.iter().map(|name| name.to_lowercase()).collect()
}

/// Takes one process snapshot and returns those of `names` (lowercase) that
/// are running, each with the first PID seen. Toolhelp gives exe names without
/// opening any process. `None` if the snapshot fails.
fn find_running(names: &HashSet<String>) -> Option<HashMap<String, u32>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        eprintln!("Failed to snapshot processes");
        return None;
    }

    let mut running = HashMap::new();
    let mut entry: PROCESSENTRY32W = unsafe { mem::zeroed() };
    entry.dwSize = mem::size_of::<PROCESSENTRY32W>() as u32;

    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more {
        let len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
        // An exited process can stay listed, with no threads, while something
        // still holds a handle to it.
        if entry.cntThreads > 0 && names.contains(&name) {
            running.entry(name).or_insert(entry.th32ProcessID);
        }
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }

    unsafe { CloseHandle(snapshot) };
    Some(running)
}

/// Lowercased exe name (no folder) of an open process.
fn exe_name(process: HANDLE) -> Option<String> {
    let mut path = [0u16; 1024];
    let mut len = path.len() as DWORD;
    if unsafe { QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len) } == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&path[..len as usize]).to_lowercase();
    path.rsplit('\\').next().map(str::to_string)
}

/// Windows calls this on the watcher thread each time another window comes to
/// the front. It looks at that window's process only.
unsafe extern "system" fn on_foreground_change(
    _hook: HWINEVENTHOOK,
    _event: DWORD,
    window: HWND,
    _object: LONG,
    _child: LONG,
    _thread: DWORD,
    _time: DWORD,
) {
    let mut pid = 0;
    GetWindowThreadProcessId(window, &mut pid);
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if process.is_null() {
        return;
    }
    let name = exe_name(process);
    CloseHandle(process);

    if name.map_or(false, |n| ADOBE_PROCESSES.iter().any(|p| p.to_lowercase() == n)) {
        PostThreadMessageW(GetCurrentThreadId(), WM_ADOBE_APP_IN_FRONT, 0, 0);
    }
}

/// The first Adobe app in list order that is running, with its PID.
fn find_adobe_app(watched: &HashSet<String>) -> Option<(&'static str, u32)> {
    let running = find_running(watched)?;
    ADOBE_PROCESSES
        .iter()
        .find_map(|name| running.get(&name.to_lowercase()).map(|&pid| (*name, pid)))
}

/// Sleeps until an Adobe app is running. The hook goes in before the first
/// snapshot, so an app that opens in between is not missed.
fn wait_for_adobe_app(watched: &HashSet<String>) -> (&'static str, u32) {
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            ptr::null_mut(),
            Some(on_foreground_change),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_null() {
        eprintln!("Failed to watch for window changes, checking on a timer instead");
    }

    loop {
        if let Some(found) = find_adobe_app(watched) {
            if !hook.is_null() {
                unsafe { UnhookWinEvent(hook) };
            }
            return found;
        }

        if hook.is_null() {
            sleep(FALLBACK_INTERVAL);
            continue;
        }

        // Runs on_foreground_change while it waits.
        let mut msg: MSG = unsafe { mem::zeroed() };
        loop {
            let result = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
            if result <= 0 {
                sleep(FALLBACK_INTERVAL);
                break;
            }
            if msg.message == WM_ADOBE_APP_IN_FRONT {
                break;
            }
        }
    }
}

/// Sleeps until every process called `name` has exited, starting with `pid`.
fn wait_for_close(name: &str, mut pid: u32) {
    let key = name.to_lowercase();
    let names = HashSet::from([key.clone()]);
    loop {
        let process =
            unsafe { OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        let mut waited = false;
        if !process.is_null() {
            // The PID may have been reused since the snapshot.
            if exe_name(process).as_deref() == Some(key.as_str()) {
                waited = unsafe { WaitForSingleObject(process, INFINITE) } == WAIT_OBJECT_0;
            }
            unsafe { CloseHandle(process) };
        }
        if !waited {
            sleep(FALLBACK_INTERVAL);
        }

        // Acrobat, for one, runs several processes under one name.
        match find_running(&names).and_then(|running| running.get(&key).copied()) {
            Some(next) => pid = next,
            None => return,
        }
    }
}

fn kill_process_by_name(process_name: &str) {
    let result = Command::new("taskkill")
        .args(["/IM", process_name, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    match result {
        Ok(output) => {
            if output.status.success() {
                println!("Stopped process: {}", process_name);
                return;
            }

            let error_msg = String::from_utf8_lossy(&output.stderr);
            if error_msg.contains("Access is denied") || error_msg.contains("ERROR:") {
                eprintln!(
                    "Failed to stop process: {} - Access denied. May need administrator privileges.",
                    process_name
                );
            } else {
                let stdout_msg = String::from_utf8_lossy(&output.stdout);
                if stdout_msg.contains("not found") || stdout_msg.contains("not running") {
                    println!("Process {} is not running (already stopped).", process_name);
                } else {
                    eprintln!(
                        "Failed to stop process: {}. Error: {}",
                        process_name, error_msg
                    );
                }
            }
        }
        Err(e) => {
            eprintln!("Failed to execute taskkill for {}: {}.", process_name, e);
        }
    }
}

/// Ends the tracked processes that are running. If the snapshot fails, tries
/// them all.
fn kill_tracked_processes(processes_to_stop: &[&str]) {
    let running = find_running(&lowercase_set(processes_to_stop));
    for process_name in processes_to_stop {
        let is_running = running
            .as_ref()
            .map_or(true, |r| r.contains_key(&process_name.to_lowercase()));
        if is_running {
            kill_process_by_name(process_name);
        }
    }
}

/// Load tray icon from embedded bytes. Not an ICON resource — Explorer would
/// otherwise pick it as the EXE shell icon.
fn apply_tray_icon(app: &Application) {
    let tray_path = env::temp_dir().join("AdobeProcessMonitor_tray.ico");
    if fs::write(&tray_path, TRAY_ICO).is_err() {
        eprintln!("Warning: Failed to write tray icon to temp");
        return;
    }

    if let Err(e) = app.set_icon_from_file(tray_path.to_string_lossy().as_ref()) {
        eprintln!("Warning: Failed to load tray icon: {}", e);
    }
    let _ = fs::remove_file(&tray_path);
}

fn main() {
    let mut app = Application::new().unwrap();
    app.set_tooltip("Adobe Process Monitor").unwrap();

    app.add_menu_item("Exit", |app: &mut Application| {
        app.quit();
        std::process::exit(0);
        #[allow(unreachable_code)]
        Ok::<(), std::io::Error>(())
    })
    .unwrap();

    apply_tray_icon(&app);

    spawn(|| {
        println!("Stopping tracked Adobe processes on startup...");
        kill_tracked_processes(&PROCESSES_TO_STOP);

        let watched = lowercase_set(&ADOBE_PROCESSES);
        loop {
            let (process, pid) = wait_for_adobe_app(&watched);
            println!("Adobe process detected: {} (PID: {})", process, pid);

            println!("Waiting for Adobe process to close...");
            wait_for_close(process, pid);

            println!("Adobe process {} has closed.", process);
            println!("Stopping related processes...");
            kill_tracked_processes(&PROCESSES_TO_STOP);
        }
    });

    app.wait_for_message().unwrap();
    println!("Exiting application...");
}
