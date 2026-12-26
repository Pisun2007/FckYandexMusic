use std::fs;
use std::path::PathBuf;

use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::hotkeys::app_data_dir;

pub static APP_ICON_PNG: &[u8] = include_bytes!("../../assets/FckYandex_icon.png");
pub static OAUTH_GUIDE_HTML: &[u8] = include_bytes!("../../assets/oauth-guide.html");
pub static GENIUS_GUIDE_HTML: &[u8] = include_bytes!("../../assets/genius-guide.html");
pub static THEME_BONBON_WEBP: &[u8] = include_bytes!("../../assets/themes/bonbon.webp");
pub static THEME_SUGAR_WEBP: &[u8] = include_bytes!("../../assets/themes/sugar-cloud.webp");
pub static THEME_NIGHT_WEBP: &[u8] = include_bytes!("../../assets/themes/night-flight.webp");
pub static THEME_CARBON_WEBP: &[u8] = include_bytes!("../../assets/themes/carbon.webp");
pub static THEME_MIDNIGHT_WEBP: &[u8] = include_bytes!("../../assets/themes/midnight.webp");
pub static THEME_SUGAR_SKY_WEBP: &[u8] = include_bytes!("../../assets/themes/sugar-cloud_sky.webp");

#[cfg(windows)]
pub fn copy_text_to_clipboard(text: &str) -> bool {
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(h_wnd_new_owner: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(u_format: u32, h_mem: isize) -> isize;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> isize;
        fn GlobalLock(h_mem: isize) -> *mut u16;
        fn GlobalUnlock(h_mem: isize) -> i32;
        fn GlobalFree(h_mem: isize) -> isize;
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(0) == 0 {
            return false;
        }
        let h_mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if h_mem == 0 {
            let _ = CloseClipboard();
            return false;
        }
        let ptr = GlobalLock(h_mem);
        if ptr.is_null() {
            let _ = GlobalFree(h_mem);
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(h_mem);
        let _ = EmptyClipboard();
        let ok = SetClipboardData(CF_UNICODETEXT, h_mem) != 0;
        if !ok {
            let _ = GlobalFree(h_mem);
        }
        let _ = CloseClipboard();
        ok
    }
}

#[cfg(not(windows))]
pub fn copy_text_to_clipboard(_text: &str) -> bool {
    false
}

#[cfg(windows)]
pub fn read_text_from_clipboard() -> Option<String> {
    const CF_UNICODETEXT: u32 = 13;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(h_wnd_new_owner: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(u_format: u32) -> isize;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalLock(h_mem: isize) -> *mut u16;
        fn GlobalUnlock(h_mem: isize) -> i32;
        fn GlobalSize(h_mem: isize) -> usize;
    }
    unsafe {
        if OpenClipboard(0) == 0 {
            return None;
        }
        let h_mem = GetClipboardData(CF_UNICODETEXT);
        if h_mem == 0 {
            let _ = CloseClipboard();
            return None;
        }
        let max_u16 = (GlobalSize(h_mem) / 2).min(16_384);
        if max_u16 == 0 {
            let _ = CloseClipboard();
            return None;
        }
        let ptr = GlobalLock(h_mem);
        if ptr.is_null() {
            let _ = CloseClipboard();
            return None;
        }
        let mut len = 0usize;
        while len < max_u16 && *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice);
        let _ = GlobalUnlock(h_mem);
        let _ = CloseClipboard();
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() { None } else { Some(trimmed) }
    }
}

#[cfg(not(windows))]
pub fn read_text_from_clipboard() -> Option<String> {
    None
}

