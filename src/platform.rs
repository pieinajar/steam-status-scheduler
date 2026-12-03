//! Windows platform adapter: Steam process checks, ShellExecuteW, mutexes, autostart, and power events.

use crate::model::SteamInfo;
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, FILETIME, HANDLE, HWND,
    INVALID_HANDLE_VALUE, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};
use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetProcessTimes, OpenProcess, WaitForSingleObject, INFINITE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIcon, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW,
    FindWindowW, GetMessageW, IsIconic, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW,
    SendMessageW, SetForegroundWindow, SetTimer, ShowWindow, TranslateMessage, HICON, ICON_BIG,
    MSG, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, WM_APP, WM_DESTROY, WM_POWERBROADCAST, WM_SETICON,
    WM_TIMER, WNDCLASSW, WS_OVERLAPPED,
};

pub const UI_WINDOW_TITLE: &str = "Steam Status Scheduler — Settings";

const AUTOSTART_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_VALUE_NAME: &str = "SteamStatusScheduler";

const MSG_WINDOW_CLASS: &str = "SteamStatusSchedulerMsgWindow";
const TIMER_RECONCILE_ID: usize = 1;
const WM_APP_WAKE: u32 = WM_APP + 1;

// Standard Win32 power-broadcast wParam constants.
const PBT_APMRESUMESUSPEND: usize = 0x0007;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;

type WindowCallback = Box<dyn Fn(WindowEvent) + Send + Sync + 'static>;
static WINDOW_CALLBACK: OnceLock<WindowCallback> = OnceLock::new();

// Fallback uptime tracker when Steam runs elevated and `OpenProcess` returns ACCESS_DENIED.
static ELEVATED_WEBHELPER_SEEN: OnceLock<Mutex<Option<(u32, Instant)>>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowEvent {
    TimerTick,
    PowerResume,
    Wake,
}

/// RAII guard for a Windows named mutex preventing duplicate instances.
pub struct NamedMutex(HANDLE);

impl NamedMutex {
    /// Attempts to acquire a per-user named mutex. Returns `Ok(None)` if another instance
    /// already holds it.
    pub fn try_acquire(name: &str) -> io::Result<Option<Self>> {
        let wide = to_wide(name);
        // SAFETY: `wide` is null-terminated; passing null security attributes uses defaults.
        let handle = unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `GetLastError` reads the calling thread's last-error code.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // SAFETY: `handle` is a valid non-null handle returned by `CreateMutexW`.
            unsafe { CloseHandle(handle) };
            return Ok(None);
        }

        Ok(Some(Self(handle)))
    }
}

impl Drop for NamedMutex {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is owned exclusively by this `NamedMutex`.
            unsafe { CloseHandle(self.0) };
        }
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is owned exclusively by this guard.
            unsafe { CloseHandle(self.0) };
        }
    }
}

struct OwnedHKey(HKEY);

impl Drop for OwnedHKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid registry handle opened by `RegOpenKeyExW`.
            unsafe { RegCloseKey(self.0) };
        }
    }
}

/// Thread-safe handle used to wake the hidden Win32 message window from background callbacks.
#[derive(Debug, Clone, Copy)]
pub struct WindowWakeHandle(usize);

impl WindowWakeHandle {
    pub fn wake(self) {
        // SAFETY: `PostMessageW` is thread-safe and safely fails if the window was destroyed.
        unsafe {
            PostMessageW(self.0 as HWND, WM_APP_WAKE, 0, 0);
        }
    }
}

/// Hidden top-level (non-message-only) Win32 window so it receives `WM_POWERBROADCAST`
/// system wake notifications as well as `WM_TIMER` and custom wake messages.
pub struct HiddenMessageWindow {
    hwnd: HWND,
}

