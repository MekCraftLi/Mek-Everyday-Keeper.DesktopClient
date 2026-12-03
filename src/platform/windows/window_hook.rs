use crate::core::context::enrich_context;
use crate::core::model::ForegroundSnapshot;
use crate::core::ports::WindowProvider;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows::core::BOOL;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EnumChildWindows, GetForegroundWindow, GetMessageW, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, TranslateMessage, EVENT_OBJECT_NAMECHANGE,
    EVENT_SYSTEM_FOREGROUND, MSG, OBJID_WINDOW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};

static HOOK_SENDER: OnceLock<Mutex<Option<Sender<ForegroundSnapshot>>>> = OnceLock::new();

pub struct WindowsWindowProvider;

impl WindowProvider for WindowsWindowProvider {
    fn current_foreground(&self) -> Result<Option<ForegroundSnapshot>, String> {
        let hwnd = unsafe { GetForegroundWindow() };
        Ok(snapshot_from_hwnd(hwnd))
    }
}

/// Spawns a dedicated Win32 message-pump thread listening to EVENT_SYSTEM_FOREGROUND
/// and EVENT_OBJECT_NAMECHANGE with zero polling overhead.
pub fn start_window_hook() -> (WindowsWindowProvider, Receiver<ForegroundSnapshot>) {
    let (tx, rx) = mpsc::channel();
    let cell = HOOK_SENDER.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        *guard = Some(tx);
    }

    thread::spawn(|| unsafe {
        let hook_fg = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        let hook_title = SetWinEventHook(
            EVENT_OBJECT_NAMECHANGE,
            EVENT_OBJECT_NAMECHANGE,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );

        // Emit initial foreground snapshot immediately on hook startup.
        if let Some(snap) = snapshot_from_hwnd(GetForegroundWindow()) {
            emit_snapshot(snap);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !hook_fg.is_invalid() {
            let _ = UnhookWinEvent(hook_fg);
        }
        if !hook_title.is_invalid() {
            let _ = UnhookWinEvent(hook_title);
        }
    });

    (WindowsWindowProvider, rx)
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    if hwnd.0.is_null() {
        return;
    }
    if event == EVENT_OBJECT_NAMECHANGE {
        if id_object != OBJID_WINDOW.0 {
            return;
        }
        // Only react to title changes of the currently active foreground window.
        if hwnd != GetForegroundWindow() {
            return;
        }
    }
    if let Some(snap) = snapshot_from_hwnd(hwnd) {
        emit_snapshot(snap);
    }
}

fn emit_snapshot(snap: ForegroundSnapshot) {
    if let Some(cell) = HOOK_SENDER.get() {
        if let Ok(guard) = cell.lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(snap);
            }
        }
    }
}

pub fn snapshot_from_hwnd(hwnd: HWND) -> Option<ForegroundSnapshot> {
    if hwnd.0.is_null() {
        return None;
    }
    unsafe {
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }

        let title_len = GetWindowTextLengthW(hwnd);
        let window_title = if title_len > 0 {
            let mut buf = vec![0u16; (title_len + 1) as usize];
            let copied = GetWindowTextW(hwnd, &mut buf);
            if copied > 0 {
                Some(String::from_utf16_lossy(&buf[..copied as usize]))
            } else {
                None
            }
        } else {
            None
        };

        let mut exe_path = query_process_path(pid);
        if exe_path
            .as_deref()
            .map(|p| p.to_ascii_lowercase().ends_with("applicationframehost.exe"))
            .unwrap_or(false)
        {
            if let Some(child_pid) = find_uwp_child_pid(hwnd, pid) {
                if let Some(child_exe) = query_process_path(child_pid) {
                    exe_path = Some(child_exe);
                }
            }
        }
        let process_name = exe_path
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .and_then(|n| n.to_str())
            .map(String::from)
            .unwrap_or_else(|| format!("pid-{}.exe", pid));

        let mut snap = ForegroundSnapshot {
            process_name,
            exe_path,
            window_title,
            domain: None,
            url: None,
            document: None,
        };
        enrich_context(&mut snap);
        Some(snap)
    }
}

unsafe fn query_process_path(pid: u32) -> Option<String> {
    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    let res = QueryFullProcessImageNameW(
        handle,
        PROCESS_NAME_WIN32,
        PWSTR(buf.as_mut_ptr()),
        &mut len,
    );
    let _ = CloseHandle(handle);
    if res.is_ok() && len > 0 {
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    } else {
        None
    }
}

struct ChildPidSearch {
    host_pid: u32,
    found_pid: Option<u32>,
}

unsafe extern "system" fn enum_child_pid_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam.0 as *mut ChildPidSearch);
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid != 0 && pid != state.host_pid {
        state.found_pid = Some(pid);
        return BOOL(0);
    }
    BOOL(1)
}

unsafe fn find_uwp_child_pid(parent: HWND, host_pid: u32) -> Option<u32> {
    let mut state = ChildPidSearch {
        host_pid,
        found_pid: None,
    };
    let _ = EnumChildWindows(
        parent,
        Some(enum_child_pid_proc),
        LPARAM(&mut state as *mut ChildPidSearch as isize),
    );
    state.found_pid
}
