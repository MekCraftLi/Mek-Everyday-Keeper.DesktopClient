use crate::control::server::CollectorControlState;
use crate::core::engine::AwayEvent;
use crate::core::model::{new_ulid, Session};
use crate::storage::sqlite::LocalStore;
use crate::sync::worker::SyncWorker;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::thread;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetStockObject, COLOR_WINDOW, DEFAULT_GUI_FONT, HBRUSH,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    GetWindowTextW, LoadCursorW, PostQuitMessage, RegisterClassW, SendMessageW,
    SetForegroundWindow, SetTimer, SetWindowLongPtrW, TrackPopupMenu, TranslateMessage,
    BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, ES_AUTOHSCROLL, GWLP_USERDATA,
    IDC_ARROW, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, SW_SHOWNORMAL, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_RBUTTONUP,
    WM_SETFONT, WM_TIMER, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_TOPMOST,
    WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

const WM_TRAYICON: u32 = WM_APP + 1;
const ID_TRAY_STATUS: usize = 1001;
const ID_TRAY_PAUSE_30M: usize = 1002;
const ID_TRAY_RESUME: usize = 1003;
const ID_TRAY_CAPTURE: usize = 1004;
const ID_TRAY_SYNC: usize = 1005;
const ID_TRAY_OPEN_WEB: usize = 1006;
const ID_TRAY_QUIT: usize = 1007;

const ID_AWAY_EDIT: isize = 2001;
const ID_AWAY_BTN_MEETING: usize = 2010;
const ID_AWAY_BTN_PHONE: usize = 2011;
const ID_AWAY_BTN_BREAK: usize = 2012;
const ID_AWAY_BTN_IGNORE: usize = 2013;

struct TrayContext {
    control: Arc<CollectorControlState>,
    sync_worker: Arc<SyncWorker>,
    web_url: String,
    hwnd: HWND,
    nid: NOTIFYICONDATAW,
}

struct AwayPopupState {
    away: AwayEvent,
    store: Arc<LocalStore>,
    sync_worker: Arc<SyncWorker>,
    edit_hwnd: HWND,
}

static AWAY_OPEN: AtomicBool = AtomicBool::new(false);

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Creates a crisp 16x16 solid-circle tray icon without needing external .ico resources.
unsafe fn create_status_icon(hinstance: HINSTANCE, paused: bool) -> windows::Win32::UI::WindowsAndMessaging::HICON {
    const W: i32 = 16;
    const H: i32 = 16;
    let and_mask = [0u8; (W * H / 8) as usize];
    let mut bgra = vec![0u8; (W * H * 4) as usize];
    let (r, g, b) = if paused { (245u8, 158u8, 11u8) } else { (56u8, 189u8, 248u8) };

    for y in 0..H {
        for x in 0..W {
            let dx = x * 2 - (W - 1);
            let dy = y * 2 - (H - 1);
            let dist2 = dx * dx + dy * dy;
            let idx = ((y * W + x) * 4) as usize;
            if dist2 <= 13 * 13 {
                bgra[idx] = b;
                bgra[idx + 1] = g;
                bgra[idx + 2] = r;
                bgra[idx + 3] = 255;
            }
        }
    }
    CreateIcon(
        hinstance,
        W,
        H,
        1,
        32,
        and_mask.as_ptr(),
        bgra.as_ptr(),
    )
    .unwrap_or_default()
}

pub fn spawn_tray_thread(
    control: Arc<CollectorControlState>,
    sync_worker: Arc<SyncWorker>,
    web_url: String,
) -> thread::JoinHandle<()> {
    thread::spawn(move || unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class_name = to_wide("MekEverydayKeeperTrayWnd");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let title = to_wide("MekEverydayKeeperTray");
        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )
        .unwrap_or_default();

        if hwnd.0.is_null() {
            return;
        }

        let icon = create_status_icon(hinstance, control.is_paused());
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAYICON,
            hIcon: icon,
            ..Default::default()
        };
        set_tip(&mut nid, "Mek Everyday Keeper (Running)");
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        let ctx = Box::new(TrayContext {
            control: control.clone(),
            sync_worker,
            web_url,
            hwnd,
            nid,
        });
        let ctx_ptr = Box::into_raw(ctx);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);

        // Poll stop_flag & paused icon state at 1Hz inside message loop.
        SetTimer(hwnd, 1, 1000, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let ctx_box = Box::from_raw(ctx_ptr);
        let _ = Shell_NotifyIconW(NIM_DELETE, &ctx_box.nid);
    })
}