impl HiddenMessageWindow {
    pub fn create<F>(callback: F) -> io::Result<Self>
    where
        F: Fn(WindowEvent) + Send + Sync + 'static,
    {
        let _ = WINDOW_CALLBACK.set(Box::new(callback));

        // SAFETY: Passing null returns the current module's `HINSTANCE`.
        let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
        let class_name = to_wide(MSG_WINDOW_CLASS);

        // SAFETY: Zeroing a POD Win32 struct before setting required fields is standard.
        let mut wc: WNDCLASSW = unsafe { std::mem::zeroed() };
        wc.lpfnWndProc = Some(wnd_proc);
        wc.hInstance = hinstance;
        wc.lpszClassName = class_name.as_ptr();

        // Ignore `ERROR_CLASS_ALREADY_EXISTS` if registered previously.
        // SAFETY: `wc` points to a valid `WNDCLASSW` with null-terminated `lpszClassName`.
        unsafe { RegisterClassW(&wc) };

        // SAFETY: Creates an invisible top-level window (never shown via `ShowWindow`).
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            )
        };

        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }

        Ok(Self { hwnd })
    }

    pub fn wake_handle(&self) -> WindowWakeHandle {
        WindowWakeHandle(self.hwnd as usize)
    }

    pub fn set_poll_interval_secs(&self, secs: u64) {
        let interval_ms = secs.saturating_mul(1000).clamp(1000, u32::MAX as u64) as u32;
        // SAFETY: `self.hwnd` is a live window owned by the calling thread.
        unsafe {
            SetTimer(self.hwnd, TIMER_RECONCILE_ID, interval_ms, None);
        }
    }

    pub fn request_quit(&self) {
        // SAFETY: Requests graceful termination of the thread's `GetMessageW` loop.
        unsafe {
            PostQuitMessage(0);
        }
    }

    /// Runs the blocking Win32 message loop until `PostQuitMessage` is invoked.
    /// Calls `on_message` after each dispatched message so queued application signals can be drained.
    pub fn run_message_loop<F>(&self, mut on_message: F)
    where
        F: FnMut(),
    {
        // SAFETY: `MSG` is a POD Win32 struct.
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: Blocks with 0% CPU until a Win32 message arrives for this thread.
            let res = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
            if res <= 0 {
                break;
            }
            // SAFETY: Standard Win32 message translation and dispatch.
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            on_message();
        }
    }
}

