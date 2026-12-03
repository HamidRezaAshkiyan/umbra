use crate::log;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, FindWindowW, GetClassNameW, GetClientRect, GetForegroundWindow,
    GetParent, GetSystemMetrics, GetWindow, GetWindowLongPtrW, GetWindowRect, IsWindow, IsZoomed,
    SendMessageTimeoutW, SetLayeredWindowAttributes, SetParent, SetWindowLongPtrW, SetWindowPos,
    GWL_EXSTYLE, GWL_STYLE, GW_CHILD, GW_HWNDLAST, HWND_BOTTOM, LWA_ALPHA, SMTO_NORMAL,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_DLGFRAME,
    WS_EX_APPWINDOW, WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_STATICEDGE, WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
    WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[derive(Default, Clone, Copy)]
struct AttachmentState {
    progman: isize,
    shell_def_view: isize,
    worker_w: isize,
    parent: isize,
    raised_desktop: bool,
    width: i32,
    height: i32,
}

static ATTACHMENT: Mutex<Option<AttachmentState>> = Mutex::new(None);

struct EnumState {
    sibling_worker_w: HWND,
    shell_def_view: HWND,
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam as *mut EnumState) };
    let def_view_cls = to_wide("SHELLDLL_DefView");
    let worker_cls = to_wide("WorkerW");

    let def_view = unsafe { FindWindowExW(hwnd, null_mut(), def_view_cls.as_ptr(), null()) };
    if !def_view.is_null() {
        state.shell_def_view = def_view;
        // Classic Windows 10 / Win11 < 24H2: WorkerW is the next top-level sibling behind the
        // window containing SHELLDLL_DefView.
        let sibling_worker =
            unsafe { FindWindowExW(null_mut(), hwnd, worker_cls.as_ptr(), null()) };
        if !sibling_worker.is_null() {
            state.sibling_worker_w = sibling_worker;
            return 0; // stop enumeration
        }
    }
    1 // continue
}

unsafe fn query_desktop_handles(progman: HWND, is_raised: bool) -> (HWND, HWND) {
    let worker_cls = to_wide("WorkerW");
    let def_view_cls = to_wide("SHELLDLL_DefView");

    let mut state = EnumState {
        sibling_worker_w: null_mut(),
        shell_def_view: null_mut(),
    };
    unsafe {
        EnumWindows(
            Some(enum_windows_proc),
            (&mut state as *mut EnumState) as LPARAM,
        );
    }

    let shell_def_view = if !state.shell_def_view.is_null() {
        state.shell_def_view
    } else {
        unsafe { FindWindowExW(progman, null_mut(), def_view_cls.as_ptr(), null()) }
    };

    let worker_w = if is_raised {
        // Windows 11 24H2+ ("raised desktop"): WorkerW is a child of Progman behind SHELLDLL_DefView.
        unsafe { FindWindowExW(progman, null_mut(), worker_cls.as_ptr(), null()) }
    } else if !state.sibling_worker_w.is_null() {
        state.sibling_worker_w
    } else {
        // Fallback: some builds expose WorkerW as a child of Progman even without NOREDIRECTIONBITMAP.
        unsafe { FindWindowExW(progman, null_mut(), worker_cls.as_ptr(), null()) }
    };

    (shell_def_view, worker_w)
}

unsafe fn get_last_child(parent: HWND) -> HWND {
    let first = unsafe { GetWindow(parent, GW_CHILD) };
    if first.is_null() {
        return null_mut();
    }
    unsafe { GetWindow(first, GW_HWNDLAST) }
}