#[cfg(windows)]
pub fn apply_hwnd_icons(hwnd_ptr: *mut std::ffi::c_void) -> bool {
    const WM_SETICON: u32 = 0x0080;
    const ICON_SMALL: usize = 0;
    const ICON_BIG: usize = 1;
    const IMAGE_ICON: u32 = 1;
    const LR_SHARED: u32 = 0x8000;
    const GCLP_HICON: i32 = -14;
    const GCLP_HICONSM: i32 = -34;
    const SM_CXICON: i32 = 11;
    const SM_CYICON: i32 = 12;
    const SM_CXSMICON: i32 = 49;
    const SM_CYSMICON: i32 = 50;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn LoadImageW(
            h_inst: isize,
            name: usize,
            img_type: u32,
            cx: i32,
            cy: i32,
            fu_load: u32,
        ) -> isize;
        fn SendMessageW(h_wnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize;
        fn SetClassLongPtrW(h_wnd: isize, n_index: i32, dw_new_long: isize) -> isize;
    }
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let big_cx = GetSystemMetrics(SM_CXICON).max(32);
        let big_cy = GetSystemMetrics(SM_CYICON).max(32);
        let sm_cx = GetSystemMetrics(SM_CXSMICON).max(16);
        let sm_cy = GetSystemMetrics(SM_CYSMICON).max(16);
        let hbig = LoadImageW(hinst, 1, IMAGE_ICON, big_cx, big_cy, LR_SHARED);
        let hsmall = LoadImageW(hinst, 1, IMAGE_ICON, sm_cx, sm_cy, LR_SHARED);
        let hwnd = hwnd_ptr as isize;
        if hbig != 0 {
            let _ = SendMessageW(hwnd, WM_SETICON, ICON_BIG, hbig);
            let _ = SetClassLongPtrW(hwnd, GCLP_HICON, hbig);
        }
        if hsmall != 0 {
            let _ = SendMessageW(hwnd, WM_SETICON, ICON_SMALL, hsmall);
            let _ = SetClassLongPtrW(hwnd, GCLP_HICONSM, hsmall);
        }
        hbig != 0 || hsmall != 0
    }
}

#[cfg(not(windows))]
pub fn apply_hwnd_icons(_hwnd_ptr: *mut std::ffi::c_void) -> bool {
    true
}

#[cfg(windows)]
pub fn apply_window_corners(hwnd_ptr: *mut std::ffi::c_void, maximized: bool) {
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            dw_attribute: u32,
            pv_attribute: *const std::ffi::c_void,
            cb_attribute: u32,
        ) -> i32;
    }
    #[repr(C)]
    struct RECT {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetClientRect(h_wnd: isize, lp_rect: *mut RECT) -> i32;
        fn SetWindowRgn(h_wnd: isize, h_rgn: isize, b_redraw: i32) -> i32;
        fn GetDpiForWindow(h_wnd: isize) -> u32;
    }
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateRoundRectRgn(x1: i32, y1: i32, x2: i32, y2: i32, w: i32, h: i32) -> isize;
        fn DeleteObject(ho: isize) -> i32;
    }
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_DONOTROUND: u32 = 1;
    const DWMWCP_ROUND: u32 = 2;

    let hwnd = hwnd_ptr as isize;
    let pref: u32 = if maximized { DWMWCP_DONOTROUND } else { DWMWCP_ROUND };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&pref as *const u32) as *const std::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        if maximized {
            let _ = SetWindowRgn(hwnd, 0, 1);
        } else {
            let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            if GetClientRect(hwnd, &mut rc) != 0 && rc.right > 0 && rc.bottom > 0 {
                let dpi = GetDpiForWindow(hwnd).max(96) as i32;
                let dia = ((16 * dpi + 48) / 96).max(16);
                let rgn = CreateRoundRectRgn(0, 0, rc.right + 1, rc.bottom + 1, dia, dia);
                if rgn != 0 && SetWindowRgn(hwnd, rgn, 1) == 0 {
                    let _ = DeleteObject(rgn);
                }
            }
        }
    }
}

#[cfg(not(windows))]
pub fn apply_window_corners(_hwnd_ptr: *mut std::ffi::c_void, _maximized: bool) {}