impl Drop for HiddenMessageWindow {
    fn drop(&mut self) {
        if !self.hwnd.is_null() {
            // SAFETY: Releases timer and window owned by this struct.
            unsafe {
                KillTimer(self.hwnd, TIMER_RECONCILE_ID);
                DestroyWindow(self.hwnd);
            }
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER if wparam == TIMER_RECONCILE_ID => {
            if let Some(cb) = WINDOW_CALLBACK.get() {
                cb(WindowEvent::TimerTick);
            }
            0
        }
        WM_POWERBROADCAST if wparam == PBT_APMRESUMEAUTOMATIC || wparam == PBT_APMRESUMESUSPEND => {
            if let Some(cb) = WINDOW_CALLBACK.get() {
                cb(WindowEvent::PowerResume);
            }
            1
        }
        WM_APP_WAKE => {
            if let Some(cb) = WINDOW_CALLBACK.get() {
                cb(WindowEvent::Wake);
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Inspects running Windows processes for `steam.exe` and the longest-running `steamwebhelper.exe`.
/// Falls back to an in-memory observation timer if `steamwebhelper.exe` is elevated and cannot
/// be queried via `OpenProcess`.
pub fn detect_steam() -> Option<SteamInfo> {
    // SAFETY: Captures a snapshot of running processes.
    let raw_snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw_snap == INVALID_HANDLE_VALUE || raw_snap.is_null() {
        return None;
    }
    let _snap = OwnedHandle(raw_snap);

    // SAFETY: `PROCESSENTRY32W` is a POD struct; `dwSize` must be initialized before use.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

    // SAFETY: `raw_snap` is valid and `entry.dwSize` is initialized.
    if unsafe { Process32FirstW(raw_snap, &mut entry) } == 0 {
        return None;
    }

    let mut steam_pid: Option<u32> = None;
    let mut saw_webhelper = false;
    let mut max_webhelper_uptime: Option<u64> = None;

    loop {
        let exe_name = decode_wide_null(&entry.szExeFile);
        if exe_name.eq_ignore_ascii_case("steam.exe") {
            steam_pid.get_or_insert(entry.th32ProcessID);
        } else if exe_name.eq_ignore_ascii_case("steamwebhelper.exe") {
            saw_webhelper = true;
            if let Some(uptime) = query_process_uptime_secs(entry.th32ProcessID) {
                max_webhelper_uptime =
                    Some(max_webhelper_uptime.map_or(uptime, |prev| prev.max(uptime)));
            }
        }

        // SAFETY: Iterates through the valid process snapshot.
        if unsafe { Process32NextW(raw_snap, &mut entry) } == 0 {
            break;
        }
    }

    let tracker = ELEVATED_WEBHELPER_SEEN.get_or_init(|| Mutex::new(None));
    let Some(pid) = steam_pid else {
        if let Ok(mut guard) = tracker.lock() {
            *guard = None;
        }
        return None;
    };

    let webhelper_uptime_secs = if let Some(exact) = max_webhelper_uptime {
        if let Ok(mut guard) = tracker.lock() {
            *guard = None;
        }
        Some(exact)
    } else if saw_webhelper {
        // `steamwebhelper.exe` exists, but `OpenProcess` failed (e.g. Steam runs as Administrator).
        let elapsed = tracker
            .lock()
            .map(|mut guard| match *guard {
                Some((seen_pid, started)) if seen_pid == pid => started.elapsed().as_secs(),
                _ => {
                    *guard = Some((pid, Instant::now()));
                    0
                }
            })
            .unwrap_or(0);
        Some(elapsed)
    } else {
        None
    };

    Some(SteamInfo {
        pid,
        webhelper_uptime_secs,
    })
}

fn query_process_uptime_secs(pid: u32) -> Option<u64> {
    // SAFETY: Requests limited query rights to read process creation time.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let _guard = OwnedHandle(handle);

    // SAFETY: `FILETIME` structs are POD values initialized by `GetProcessTimes`.
    let mut creation: FILETIME = unsafe { std::mem::zeroed() };
    let mut exit: FILETIME = unsafe { std::mem::zeroed() };
    let mut kernel: FILETIME = unsafe { std::mem::zeroed() };
    let mut user: FILETIME = unsafe { std::mem::zeroed() };
    let mut now: FILETIME = unsafe { std::mem::zeroed() };

    // SAFETY: `handle` is valid and all out-pointers are valid stack references.
    if unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return None;
    }
    // SAFETY: `now` is a valid stack reference.
    unsafe { GetSystemTimeAsFileTime(&mut now) };

    let creation_100ns = filetime_to_u64(creation);
    let now_100ns = filetime_to_u64(now);
    Some(now_100ns.saturating_sub(creation_100ns) / 10_000_000)
}

const fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

/// Dispatches a `steam://` protocol URI via `ShellExecuteW`.
pub fn dispatch_steam_uri(uri: &str) -> io::Result<()> {
    shell_open(uri)
}

/// Opens a file or folder in Windows Explorer / default associated application.
pub fn open_path_in_shell(path: &Path) -> io::Result<()> {
    let target = path.to_string_lossy();
    shell_open(&target)
}

/// Opens a text/config file in its associated editor, falling back to Notepad if the extension
/// (such as `.toml`) has no Windows file association.
pub fn open_file_in_editor(path: &Path) -> io::Result<()> {
    if open_path_in_shell(path).is_ok() {
        return Ok(());
    }
    std::process::Command::new("notepad.exe")
        .arg(path)
        .spawn()?;
    Ok(())
}

fn shell_open(target: &str) -> io::Result<()> {
    let op = to_wide("open");
    let file = to_wide(target);
    // SAFETY: Null-terminated UTF-16 strings; `ShellExecuteW` returns > 32 on success.
    let res = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };

    if (res as isize) <= 32 {
        return Err(io::Error::other(format!(
            "ShellExecuteW failed for '{target}' (code {})",
            res as isize
        )));
    }
    Ok(())
}

/// Spawns this same executable with `--ui` linked to the current daemon's PID so the UI
/// exits automatically if the daemon terminates.
pub fn spawn_ui_process() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    std::process::Command::new(exe)
        .arg("--ui")
        .arg("--daemon-pid")
        .arg(std::process::id().to_string())
        .spawn()?;
    Ok(())
}

/// Finds an already-open Settings window, restores it if minimized, and brings it to the foreground.
pub fn focus_existing_ui_window() -> bool {
    let title = to_wide(UI_WINDOW_TITLE);
    // SAFETY: Null class name searches all top-level windows matching `title`.
    let hwnd = unsafe { FindWindowW(ptr::null(), title.as_ptr()) };
    if hwnd.is_null() {
        return false;
    }

    // SAFETY: `hwnd` is a valid non-null window handle returned by `FindWindowW`.
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
        }
        SetForegroundWindow(hwnd);
    }
    true
}

/// RAII guard for a Win32 `HICON` assigned to the Settings window's taskbar slot (`ICON_BIG`).
pub struct TaskbarIconGuard(HICON);

impl Drop for TaskbarIconGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was created by `CreateIcon` and is owned exclusively by this guard.
            unsafe { DestroyIcon(self.0) };
        }
    }
}