unsafe fn ensure_worker_w_bottom(progman: HWND, worker_w: HWND) -> bool {
    if progman.is_null() || worker_w.is_null() {
        return false;
    }
    let last_child = unsafe { get_last_child(progman) };
    if last_child != worker_w {
        unsafe {
            SetWindowPos(
                worker_w,
                HWND_BOTTOM,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        return true;
    }
    false
}

unsafe fn desktop_dimensions(parent: HWND) -> (i32, i32) {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    if !parent.is_null() && unsafe { GetClientRect(parent, &mut rc) } != 0 {
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        if w > 0 && h > 0 {
            return (w, h);
        }
    }
    let w = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(1);
    let h = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(1);
    (w, h)
}

fn window_hwnd(window: &Window) -> Option<HWND> {
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return None;
    };
    Some(win32.hwnd.get() as HWND)
}

pub fn attach_to_desktop(window: &Window) {
    let Some(my_hwnd) = window_hwnd(window) else {
        log::error("attach_to_desktop: failed to obtain Win32 HWND");
        return;
    };

    unsafe {
        let progman_cls = to_wide("Progman");
        let progman = FindWindowW(progman_cls.as_ptr(), null());
        if progman.is_null() {
            log::error("attach_to_desktop: Progman window not found");
            return;
        }

        // Detect Windows 11 24H2+ "raised desktop" with layered SHELLDLL_DefView.
        // On these builds, Progman has WS_EX_NOREDIRECTIONBITMAP, SHELLDLL_DefView is a
        // WS_EX_LAYERED child of Progman, and WorkerW is a child of Progman underneath it.
        let progman_ex = GetWindowLongPtrW(progman, GWL_EXSTYLE);
        let is_raised = (progman_ex & (WS_EX_NOREDIRECTIONBITMAP as isize)) != 0;

        // Ask Progman to spawn the wallpaper WorkerW behind desktop icons.
        let mut _result: usize = 0;
        SendMessageTimeoutW(
            progman,
            0x052C,
            0x0000_000D,
            0x0000_0001,
            SMTO_NORMAL,
            1000,
            &mut _result,
        );

        let (mut shell_def_view, mut worker_w) = query_desktop_handles(progman, is_raised);

        // Fallback for Windows 10/11 environments (e.g. GPO with animations disabled)
        // where (0xD, 0x1) alone didn't spawn WorkerW.
        if worker_w.is_null() {
            SendMessageTimeoutW(progman, 0x052C, 0, 0, SMTO_NORMAL, 1000, &mut _result);
            let retry = query_desktop_handles(progman, is_raised);
            if !retry.0.is_null() {
                shell_def_view = retry.0;
            }
            worker_w = retry.1;
        }

        // Strip top-level chrome and convert to a non-activating child tool window.
        let style = GetWindowLongPtrW(my_hwnd, GWL_STYLE);
        let strip_style = (WS_POPUP
            | WS_CAPTION
            | WS_THICKFRAME
            | WS_MINIMIZEBOX
            | WS_MAXIMIZEBOX
            | WS_SYSMENU
            | WS_BORDER
            | WS_DLGFRAME) as isize;
        let new_style = (style & !strip_style) | (WS_CHILD as isize);
        SetWindowLongPtrW(my_hwnd, GWL_STYLE, new_style);

        let ex_style = GetWindowLongPtrW(my_hwnd, GWL_EXSTYLE);
        let strip_ex =
            (WS_EX_APPWINDOW | WS_EX_DLGMODALFRAME | WS_EX_CLIENTEDGE | WS_EX_STATICEDGE) as isize;
        let mut new_ex_style =
            (ex_style & !strip_ex) | ((WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) as isize);

        // On Windows 11 24H2+ raised desktops, child HWNDs under Progman MUST have WS_EX_LAYERED
        // with full opacity (bAlpha = 255) applied *before* SetParent so DWM composites them
        // cleanly between SHELLDLL_DefView and WorkerW.
        if is_raised {
            new_ex_style |= WS_EX_LAYERED as isize;
        }
        SetWindowLongPtrW(my_hwnd, GWL_EXSTYLE, new_ex_style);

        if is_raised {
            SetLayeredWindowAttributes(my_hwnd, 0, 255, LWA_ALPHA);
        }

        let target_parent = if is_raised {
            progman
        } else if !worker_w.is_null() {
            worker_w
        } else {
            progman
        };

        SetParent(my_hwnd, target_parent);

        let (width, height) = desktop_dimensions(target_parent);

        if is_raised {
            // Sandwich Umbra immediately under SHELLDLL_DefView and above WorkerW.
            let insert_after = if !shell_def_view.is_null() {
                shell_def_view
            } else {
                HWND_BOTTOM
            };
            SetWindowPos(
                my_hwnd,
                insert_after,
                0,
                0,
                width,
                height,
                SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
            ensure_worker_w_bottom(progman, worker_w);
        } else {
            SetWindowPos(
                my_hwnd,
                null_mut(),
                0,
                0,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
        }

        let state = AttachmentState {
            progman: progman as isize,
            shell_def_view: shell_def_view as isize,
            worker_w: worker_w as isize,
            parent: target_parent as isize,
            raised_desktop: is_raised,
            width,
            height,
        };
        if let Ok(mut guard) = ATTACHMENT.lock() {
            *guard = Some(state);
        }

        log::info(&format!(
            "Desktop attached (mode={}, progman=0x{:X}, def_view=0x{:X}, worker_w=0x{:X}, parent=0x{:X}, size={}x{})",
            if is_raised { "raised-24h2" } else { "classic-workerw" },
            progman as usize,
            shell_def_view as usize,
            worker_w as usize,
            target_parent as usize,
            width,
            height,
        ));
    }
}

/// Periodically verifies that Umbra is still properly attached and Z-ordered behind desktop icons.
/// Handles GPO wallpaper refreshes, Explorer restarts, lock/unlock, and display geometry changes.
/// Returns `true` if re-attachment or Z-order repair occurred.
pub fn ensure_desktop_attachment(window: &Window) -> bool {
    let Some(my_hwnd) = window_hwnd(window) else {
        return false;
    };

    let prev = match ATTACHMENT.lock() {
        Ok(guard) => *guard,
        Err(_) => return false,
    };
    let Some(prev) = prev else {
        attach_to_desktop(window);
        return true;
    };

    unsafe {
        let progman_cls = to_wide("Progman");
        let current_progman = FindWindowW(progman_cls.as_ptr(), null());
        if current_progman.is_null() {
            return false;
        }

        let current_parent = GetParent(my_hwnd);
        let worker_dead = prev.worker_w != 0 && IsWindow(prev.worker_w as HWND) == 0;
        let progman_changed = current_progman as isize != prev.progman;
        let parent_changed = current_parent as isize != prev.parent;
        let (cur_w, cur_h) = desktop_dimensions(current_parent);
        let size_changed = cur_w != prev.width || cur_h != prev.height;

        if progman_changed || parent_changed || worker_dead || size_changed {
            log::warn(&format!(
                "Desktop state drifted (progman_changed={progman_changed}, parent_changed={parent_changed}, worker_dead={worker_dead}, size_changed={size_changed}); re-attaching"
            ));
            attach_to_desktop(window);
            return true;
        }

        if prev.raised_desktop && prev.worker_w != 0 {
            let worker_w = prev.worker_w as HWND;
            let shell_def_view = prev.shell_def_view as HWND;
            if ensure_worker_w_bottom(current_progman, worker_w) {
                log::info("Restored WorkerW Z-order below Umbra (raised desktop)");
                if !shell_def_view.is_null() {
                    SetWindowPos(
                        my_hwnd,
                        shell_def_view,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
                return true;
            }
        }
    }

    false
}

pub fn is_desktop_occluded() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return false;
        }

        // Ignore desktop shell windows themselves.
        let mut cls_buf = [0u16; 128];
        let len = GetClassNameW(fg, cls_buf.as_mut_ptr(), cls_buf.len() as i32);
        if len > 0 {
            let cls = String::from_utf16_lossy(&cls_buf[..len as usize]);
            if matches!(
                cls.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return false;
            }
        }

        if IsZoomed(fg) != 0 {
            return true;
        }

        let mut win_rect: RECT = std::mem::zeroed();
        if GetWindowRect(fg, &mut win_rect) == 0 {
            return false;
        }

        let monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() {
            return false;
        }
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut mi) == 0 {
            return false;
        }

        let mr = mi.rcMonitor;
        win_rect.left <= mr.left
            && win_rect.top <= mr.top
            && win_rect.right >= mr.right
            && win_rect.bottom >= mr.bottom
    }
}

const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE_NAME: &str = "Umbra";

pub fn is_autostart_enabled() -> bool {
    unsafe {
        let subkey = to_wide(RUN_SUBKEY);
        let value = to_wide(RUN_VALUE_NAME);
        let mut hkey: HKEY = null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return false;
        }
        let mut data_len: u32 = 0;
        let status = RegQueryValueExW(
            hkey,
            value.as_ptr(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut data_len,
        );
        RegCloseKey(hkey);
        status == 0 && data_len > 0
    }
}

pub fn set_autostart(enable: bool) -> Result<(), String> {
    unsafe {
        let subkey = to_wide(RUN_SUBKEY);
        let value = to_wide(RUN_VALUE_NAME);
        let mut hkey: HKEY = null_mut();
        let open_status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if open_status != 0 {
            return Err(format!("RegOpenKeyExW failed ({open_status})"));
        }

        let res = if enable {
            let exe = std::env::current_exe()
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .to_string();
            let quoted = format!("\"{exe}\"");
            let data = to_wide(&quoted);
            let byte_len = (data.len() * std::mem::size_of::<u16>()) as u32;
            let status = RegSetValueExW(
                hkey,
                value.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                byte_len,
            );
            if status == 0 {
                Ok(())
            } else {
                Err(format!("RegSetValueExW failed ({status})"))
            }
        } else {
            let status = RegDeleteValueW(hkey, value.as_ptr());
            if status == 0 || status == 2 {
                Ok(())
            } else {
                Err(format!("RegDeleteValueW failed ({status})"))
            }
        };

        RegCloseKey(hkey);
        res
    }
}