#[cfg(windows)]
pub fn winit_hwnd_ptr(ww: &slint::winit_030::winit::window::Window) -> Option<*mut std::ffi::c_void> {
    match ww.window_handle() {
        Ok(h) => match h.as_raw() {
            RawWindowHandle::Win32(wh) => Some(wh.hwnd.get() as *mut std::ffi::c_void),
            _ => None,
        },
        Err(_) => None,
    }
}

#[cfg(not(windows))]
pub fn winit_hwnd_ptr(_ww: &slint::winit_030::winit::window::Window) -> Option<*mut std::ffi::c_void> {
    None
}

#[cfg(windows)]
pub struct SingleInstanceGuard {
    mutex: isize,
    event: isize,
}

#[cfg(windows)]
impl SingleInstanceGuard {
    pub fn acquire() -> Option<Self> {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateMutexW(
                lp_mutex_attributes: *const std::ffi::c_void,
                b_initial_owner: i32,
                lp_name: *const u16,
            ) -> isize;
            fn CreateEventW(
                lp_event_attributes: *const std::ffi::c_void,
                b_manual_reset: i32,
                b_initial_state: i32,
                lp_name: *const u16,
            ) -> isize;
            fn OpenEventW(
                dw_desired_access: u32,
                b_inherit_handle: i32,
                lp_name: *const u16,
            ) -> isize;
            fn SetEvent(h_event: isize) -> i32;
            fn CloseHandle(h_object: isize) -> i32;
            fn GetLastError() -> u32;
        }
        const ERROR_ALREADY_EXISTS: u32 = 183;
        const EVENT_MODIFY_STATE: u32 = 0x0002;
        let mutex_name: Vec<u16> = "Local\\FckYandex_SingleInstance_Mutex\0".encode_utf16().collect();
        let event_name: Vec<u16> = "Local\\FckYandex_Activate_Event\0".encode_utf16().collect();
        unsafe {
            let mutex = CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr());
            if mutex != 0 && GetLastError() == ERROR_ALREADY_EXISTS {
                let ev = OpenEventW(EVENT_MODIFY_STATE, 0, event_name.as_ptr());
                if ev != 0 {
                    let _ = SetEvent(ev);
                    let _ = CloseHandle(ev);
                }
                let _ = CloseHandle(mutex);
                return None;
            }
            let event = CreateEventW(std::ptr::null(), 0, 0, event_name.as_ptr());
            Some(Self { mutex, event })
        }
    }

    pub fn poll_activated(&self) -> bool {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        }
        const WAIT_OBJECT_0: u32 = 0;
        if self.event == 0 {
            return false;
        }
        unsafe { WaitForSingleObject(self.event, 0) == WAIT_OBJECT_0 }
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CloseHandle(h_object: isize) -> i32;
        }
        unsafe {
            if self.event != 0 {
                let _ = CloseHandle(self.event);
            }
            if self.mutex != 0 {
                let _ = CloseHandle(self.mutex);
            }
        }
    }
}

#[cfg(not(windows))]
pub struct SingleInstanceGuard;

#[cfg(not(windows))]
impl SingleInstanceGuard {
    pub fn acquire() -> Option<Self> {
        Some(Self)
    }
    pub fn poll_activated(&self) -> bool {
        false
    }
}

#[cfg(windows)]
pub fn force_window_repaint(hwnd_ptr: *mut std::ffi::c_void) {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn ShowWindow(h_wnd: isize, n_cmd_show: i32) -> i32;
        fn SetForegroundWindow(h_wnd: isize) -> i32;
        fn SetWindowPos(
            h_wnd: isize,
            h_wnd_insert_after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
        fn InvalidateRect(h_wnd: isize, lp_rect: *const std::ffi::c_void, b_erase: i32) -> i32;
        fn UpdateWindow(h_wnd: isize) -> i32;
    }
    const SW_RESTORE: i32 = 9;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_FRAMECHANGED: u32 = 0x0020;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    let hwnd = hwnd_ptr as isize;
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetWindowPos(
            hwnd,
            0,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(hwnd);
        let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
        let _ = UpdateWindow(hwnd);
    }
}