/// Updates the Settings window's taskbar / Alt-Tab icon (`ICON_BIG`) from top-down RGBA pixels.
/// Keeps the returned guard alive until the next update so Windows never sees a freed `HICON`.
pub fn set_window_taskbar_icon(rgba: &[u8], size: u32) -> Option<TaskbarIconGuard> {
    let width = size as usize;
    let height = size as usize;
    if width == 0 || height == 0 || rgba.len() != width * height * 4 {
        return None;
    }

    let title = to_wide(UI_WINDOW_TITLE);
    // SAFETY: Null class name searches top-level windows matching `UI_WINDOW_TITLE`.
    let hwnd = unsafe { FindWindowW(ptr::null(), title.as_ptr()) };
    if hwnd.is_null() {
        return None;
    }

    // `CreateIcon` expects top-down 32bpp BGRA XOR bits and a 1bpp AND mask padded to 16-bit rows.
    let mut bgra = Vec::with_capacity(rgba.len());
    let mask_row_bytes = width.div_ceil(16) * 2;
    let mut and_mask = vec![0u8; mask_row_bytes * height];

    for y in 0..height {
        for x in 0..width {
            let idx = (y * width + x) * 4;
            let r = rgba[idx];
            let g = rgba[idx + 1];
            let b = rgba[idx + 2];
            let a = rgba[idx + 3];
            bgra.extend_from_slice(&[b, g, r, a]);
            if a == 0 {
                and_mask[y * mask_row_bytes + (x / 8)] |= 0x80 >> (x % 8);
            }
        }
    }

    // SAFETY: Both buffers match `width x height` for 1bpp AND and 32bpp XOR planes.
    let hicon = unsafe {
        CreateIcon(
            ptr::null_mut(),
            size as i32,
            size as i32,
            1,
            32,
            and_mask.as_ptr(),
            bgra.as_ptr(),
        )
    };
    if hicon.is_null() {
        return None;
    }

    // SAFETY: Called on the UI thread owning `hwnd`; `hicon` remains alive in `TaskbarIconGuard`.
    unsafe {
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as WPARAM, hicon as LPARAM);
    }

    Some(TaskbarIconGuard(hicon))
}

/// Blocks with 0% CPU until the process with `pid` exits.
/// Returns `true` when the process has terminated (including if it already exited before the call).
pub fn wait_for_process_exit(pid: u32) -> bool {
    // SAFETY: Requests only `PROCESS_SYNCHRONIZE` so we can wait on process termination.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return true;
    }
    let _guard = OwnedHandle(handle);

    // SAFETY: `handle` is a valid process handle with `SYNCHRONIZE` access.
    let wait_res = unsafe { WaitForSingleObject(handle, INFINITE) };
    wait_res == WAIT_OBJECT_0
}

/// Checks whether the current-user Windows autostart Registry entry exists AND points to the
/// currently running executable path.
pub fn is_autostart_enabled() -> bool {
    let Ok(current_exe) = std::env::current_exe() else {
        return false;
    };
    let current_str = current_exe.to_string_lossy();

    let subkey = to_wide(AUTOSTART_SUBKEY);
    let value_name = to_wide(AUTOSTART_VALUE_NAME);
    let mut hkey: HKEY = ptr::null_mut();

    // SAFETY: Opens `HKCU\...\Run` read-only.
    let open_status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if open_status != 0 {
        return false;
    }
    let _guard = OwnedHKey(hkey);

    let mut value_type: u32 = 0;
    let mut byte_len: u32 = 0;
    // SAFETY: First call queries required buffer size in bytes.
    let size_status = unsafe {
        RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            ptr::null_mut(),
            &mut value_type,
            ptr::null_mut(),
            &mut byte_len,
        )
    };
    if size_status != 0 || value_type != REG_SZ || byte_len == 0 {
        return false;
    }

    let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
    // SAFETY: `buf` has at least `byte_len` bytes available for `RegQueryValueExW`.
    let read_status = unsafe {
        RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            ptr::null_mut(),
            &mut value_type,
            buf.as_mut_ptr().cast::<u8>(),
            &mut byte_len,
        )
    };
    if read_status != 0 || value_type != REG_SZ {
        return false;
    }

    let stored = decode_wide_null(&buf);
    let normalized = stored.trim().trim_matches('"');
    normalized.eq_ignore_ascii_case(&current_str)
}

/// Adds or removes the current executable from `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub fn set_autostart_enabled(enabled: bool) -> io::Result<()> {
    let subkey = to_wide(AUTOSTART_SUBKEY);
    let value_name = to_wide(AUTOSTART_VALUE_NAME);
    let mut hkey: HKEY = ptr::null_mut();

    // SAFETY: Opens `HKCU\...\Run` with write access.
    let open_status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if open_status != 0 {
        return Err(io::Error::from_raw_os_error(open_status as i32));
    }
    let _guard = OwnedHKey(hkey);

    if enabled {
        let exe = std::env::current_exe()?;
        let quoted = format!("\"{}\"", exe.display());
        let data = to_wide(&quoted);
        let byte_len = (data.len() * size_of::<u16>()) as u32;

        // SAFETY: `data` is a null-terminated UTF-16 buffer of `byte_len` bytes.
        let status = unsafe {
            RegSetValueExW(
                hkey,
                value_name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast::<u8>(),
                byte_len,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
    } else {
        // SAFETY: Deletes the value if present.
        let status = unsafe { RegDeleteValueW(hkey, value_name.as_ptr()) };
        if status != 0 && status != ERROR_FILE_NOT_FOUND {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
    }

    Ok(())
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn decode_wide_null(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}