fn set_tip(nid: &mut NOTIFYICONDATAW, text: &str) {
    nid.szTip.fill(0);
    for (i, ch) in text.encode_utf16().take(nid.szTip.len() - 1).enumerate() {
        nid.szTip[i] = ch;
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayContext;
    match msg {
        WM_TIMER => {
            if !ptr.is_null() {
                let ctx = &mut *ptr;
                if ctx.control.stop_flag.load(Ordering::Relaxed) {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                let paused = ctx.control.is_paused();
                set_tip(
                    &mut ctx.nid,
                    if paused {
                        "Mek Everyday Keeper (Paused)"
                    } else {
                        "Mek Everyday Keeper (Running)"
                    },
                );
                let _ = Shell_NotifyIconW(NIM_MODIFY, &ctx.nid);
            }
            LRESULT(0)
        }
        WM_TRAYICON => {
            let mouse_msg = lparam.0 as u32;
            if !ptr.is_null() && mouse_msg == WM_RBUTTONUP {
                show_tray_menu(&*ptr);
            } else if !ptr.is_null() && mouse_msg == WM_LBUTTONDBLCLK {
                open_url(&(*ptr).web_url);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            if !ptr.is_null() {
                let ctx = &*ptr;
                let cmd_id = wparam.0 & 0xFFFF;
                match cmd_id {
                    ID_TRAY_PAUSE_30M => ctx.control.pause_for_sec(Some(30 * 60)),
                    ID_TRAY_RESUME => ctx.control.resume(),
                    ID_TRAY_CAPTURE => ctx.control.capture_requested.store(true, Ordering::SeqCst),
                    ID_TRAY_SYNC => {
                        let sw = ctx.sync_worker.clone();
                        thread::spawn(move || {
                            let _ = sw.sync_once();
                        });
                    }
                    ID_TRAY_OPEN_WEB => open_url(&ctx.web_url),
                    ID_TRAY_QUIT => {
                        ctx.control.stop_flag.store(true, Ordering::SeqCst);
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_tray_menu(ctx: &TrayContext) {
    let Ok(hmenu) = CreatePopupMenu() else {
        return;
    };
    let paused = ctx.control.is_paused();
    let status_lbl = to_wide(if paused {
        "Mek Everyday Keeper (Paused)"
    } else {
        "Mek Everyday Keeper (Running)"
    });
    let _ = AppendMenuW(hmenu, MF_STRING | MF_GRAYED, ID_TRAY_STATUS, PCWSTR(status_lbl.as_ptr()));
    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, None);

    if paused {
        let lbl = to_wide("Resume Collection");
        let _ = AppendMenuW(hmenu, MF_STRING, ID_TRAY_RESUME, PCWSTR(lbl.as_ptr()));
    } else {
        let lbl = to_wide("Pause 30 min");
        let _ = AppendMenuW(hmenu, MF_STRING, ID_TRAY_PAUSE_30M, PCWSTR(lbl.as_ptr()));
    }

    let cap_lbl = to_wide("Capture Screenshot Now");
    let _ = AppendMenuW(hmenu, MF_STRING, ID_TRAY_CAPTURE, PCWSTR(cap_lbl.as_ptr()));

    let sync_lbl = to_wide("Sync Now");
    let _ = AppendMenuW(hmenu, MF_STRING, ID_TRAY_SYNC, PCWSTR(sync_lbl.as_ptr()));

    let web_lbl = to_wide("Open Web Dashboard");
    let _ = AppendMenuW(hmenu, MF_STRING, ID_TRAY_OPEN_WEB, PCWSTR(web_lbl.as_ptr()));

    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, None);
    let quit_lbl = to_wide("Quit");
    let _ = AppendMenuW(hmenu, MF_STRING, ID_TRAY_QUIT, PCWSTR(quit_lbl.as_ptr()));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(ctx.hwnd);
    let _ = TrackPopupMenu(
        hmenu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        0,
        ctx.hwnd,
        None,
    );
    let _ = DestroyMenu(hmenu);
}

unsafe fn open_url(url: &str) {
    let op = to_wide("open");
    let target = to_wide(url);
    ShellExecuteW(
        HWND::default(),
        PCWSTR(op.as_ptr()),
        PCWSTR(target.as_ptr()),
        None,
        None,
        SW_SHOWNORMAL,
    );
}

/// Spawns a background listener that displays a lightweight native Win32 Away Time backfill dialog
/// whenever the user returns after an extended idle interval.
pub fn spawn_away_prompt_listener(
    rx: Receiver<AwayEvent>,
    store: Arc<LocalStore>,
    sync_worker: Arc<SyncWorker>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        while let Ok(ev) = rx.recv() {
            if AWAY_OPEN.swap(true, Ordering::SeqCst) {
                continue;
            }
            let st = store.clone();
            let sw = sync_worker.clone();
            thread::spawn(move || {
                unsafe { show_away_popup(ev, st, sw) };
                AWAY_OPEN.store(false, Ordering::SeqCst);
            });
        }
    })
}

unsafe fn show_away_popup(away: AwayEvent, store: Arc<LocalStore>, sync_worker: Arc<SyncWorker>) {
    let hinstance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
    let class_name = to_wide("MekAwayPromptWnd");
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(away_wnd_proc),
        hInstance: hinstance,
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    RegisterClassW(&wc);

    let mins = (away.duration_sec / 60).max(1);
    let title = to_wide(&format!("Mek Everyday Keeper - Away ({} min)", mins));
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST,
        PCWSTR(class_name.as_ptr()),
        PCWSTR(title.as_ptr()),
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
        200,
        200,
        430,
        180,
        None,
        None,
        hinstance,
        None,
    )
    .unwrap_or_default();

    if hwnd.0.is_null() {
        return;
    }

    let font = GetStockObject(DEFAULT_GUI_FONT);

    let lbl_cls = to_wide("STATIC");
    let lbl_txt = to_wide(&format!(
        "You were away for {} minutes. Log this offline time as:",
        mins
    ));
    let lbl = CreateWindowExW(
        Default::default(),
        PCWSTR(lbl_cls.as_ptr()),
        PCWSTR(lbl_txt.as_ptr()),
        WS_CHILD | WS_VISIBLE,
        16,
        14,
        390,
        22,
        hwnd,
        None,
        hinstance,
        None,
    )
    .unwrap_or_default();
    SendMessageW(lbl, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));

    let edit_cls = to_wide("EDIT");
    let edit_txt = to_wide("Offline Meeting");
    let edit_hwnd = CreateWindowExW(
        Default::default(),
        PCWSTR(edit_cls.as_ptr()),
        PCWSTR(edit_txt.as_ptr()),
        windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_BORDER.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32,
        ),
        16,
        42,
        384,
        26,
        hwnd,
        windows::Win32::UI::WindowsAndMessaging::HMENU(ID_AWAY_EDIT as *mut _),
        hinstance,
        None,
    )
    .unwrap_or_default();
    SendMessageW(edit_hwnd, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));

    let btn_cls = to_wide("BUTTON");
    let buttons = [
        (ID_AWAY_BTN_MEETING, "Meeting", 16, true),
        (ID_AWAY_BTN_PHONE, "Phone Call", 114, false),
        (ID_AWAY_BTN_BREAK, "Break", 212, false),
        (ID_AWAY_BTN_IGNORE, "Ignore", 310, false),
    ];
    for (id, label, x, is_def) in buttons {
        let lbl_w = to_wide(label);
        let style = WS_CHILD.0
            | WS_VISIBLE.0
            | WS_TABSTOP.0
            | if is_def { BS_DEFPUSHBUTTON as u32 } else { BS_PUSHBUTTON as u32 };
        let b = CreateWindowExW(
            Default::default(),
            PCWSTR(btn_cls.as_ptr()),
            PCWSTR(lbl_w.as_ptr()),
            windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(style),
            x,
            86,
            90,
            32,
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::HMENU(id as *mut _),
            hinstance,
            None,
        )
        .unwrap_or_default();
        SendMessageW(b, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }

    let state = Box::new(AwayPopupState {
        away,
        store,
        sync_worker,
        edit_hwnd,
    });
    let state_ptr = Box::into_raw(state);
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

    let mut msg = MSG::default();
    while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    let _ = Box::from_raw(state_ptr);
}

unsafe extern "system" fn away_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AwayPopupState;
    match msg {
        WM_COMMAND => {
            if !ptr.is_null() {
                let st = &*ptr;
                let id = wparam.0 & 0xFFFF;
                let title_opt = match id {
                    ID_AWAY_BTN_MEETING => Some(read_edit_or(st.edit_hwnd, "Offline Meeting")),
                    ID_AWAY_BTN_PHONE => Some("Phone Call".to_string()),
                    ID_AWAY_BTN_BREAK => Some("Break".to_string()),
                    ID_AWAY_BTN_IGNORE => None,
                    _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
                };

                if let Some(title) = title_opt {
                    let s = Session {
                        id: new_ulid(),
                        project: None,
                        title,
                        tags: vec!["away".to_string()],
                        start_at: st.away.start_at,
                        end_at: Some(st.away.end_at),
                        note: None,
                        source: "away_prompt".to_string(),
                    };
                    if st.store.record_session(&s).is_ok() {
                        let sw = st.sync_worker.clone();
                        thread::spawn(move || {
                            let _ = sw.sync_once();
                        });
                    }
                }
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn read_edit_or(edit_hwnd: HWND, fallback: &str) -> String {
    let mut buf = [0u16; 256];
    let len = GetWindowTextW(edit_hwnd, &mut buf);
    if len > 0 {
        let s = String::from_utf16_lossy(&buf[..len as usize]).trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    fallback.to_string()
}