#[cfg(not(windows))]
pub fn force_window_repaint(_hwnd_ptr: *mut std::ffi::c_void) {}

#[cfg(windows)]
pub fn position_tray_popup_win32(hwnd_ptr: *mut std::ffi::c_void, popup_w: i32, popup_h: i32) {
    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct POINT {
        x: i32,
        y: i32,
    }
    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct RECT {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[repr(C)]
    struct MONITORINFO {
        cb_size: u32,
        rc_monitor: RECT,
        rc_work: RECT,
        dw_flags: u32,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetCursorPos(lp_point: *mut POINT) -> i32;
        fn MonitorFromPoint(pt: POINT, dw_flags: u32) -> isize;
        fn GetMonitorInfoW(h_monitor: isize, lpmi: *mut MONITORINFO) -> i32;
        fn GetWindowRect(h_wnd: isize, lp_rect: *mut RECT) -> i32;
        fn SetWindowPos(
            h_wnd: isize,
            h_wnd_insert_after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
        fn SetForegroundWindow(h_wnd: isize) -> i32;
        fn InvalidateRect(h_wnd: isize, lp_rect: *const std::ffi::c_void, b_erase: i32) -> i32;
        fn UpdateWindow(h_wnd: isize) -> i32;
    }
    const HWND_TOPMOST: isize = -1;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const MONITOR_DEFAULTTONEAREST: u32 = 2;

    let hwnd = hwnd_ptr as isize;
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mut rc = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rc);
        let w = (rc.right - rc.left).max(popup_w);
        let h = (rc.bottom - rc.top).max(popup_h);
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cb_size: std::mem::size_of::<MONITORINFO>() as u32,
            rc_monitor: RECT::default(),
            rc_work: RECT { left: 0, top: 0, right: 1920, bottom: 1040 },
            dw_flags: 0,
        };
        if hmon != 0 {
            let _ = GetMonitorInfoW(hmon, &mut mi);
        }
        let work = mi.rc_work;
        let x = (pt.x - w / 2).clamp(work.left + 8, (work.right - w - 8).max(work.left + 8));
        let y = if pt.y - h - 18 < work.top {
            (pt.y + 18).min((work.bottom - h - 8).max(work.top + 8))
        } else if pt.y + h + 18 > work.bottom {
            (work.bottom - h - 18).max(work.top + 8)
        } else {
            (pt.y - h - 18).max(work.top + 8)
        };
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_SHOWWINDOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
        let _ = UpdateWindow(hwnd);
    }
}

#[cfg(not(windows))]
pub fn position_tray_popup_win32(_hwnd_ptr: *mut std::ffi::c_void, _popup_w: i32, _popup_h: i32) {}

#[cfg(windows)]
pub fn is_hwnd_foreground(hwnd_ptr: *mut std::ffi::c_void) -> bool {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> isize;
        fn IsIconic(h_wnd: isize) -> i32;
    }
    let hwnd = hwnd_ptr as isize;
    unsafe { GetForegroundWindow() == hwnd && IsIconic(hwnd) == 0 }
}

#[cfg(not(windows))]
pub fn is_hwnd_foreground(_hwnd_ptr: *mut std::ffi::c_void) -> bool {
    true
}

