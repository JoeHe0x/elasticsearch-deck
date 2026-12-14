//! A Windows tray icon, so closing the window hides it the way Argus does
//! instead of leaving a minimized copy in the taskbar.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use rust_i18n::t;
use std::os::windows::ffi::OsStrExt as _;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    ExtractIconExW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, GetCursorPos, HICON, HWND_MESSAGE, IsIconic, IsWindowVisible, MF_SEPARATOR,
    MF_STRING, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SW_HIDE, SW_RESTORE,
    SW_SHOW, SetForegroundWindow, ShowWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CONTEXTMENU, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
};
use windows::core::{PCWSTR, w};

const CALLBACK: u32 = WM_APP + 1;
const SHOW: usize = 1;
const QUIT: usize = 2;

static MAIN: AtomicIsize = AtomicIsize::new(0);
static TRAY: AtomicIsize = AtomicIsize::new(0);
static ICON: AtomicIsize = AtomicIsize::new(0);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// Adds the tray icon on the window's thread, so GPUI's message loop dispatches its messages.
pub fn install(window: &gpui_kit::Window) {
    if INSTALLED.load(Ordering::Relaxed) {
        return;
    }
    let Some(main) = hwnd(window) else {
        return;
    };
    // SAFETY: all handles are created here and only used after the calls that returned them.
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            return;
        };
        let instance = HINSTANCE(module.0);
        let class = w!("EsDeckTray");
        let window_class = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance,
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&window_class);
        let Ok(tray) = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("Elasticsearch Deck"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        ) else {
            return;
        };

        let mut icon = Default::default();
        let path = std::env::current_exe().unwrap_or_default();
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        ExtractIconExW(PCWSTR(wide.as_ptr()), 0, None, Some(&raw mut icon), 1);

        if !add_icon(tray, icon) {
            let _ = DestroyWindow(tray);
            return;
        }

        MAIN.store(main.0 as isize, Ordering::Relaxed);
        TRAY.store(tray.0 as isize, Ordering::Relaxed);
        ICON.store(icon.0 as isize, Ordering::Relaxed);
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(w!("TaskbarCreated")),
            Ordering::Relaxed,
        );
        INSTALLED.store(true, Ordering::Relaxed);
    }
}

/// Hides the window; returns false when the tray icon is unavailable and the caller should
/// fall back to minimizing.
pub fn hide(window: &gpui_kit::Window) -> bool {
    if !INSTALLED.load(Ordering::Relaxed) {
        return false;
    }
    let Some(main) = hwnd(window) else {
        return false;
    };
    // SAFETY: `main` is the live window supplied by GPUI.
    unsafe {
        let _ = ShowWindow(main, SW_HIDE);
    }
    true
}

fn hwnd(window: &gpui_kit::Window) -> Option<HWND> {
    let handle = <gpui_kit::Window as HasWindowHandle>::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut _)),
        _ => None,
    }
}

fn main_window() -> HWND {
    HWND(MAIN.load(Ordering::Relaxed) as *mut _)
}

fn add_icon(tray: HWND, icon: HICON) -> bool {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: tray,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: CALLBACK,
        hIcon: icon,
        ..Default::default()
    };
    let tip: Vec<u16> = "Elasticsearch Deck".encode_utf16().collect();
    data.szTip[..tip.len()].copy_from_slice(&tip);
    // SAFETY: the data is fully initialized for this window.
    unsafe { Shell_NotifyIconW(NIM_ADD, &data).as_bool() }
}

fn show_main() {
    let main = main_window();
    if main.0.is_null() {
        return;
    }
    // SAFETY: `main` comes from the live GPUI window.
    unsafe {
        // SW_SHOW keeps a hidden maximized window maximized; SW_RESTORE un-minimizes.
        if IsIconic(main).as_bool() {
            let _ = ShowWindow(main, SW_RESTORE);
        } else {
            let _ = ShowWindow(main, SW_SHOW);
        }
        let _ = SetForegroundWindow(main);
    }
}

fn toggle() {
    let main = main_window();
    if main.0.is_null() {
        return;
    }
    // SAFETY: `main` comes from the live GPUI window.
    unsafe {
        if IsWindowVisible(main).as_bool() && !IsIconic(main).as_bool() {
            let _ = ShowWindow(main, SW_HIDE);
        } else {
            show_main();
        }
    }
}

fn menu(tray: HWND) {
    // SAFETY: the menu and the tray window are alive for the duration of the call.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let show_label: Vec<u16> = t!("app.tray.show").encode_utf16().chain(Some(0)).collect();
        let quit_label: Vec<u16> = t!("app.tray.quit").encode_utf16().chain(Some(0)).collect();
        let _ = AppendMenuW(menu, MF_STRING, SHOW, PCWSTR(show_label.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, QUIT, PCWSTR(quit_label.as_ptr()));
        let mut point = POINT::default();
        let _ = GetCursorPos(&mut point);
        let _ = SetForegroundWindow(tray);
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            None,
            tray,
            None,
        )
        .0 as usize;
        let _ = DestroyMenu(menu);
        match command {
            SHOW => show_main(),
            QUIT => quit(),
            _ => {}
        }
    }
}

fn quit() {
    // SAFETY: the handles were created by `install` and are no longer used for anything else.
    unsafe {
        let tray = HWND(TRAY.load(Ordering::Relaxed) as *mut _);
        if !tray.0.is_null() {
            let data = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: tray,
                uID: 1,
                ..Default::default()
            };
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        }
        let icon = ICON.load(Ordering::Relaxed) as *mut std::ffi::c_void;
        if let Some(icon) = std::ptr::NonNull::new(icon) {
            let _ = DestroyIcon(windows::Win32::UI::WindowsAndMessaging::HICON(
                icon.as_ptr(),
            ));
        }
        PostQuitMessage(0);
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Windows calls this for the live tray window only.
    unsafe {
        if TASKBAR_CREATED.load(Ordering::Relaxed) == message && message != 0 {
            add_icon(hwnd, HICON(ICON.load(Ordering::Relaxed) as *mut _));
            return LRESULT(0);
        }
        if message == CALLBACK {
            match lparam.0 as u32 {
                WM_LBUTTONUP => toggle(),
                WM_RBUTTONUP | WM_CONTEXTMENU => menu(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}