#[cfg(windows)]
pub fn pick_save_playlist_file(hwnd_owner: isize, default_name: &str) -> Option<PathBuf> {
    #[repr(C)]
    struct OPENFILENAMEW {
        l_struct_size: u32,
        hwnd_owner: isize,
        h_instance: isize,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: isize,
        lpfn_hook: isize,
        lp_template_name: *const u16,
        pv_reserved: *mut std::ffi::c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }
    #[link(name = "comdlg32")]
    unsafe extern "system" {
        fn GetSaveFileNameW(lpofn: *mut OPENFILENAMEW) -> i32;
    }
    const OFN_OVERWRITEPROMPT: u32 = 0x0000_0002;
    const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;

    let filter: Vec<u16> = "FckYandex Playlist (*.json)\0*.json\0All files (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title: Vec<u16> = "Сохранить плейлист приложения\0".encode_utf16().collect();
    let def_ext: Vec<u16> = "json\0".encode_utf16().collect();
    let mut file_buf = vec![0u16; 1024];
    for (i, u) in default_name.encode_utf16().take(1020).enumerate() {
        file_buf[i] = u;
    }
    let mut ofn = OPENFILENAMEW {
        l_struct_size: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwnd_owner,
        h_instance: 0,
        lpstr_filter: filter.as_ptr(),
        lpstr_custom_filter: std::ptr::null_mut(),
        n_max_cust_filter: 0,
        n_filter_index: 1,
        lpstr_file: file_buf.as_mut_ptr(),
        n_max_file: file_buf.len() as u32,
        lpstr_file_title: std::ptr::null_mut(),
        n_max_file_title: 0,
        lpstr_initial_dir: std::ptr::null(),
        lpstr_title: title.as_ptr(),
        flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        n_file_offset: 0,
        n_file_extension: 0,
        lpstr_def_ext: def_ext.as_ptr(),
        l_cust_data: 0,
        lpfn_hook: 0,
        lp_template_name: std::ptr::null(),
        pv_reserved: std::ptr::null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    };
    let ok = unsafe { GetSaveFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let len = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    let path_str = String::from_utf16_lossy(&file_buf[..len]);
    let trimmed = path_str.trim();
    if trimmed.is_empty() { None } else { Some(PathBuf::from(trimmed)) }
}

#[cfg(not(windows))]
pub fn pick_save_playlist_file(_hwnd_owner: isize, _default_name: &str) -> Option<PathBuf> {
    None
}

#[cfg(windows)]
pub fn pick_open_playlist_file(hwnd_owner: isize) -> Option<PathBuf> {
    #[repr(C)]
    struct OPENFILENAMEW {
        l_struct_size: u32,
        hwnd_owner: isize,
        h_instance: isize,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: isize,
        lpfn_hook: isize,
        lp_template_name: *const u16,
        pv_reserved: *mut std::ffi::c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }
    #[link(name = "comdlg32")]
    unsafe extern "system" {
        fn GetOpenFileNameW(lpofn: *mut OPENFILENAMEW) -> i32;
    }
    const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
    const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;

    let filter: Vec<u16> = "FckYandex Playlist (*.json)\0*.json\0All files (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title: Vec<u16> = "Импортировать плейлист приложения\0".encode_utf16().collect();
    let mut file_buf = vec![0u16; 1024];
    let mut ofn = OPENFILENAMEW {
        l_struct_size: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwnd_owner,
        h_instance: 0,
        lpstr_filter: filter.as_ptr(),
        lpstr_custom_filter: std::ptr::null_mut(),
        n_max_cust_filter: 0,
        n_filter_index: 1,
        lpstr_file: file_buf.as_mut_ptr(),
        n_max_file: file_buf.len() as u32,
        lpstr_file_title: std::ptr::null_mut(),
        n_max_file_title: 0,
        lpstr_initial_dir: std::ptr::null(),
        lpstr_title: title.as_ptr(),
        flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        n_file_offset: 0,
        n_file_extension: 0,
        lpstr_def_ext: std::ptr::null(),
        l_cust_data: 0,
        lpfn_hook: 0,
        lp_template_name: std::ptr::null(),
        pv_reserved: std::ptr::null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    };
    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let len = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    let path_str = String::from_utf16_lossy(&file_buf[..len]);
    let trimmed = path_str.trim();
    if trimmed.is_empty() { None } else { Some(PathBuf::from(trimmed)) }
}

#[cfg(not(windows))]
pub fn pick_open_playlist_file(_hwnd_owner: isize) -> Option<PathBuf> {
    None
}

pub fn open_html_guide_in_browser(filename: &str, embedded_html: &[u8]) -> bool {
    let mut target: Option<PathBuf> = None;
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let installed_copy = dir.join("assets").join(filename);
            if installed_copy.exists() {
                target = Some(installed_copy);
            }
        }
    }
    if target.is_none() {
        let ad_assets = app_data_dir().join("assets");
        let _ = fs::create_dir_all(&ad_assets);
        let fallback = ad_assets.join(filename);
        if fs::write(&fallback, embedded_html).is_ok() {
            target = Some(fallback);
        }
    }
    let Some(path) = target else { return false };
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "shell32")]
        unsafe extern "system" {
            fn ShellExecuteW(
                hwnd: isize,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }
        let op: Vec<u16> = "open\0".encode_utf16().collect();
        let file: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let rc = unsafe { ShellExecuteW(0, op.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
        rc > 32
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

pub fn open_folder_in_shell(path: &std::path::Path) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}

pub fn build_tray_icon_rgba() -> (Vec<u8>, u32, u32) {
    let img = image::load_from_memory(APP_ICON_PNG)
        .expect("app icon decode")
        .resize_exact(32, 32, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    let (w, h) = img.dimensions();
    (img.into_raw(), w, h)
}

#[cfg(windows)]
pub fn is_alt_f4_pressed() -> bool {
    const VK_MENU: i32 = 0x12;
    const VK_F4: i32 = 0x73;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetAsyncKeyState(v_key: i32) -> i16;
    }
    unsafe {
        let alt_down = (GetAsyncKeyState(VK_MENU) as u16 & 0x8000) != 0;
        let f4_down = (GetAsyncKeyState(VK_F4) as u16 & 0x8000) != 0;
        alt_down && f4_down
    }
}

#[cfg(not(windows))]
pub fn is_alt_f4_pressed() -> bool {
    false
}

#[cfg(windows)]
pub fn trim_process_memory() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetProcessWorkingSetSizeEx(
            h_process: isize,
            dw_minimum_working_set_size: usize,
            dw_maximum_working_set_size: usize,
            flags: u32,
        ) -> i32;
        fn K32EmptyWorkingSet(h_process: isize) -> i32;
    }
    unsafe {
        let proc_h = GetCurrentProcess();
        let _ = SetProcessWorkingSetSizeEx(proc_h, usize::MAX, usize::MAX, 0);
        let _ = K32EmptyWorkingSet(proc_h);
    }
}

#[cfg(not(windows))]
pub fn trim_process_memory() {}

#[cfg(windows)]
pub fn create_hidden_media_hwnd() -> Option<*mut std::ffi::c_void> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: isize,
            h_menu: isize,
            h_instance: isize,
            lp_param: *mut std::ffi::c_void,
        ) -> isize;
    }
    const CLASS_STATIC: [u16; 7] = [
        b'S' as u16,
        b'T' as u16,
        b'A' as u16,
        b'T' as u16,
        b'I' as u16,
        b'C' as u16,
        0,
    ];
    const TITLE: [u16; 10] = [
        b'F' as u16,
        b'c' as u16,
        b'k' as u16,
        b'Y' as u16,
        b'a' as u16,
        b'n' as u16,
        b'd' as u16,
        b'e' as u16,
        b'x' as u16,
        0,
    ];
    let hwnd = unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        CreateWindowExW(
            0,
            CLASS_STATIC.as_ptr(),
            TITLE.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            hinst,
            std::ptr::null_mut(),
        )
    };
    (hwnd != 0).then_some(hwnd as *mut std::ffi::c_void)
}

#[cfg(not(windows))]
pub fn create_hidden_media_hwnd() -> Option<*mut std::ffi::c_void> {
    None
}

pub fn format_monthly_listeners(n: i64) -> String {
    if n <= 0 {
        return String::new();
    }
    let digits = n.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(' ');
        }
        grouped.push(ch);
    }
    let m100 = n % 100;
    let m10 = n % 10;
    let word = if (11..=14).contains(&m100) {
        "слушателей"
    } else if m10 == 1 {
        "слушатель"
    } else if (2..=4).contains(&m10) {
        "слушателя"
    } else {
        "слушателей"
    };
    format!("{} {} в месяц", grouped, word)
}
