#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod models;
mod net;
mod platform;
mod storage;

pub use net::{catalog, fckcensor, lyrics, sources, yandex};
pub use platform::{hotkeys, media};
pub use storage::{cache, db, local};

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use image::imageops::{blur, FilterType};
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::WinitWindowAccessor;
use slint::{Color, ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel};
use tokio::runtime::{Builder as RtBuilder, Runtime};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

use audio::{AudioCmd, AudioEngine, AudioErrorKind, AudioEvent, AudioSourceInput, StreamBuffer};
use cache::DiskCache;
use catalog::{fetch_album_page, fetch_artist_page, AlbumPageData, ArtistPageData};
use db::Database;
use hotkeys::{
    app_data_dir, load_bg_theme, load_cache_enabled, load_cache_limit_gb, load_fck_enabled,
    load_hotkeys_enabled, load_saved_hotkey, load_yandex_token, sanitize_token, save_hotkey,
    save_setting, save_yandex_token, spec_from_slint_key, win_modifiers_held, GlobalHotkeyManager,
    HotkeyAction, HotkeyRecordEvent, HotkeyRecorder,
};
use local::{
    default_music_folder, ensure_default_music_folder, read_local_lyrics, scan_local_folders_checked,
    LocalScanResult,
};
use lyrics::fetch_lyrics;
use media::{MediaSession, OsMediaAction};
use models::{
    artist_names_norm, canonical_pair_key, chunk_saved_tracks, contains_cyrillic, dedup_rank,
    format_gb, format_time, is_valid_wave_duration, is_wave_track_allowed, normalize_text,
    parse_playlist_json, preview_waveform, resample_waveform, split_artist_chips, LyricEntry,
    LyricsPayload, Track,
};
use sources::SourceClient;
use yandex::{ResolvedStream, TokenCheckError};

slint::include_modules!();

#[cfg(windows)]
fn copy_text_to_clipboard(text: &str) -> bool {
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
fn copy_text_to_clipboard(_text: &str) -> bool {
    false
}

#[cfg(windows)]
fn read_text_from_clipboard() -> Option<String> {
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
fn read_text_from_clipboard() -> Option<String> {
    None
}

#[cfg(windows)]
fn apply_hwnd_icons(hwnd_ptr: *mut std::ffi::c_void, _rgba: &[u8], _w: u32, _h: u32) -> bool {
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
fn apply_hwnd_icons(_hwnd_ptr: *mut std::ffi::c_void, _rgba: &[u8], _w: u32, _h: u32) -> bool {
    true
}

#[cfg(windows)]
fn apply_window_corners(hwnd_ptr: *mut std::ffi::c_void, maximized: bool) {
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
                if rgn != 0 {
                    if SetWindowRgn(hwnd, rgn, 1) == 0 {
                        let _ = DeleteObject(rgn);
                    }
                }
            }
        }
    }
}

#[cfg(not(windows))]
fn apply_window_corners(_hwnd_ptr: *mut std::ffi::c_void, _maximized: bool) {}

#[cfg(windows)]
fn winit_hwnd_ptr(ww: &slint::winit_030::winit::window::Window) -> Option<*mut std::ffi::c_void> {
    match ww.window_handle() {
        Ok(h) => match h.as_raw() {
            RawWindowHandle::Win32(wh) => Some(wh.hwnd.get() as *mut std::ffi::c_void),
            _ => None,
        },
        Err(_) => None,
    }
}

#[cfg(not(windows))]
fn winit_hwnd_ptr(_ww: &slint::winit_030::winit::window::Window) -> Option<*mut std::ffi::c_void> {
    None
}

#[cfg(windows)]
struct SingleInstanceGuard {
    mutex: isize,
    event: isize,
}

#[cfg(windows)]
impl SingleInstanceGuard {
    fn acquire() -> Option<Self> {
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

    fn poll_activated(&self) -> bool {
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
struct SingleInstanceGuard;

#[cfg(not(windows))]
impl SingleInstanceGuard {
    fn acquire() -> Option<Self> {
        Some(Self)
    }
    fn poll_activated(&self) -> bool {
        false
    }
}

#[cfg(windows)]
fn force_window_repaint(hwnd_ptr: *mut std::ffi::c_void) {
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
fn force_window_repaint(_hwnd_ptr: *mut std::ffi::c_void) {}

#[cfg(windows)]
fn trim_process_memory() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetProcessWorkingSetSize(
            h_process: isize,
            dw_minimum_working_set_size: usize,
            dw_maximum_working_set_size: usize,
        ) -> i32;
    }
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(not(windows))]
fn trim_process_memory() {}

#[cfg(windows)]
fn position_tray_popup_win32(hwnd_ptr: *mut std::ffi::c_void, popup_w: i32, popup_h: i32) {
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
fn position_tray_popup_win32(_hwnd_ptr: *mut std::ffi::c_void, _popup_w: i32, _popup_h: i32) {}

#[cfg(windows)]
fn is_hwnd_foreground(hwnd_ptr: *mut std::ffi::c_void) -> bool {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> isize;
        fn IsIconic(h_wnd: isize) -> i32;
    }
    let hwnd = hwnd_ptr as isize;
    unsafe { GetForegroundWindow() == hwnd && IsIconic(hwnd) == 0 }
}

#[cfg(not(windows))]
fn is_hwnd_foreground(_hwnd_ptr: *mut std::ffi::c_void) -> bool {
    true
}

#[cfg(windows)]
fn pick_save_playlist_file(default_name: &str) -> Option<PathBuf> {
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
        hwnd_owner: 0,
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
fn pick_save_playlist_file(_default_name: &str) -> Option<PathBuf> {
    None
}

#[cfg(windows)]
fn pick_open_playlist_file() -> Option<PathBuf> {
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
        hwnd_owner: 0,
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
fn pick_open_playlist_file() -> Option<PathBuf> {
    None
}

const GENRES: [&str; 6] = ["Все жанры", "Фонк", "Электроника", "Пост-панк", "Эмбиент", "Синтвейв"];
const REGIONS: [&str; 3] = ["RU / EU", "Только RU", "Только EU"];
const MOODS: [&str; 4] = ["Вайб", "Энергично", "Спокойно", "Ночное"];

static APP_ICON_PNG: &[u8] = include_bytes!("../assets/FckYandex_icon.png");
static OAUTH_GUIDE_HTML: &[u8] = include_bytes!("../assets/oauth-guide.html");
static THEME_BONBON_WEBP: &[u8] = include_bytes!("../assets/themes/bonbon.webp");
static THEME_SUGAR_WEBP: &[u8] = include_bytes!("../assets/themes/sugar-cloud.webp");
static THEME_NIGHT_WEBP: &[u8] = include_bytes!("../assets/themes/night-flight.webp");
static THEME_CARBON_WEBP: &[u8] = include_bytes!("../assets/themes/carbon.webp");
static THEME_MIDNIGHT_WEBP: &[u8] = include_bytes!("../assets/themes/midnight.webp");
static THEME_SUGAR_SKY_WEBP: &[u8] = include_bytes!("../assets/themes/sugar-cloud_sky.webp");

fn decode_embedded_image(bytes: &[u8]) -> Image {
    if let Ok(img) = image::load_from_memory(bytes) {
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba.as_raw(), w, h);
        Image::from_rgba8(buf)
    } else {
        Image::default()
    }
}

fn infer_audio_ext_from_url(url: &str) -> String {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    let low = base.to_ascii_lowercase();
    for ext in ["flac", "m4a", "mp4", "ogg", "wav", "aac", "mp3"] {
        if low.ends_with(&format!(".{}", ext)) {
            return if ext == "mp4" {
                "m4a".to_string()
            } else {
                ext.to_string()
            };
        }
    }
    "mp3".to_string()
}

fn build_tray_icon_rgba() -> (Vec<u8>, u32, u32) {
    if let Ok(img) = image::load_from_memory(APP_ICON_PNG) {
        let resized = img.resize_exact(64, 64, FilterType::Triangle).to_rgba8();
        let (w, h) = resized.dimensions();
        return (resized.into_raw(), w, h);
    }
    (vec![244, 63, 94, 255].repeat(32 * 32), 32, 32)
}

fn load_image_from_path(path: &Path) -> Option<(Image, Image, (u8, u8, u8))> {
    let bytes = fs::read(path).ok()?;
    let raw = image::load_from_memory(&bytes).ok()?;
    let decoded = if raw.width() > 320 || raw.height() > 320 {
        raw.resize(320, 320, FilterType::Triangle).to_rgba8()
    } else {
        raw.to_rgba8()
    };
    let (w, h) = decoded.dimensions();
    let cover_buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(decoded.as_raw(), w, h);
    let cover_img = Image::from_rgba8(cover_buf);

    let tiny = image::imageops::resize(&decoded, 48, 48, FilterType::Triangle);
    let mut r_sum = 0u64;
    let mut g_sum = 0u64;
    let mut b_sum = 0u64;
    let mut cnt = 0u64;
    let mut blurred = blur(&tiny, 4.5);
    for px in blurred.pixels_mut() {
        r_sum += px[0] as u64;
        g_sum += px[1] as u64;
        b_sum += px[2] as u64;
        cnt += 1;
        px[0] = ((px[0] as f32) * 0.90).min(255.0) as u8;
        px[1] = ((px[1] as f32) * 0.84).min(255.0) as u8;
        px[2] = ((px[2] as f32) * 0.92).min(255.0) as u8;
        px[3] = 255;
    }
    let avg = if cnt > 0 {
        ((r_sum / cnt) as u8, (g_sum / cnt) as u8, (b_sum / cnt) as u8)
    } else {
        (244, 63, 94)
    };
    let (bw, bh) = blurred.dimensions();
    let bd_buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(blurred.as_raw(), bw, bh);
    let bd_img = Image::from_rgba8(bd_buf);
    Some((cover_img, bd_img, avg))
}

struct ImageCache {
    entries: HashMap<String, (u64, (Image, Image, (u8, u8, u8)))>,
    tick: u64,
    inflight: HashMap<String, Instant>,
}

impl ImageCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
            inflight: HashMap::new(),
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn is_inflight(&mut self, key: &str) -> bool {
        if let Some(ts) = self.inflight.get(key) {
            if ts.elapsed() < Duration::from_secs(15) {
                return true;
            }
            self.inflight.remove(key);
        }
        false
    }

    fn insert(&mut self, key: String, val: (Image, Image, (u8, u8, u8))) {
        if self.entries.len() >= 96 && !self.entries.contains_key(&key) {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (ts, _))| *ts)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        let ts = self.next_tick();
        self.entries.insert(key, (ts, val));
    }

    fn shrink_for_tray(&mut self, keep_keys: &HashSet<String>) {
        self.entries.retain(|k, _| keep_keys.contains(k));
        self.entries.shrink_to_fit();
        self.inflight.clear();
        self.inflight.shrink_to_fit();
    }

    fn touch(&mut self, key: &str) {
        let ts = self.next_tick();
        if let Some((slot_ts, _)) = self.entries.get_mut(key) {
            *slot_ts = ts;
        }
    }

    fn get(&self, key: &str) -> Option<&(Image, Image, (u8, u8, u8))> {
        self.entries.get(key).map(|(_, v)| v)
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.inflight.clear();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlaybackContext {
    Wave,
    Saved,
    HistoryListened,
    HistorySearch,
    Search,
    Artist,
    Album,
    Local,
}

struct AppState {
    db: Database,
    cache: DiskCache,
    rt: Arc<Runtime>,
    sources: SourceClient,
    fck_enabled: bool,
    fck_status: String,
    fck_busy: bool,
    fck_gen: Arc<AtomicU64>,
    yandex_token: String,
    play_gen: Arc<AtomicU64>,
    active_is_fck_replacement: bool,
    active_fck_url: Option<String>,
    fck_mirror_tried_for_current: bool,
    fck_failed_for_current: bool,
    mp3_fallback_tried_for_current: bool,
    pending_fallback_seek_ms: Option<u64>,
    audio: AudioEngine,
    images: ImageCache,
    tracks: HashMap<String, Track>,
    wave_keys: Vec<String>,
    wave_fetched_keys: HashSet<String>,
    wave_fetched_order: HashMap<String, usize>,
    history_playlist_keys: Vec<String>,
    search_result_keys: Vec<String>,
    playback_ctx: PlaybackContext,
    current_key: Option<String>,
    current_lyrics: LyricsPayload,
    lyrics_track_key: Option<String>,
    lyrics_model: Rc<VecModel<LyricLine>>,
    home_lyrics_model: Rc<VecModel<LyricLine>>,
    lyrics_loading: bool,
    lyrics_status: String,
    preview_lyrics_track_key: Option<String>,
    preview_lyrics: LyricsPayload,
    preview_lyrics_model: Rc<VecModel<LyricLine>>,
    preview_lyrics_loading: bool,
    preview_lyrics_status: String,
    preview_lyrics_gen: Arc<AtomicU64>,
    last_karaoke_active_idx: std::cell::Cell<Option<i32>>,
    last_karaoke_fill: std::cell::Cell<f32>,
    last_karaoke_now_ms: std::cell::Cell<u64>,
    lyrics_offset_ms: i64,
    lyrics_offset_pair: String,
    last_ui_offset_ms: std::cell::Cell<Option<i64>>,
    last_ui_time_secs: std::cell::Cell<i32>,
    last_ui_waveform_key: RefCell<String>,
    last_ui_waveform_len: std::cell::Cell<usize>,
    cached_cache_bytes: std::cell::Cell<u64>,
    cache_stats_dirty: std::cell::Cell<bool>,
    theme_previews_loaded: std::cell::Cell<bool>,
    current_vocal_env: Vec<f32>,
    waveform_gen: Arc<AtomicU64>,
    active_stream_buf: Option<Arc<StreamBuffer>>,
    prefetched_key: Option<String>,
    search_gen: Arc<AtomicU64>,
    wave_gen: Arc<AtomicU64>,
    lyrics_gen: Arc<AtomicU64>,
    is_playing: bool,
    is_buffering: bool,
    buffering_started_at: Option<Instant>,
    like_order: HashMap<String, (i32, i64, i64)>,
    saved_session_pinned: HashMap<String, (i32, i64, i64)>,
    is_shuffle: bool,
    is_repeat: bool,
    volume: f32,
    is_muted: bool,
    window_hidden: bool,
    window_focused: bool,
    pending_ui_dirty: bool,
    auth_gen: Arc<AtomicU64>,
    last_blocked_artist: Option<(String, Option<String>)>,
    active_page: i32,
    nav_history: Vec<i32>,
    nav_index: usize,
    search_query: String,
    searching: bool,
    search_error: String,
    wave_loading: bool,
    wave_error: String,
    wave_fresh: bool,
    wave_hide_liked: bool,
    wave_session_id: String,
    wave_session_seed: u64,
    wave_page: u32,
    wave_play_on_ready: bool,
    wave_refill_mode: bool,
    wave_topup_attempts: u8,
    wave_seen_prev: HashSet<String>,
    wave_played_keys: HashSet<String>,
    wave_played_pairs: HashSet<String>,
    genre_idx: usize,
    region_idx: usize,
    mood_idx: usize,
    active_wave_id: String,
    active_wave_title: String,
    last_disliked: Option<(String, Option<String>)>,
    media: Option<MediaSession>,
    last_elapsed_secs_before_switch: i32,
    local_count: i32,
    artist_page: ArtistPageData,
    artist_loading: bool,
    artist_error: String,
    album_page: AlbumPageData,
    album_loading: bool,
    album_error: String,
    artist_gen: Arc<AtomicU64>,
    album_gen: Arc<AtomicU64>,
    saved_limit: usize,
    history_limit: usize,
    search_limit: usize,
    local_limit: usize,
}

impl AppState {
    fn to_item(&self, t: &Track) -> TrackItem {
        let (disp, cover_spoofed) = self.sources.display_track(t);
        let img_key = if cover_spoofed {
            format!("fck_{}", t.key)
        } else {
            t.key.clone()
        };
        let img_entry = self.images.get(&img_key).or_else(|| self.images.get(&t.key));
        let (has_cover, cover, accent) = match img_entry {
            Some((cov, _, rgb)) => (true, cov.clone(), Color::from_rgb_u8(rgb.0, rgb.1, rgb.2)),
            None => (false, Image::default(), Color::from_rgb_u8(244, 63, 94)),
        };
        let artist_chips: Vec<ArtistChip> = split_artist_chips(&disp.artist, &disp.artist_id)
            .into_iter()
            .map(|(name, id, sep)| ArtistChip {
                name: SharedString::from(name),
                id: SharedString::from(id),
                sep: SharedString::from(sep),
            })
            .collect();
        TrackItem {
            key: SharedString::from(disp.key.as_str()),
            title: SharedString::from(disp.title.as_str()),
            artist: SharedString::from(disp.artist.as_str()),
            artists: ModelRc::new(VecModel::from(artist_chips)),
            duration: SharedString::from(if disp.duration_secs > 0 {
                format_time(disp.duration_secs)
            } else {
                "—:—".to_string()
            }),
            duration_secs: disp.duration_secs,
            source: SharedString::from(disp.source.as_str()),
            quality: SharedString::from(if disp.lossless {
                "FLAC".to_string()
            } else if disp.bitrate_kbps > 0 {
                format!("{} kbps", disp.bitrate_kbps)
            } else {
                String::new()
            }),
            cached: disp.cached,
            liked: disp.liked,
            disliked: disp.disliked,
            explicit: disp.explicit,
            fck_replaced: self.sources.is_fck_processed(t),
            genre: SharedString::from(disp.genre.as_str()),
            region: SharedString::from(disp.region.as_str()),
            album: SharedString::from(disp.album.as_str()),
            album_type: SharedString::from(disp.album_type.as_str()),
            label: SharedString::from(disp.label.as_str()),
            release_year: disp.release_year,
            artist_id: SharedString::from(disp.artist_id.as_str()),
            album_id: SharedString::from(disp.album_id.as_str()),
            local_path: SharedString::from(disp.local_path.as_deref().unwrap_or("")),
            codec: SharedString::from(disp.codec.as_str()),
            bitrate_kbps: disp.bitrate_kbps,
            has_cover,
            cover,
            cover_accent: accent,
        }
    }

    fn current_track(&self) -> Option<&Track> {
        self.current_key.as_deref().and_then(|k| self.tracks.get(k))
    }

    fn mark_wave_played(&mut self, key: &str) {
        if self.wave_played_keys.len() > 2500 {
            self.wave_played_keys.clear();
            self.wave_played_pairs.clear();
            self.wave_seen_prev.clear();
        }
        self.wave_played_keys.insert(key.to_string());
        self.wave_seen_prev.insert(key.to_string());
        if let Some(t) = self.tracks.get(key) {
            self.wave_played_pairs
                .insert(canonical_pair_key(&t.title, &t.artist));
        }
        let sid = self.wave_session_id.clone();
        self.db.record_wave_shown(&sid, &[key.to_string()]);
    }

    fn primary_artist_norm(s: &str) -> String {
        let low = s.to_lowercase();
        let mut head = low.as_str();
        for sep in [",", " feat.", " feat ", " ft.", " ft ", " & ", " x "] {
            if let Some(pos) = head.find(sep) {
                head = &head[..pos];
            }
        }
        normalize_text(head.trim())
    }

    fn remove_from_wave(&mut self, key: &str, disliked_artist: Option<&str>) {
        let cur = self.current_key.clone();
        let d_norms: HashSet<String> = disliked_artist
            .map(|a| artist_names_norm(a).into_iter().collect())
            .unwrap_or_default();
        self.wave_keys.retain(|k| {
            if k == key {
                return false;
            }
            if cur.as_deref() == Some(k.as_str()) {
                return true;
            }
            if !d_norms.is_empty() {
                if let Some(t) = self.tracks.get(k) {
                    if !t.liked
                        && artist_names_norm(&t.artist)
                            .iter()
                            .any(|n| d_norms.contains(n))
                    {
                        return false;
                    }
                }
            }
            true
        });
    }

    fn append_wave_candidates(&mut self, keys: Vec<String>) {
        if keys.is_empty() {
            return;
        }
        let mut existing_keys: HashSet<String> = self.wave_keys.iter().cloned().collect();
        let mut existing_pairs: HashSet<String> = self
            .wave_keys
            .iter()
            .filter_map(|k| self.tracks.get(k))
            .map(|t| canonical_pair_key(&t.title, &t.artist))
            .collect();
        let disliked_artists = self.db.disliked_artists();
        let blocked_artists = self.db.blocked_artists();
        let mut fresh: Vec<String> = Vec::new();
        for k in keys {
            if existing_keys.contains(&k) || self.wave_played_keys.contains(&k) {
                continue;
            }
            let Some(t) = self.tracks.get(&k) else {
                continue;
            };
            if t.disliked || !is_wave_track_allowed(t, &self.active_wave_id) {
                continue;
            }
            let art_norms = artist_names_norm(&t.artist);
            if art_norms.iter().any(|a| blocked_artists.contains(a)) {
                continue;
            }
            if !t.liked && art_norms.iter().any(|a| disliked_artists.contains(a)) {
                continue;
            }
            if self.wave_hide_liked && t.liked && self.active_wave_id != "forgotten" {
                continue;
            }
            let pk = canonical_pair_key(&t.title, &t.artist);
            if existing_pairs.contains(&pk) || self.wave_played_pairs.contains(&pk) {
                continue;
            }
            existing_keys.insert(k.clone());
            existing_pairs.insert(pk);
            fresh.push(k);
        }
        const ARTIST_GAP: usize = 5;
        let mut deferred: Vec<String> = Vec::new();
        for k in fresh {
            let a_norm = self
                .tracks
                .get(&k)
                .map(|t| Self::primary_artist_norm(&t.artist))
                .unwrap_or_default();
            let recent_clash = !a_norm.is_empty()
                && self.wave_keys.iter().rev().take(ARTIST_GAP).any(|prev_k| {
                    self.tracks
                        .get(prev_k)
                        .map(|pt| Self::primary_artist_norm(&pt.artist) == a_norm)
                        .unwrap_or(false)
                });
            if recent_clash {
                deferred.push(k);
            } else {
                self.wave_keys.push(k);
            }
        }
        self.wave_keys.extend(deferred);
    }

    fn rebuild_wave_ranking(&mut self) {
        let (artist_w, genre_w) = self.db.load_weights();
        let disliked_artists = self.db.disliked_artists();
        let blocked_artists = self.db.blocked_artists();
        let genre_filter = GENRES[self.genre_idx];
        let region_filter = REGIONS[self.region_idx];
        let only_fetched = self.active_wave_id != "forgotten" && !self.wave_fetched_keys.is_empty();

        let forgotten_order: HashMap<String, usize> = self
            .db
            .forgotten_liked_keys()
            .into_iter()
            .enumerate()
            .map(|(i, k)| (k, i))
            .collect();

        let mut best_all: HashMap<String, &Track> = HashMap::new();
        let mut best_unseen: HashMap<String, &Track> = HashMap::new();
        for t in self.tracks.values() {
            if t.source != "yandex" && t.source != "local" {
                continue;
            }
            if only_fetched && !self.wave_fetched_keys.contains(&t.key) {
                continue;
            }
            if t.disliked {
                continue;
            }
            if !is_wave_track_allowed(t, &self.active_wave_id) {
                continue;
            }
            let art_norms = artist_names_norm(&t.artist);
            if art_norms.iter().any(|a| blocked_artists.contains(a)) {
                continue;
            }
            if !t.liked && art_norms.iter().any(|a| disliked_artists.contains(a)) {
                continue;
            }
            if self.wave_hide_liked && t.liked && self.active_wave_id != "forgotten" {
                continue;
            }
            if self.active_wave_id == "forgotten" && !t.liked {
                continue;
            }
            if genre_filter != "Все жанры" && !t.genre.to_lowercase().contains(&genre_filter.to_lowercase()) {
                continue;
            }
            if region_filter == "Только RU" && t.region != "RU" {
                continue;
            }
            if region_filter == "Только EU" && t.region != "EU" && t.region != "GLOBAL" {
                continue;
            }
            let pk = canonical_pair_key(&t.title, &t.artist);
            match best_all.get(&pk) {
                Some(existing) if dedup_rank(existing) >= dedup_rank(t) => {}
                _ => {
                    best_all.insert(pk.clone(), t);
                }
            }
            let seen_or_played = self.wave_seen_prev.contains(&t.key)
                || self.wave_played_keys.contains(&t.key)
                || self.wave_played_pairs.contains(&pk);
            if !seen_or_played || self.active_wave_id == "forgotten" {
                match best_unseen.get(&pk) {
                    Some(existing) if dedup_rank(existing) >= dedup_rank(t) => {}
                    _ => {
                        best_unseen.insert(pk, t);
                    }
                }
            }
        }

        let pool = if best_unseen.len() >= 4 || best_all.is_empty() {
            best_unseen
        } else {
            best_all
        };

        let seed = self.wave_session_seed;
        let is_ru_wave = self.active_wave_id == "ru-top";
        let is_world_wave = self.active_wave_id == "world-top";
        let preserve_rotor_order = !self.wave_fetched_order.is_empty() && self.active_wave_id != "forgotten";
        let mut ranked: Vec<(f32, String)> = pool
            .into_values()
            .map(|t| {
                let mut score = if preserve_rotor_order {
                    if let Some(&pos) = self.wave_fetched_order.get(&t.key) {
                        1000.0 - (pos as f32) * 2.0
                    } else {
                        0.0
                    }
                } else {
                    (dedup_rank(t) as f32) * 0.001
                };
                if let Some(&aw) = artist_w.get(&normalize_text(&t.artist)) {
                    score += (aw * 0.8).clamp(-8.0, 6.0);
                }
                if let Some(&gw) = genre_w.get(&normalize_text(&t.genre)) {
                    score += (gw * 0.5).clamp(-4.0, 4.0);
                }
                if !preserve_rotor_order {
                    if t.liked {
                        score += 3.0;
                    }
                    if t.release_year >= 2024 {
                        score += 6.0;
                    } else if t.release_year >= 2021 {
                        score += 4.0;
                    } else if t.release_year >= 2016 {
                        score += 1.5;
                    } else if t.release_year > 0 && t.release_year < 2012 {
                        score -= 4.5;
                    }
                }
                let has_cyr = contains_cyrillic(&t.title) || contains_cyrillic(&t.artist);
                if is_ru_wave && has_cyr {
                    score += 3.5;
                }
                if is_world_wave && !has_cyr {
                    score += 5.0;
                }
                if self.active_wave_id == "forgotten" {
                    if let Some(&rank) = forgotten_order.get(&t.key) {
                        score += 100.0 - (rank as f32);
                    }
                }
                if !preserve_rotor_order {
                    let mut h = seed ^ 0x9E37_79B9_7F4A_7C15;
                    for b in t.key.bytes() {
                        h = h.wrapping_mul(6364136223846793005).wrapping_add(b as u64);
                    }
                    let jitter = ((h >> 40) as f32) / ((1u64 << 24) as f32);
                    score += jitter * 2.2;
                }
                (score, t.key.clone())
            })
            .collect();

        ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

        const ARTIST_GAP: usize = 6;
        let mut spaced: Vec<String> = Vec::with_capacity(ranked.len());
        let mut deferred: Vec<String> = Vec::new();
        for (_, k) in ranked {
            let a_norm = self
                .tracks
                .get(&k)
                .map(|t| Self::primary_artist_norm(&t.artist))
                .unwrap_or_default();
            let recent_clash = !a_norm.is_empty()
                && spaced.iter().rev().take(ARTIST_GAP).any(|prev_k| {
                    self.tracks
                        .get(prev_k)
                        .map(|pt| Self::primary_artist_norm(&pt.artist) == a_norm)
                        .unwrap_or(false)
                });
            if recent_clash {
                deferred.push(k);
            } else {
                spaced.push(k);
            }
        }
        spaced.extend(deferred);
        if self.playback_ctx == PlaybackContext::Wave {
            if let Some(ck) = self.current_key.clone() {
                let valid = self
                    .tracks
                    .get(&ck)
                    .map(|t| !t.disliked && is_valid_wave_duration(t.duration_secs))
                    .unwrap_or(false);
                if valid && !spaced.iter().any(|k| k == &ck) {
                    spaced.insert(0, ck);
                }
            }
        }
        self.wave_keys = spaced;
    }

    fn ensure_theme_previews_loaded(&self, ui: &MainWindow) {
        if self.theme_previews_loaded.get() {
            return;
        }
        self.theme_previews_loaded.set(true);
        ui.set_theme_preview_bonbon(decode_embedded_image(THEME_BONBON_WEBP));
        ui.set_theme_preview_sugar(decode_embedded_image(THEME_SUGAR_WEBP));
        ui.set_theme_preview_night(decode_embedded_image(THEME_NIGHT_WEBP));
        ui.set_theme_preview_carbon(decode_embedded_image(THEME_CARBON_WEBP));
        ui.set_theme_preview_midnight(decode_embedded_image(THEME_MIDNIGHT_WEBP));
    }

    fn refresh_cache_ui(&self, ui: &MainWindow) {
        if self.cache_stats_dirty.get() {
            self.cached_cache_bytes.set(self.cache.total_bytes(&self.db));
            self.cache_stats_dirty.set(false);
        }
        let used = self.cached_cache_bytes.get();
        let limit_gb = self.cache.limit_gb();
        let limit_bytes = self.cache.limit_bytes().max(1);
        let enabled = self.cache.is_enabled();
        let ratio = (used as f64 / limit_bytes as f64).clamp(0.0, 1.0) as f32;
        ui.set_cache_enabled(enabled);
        ui.set_cache_limit_gb(limit_gb as i32);
        ui.set_cache_fill_ratio(if enabled { ratio } else { 0.0 });
        ui.set_cache_usage_label(SharedString::from(if enabled {
            format!("{} / {},00 ГБ", format_gb(used), limit_gb)
        } else {
            format!("Выключен · {}", format_gb(used))
        }));
    }

    fn sorted_liked_tracks(&self) -> Vec<&Track> {
        let on_saved = self.active_page == 3;
        let mut liked: Vec<&Track> = self
            .tracks
            .values()
            .filter(|t| (t.liked && !t.disliked) || (on_saved && self.saved_session_pinned.contains_key(&t.key)))
            .collect();
        liked.sort_by(|a, b| {
            let (ora, oa, ta) = self
                .like_order
                .get(&a.key)
                .or_else(|| self.saved_session_pinned.get(&a.key))
                .copied()
                .unwrap_or((0, 0, 0));
            let (orb, ob, tb) = self
                .like_order
                .get(&b.key)
                .or_else(|| self.saved_session_pinned.get(&b.key))
                .copied()
                .unwrap_or((0, 0, 0));
            match ora.cmp(&orb) {
                std::cmp::Ordering::Equal => {
                    if ora == 0 {
                        (tb, ob).cmp(&(ta, oa)).then_with(|| a.title.cmp(&b.title))
                    } else {
                        (oa == 0, oa, ta)
                            .cmp(&(ob == 0, ob, tb))
                            .then_with(|| a.title.cmp(&b.title))
                    }
                }
                ord => ord,
            }
        });
        liked
    }

    fn clear_lyrics_preview_state(&mut self) {
        self.preview_lyrics_track_key = None;
        self.preview_lyrics = LyricsPayload::default();
        self.preview_lyrics_loading = false;
        self.preview_lyrics_status.clear();
        self.preview_lyrics_gen.fetch_add(1, Ordering::SeqCst);
        update_lyric_vec_model(&self.preview_lyrics_model, Vec::new());
    }

    fn format_lyrics_offset(ms: i64) -> String {
        if ms == 0 {
            return "0.00 с".to_string();
        }
        let sign = if ms > 0 { "+" } else { "−" };
        let abs = ms.unsigned_abs();
        format!("{}{}.{:02} с", sign, abs / 1000, (abs % 1000) / 10)
    }

    fn sync_offset_ui(&self, ui: &MainWindow) {
        if self.last_ui_offset_ms.get() == Some(self.lyrics_offset_ms) {
            return;
        }
        self.last_ui_offset_ms.set(Some(self.lyrics_offset_ms));
        ui.set_lyrics_offset_label(SharedString::from(Self::format_lyrics_offset(self.lyrics_offset_ms)));
        ui.set_lyrics_offset_nonzero(self.lyrics_offset_ms != 0);
    }

    fn compute_line_fill(&self, entry: &LyricEntry, now_ms: u64, active_idx: i32, reduced: bool) -> f32 {
        if reduced {
            return 1.0;
        }
        let env_opt = (!self.current_vocal_env.is_empty()).then_some(self.current_vocal_env.as_slice());
        let raw_fill = if !entry.words.is_empty() {
            entry.fill_at(now_ms)
        } else {
            entry.fill_at_with_vocal(now_ms, env_opt, audio::VOCAL_ENV_STEP_MS)
        };
        let prev_now = self.last_karaoke_now_ms.get();
        let same_line = self.last_karaoke_active_idx.get() == Some(active_idx);
        let fill = if same_line && now_ms >= prev_now && now_ms.saturating_sub(prev_now) < 600 {
            raw_fill.max(self.last_karaoke_fill.get())
        } else {
            raw_fill
        };
        fill.clamp(0.0, 1.0)
    }

    fn sync_lyrics_models(&self, ui: &MainWindow, update_plain: bool) {
        let now_ms = (self.audio.position_ms() as i64 - self.lyrics_offset_ms).max(0) as u64;
        self.sync_offset_ui(ui);
        let reduced = ui.global::<Theme>().get_reduced_motion();
        let mut out_active_idx = 0i32;
        if !update_plain && self.current_lyrics.has_synced {
            let lines = &self.current_lyrics.lines;
            if lines.is_empty() {
                ui.set_karaoke_gap_active(false);
                return;
            }
            let active_key: i32 = if now_ms < lines[0].start_ms {
                -1
            } else {
                lines
                    .partition_point(|e| e.start_ms <= now_ms)
                    .saturating_sub(1) as i32
            };
            out_active_idx = active_key.max(0);
            let gap_active = !reduced
                && (active_key < 0
                    || (active_key as usize + 1 < lines.len()
                        && lines[active_key as usize + 1]
                            .start_ms
                            .saturating_sub(lines[active_key as usize].end_ms)
                            >= 4000
                        && now_ms >= lines[active_key as usize].end_ms));
            ui.set_karaoke_gap_active(gap_active);
            let model_len = slint::Model::row_count(self.lyrics_model.as_ref());
            if model_len == lines.len() && self.last_karaoke_active_idx.get() == Some(active_key) {
                if active_key >= 0 {
                    let active_idx = active_key as usize;
                    let fill = self.compute_line_fill(&lines[active_idx], now_ms, active_key, reduced);
                    self.last_karaoke_fill.set(fill);
                    self.last_karaoke_now_ms.set(now_ms);
                    if let Some(mut old) = slint::Model::row_data(self.lyrics_model.as_ref(), active_idx) {
                        if (old.fill - fill).abs() > 0.002 || old.state != 0 {
                            old.state = 0;
                            old.fill = fill;
                            slint::Model::set_row_data(self.lyrics_model.as_ref(), active_idx, old);
                        }
                    }
                    let total = lines.len();
                    let win_start = active_idx.saturating_sub(4);
                    let win_end = (win_start + 9).min(total);
                    let win_start = win_end.saturating_sub(9);
                    let home_idx = active_idx - win_start;
                    if let Some(mut old_h) = slint::Model::row_data(self.home_lyrics_model.as_ref(), home_idx) {
                        if (old_h.fill - fill).abs() > 0.002 || old_h.state != 0 {
                            old_h.state = 0;
                            old_h.fill = fill;
                            slint::Model::set_row_data(self.home_lyrics_model.as_ref(), home_idx, old_h);
                        }
                    }
                }
                ui.set_active_lyric_index(out_active_idx);
                if self.preview_lyrics_track_key.is_none() {
                    ui.set_fs_active_lyric_index(out_active_idx);
                }
                return;
            }
        }
        let (synced, home_synced) = if self.current_lyrics.has_synced {
            let lines = &self.current_lyrics.lines;
            let active_key: i32 = if lines.is_empty() || now_ms < lines[0].start_ms {
                -1
            } else {
                lines
                    .partition_point(|e| e.start_ms <= now_ms)
                    .saturating_sub(1) as i32
            };
            let scroll_idx = active_key.max(0) as usize;
            let gap_active = !reduced
                && !lines.is_empty()
                && (active_key < 0
                    || (active_key as usize + 1 < lines.len()
                        && lines[active_key as usize + 1]
                            .start_ms
                            .saturating_sub(lines[active_key as usize].end_ms)
                            >= 4000
                        && now_ms >= lines[active_key as usize].end_ms));
            ui.set_karaoke_gap_active(gap_active);
            let active_fill = if active_key >= 0 {
                lines
                    .get(active_key as usize)
                    .map(|e| self.compute_line_fill(e, now_ms, active_key, reduced))
                    .unwrap_or(0.0)
            } else {
                0.0
            };
            self.last_karaoke_active_idx.set(Some(active_key));
            self.last_karaoke_fill.set(active_fill);
            self.last_karaoke_now_ms.set(now_ms);
            out_active_idx = active_key.max(0);
            let all: Vec<LyricLine> = lines
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let ii = i as i32;
                    let fill = if active_key >= 0 && ii < active_key {
                        1.0
                    } else if active_key >= 0 && ii == active_key {
                        active_fill
                    } else {
                        0.0
                    };
                    let diff = ii - active_key;
                    let state = match diff {
                        d if d <= -2 => -2,
                        -1 => -1,
                        0 => 0,
                        1 => 1,
                        _ => 2,
                    };
                    LyricLine {
                        time_secs: (e.start_ms / 1000) as i32,
                        time_label: SharedString::from(format_time((e.start_ms / 1000) as i32)),
                        text: SharedString::from(e.text.as_str()),
                        state,
                        fill,
                        has_word_sync: !e.words.is_empty(),
                    }
                })
                .collect();
            let total = all.len();
            let win_start = scroll_idx.saturating_sub(4);
            let win_end = (win_start + 9).min(total);
            let win_start = win_end.saturating_sub(9);
            let home_win = all[win_start..win_end].to_vec();
            (all, home_win)
        } else {
            self.last_karaoke_active_idx.set(None);
            self.last_karaoke_fill.set(0.0);
            ui.set_karaoke_gap_active(false);
            (Vec::new(), Vec::new())
        };

        update_lyric_vec_model(&self.lyrics_model, synced);
        update_lyric_vec_model(&self.home_lyrics_model, home_synced);
        ui.set_active_lyric_index(out_active_idx);
        if self.preview_lyrics_track_key.is_none() {
            ui.set_fs_active_lyric_index(out_active_idx);
        }

        if update_plain {
            let plain: Vec<SharedString> = self
                .current_lyrics
                .plain_lines
                .iter()
                .map(|s| SharedString::from(s.as_str()))
                .collect();
            let plain_model = ModelRc::new(VecModel::from(plain));
            ui.set_plain_lyrics(plain_model.clone());
            let want_pv = self.preview_lyrics_track_key.is_some();
            let was_pv = ui.get_fs_is_preview();
            if want_pv {
                let pv_lines: Vec<LyricLine> = if self.preview_lyrics.has_synced {
                    self.preview_lyrics
                        .lines
                        .iter()
                        .map(|e| LyricLine {
                            time_secs: (e.start_ms / 1000) as i32,
                            time_label: SharedString::from(format_time((e.start_ms / 1000) as i32)),
                            text: SharedString::from(e.text.as_str()),
                            state: -1,
                            fill: 0.0,
                            has_word_sync: !e.words.is_empty(),
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                update_lyric_vec_model(&self.preview_lyrics_model, pv_lines);
                if !was_pv {
                    ui.set_fs_lyrics(ModelRc::from(self.preview_lyrics_model.clone()));
                }
                ui.set_fs_active_lyric_index(0);
                let pv_plain: Vec<SharedString> = self
                    .preview_lyrics
                    .plain_lines
                    .iter()
                    .map(|s| SharedString::from(s.as_str()))
                    .collect();
                ui.set_fs_plain_lyrics(ModelRc::new(VecModel::from(pv_plain)));
            } else {
                if was_pv {
                    ui.set_fs_lyrics(ModelRc::from(self.lyrics_model.clone()));
                }
                ui.set_fs_plain_lyrics(plain_model);
            }
        }
    }

    fn refresh_ui(&self, ui: &MainWindow) {
        if let Some(cur) = self.current_track() {
            ui.set_has_current_track(true);
            ui.set_current_track(self.to_item(cur));
            let (disp, cover_spoofed) = self.sources.display_track(cur);
            let bd_key = if cover_spoofed {
                format!("fck_{}", cur.key)
            } else {
                cur.key.clone()
            };
            if let Some((_, bd, _)) = self.images.get(&bd_key).or_else(|| self.images.get(&cur.key)) {
                ui.set_has_backdrop(true);
                ui.set_backdrop_image(bd.clone());
            } else {
                ui.set_has_backdrop(false);
            }
            let _ = disp;
            let wf_len = cur.waveform_48.len();
            if self.last_ui_waveform_key.borrow().as_str() != cur.key.as_str()
                || self.last_ui_waveform_len.get() != wf_len
            {
                let (wf48, wf76) = if cur.waveform_48.is_empty() {
                    (preview_waveform(&cur.key, 48), preview_waveform(&cur.key, 76))
                } else {
                    (
                        resample_waveform(&cur.waveform_48, 48),
                        resample_waveform(&cur.waveform_48, 76),
                    )
                };
                ui.set_waveform_bars(ModelRc::new(VecModel::from(wf48)));
                ui.set_bar_waveform_bars(ModelRc::new(VecModel::from(wf76)));
                *self.last_ui_waveform_key.borrow_mut() = cur.key.clone();
                self.last_ui_waveform_len.set(wf_len);
            }
            let dur_ms = (cur.duration_secs.max(1) as u64) * 1000;
            let pos_ms = self.audio.position_ms();
            ui.set_progress((pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0));
            let pos_s = (pos_ms / 1000) as i32;
            if self.last_ui_time_secs.get() != pos_s {
                self.last_ui_time_secs.set(pos_s);
                ui.set_current_time(SharedString::from(format_time(pos_s)));
            }
        } else {
            ui.set_has_current_track(false);
            ui.set_has_backdrop(false);
            if !self.last_ui_waveform_key.borrow().is_empty() {
                ui.set_waveform_bars(ModelRc::new(VecModel::from(vec![0.24f32; 48])));
                ui.set_bar_waveform_bars(ModelRc::new(VecModel::from(vec![0.24f32; 76])));
                self.last_ui_waveform_key.borrow_mut().clear();
                self.last_ui_waveform_len.set(0);
            }
            ui.set_progress(0.0);
            if self.last_ui_time_secs.get() != 0 {
                self.last_ui_time_secs.set(0);
                ui.set_current_time(SharedString::from("0:00"));
            }
        }

        ui.set_is_playing(self.is_playing);
        ui.set_is_buffering(self.is_buffering);
        ui.set_is_shuffle(self.is_shuffle);
        ui.set_is_repeat(self.is_repeat);
        ui.set_volume(self.volume);
        ui.set_is_muted(self.is_muted);
        ui.set_active_page(self.active_page);
        ui.set_wave_loading(self.wave_loading);
        ui.set_wave_error(SharedString::from(self.wave_error.as_str()));
        ui.set_searching(self.searching);
        ui.set_search_error(SharedString::from(self.search_error.as_str()));
        ui.set_lyrics_loading(self.lyrics_loading);
        ui.set_lyrics_status(SharedString::from(self.lyrics_status.as_str()));
        ui.set_wave_fresh(self.wave_fresh);
        ui.set_wave_hide_liked(self.wave_hide_liked);
        ui.set_wave_genre_label(SharedString::from(GENRES[self.genre_idx]));
        ui.set_wave_region_label(SharedString::from(REGIONS[self.region_idx]));
        ui.set_wave_mood_label(SharedString::from(MOODS[self.mood_idx]));
        ui.set_active_wave_id(SharedString::from(self.active_wave_id.as_str()));
        ui.set_active_wave_title(SharedString::from(self.active_wave_title.as_str()));
        ui.set_local_tracks_count(self.local_count);
        ui.set_fck_enabled(self.fck_enabled);
        ui.set_fck_status(SharedString::from(self.fck_status.as_str()));
        ui.set_fck_busy(self.fck_busy);
        self.refresh_cache_ui(ui);

        let cur_wave_pos = self
            .current_key
            .as_deref()
            .and_then(|c| self.wave_keys.iter().position(|k| k == c))
            .unwrap_or(0);
        let win_start = cur_wave_pos.saturating_sub(1);
        let wave_items: Vec<TrackItem> = (0..5)
            .filter_map(|offset| {
                if self.wave_keys.is_empty() {
                    None
                } else {
                    let idx = (win_start + offset) % self.wave_keys.len();
                    self.tracks.get(&self.wave_keys[idx])
                }
            })
            .take(self.wave_keys.len().min(5))
            .map(|t| self.to_item(t))
            .collect();
        ui.set_wave_tracks(ModelRc::new(VecModel::from(wave_items)));

        let ctx_raw = self.active_playlist_keys();
        let ctx_raw_len = ctx_raw.len();
        let ctx_keys = if ctx_raw.len() <= 1 && !self.wave_keys.is_empty() {
            self.wave_keys.clone()
        } else if ctx_raw.is_empty() {
            self.wave_keys.clone()
        } else {
            ctx_raw
        };
        let cur_ctx_pos = self
            .current_key
            .as_deref()
            .and_then(|ck| ctx_keys.iter().position(|k| k == ck))
            .unwrap_or(0);
        let ctx_label = match self.playback_ctx {
            PlaybackContext::Wave => String::new(),
            PlaybackContext::Saved => "Мне нравится".to_string(),
            PlaybackContext::Album => {
                if self.album_page.tracks.len() <= 1 {
                    String::new()
                } else if !self.album_page.title.is_empty() {
                    format!("Альбом · {}", self.album_page.title)
                } else {
                    "Альбом".to_string()
                }
            }
            PlaybackContext::Artist => {
                if !self.artist_page.name.is_empty() {
                    format!("Артист · {}", self.artist_page.name)
                } else {
                    "Артист".to_string()
                }
            }
            PlaybackContext::Local => "Локальные песни".to_string(),
            PlaybackContext::HistoryListened | PlaybackContext::HistorySearch => "История".to_string(),
            PlaybackContext::Search => "Из поиска".to_string(),
        };
        ui.set_playback_ctx_label(SharedString::from(ctx_label.as_str()));
        let is_wave_ctx = self.playback_ctx == PlaybackContext::Wave
            || ctx_raw_len <= 1;
        let mut seen_upcoming_pairs: HashSet<String> = HashSet::new();
        if let Some(cur_t) = self.current_track() {
            seen_upcoming_pairs.insert(canonical_pair_key(&cur_t.title, &cur_t.artist));
        }
        let upcoming_items: Vec<TrackItem> = (1..=64)
            .filter_map(|offset| {
                if ctx_keys.len() <= 1 {
                    return None;
                }
                let idx = if is_wave_ctx {
                    let next = cur_ctx_pos + offset;
                    if next >= ctx_keys.len() {
                        return None;
                    }
                    next
                } else {
                    if offset >= ctx_keys.len() {
                        return None;
                    }
                    (cur_ctx_pos + offset) % ctx_keys.len()
                };
                let k = &ctx_keys[idx];
                if Some(k.as_str()) == self.current_key.as_deref() {
                    return None;
                }
                let t = self.tracks.get(k)?;
                let pk = canonical_pair_key(&t.title, &t.artist);
                if !seen_upcoming_pairs.insert(pk) {
                    return None;
                }
                Some(t)
            })
            .take(6)
            .map(|t| self.to_item(t))
            .collect();
        ui.set_upcoming_tracks(ModelRc::new(VecModel::from(upcoming_items)));

        let liked_all = self.sorted_liked_tracks();
        let total_liked = liked_all.len();
        let shown_liked: Vec<TrackItem> = liked_all
            .into_iter()
            .take(self.saved_limit)
            .map(|t| self.to_item(t))
            .collect();
        let chunks: Vec<SavedChunk> = chunk_saved_tracks(shown_liked, 8)
            .into_iter()
            .map(|(left, right)| SavedChunk {
                left: ModelRc::new(VecModel::from(left)),
                right: ModelRc::new(VecModel::from(right)),
            })
            .collect();
        ui.set_saved_chunks(ModelRc::new(VecModel::from(chunks)));
        ui.set_liked_total_count(total_liked as i32);
        ui.set_saved_has_more(total_liked > self.saved_limit);

        let mut disliked_items: Vec<TrackItem> = self
            .tracks
            .values()
            .filter(|t| t.disliked)
            .map(|t| self.to_item(t))
            .collect();
        disliked_items.sort_by(|a, b| a.title.cmp(&b.title));
        ui.set_disliked_tracks(ModelRc::new(VecModel::from(disliked_items)));
        let blocked_items: Vec<SharedString> = self
            .db
            .blocked_artists_list()
            .into_iter()
            .map(SharedString::from)
            .collect();
        ui.set_blocked_artists(ModelRc::new(VecModel::from(blocked_items)));

        let search_all: Vec<&Track> = self
            .search_result_keys
            .iter()
            .filter_map(|k| self.tracks.get(k))
            .filter(|t| !t.disliked)
            .collect();
        let total_search = search_all.len();
        let search_items: Vec<TrackItem> = search_all
            .into_iter()
            .take(self.search_limit)
            .map(|t| self.to_item(t))
            .collect();
        ui.set_search_results(ModelRc::new(VecModel::from(search_items)));
        ui.set_search_has_more(total_search > self.search_limit);

        let listened_keys = self.db.recent_listened_keys(100);
        let total_hist = listened_keys.len();
        let listened_items: Vec<TrackItem> = listened_keys
            .into_iter()
            .take(self.history_limit)
            .filter_map(|k| self.tracks.get(&k))
            .map(|t| self.to_item(t))
            .collect();
        ui.set_history_listened(ModelRc::new(VecModel::from(listened_items)));
        ui.set_history_has_more(total_hist > self.history_limit);

        let query_items: Vec<SharedString> = self
            .db
            .recent_search_queries(12)
            .into_iter()
            .map(SharedString::from)
            .collect();
        ui.set_history_queries(ModelRc::new(VecModel::from(query_items)));

        let search_played_items: Vec<TrackItem> = self
            .db
            .recent_search_played_keys(100)
            .into_iter()
            .take(self.history_limit)
            .filter_map(|k| self.tracks.get(&k))
            .map(|t| self.to_item(t))
            .collect();
        ui.set_history_search_played(ModelRc::new(VecModel::from(search_played_items)));

        let mut local_all: Vec<&Track> = self
            .tracks
            .values()
            .filter(|t| t.local_path.is_some())
            .collect();
        local_all.sort_by(|a, b| a.title.cmp(&b.title));
        let total_local = local_all.len();
        let local_items: Vec<TrackItem> = local_all
            .into_iter()
            .take(self.local_limit)
            .map(|t| self.to_item(t))
            .collect();
        ui.set_local_tracks(ModelRc::new(VecModel::from(local_items)));
        ui.set_local_has_more(total_local > self.local_limit);

        self.sync_lyrics_models(ui, true);
        if let Some(pt) = self
            .preview_lyrics_track_key
            .as_deref()
            .and_then(|pk| self.tracks.get(pk))
        {
            ui.set_fs_is_preview(true);
            ui.set_fs_track(self.to_item(pt));
            let (_disp, cover_spoofed) = self.sources.display_track(pt);
            let bd_key = if cover_spoofed {
                format!("fck_{}", pt.key)
            } else {
                pt.key.clone()
            };
            if let Some((_, bd, _)) = self.images.get(&bd_key).or_else(|| self.images.get(&pt.key)) {
                ui.set_fs_has_backdrop(true);
                ui.set_fs_backdrop_image(bd.clone());
            } else {
                ui.set_fs_has_backdrop(false);
            }
            let pwf = if pt.waveform_48.is_empty() {
                preview_waveform(&pt.key, 48)
            } else {
                resample_waveform(&pt.waveform_48, 48)
            };
            ui.set_fs_waveform_bars(ModelRc::new(VecModel::from(pwf)));
            ui.set_fs_lyrics_loading(self.preview_lyrics_loading);
            ui.set_fs_lyrics_status(SharedString::from(self.preview_lyrics_status.as_str()));
        } else {
            ui.set_fs_is_preview(false);
            ui.set_fs_track(ui.get_current_track());
            ui.set_fs_has_backdrop(ui.get_has_backdrop());
            ui.set_fs_backdrop_image(ui.get_backdrop_image());
            ui.set_fs_waveform_bars(ui.get_waveform_bars());
            ui.set_fs_lyrics_loading(self.lyrics_loading);
            ui.set_fs_lyrics_status(SharedString::from(self.lyrics_status.as_str()));
        }

        ui.set_artist_view_name(SharedString::from(self.artist_page.name.as_str()));
        ui.set_artist_view_genre(SharedString::from(self.artist_page.genre.as_str()));
        ui.set_artist_view_listeners(SharedString::from(format_monthly_listeners(
            self.artist_page.monthly_listeners,
        )));
        ui.set_artist_view_loading(self.artist_loading);
        ui.set_artist_view_error(SharedString::from(self.artist_error.as_str()));
        let art_ck = format!("art_{}", self.artist_page.artist_id);
        let art_hq_ck = format!("art_hq_{}", self.artist_page.artist_id);
        if let Some((cov_hq, _, _)) = self.images.get(&art_hq_ck) {
            ui.set_artist_view_has_cover_hq(true);
            ui.set_artist_view_cover_hq(cov_hq.clone());
        } else {
            ui.set_artist_view_has_cover_hq(false);
        }
        if let Some((cov, _, _)) = self.images.get(&art_ck) {
            ui.set_artist_view_has_cover(true);
            ui.set_artist_view_cover(cov.clone());
        } else if let Some(first_k) = self.artist_page.top_tracks.first().map(|t| &t.key) {
            if let Some((cov, _, _)) = self.images.get(first_k) {
                ui.set_artist_view_has_cover(true);
                ui.set_artist_view_cover(cov.clone());
            } else {
                ui.set_artist_view_has_cover(false);
            }
        } else {
            ui.set_artist_view_has_cover(false);
        }
        let artist_items: Vec<TrackItem> = self
            .artist_page
            .top_tracks
            .iter()
            .map(|t| self.to_item(t))
            .collect();
        ui.set_artist_view_tracks(ModelRc::new(VecModel::from(artist_items)));
        let rel_items: Vec<ReleaseItem> = self
            .artist_page
            .releases
            .iter()
            .map(|r| {
                let rk = format!("rel_{}", r.album_id);
                let (hc, cv) = match self.images.get(&rk) {
                    Some((img, _, _)) => (true, img.clone()),
                    None => (false, Image::default()),
                };
                ReleaseItem {
                    album_id: SharedString::from(r.album_id.as_str()),
                    title: SharedString::from(r.title.as_str()),
                    artist: SharedString::from(r.artist.as_str()),
                    artist_id: SharedString::from(r.artist_id.as_str()),
                    release_type: SharedString::from(r.release_type.as_str()),
                    year: r.year,
                    track_count: r.track_count,
                    label: SharedString::from(r.label.as_str()),
                    has_cover: hc,
                    cover: cv,
                }
            })
            .collect();
        ui.set_artist_view_releases(ModelRc::new(VecModel::from(rel_items)));

        ui.set_album_view_title(SharedString::from(self.album_page.title.as_str()));
        ui.set_album_view_artist(SharedString::from(self.album_page.artist.as_str()));
        ui.set_album_view_artist_id(SharedString::from(self.album_page.artist_id.as_str()));
        let alb_chips: Vec<ArtistChip> = models::split_artist_chips(
            self.album_page.artist.as_str(),
            self.album_page.artist_id.as_str(),
        )
        .into_iter()
        .map(|(name, id, sep)| ArtistChip {
            name: SharedString::from(name),
            id: SharedString::from(id),
            sep: SharedString::from(sep),
        })
        .collect();
        ui.set_album_view_artists(ModelRc::new(VecModel::from(alb_chips)));
        ui.set_album_view_type(SharedString::from(self.album_page.release_type.as_str()));
        ui.set_album_view_year(self.album_page.year);
        ui.set_album_view_track_count(self.album_page.track_count);
        ui.set_album_view_label(SharedString::from(self.album_page.label.as_str()));
        ui.set_album_view_genre(SharedString::from(self.album_page.genre.as_str()));
        ui.set_album_view_loading(self.album_loading);
        ui.set_album_view_error(SharedString::from(self.album_error.as_str()));
        let alb_ck = format!("rel_{}", self.album_page.album_id);
        if let Some((cov, _, _)) = self.images.get(&alb_ck) {
            ui.set_album_view_has_cover(true);
            ui.set_album_view_cover(cov.clone());
        } else {
            ui.set_album_view_has_cover(false);
        }
        let alb_items: Vec<TrackItem> = self
            .album_page
            .tracks
            .iter()
            .map(|t| self.to_item(t))
            .collect();
        ui.set_album_view_tracks(ModelRc::new(VecModel::from(alb_items)));
    }

    fn navigate_to(&mut self, page: i32) {
        if self.active_page == page {
            return;
        }
        if self.active_page == 3 && page != 3 {
            self.saved_session_pinned.clear();
        }
        self.active_page = page;
        if self.nav_index + 1 < self.nav_history.len() {
            self.nav_history.truncate(self.nav_index + 1);
        }
        self.nav_history.push(page);
        self.nav_index = self.nav_history.len() - 1;
    }

    fn queue_cover_key(&mut self, key: String, url: String, out: &mut Vec<(String, String)>) {
        if key.is_empty() || self.images.get(&key).is_some() || self.images.is_inflight(&key) {
            return;
        }
        let cached_path = self.cache.cover_path(&key);
        if cached_path.exists() {
            if let Some(loaded) = load_image_from_path(&cached_path) {
                self.images.insert(key, loaded);
                return;
            }
            let _ = fs::remove_file(&cached_path);
        }
        if !url.is_empty() {
            self.images.inflight.insert(key.clone(), Instant::now());
            out.push((key, url));
        }
    }

    fn ensure_covers_loaded(&mut self, ui_weak: slint::Weak<MainWindow>, st_arc: &Rc<RefCell<AppState>>) {
        let mut to_fetch = Vec::new();
        let mut candidates: Vec<(String, String)> = Vec::new();

        let ctx_raw = self.active_playlist_keys();
        let ctx_keys = if ctx_raw.len() <= 1 && !self.wave_keys.is_empty() {
            self.wave_keys.clone()
        } else if ctx_raw.is_empty() {
            self.wave_keys.clone()
        } else {
            ctx_raw
        };
        let cur_ctx_pos = self
            .current_key
            .as_deref()
            .and_then(|ck| ctx_keys.iter().position(|k| k == ck))
            .unwrap_or(0);
        let queue_keys: Vec<String> = (1..=24)
            .filter_map(|offset| {
                if ctx_keys.len() <= 1 || offset >= ctx_keys.len() {
                    None
                } else {
                    Some(ctx_keys[(cur_ctx_pos + offset) % ctx_keys.len()].clone())
                }
            })
            .collect();

        let base_keys: Vec<String> = self
            .current_key
            .iter()
            .cloned()
            .chain(self.preview_lyrics_track_key.iter().cloned())
            .chain(queue_keys)
            .chain(self.wave_keys.iter().take(20).cloned())
            .chain(self.search_result_keys.iter().take(36).cloned())
            .collect();
        for key in base_keys {
            if let Some(t) = self.tracks.get(&key) {
                let (disp, spoofed) = self.sources.display_track(t);
                candidates.push((key.clone(), t.artwork_url.clone()));
                if spoofed && !disp.artwork_url.is_empty() {
                    candidates.push((format!("fck_{}", key), disp.artwork_url));
                }
            }
        }

        match self.active_page {
            2 => {
                for key in self
                    .db
                    .recent_listened_keys(40)
                    .into_iter()
                    .chain(self.db.recent_search_played_keys(40))
                {
                    if let Some(t) = self.tracks.get(&key) {
                        let (disp, spoofed) = self.sources.display_track(t);
                        candidates.push((key.clone(), t.artwork_url.clone()));
                        if spoofed && !disp.artwork_url.is_empty() {
                            candidates.push((format!("fck_{}", key), disp.artwork_url));
                        }
                    }
                }
            }
            3 => {
                let liked: Vec<Track> = self
                    .sorted_liked_tracks()
                    .into_iter()
                    .take(60)
                    .cloned()
                    .collect();
                for t in liked {
                    let (disp, spoofed) = self.sources.display_track(&t);
                    candidates.push((t.key.clone(), t.artwork_url.clone()));
                    if spoofed && !disp.artwork_url.is_empty() {
                        candidates.push((format!("fck_{}", t.key), disp.artwork_url));
                    }
                }
            }
            4 => {
                let disliked: Vec<Track> = self
                    .tracks
                    .values()
                    .filter(|t| t.disliked)
                    .take(40)
                    .cloned()
                    .collect();
                for t in disliked {
                    candidates.push((t.key, t.artwork_url));
                }
            }
            7 => {
                if !self.artist_page.artist_id.is_empty() && !self.artist_page.cover_url.is_empty() {
                    candidates.push((
                        format!("art_{}", self.artist_page.artist_id),
                        self.artist_page.cover_url.clone(),
                    ));
                }
                let t_list: Vec<Track> = self.artist_page.top_tracks.iter().take(50).cloned().collect();
                for t in t_list {
                    let (disp, spoofed) = self.sources.display_track(&t);
                    candidates.push((t.key.clone(), t.artwork_url.clone()));
                    if spoofed && !disp.artwork_url.is_empty() {
                        candidates.push((format!("fck_{}", t.key), disp.artwork_url));
                    }
                }
                let r_list: Vec<(String, String)> = self
                    .artist_page
                    .releases
                    .iter()
                    .take(40)
                    .map(|r| (format!("rel_{}", r.album_id), r.artwork_url.clone()))
                    .collect();
                candidates.extend(r_list);
            }
            8 => {
                if !self.album_page.album_id.is_empty() && !self.album_page.artwork_url.is_empty() {
                    candidates.push((
                        format!("rel_{}", self.album_page.album_id),
                        self.album_page.artwork_url.clone(),
                    ));
                }
                let t_list: Vec<Track> = self.album_page.tracks.iter().take(60).cloned().collect();
                for t in t_list {
                    let (disp, spoofed) = self.sources.display_track(&t);
                    candidates.push((t.key.clone(), t.artwork_url.clone()));
                    if spoofed && !disp.artwork_url.is_empty() {
                        candidates.push((format!("fck_{}", t.key), disp.artwork_url));
                    }
                }
            }
            9 => {
                let loc: Vec<Track> = self
                    .tracks
                    .values()
                    .filter(|t| t.local_path.is_some())
                    .take(60)
                    .cloned()
                    .collect();
                for t in loc {
                    candidates.push((t.key, t.artwork_url));
                }
            }
            _ => {}
        }

        let mut seen_ck = HashSet::new();
        for (ck, curl) in candidates {
            if seen_ck.insert(ck.clone()) {
                self.images.touch(&ck);
                self.queue_cover_key(ck, curl, &mut to_fetch);
            }
        }

        if to_fetch.is_empty() {
            return;
        }
        let _ = st_arc;
        let client = self.sources.clone();
        let cache = self.cache.clone();
        for (k, url) in to_fetch {
            let cl = client.clone();
            let ca = cache.clone();
            let ui_w = ui_weak.clone();
            self.rt.spawn(async move {
                let saved = cl.fetch_and_cache_cover(&ca, &k, &url).await;
                let _ = slint::invoke_from_event_loop(move || {
                    COVER_RESULTS.with(|cr| {
                        cr.borrow_mut().push((k, saved));
                    });
                    let _ = ui_w;
                });
            });
        }
    }

    fn active_playlist_keys(&self) -> Vec<String> {
        match self.playback_ctx {
            PlaybackContext::Wave => self.wave_keys.clone(),
            PlaybackContext::Saved => self
                .sorted_liked_tracks()
                .into_iter()
                .map(|t| t.key.clone())
                .collect(),
            PlaybackContext::HistoryListened => {
                if !self.history_playlist_keys.is_empty() {
                    self.history_playlist_keys.clone()
                } else {
                    self.db.recent_listened_keys(100)
                }
            }
            PlaybackContext::HistorySearch => {
                if !self.history_playlist_keys.is_empty() {
                    self.history_playlist_keys.clone()
                } else {
                    self.db.recent_search_played_keys(100)
                }
            }
            PlaybackContext::Search => self.search_result_keys.clone(),
            PlaybackContext::Artist => self.artist_page.top_tracks.iter().map(|t| t.key.clone()).collect(),
            PlaybackContext::Album => self.album_page.tracks.iter().map(|t| t.key.clone()).collect(),
            PlaybackContext::Local => {
                let mut loc: Vec<&Track> = self
                    .tracks
                    .values()
                    .filter(|t| t.local_path.is_some())
                    .collect();
                loc.sort_by(|a, b| a.title.cmp(&b.title));
                loc.into_iter().map(|t| t.key.clone()).collect()
            }
        }
    }

    fn remaining_wave_tracks(&self) -> usize {
        if self.wave_keys.is_empty() {
            return 0;
        }
        let Some(pos) = self
            .current_key
            .as_deref()
            .and_then(|c| self.wave_keys.iter().position(|k| k == c))
        else {
            return 0;
        };
        self.wave_keys.len().saturating_sub(pos + 1)
    }
}

fn pick_next_from_wave(
    ctx_raw: &[String],
    wave_keys: &[String],
    tracks: &HashMap<String, Track>,
    current_key: Option<&str>,
    wave_played_keys: &HashSet<String>,
    wave_played_pairs: &HashSet<String>,
) -> Option<String> {
    let list = if ctx_raw.len() <= 1 {
        wave_keys
    } else {
        ctx_raw
    };
    if list.is_empty() {
        return None;
    }
    let cur_pair = current_key
        .and_then(|c| tracks.get(c))
        .map(|t| canonical_pair_key(&t.title, &t.artist));
    let is_distinct_valid = |k: &str| -> bool {
        if Some(k) == current_key {
            return false;
        }
        if let Some(t) = tracks.get(k) {
            if t.disliked {
                return false;
            }
            if let Some(ref cp) = cur_pair {
                if &canonical_pair_key(&t.title, &t.artist) == cp {
                    return false;
                }
            }
        }
        true
    };
    let is_pair_played = |k: &str| -> bool {
        tracks
            .get(k)
            .map(|t| wave_played_pairs.contains(&canonical_pair_key(&t.title, &t.artist)))
            .unwrap_or(false)
    };
    let start = current_key
        .and_then(|c| list.iter().position(|k| k == c))
        .map(|i| i + 1)
        .unwrap_or(0);
    for k in list.iter().skip(start) {
        if !is_distinct_valid(k) || wave_played_keys.contains(k) || is_pair_played(k) {
            continue;
        }
        return Some(k.clone());
    }
    for k in list.iter() {
        if !is_distinct_valid(k) || wave_played_keys.contains(k) || is_pair_played(k) {
            continue;
        }
        return Some(k.clone());
    }
    for k in list.iter().skip(start).chain(list.iter().take(start)) {
        if is_distinct_valid(k) {
            return Some(k.clone());
        }
    }
    None
}

impl AppState {
    fn unplayed_wave_tracks(&self) -> usize {
        self.wave_keys
            .iter()
            .filter(|k| {
                if self.wave_played_keys.contains(*k) {
                    return false;
                }
                if let Some(t) = self.tracks.get(*k) {
                    if t.disliked {
                        return false;
                    }
                    if self
                        .wave_played_pairs
                        .contains(&canonical_pair_key(&t.title, &t.artist))
                    {
                        return false;
                    }
                }
                true
            })
            .count()
    }

    fn next_track_key(&self) -> Option<String> {
        let ctx_raw = self.active_playlist_keys();
        let is_wave = self.playback_ctx == PlaybackContext::Wave || ctx_raw.len() <= 1;
        let cur = self.current_key.as_deref();
        if is_wave {
            return pick_next_from_wave(
                &ctx_raw,
                &self.wave_keys,
                &self.tracks,
                cur,
                &self.wave_played_keys,
                &self.wave_played_pairs,
            );
        }
        let list = ctx_raw;
        if list.is_empty() {
            return None;
        }
        if self.is_shuffle && list.len() > 1 {
            let cur_idx = cur
                .and_then(|c| list.iter().position(|k| k == c))
                .unwrap_or(0);
            let mut h = self
                .wave_session_seed
                .wrapping_add(cur_idx as u64)
                .wrapping_add(self.wave_played_keys.len() as u64)
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            for _ in 0..list.len() * 2 {
                let offset = 1 + ((h >> 33) as usize % (list.len() - 1));
                let idx = (cur_idx + offset) % list.len();
                let cand = &list[idx];
                if Some(cand.as_str()) != cur && !self.wave_played_keys.contains(cand) {
                    return Some(cand.clone());
                }
                h = h.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            }
            list.iter()
                .skip(cur_idx + 1)
                .chain(list.iter().take(cur_idx))
                .find(|k| Some(k.as_str()) != cur)
                .cloned()
        } else if let Some(idx) = cur.and_then(|c| list.iter().position(|k| k == c)) {
            if list.len() <= 1 {
                return None;
            }
            let cand = &list[(idx + 1) % list.len()];
            if Some(cand.as_str()) != cur {
                Some(cand.clone())
            } else {
                list.iter().find(|k| Some(k.as_str()) != cur).cloned()
            }
        } else {
            list.iter().find(|k| Some(k.as_str()) != cur).cloned()
        }
    }

    fn prev_track_key(&self) -> Option<String> {
        let list = {
            let ctx = self.active_playlist_keys();
            if ctx.len() <= 1 {
                self.wave_keys.clone()
            } else {
                ctx
            }
        };
        if list.is_empty() {
            return None;
        }
        let cur = self.current_key.as_deref();
        if let Some(idx) = cur.and_then(|c| list.iter().position(|k| k == c)) {
            Some(list[(idx + list.len() - 1) % list.len()].clone())
        } else {
            Some(list[0].clone())
        }
    }
}

thread_local! {
    static COVER_RESULTS: RefCell<Vec<(String, Option<PathBuf>)>> = RefCell::new(Vec::new());
    static CACHE_COMMITS: RefCell<Vec<(String, PathBuf)>> = RefCell::new(Vec::new());
    static WAVE_RESULTS: RefCell<Vec<(u64, Result<Vec<Track>, String>)>> = RefCell::new(Vec::new());
    static SEARCH_RESULTS: RefCell<Vec<(u64, String, Result<Vec<Track>, String>)>> = RefCell::new(Vec::new());
    static LYRICS_RESULTS: RefCell<Vec<(u64, String, Result<Option<LyricsPayload>, String>)>> = RefCell::new(Vec::new());
    static PREVIEW_LYRICS_RESULTS: RefCell<Vec<(u64, String, Result<Option<LyricsPayload>, String>)>> = RefCell::new(Vec::new());
    static LOCAL_SCAN_RESULTS: RefCell<Option<LocalScanResult>> = RefCell::new(None);
    static ARTIST_RESULTS: RefCell<Vec<(u64, Result<ArtistPageData, String>)>> = RefCell::new(Vec::new());
    static ALBUM_RESULTS: RefCell<Vec<(u64, Result<AlbumPageData, String>)>> = RefCell::new(Vec::new());
    static FCK_RESULTS: RefCell<Vec<(u64, Result<(), String>)>> = RefCell::new(Vec::new());
    static AUTH_RESULTS: RefCell<Vec<AuthResultMsg>> = RefCell::new(Vec::new());
    static WAVEFORM_RESULTS: RefCell<Vec<(String, Vec<f32>, Vec<f32>, i32)>> = RefCell::new(Vec::new());
    static PLAYLIST_IMPORT_RESULTS: RefCell<Vec<Result<(String, Vec<Track>), String>>> =
        RefCell::new(Vec::new());
    static STREAM_RESOLVE_RESULTS: RefCell<Vec<(u64, String, Result<ResolvedStream, String>)>> =
        RefCell::new(Vec::new());
}

enum AuthResultOrigin {
    Gate { save_on_ok: bool },
    Settings,
}

struct AuthResultMsg {
    req_gen: u64,
    token: String,
    origin: AuthResultOrigin,
    res: Result<yandex::AccountInfo, TokenCheckError>,
}

fn update_lyric_vec_model(model: &Rc<VecModel<LyricLine>>, new_items: Vec<LyricLine>) {
    if slint::Model::row_count(model.as_ref()) == new_items.len() {
        for (i, item) in new_items.into_iter().enumerate() {
            let changed = match slint::Model::row_data(model.as_ref(), i) {
                Some(old) => {
                    old.state != item.state
                        || (old.fill - item.fill).abs() > 0.002
                        || old.time_secs != item.time_secs
                        || old.text != item.text
                }
                None => true,
            };
            if changed {
                slint::Model::set_row_data(model.as_ref(), i, item);
            }
        }
    } else {
        model.set_vec(new_items);
    }
}

fn show_toast(ui: &MainWindow, timer: &Timer, msg: &str, has_undo: bool) {
    ui.set_toast_text(SharedString::from(msg));
    ui.set_toast_has_undo(has_undo);
    ui.set_toast_visible(true);
    let ui_weak = ui.as_weak();
    timer.start(TimerMode::SingleShot, Duration::from_secs(5), move || {
        if let Some(w) = ui_weak.upgrade() {
            w.set_toast_visible(false);
        }
    });
}

fn path_ext(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

fn begin_remote_stream(
    st: &Rc<RefCell<AppState>>,
    ui: &MainWindow,
    track_key: String,
    url: String,
    ext: String,
    allow_cache: bool,
) {
    let (http, cache, rt, sb, wf_gen_arc, wf_gen) = {
        let mut s = st.borrow_mut();
        if let Some(old) = s.active_stream_buf.take() {
            old.cancel();
        }
        let sb = StreamBuffer::new(None);
        s.active_stream_buf = Some(Arc::clone(&sb));
        let wf_gen = s.waveform_gen.fetch_add(1, Ordering::SeqCst) + 1;
        s.audio.send(AudioCmd::Play(AudioSourceInput::Streaming {
            track_key: track_key.clone(),
            stream: Arc::clone(&sb),
            ext: ext.clone(),
        }));
        (
            s.sources.media_http().clone(),
            s.cache.clone(),
            Arc::clone(&s.rt),
            sb,
            Arc::clone(&s.waveform_gen),
            wf_gen,
        )
    };
    let ui_w = ui.as_weak();
    rt.spawn(async move {
        use futures_stream_helper::download_into_buffer;
        download_into_buffer(http, url, sb, allow_cache, cache, track_key, ext, ui_w, wf_gen_arc, wf_gen).await;
    });
}

fn start_playing_track(
    st: &Rc<RefCell<AppState>>,
    ui: &MainWindow,
    toast_timer: &Timer,
    key: String,
    from_search: bool,
    auto_skip_penalty: bool,
) {
    let (track, prev_track_info, prev_elapsed, local_path, cached_path, play_gen) = {
        let mut s = st.borrow_mut();
        let play_gen = s.play_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let prev_elapsed = (s.audio.position_ms() / 1000) as i32;
        let prev_info = s
            .current_track()
            .map(|t| (t.key.clone(), t.artist.clone(), t.genre.clone(), t.liked));

        if let Some(old_sb) = s.active_stream_buf.take() {
            old_sb.cancel();
        }
        let Some(tr) = s.tracks.get(&key).cloned() else {
            return;
        };

        if auto_skip_penalty && prev_elapsed > 1 && prev_elapsed < 30 {
            if let Some((pk, artist, genre, liked)) = &prev_info {
                if pk != &tr.key && !liked {
                    let _ = s.db.bump_artist_weight(artist, -0.6);
                    let _ = s.db.bump_genre_weight(genre, -0.2);
                }
            }
        }

        if prev_info.as_ref().map(|(pk, _, _, _)| pk.as_str()) != Some(tr.key.as_str()) {
            s.audio.clear_pending_seek();
        }
        if s.preview_lyrics_track_key.as_deref() == Some(tr.key.as_str()) {
            s.clear_lyrics_preview_state();
        }
        s.current_key = Some(tr.key.clone());
        s.current_vocal_env.clear();
        s.last_karaoke_active_idx.set(None);
        s.last_karaoke_fill.set(0.0);
        s.last_karaoke_now_ms.set(0);
        s.lyrics_offset_ms = 0;
        s.lyrics_offset_pair.clear();
        s.is_playing = true;
        let buffering_now = tr.local_path.is_none() && !tr.cached;
        s.is_buffering = buffering_now;
        s.buffering_started_at = buffering_now.then(Instant::now);
        s.active_is_fck_replacement = false;
        s.active_fck_url = None;
        s.fck_mirror_tried_for_current = false;
        s.fck_failed_for_current = false;
        s.mp3_fallback_tried_for_current = false;
        s.pending_fallback_seek_ms = None;
        s.last_elapsed_secs_before_switch = prev_elapsed;
        s.mark_wave_played(&tr.key);
        s.db.record_play(&tr.key, 0, false, from_search);
        s.db.set_setting("last_track_key", &tr.key);

        let local_p = tr
            .local_path
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| p.exists());
        let cached_p = s.cache.existing_audio(&s.db, &tr.key);
        (tr, prev_info, prev_elapsed, local_p, cached_p, play_gen)
    };

    {
        let mut s = st.borrow_mut();
        let (disp, cover_spoofed) = s.sources.display_track(&track);
        let ck = if cover_spoofed {
            format!("fck_{}", track.key)
        } else {
            track.key.clone()
        };
        let cover_p = s.cache.cover_path(&ck);
        let cover_url = cover_p
            .exists()
            .then(|| format!("file:///{}", cover_p.to_string_lossy().replace('\\', "/")))
            .or_else(|| {
                let orig = s.cache.cover_path(&track.key);
                orig.exists()
                    .then(|| format!("file:///{}", orig.to_string_lossy().replace('\\', "/")))
            });
        if let Some(m) = &mut s.media {
            m.update_metadata(
                &disp.title,
                &disp.artist,
                disp.duration_secs,
                cover_url.as_deref(),
            );
            m.update_playback(true, 0);
        }
    }

    let (prev_feedback, start_feedback) = {
        let s = st.borrow();
        let in_wave = s.playback_ctx == PlaybackContext::Wave;
        let pf = if in_wave && auto_skip_penalty && prev_elapsed > 1 && prev_elapsed < 30 {
            prev_track_info.as_ref().and_then(|(pk, _, _, liked)| {
                if pk != &track.key && !liked {
                    s.tracks
                        .get(pk)
                        .filter(|pt| pt.source == "yandex" && !pt.source_id.is_empty())
                        .map(|pt| (s.active_wave_id.clone(), pt.source_id.clone(), prev_elapsed as f32))
                } else {
                    None
                }
            })
        } else {
            None
        };
        let sf = (in_wave && track.source == "yandex" && !track.source_id.is_empty())
            .then(|| (s.active_wave_id.clone(), track.source_id.clone()));
        (pf, sf)
    };
    {
        let s = st.borrow();
        let src = s.sources.clone();
        let rt = Arc::clone(&s.rt);
        if let Some((cat, sid, secs)) = prev_feedback {
            let src2 = src.clone();
            rt.spawn(async move {
                src2.send_rotor_feedback(&cat, "skip", Some(&sid), Some(secs)).await;
            });
        }
        if let Some((cat, sid)) = start_feedback {
            rt.spawn(async move {
                src.send_rotor_feedback(&cat, "trackStarted", Some(&sid), None).await;
            });
        }
    }

    if let Some(lp) = local_path {
        let ext = path_ext(&lp).unwrap_or_else(|| track.codec.clone());
        let wf_path = lp.clone();
        let wf_key = track.key.clone();
        let wf_ext = ext.clone();
        let (wf_gen_arc, wf_gen) = {
            let s = st.borrow();
            let g = s.waveform_gen.fetch_add(1, Ordering::SeqCst) + 1;
            (Arc::clone(&s.waveform_gen), g)
        };
        std::thread::spawn(move || {
            if let Some((peaks_48, vocal_env, dur)) =
                audio::compute_file_waveform_and_vocal(&wf_path, &wf_ext, Some((&wf_gen_arc, wf_gen)))
            {
                let _ = slint::invoke_from_event_loop(move || {
                    WAVEFORM_RESULTS.with(|wr| wr.borrow_mut().push((wf_key, peaks_48, vocal_env, dur)));
                });
            }
        });
        st.borrow().audio.send(AudioCmd::Play(AudioSourceInput::LocalFile {
            track_key: track.key.clone(),
            path: lp,
            ext,
        }));
    } else if track.source == "yandex" {
        let sources = st.borrow().sources.clone();
        if let Some(url) = sources.fck_replacement(&track.source_id) {
            let ext = infer_audio_ext_from_url(&url);
            {
                let mut s = st.borrow_mut();
                s.active_is_fck_replacement = true;
                s.active_fck_url = Some(url.clone());
            }
            begin_remote_stream(st, ui, track.key.clone(), url, ext, false);
        } else if let Some(cp) = cached_path {
            let ext = path_ext(&cp).unwrap_or_else(|| track.codec.clone());
            let wf_path = cp.clone();
            let wf_key = track.key.clone();
            let wf_ext = ext.clone();
            let (wf_gen_arc, wf_gen) = {
                let s = st.borrow();
                let g = s.waveform_gen.fetch_add(1, Ordering::SeqCst) + 1;
                (Arc::clone(&s.waveform_gen), g)
            };
            std::thread::spawn(move || {
                if let Some((peaks_48, vocal_env, dur)) =
                    audio::compute_file_waveform_and_vocal(&wf_path, &wf_ext, Some((&wf_gen_arc, wf_gen)))
                {
                    let _ = slint::invoke_from_event_loop(move || {
                        WAVEFORM_RESULTS.with(|wr| wr.borrow_mut().push((wf_key, peaks_48, vocal_env, dur)));
                    });
                }
            });
            st.borrow().audio.send(AudioCmd::Play(AudioSourceInput::LocalFile {
                track_key: track.key.clone(),
                path: cp,
                ext,
            }));
        } else {
            {
                let mut s = st.borrow_mut();
                s.audio.send(AudioCmd::Stop);
                s.is_buffering = true;
                s.buffering_started_at = Some(Instant::now());
            }
            let client = sources;
            let rt = Arc::clone(&st.borrow().rt);
            let key = track.key.clone();
            let sid = track.source_id.clone();
            rt.spawn(async move {
                let res = match tokio::time::timeout(
                    Duration::from_secs(12),
                    client.resolve_stream(&sid),
                )
                .await
                {
                    Ok(r) => r,
                    Err(_) => Err("Таймаут получения аудиопотока (12 с)".to_string()),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    STREAM_RESOLVE_RESULTS.with(|q| q.borrow_mut().push((play_gen, key, res)));
                });
            });
        }
    } else if let Some(cp) = cached_path {
        let ext = path_ext(&cp).unwrap_or_else(|| track.codec.clone());
        st.borrow().audio.send(AudioCmd::Play(AudioSourceInput::LocalFile {
            track_key: track.key.clone(),
            path: cp,
            ext,
        }));
    } else if !track.stream_url.is_empty() {
        let allow_cache = track.cache_allowed && st.borrow().cache.is_enabled();
        begin_remote_stream(
            st,
            ui,
            track.key.clone(),
            track.stream_url.clone(),
            track.codec.clone(),
            allow_cache,
        );
    } else {
        show_toast(ui, toast_timer, "Нет доступной ссылки на поток", false);
    }

    trigger_lyrics_fetch(st, ui, &track);

    let need_more_wave = {
        let mut s = st.borrow_mut();
        s.ensure_covers_loaded(ui.as_weak(), st);
        s.refresh_ui(ui);
        s.playback_ctx == PlaybackContext::Wave
            && !s.wave_loading
            && (s.remaining_wave_tracks() <= 10 || s.unplayed_wave_tracks() <= 6)
    };
    if need_more_wave {
        {
            let mut s = st.borrow_mut();
            s.wave_page = s.wave_page.wrapping_add(1).max(1);
        }
        trigger_wave_fetch(st, ui, false, true);
    }
    trigger_prefetch_next(st, ui);
}

mod futures_stream_helper {
    use super::*;
    pub async fn download_into_buffer(
        http: reqwest::Client,
        url: String,
        sb: Arc<StreamBuffer>,
        allow_cache: bool,
        cache: DiskCache,
        track_key: String,
        ext: String,
        ui_w: slint::Weak<MainWindow>,
        wf_gen_arc: Arc<AtomicU64>,
        wf_gen: u64,
    ) {
        let mut resp = match tokio::time::timeout(Duration::from_secs(10), http.get(&url).send()).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                sb.fail(format!("Ошибка сети: {}", e));
                return;
            }
            Err(_) => {
                sb.fail("Таймаут подключения к аудиосерверу (10 с)".to_string());
                return;
            }
        };
        if !resp.status().is_success() {
            sb.fail(format!("Источник вернул HTTP {}", resp.status()));
            return;
        }
        sb.set_total_len(resp.content_length());
        loop {
            if sb.is_cancelled() {
                return;
            }
            match tokio::time::timeout(Duration::from_secs(12), resp.chunk()).await {
                Ok(Ok(Some(chunk))) => sb.push(&chunk),
                Ok(Ok(None)) => {
                    sb.finish();
                    break;
                }
                Ok(Err(e)) => {
                    sb.fail(format!("Обрыв потока: {}", e));
                    return;
                }
                Err(_) => {
                    sb.fail("Таймаут загрузки аудиопотока (12 с)".to_string());
                    return;
                }
            }
        }
        if let Some(all_bytes) = sb.take_bytes_if_complete() {
            let wf_bytes = Arc::clone(&all_bytes);
            let wf_key = track_key.clone();
            let wf_ext = ext.clone();
            std::thread::spawn(move || {
                if let Some((peaks_48, vocal_env, dur)) =
                    audio::compute_bytes_waveform_and_vocal(wf_bytes, &wf_ext, Some((&wf_gen_arc, wf_gen)))
                {
                    let _ = slint::invoke_from_event_loop(move || {
                        WAVEFORM_RESULTS.with(|wr| wr.borrow_mut().push((wf_key, peaks_48, vocal_env, dur)));
                    });
                }
            });
            if allow_cache {
                let tmp = cache.temp_audio_path(&track_key, &ext);
                let final_p = cache.audio_path(&track_key, &ext);
                let save_bytes = all_bytes;
                let _ = tokio::task::spawn_blocking(move || {
                    if fs::write(&tmp, save_bytes.as_slice()).is_ok() {
                        #[cfg(windows)]
                        let moved = {
                            use std::os::windows::ffi::OsStrExt;
                            #[link(name = "kernel32")]
                            unsafe extern "system" {
                                fn MoveFileExW(
                                    lp_existing_file_name: *const u16,
                                    lp_new_file_name: *const u16,
                                    dw_flags: u32,
                                ) -> i32;
                            }
                            let src_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                            let dst_w: Vec<u16> = final_p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                            unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0x1 | 0x8) != 0 }
                        };
                        #[cfg(not(windows))]
                        let moved = fs::rename(&tmp, &final_p).is_ok();
                        if moved {
                            let _ = slint::invoke_from_event_loop(move || {
                                CACHE_COMMITS.with(|cc| {
                                    cc.borrow_mut().push((track_key, final_p));
                                });
                                let _ = ui_w;
                            });
                        } else {
                            let _ = fs::remove_file(&tmp);
                        }
                    }
                })
                .await;
            }
        }
    }
}

fn trigger_prefetch_next(st: &Rc<RefCell<AppState>>, ui: &MainWindow) {
    let maybe_next = {
        let mut s = st.borrow_mut();
        let next_key = match s.next_track_key() {
            Some(k) if Some(k.as_str()) != s.current_key.as_deref() => k,
            _ => return,
        };
        if s.prefetched_key.as_deref() == Some(next_key.as_str()) {
            return;
        }
        let Some(tr) = s.tracks.get(&next_key).cloned() else { return };
        if !tr.cache_allowed || !s.cache.is_enabled() || tr.local_path.is_some() || tr.cached {
            return;
        }
        if tr.source == "yandex" && s.sources.fck_replacement(&tr.source_id).is_some() {
            return;
        }
        if tr.source != "yandex" && tr.stream_url.is_empty() {
            return;
        }
        s.prefetched_key = Some(next_key);
        (tr, s.sources.clone(), s.cache.clone(), Arc::clone(&s.rt))
    };

    let (tr, client, cache, rt) = maybe_next;
    let ui_w = ui.as_weak();
    rt.spawn(async move {
        let (url, ext) = if tr.source == "yandex" {
            match client.resolve_stream(&tr.source_id).await {
                Ok(r) => (r.url, r.ext),
                Err(_) => return,
            }
        } else {
            (tr.stream_url.clone(), tr.codec.clone())
        };
        let Ok(resp) = client.media_http().get(&url).send().await else { return };
        if !resp.status().is_success() {
            return;
        }
        let Ok(bytes) = resp.bytes().await else { return };
        if bytes.len() < 16 * 1024 {
            return;
        }
        let tmp = cache.temp_audio_path(&tr.key, &ext);
        let final_p = cache.audio_path(&tr.key, &ext);
        if fs::write(&tmp, &bytes).is_ok() && fs::rename(&tmp, &final_p).is_ok() {
            let k = tr.key;
            let _ = slint::invoke_from_event_loop(move || {
                CACHE_COMMITS.with(|cc| cc.borrow_mut().push((k, final_p)));
                let _ = ui_w;
            });
        } else {
            let _ = fs::remove_file(&tmp);
        }
    });
}

fn trigger_lyrics_fetch(st: &Rc<RefCell<AppState>>, _ui: &MainWindow, track: &Track) {
    let (disp, _) = {
        let s = st.borrow();
        s.sources.display_track(track)
    };
    let pair = canonical_pair_key(&disp.title, &disp.artist);
    {
        let mut s = st.borrow_mut();
        if s.lyrics_track_key.as_deref() == Some(track.key.as_str())
            && (s.lyrics_loading
                || s.current_lyrics.has_synced
                || !s.current_lyrics.plain_lines.is_empty())
        {
            return;
        }
        s.lyrics_track_key = Some(track.key.clone());
        let saved_offset = s
            .db
            .get_setting(&format!("lyric_offset::{}", pair))
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(0)
            .clamp(-10_000, 10_000);
        s.lyrics_offset_ms = saved_offset;
        s.lyrics_offset_pair = pair.clone();
        if let Some(lp) = track.local_path.as_deref().map(PathBuf::from).filter(|p| p.exists()) {
            if let Some(local_lyr) = read_local_lyrics(&lp, disp.duration_secs) {
                s.current_lyrics = local_lyr;
                s.lyrics_loading = false;
                s.lyrics_status.clear();
                return;
            }
        }
        if let Some(cached) = s.db.get_cached_lyrics(&pair) {
            let has_synced = cached.has_synced;
            s.current_lyrics = cached;
            s.lyrics_loading = false;
            s.lyrics_status.clear();
            if has_synced {
                return;
            }
        } else {
            s.current_lyrics = LyricsPayload::default();
            s.lyrics_loading = true;
            s.lyrics_status.clear();
        }
    }

    let req_gen = st.borrow().lyrics_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let http = st.borrow().sources.http().clone();
    let title = disp.title;
    let artist = disp.artist;
    let dur = disp.duration_secs;
    let key = track.key.clone();
    let rt = Arc::clone(&st.borrow().rt);

    rt.spawn(async move {
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            fetch_lyrics(&http, &title, &artist, dur),
        )
        .await
        .unwrap_or(Ok(None));
        let _ = slint::invoke_from_event_loop(move || {
            LYRICS_RESULTS.with(|lr| {
                lr.borrow_mut().push((req_gen, key, res));
            });
        });
    });
}

fn trigger_preview_lyrics_fetch(st: &Rc<RefCell<AppState>>, _ui: &MainWindow, track: &Track) {
    let (disp, _) = {
        let s = st.borrow();
        s.sources.display_track(track)
    };
    let pair = canonical_pair_key(&disp.title, &disp.artist);
    {
        let mut s = st.borrow_mut();
        if s.preview_lyrics_track_key.as_deref() == Some(track.key.as_str())
            && (s.preview_lyrics_loading
                || s.preview_lyrics.has_synced
                || !s.preview_lyrics.plain_lines.is_empty())
        {
            return;
        }
        s.preview_lyrics_track_key = Some(track.key.clone());
        if let Some(lp) = track.local_path.as_deref().map(PathBuf::from).filter(|p| p.exists()) {
            if let Some(local_lyr) = read_local_lyrics(&lp, disp.duration_secs) {
                s.preview_lyrics = local_lyr;
                s.preview_lyrics_loading = false;
                s.preview_lyrics_status.clear();
                return;
            }
        }
        if let Some(cached) = s.db.get_cached_lyrics(&pair) {
            let has_synced = cached.has_synced;
            s.preview_lyrics = cached;
            s.preview_lyrics_loading = false;
            s.preview_lyrics_status.clear();
            if has_synced {
                return;
            }
        } else {
            s.preview_lyrics = LyricsPayload::default();
            s.preview_lyrics_loading = true;
            s.preview_lyrics_status.clear();
        }
    }

    let req_gen = st.borrow().preview_lyrics_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let http = st.borrow().sources.http().clone();
    let title = disp.title;
    let artist = disp.artist;
    let dur = disp.duration_secs;
    let key = track.key.clone();
    let rt = Arc::clone(&st.borrow().rt);

    rt.spawn(async move {
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            fetch_lyrics(&http, &title, &artist, dur),
        )
        .await
        .unwrap_or(Ok(None));
        let _ = slint::invoke_from_event_loop(move || {
            PREVIEW_LYRICS_RESULTS.with(|lr| {
                lr.borrow_mut().push((req_gen, key, res));
            });
        });
    });
}

fn trigger_wave_fetch(st: &Rc<RefCell<AppState>>, ui: &MainWindow, play_on_ready: bool, is_refill: bool) {
    let (req_gen, cat_id, genre, page, seed, liked_artist_ids, liked_genres, blocked_artists, exclude_keys, client, rt) = {
        let mut s = st.borrow_mut();
        let req_gen = s.wave_gen.fetch_add(1, Ordering::SeqCst) + 1;
        s.wave_loading = true;
        s.wave_error.clear();
        s.wave_play_on_ready = play_on_ready;
        s.wave_refill_mode = is_refill;
        if !is_refill {
            s.wave_topup_attempts = 0;
        }
        let la_ids = s.db.top_liked_artist_ids(8);
        let lg = s.db.top_liked_genres(4);
        let blocked = s.db.blocked_artists();
        let mut exclude_keys = s.wave_played_keys.clone();
        exclude_keys.extend(s.wave_seen_prev.iter().cloned());
        exclude_keys.extend(s.wave_keys.iter().cloned());
        (
            req_gen,
            s.active_wave_id.clone(),
            GENRES[s.genre_idx].to_string(),
            s.wave_page,
            s.wave_session_seed,
            la_ids,
            lg,
            blocked,
            exclude_keys,
            s.sources.clone(),
            Arc::clone(&s.rt),
        )
    };
    st.borrow().refresh_ui(ui);

    rt.spawn(async move {
        let res = client
            .fetch_wave_category(
                &cat_id,
                &genre,
                page,
                seed,
                &liked_artist_ids,
                &liked_genres,
                &blocked_artists,
                &exclude_keys,
            )
            .await;
        let _ = slint::invoke_from_event_loop(move || {
            WAVE_RESULTS.with(|wr| {
                wr.borrow_mut().push((req_gen, res));
            });
        });
    });
}

fn trigger_fck_refresh(st: &Rc<RefCell<AppState>>, ui: &MainWindow) {
    let (req_gen, client, rt) = {
        let mut s = st.borrow_mut();
        let req_gen = s.fck_gen.fetch_add(1, Ordering::SeqCst) + 1;
        s.fck_busy = true;
        s.fck_status = "Загрузка списка FckCensor…".to_string();
        (req_gen, s.sources.clone(), Arc::clone(&s.rt))
    };
    st.borrow().refresh_ui(ui);
    rt.spawn(async move {
        let res = client.refresh_fck().await;
        let _ = slint::invoke_from_event_loop(move || {
            FCK_RESULTS.with(|r| r.borrow_mut().push((req_gen, res)));
        });
    });
}

fn trigger_search(st: &Rc<RefCell<AppState>>, ui: &MainWindow, query: &str) {
    let q = query.trim().to_string();
    if q.is_empty() {
        let mut s = st.borrow_mut();
        s.search_gen.fetch_add(1, Ordering::SeqCst);
        s.searching = false;
        s.search_error.clear();
        s.search_result_keys.clear();
        s.refresh_ui(ui);
        return;
    }

    let q_norm = normalize_text(&q);
    let (req_gen, local_matches, client, rt, neg_cached) = {
        let mut s = st.borrow_mut();
        let req_gen = s.search_gen.fetch_add(1, Ordering::SeqCst) + 1;
        s.searching = true;
        s.search_error.clear();
        let neg = s.db.is_negative_cached(&q_norm);
        let ql = q.to_lowercase();
        let local_matches: Vec<Track> = s
            .tracks
            .values()
            .filter(|t| !t.disliked)
            .filter(|t| {
                t.title.to_lowercase().contains(&ql)
                    || t.artist.to_lowercase().contains(&ql)
                    || t.genre.to_lowercase().contains(&ql)
            })
            .cloned()
            .collect();
        (req_gen, local_matches, s.sources.clone(), Arc::clone(&s.rt), neg)
    };
    st.borrow().refresh_ui(ui);

    if neg_cached && local_matches.is_empty() {
        let mut s = st.borrow_mut();
        s.searching = false;
        s.search_result_keys.clear();
        s.refresh_ui(ui);
        return;
    }

    rt.spawn(async move {
        let res = client.search(&q, local_matches).await;
        let _ = slint::invoke_from_event_loop(move || {
            SEARCH_RESULTS.with(|sr| {
                sr.borrow_mut().push((req_gen, q, res));
            });
        });
    });
}

fn trigger_local_scan(st: &Rc<RefCell<AppState>>) {
    let (mut folders, cache, rt) = {
        let s = st.borrow();
        let mut f: Vec<PathBuf> = s.db.local_folders().into_iter().map(PathBuf::from).collect();
        if let Some(def) = default_music_folder() {
            if !f.contains(&def) {
                f.push(def);
            }
        }
        (f, s.cache.clone(), Arc::clone(&s.rt))
    };
    folders.retain(|p| p.exists());
    rt.spawn_blocking(move || {
        let scan = scan_local_folders_checked(&folders, &cache);
        let _ = slint::invoke_from_event_loop(move || {
            LOCAL_SCAN_RESULTS.with(|lr| {
                *lr.borrow_mut() = Some(scan);
            });
        });
    });
}

fn main() -> Result<(), slint::PlatformError> {
    let Some(single_instance) = SingleInstanceGuard::acquire() else {
        return Ok(());
    };
    let single_instance = Rc::new(single_instance);
    let app_dir = app_data_dir();
    let _ = fs::create_dir_all(&app_dir);
    let panic_log = app_dir.join("last_panic.log");
    std::panic::set_hook(Box::new(move |info| {
        let _ = fs::write(&panic_log, format!("{}\n", info));
    }));

    let db = Database::open(&app_dir.join("FckYandex.db")).expect("SQLite open failed");
    let like_order = db.load_like_order();
    let cache = DiskCache::new(&app_dir);
    let saved_cache_limit_gb = load_cache_limit_gb();
    let saved_cache_enabled = load_cache_enabled();
    let saved_bg_theme = load_bg_theme();
    cache.set_limit_gb(saved_cache_limit_gb);
    cache.set_enabled(saved_cache_enabled);
    cache.reconcile_audio_cache(&db);
    let yandex_token = load_yandex_token().unwrap_or_default();
    let fck_enabled = load_fck_enabled();
    let sources = SourceClient::new(if yandex_token.is_empty() {
        None
    } else {
        Some(yandex_token.clone())
    });
    sources.set_fck_enabled(fck_enabled);
    let _fck_loaded = sources.load_fck_cache();
    let fck_status = sources.fck_status();

    let rt = Arc::new(
        RtBuilder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime failed"),
    );

    let audio = AudioEngine::start();

    let ui = MainWindow::new()?;
    ui.set_app_data_path(SharedString::from(app_dir.to_string_lossy().to_string()));

    let saved_vol = db
        .get_setting("volume")
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(0.72)
        .clamp(0.0, 1.0);
    let saved_ambient = db.get_bool_setting("ambient_backdrop", true);
    let saved_reduced = db.get_bool_setting("reduced_motion", false);
    let saved_tray = db.get_bool_setting("close_to_tray", true);
    let saved_fresh = db.get_bool_setting("wave_fresh", true);
    let saved_hide_liked = db.get_bool_setting("wave_hide_liked", false);
    let saved_wave_id = db.get_setting("active_wave_id").unwrap_or_else(|| "ru-top".to_string());
    let saved_wave_title = db.get_setting("active_wave_title").unwrap_or_else(|| "Популярное в России".to_string());
    let last_track_key = db.get_setting("last_track_key");

    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let wave_session_seed = now_nanos ^ ((std::process::id() as u64).wrapping_mul(0x9E37_79B9));
    let wave_session_id = format!("{:x}-{:x}", now_nanos, std::process::id());
    let wave_seen_prev = db.wave_seen_in_previous_sessions(&wave_session_id);
    let initial_wave_page = ((wave_session_seed % 3) as u32) + 1;

    audio.send(AudioCmd::SetVolume(saved_vol));

    ui.set_ambient_backdrop(saved_ambient);
    ui.set_close_to_tray(saved_tray);
    ui.set_yandex_token(SharedString::from(yandex_token.as_str()));
    ui.set_auth_gate_open(true);
    ui.set_auth_token_input(SharedString::from(yandex_token.as_str()));
    ui.set_auth_allow_offline(false);
    ui.set_auth_error(SharedString::from(""));
    ui.set_cache_enabled(saved_cache_enabled);
    ui.set_cache_limit_gb(saved_cache_limit_gb as i32);
    ui.set_bg_theme(SharedString::from(saved_bg_theme.as_str()));
    if saved_bg_theme == "sugar-cloud" {
        ui.set_sugar_cloud_bg(decode_embedded_image(THEME_SUGAR_SKY_WEBP));
    }

    let saved_mute_hk = load_saved_hotkey("mute");
    let saved_prev_hk = load_saved_hotkey("prev");
    let saved_next_hk = load_saved_hotkey("next");
    let saved_hotkeys_enabled = load_hotkeys_enabled();
    ui.set_hotkeys_enabled(saved_hotkeys_enabled);
    ui.set_mute_hotkey_label(SharedString::from(
        saved_mute_hk.as_ref().map(|h| h.label.as_str()).unwrap_or("Не задано"),
    ));
    ui.set_prev_hotkey_label(SharedString::from(
        saved_prev_hk.as_ref().map(|h| h.label.as_str()).unwrap_or("Не задано"),
    ));
    ui.set_next_hotkey_label(SharedString::from(
        saved_next_hk.as_ref().map(|h| h.label.as_str()).unwrap_or("Не задано"),
    ));

    let mut tracks_map = HashMap::new();
    let mut local_count = 0i32;
    if let Ok(existing) = db.load_all_tracks() {
        for t in existing {
            if t.local_path.is_some() {
                local_count += 1;
            }
            tracks_map.insert(t.key.clone(), t);
        }
    }

    let restored_current_key = last_track_key.filter(|k| {
        !wave_seen_prev.contains(k)
            && tracks_map
                .get(k)
                .map(|t| is_valid_wave_duration(t.duration_secs))
                .unwrap_or(false)
    });

    let state = Rc::new(RefCell::new(AppState {
        db,
        cache,
        rt,
        sources,
        fck_enabled,
        fck_status,
        fck_busy: false,
        fck_gen: Arc::new(AtomicU64::new(0)),
        yandex_token,
        play_gen: Arc::new(AtomicU64::new(0)),
        active_is_fck_replacement: false,
        active_fck_url: None,
        fck_mirror_tried_for_current: false,
        fck_failed_for_current: false,
        mp3_fallback_tried_for_current: false,
        pending_fallback_seek_ms: None,
        audio,
        images: ImageCache::new(),
        tracks: tracks_map,
        wave_keys: Vec::new(),
        wave_fetched_keys: HashSet::new(),
        wave_fetched_order: HashMap::new(),
        history_playlist_keys: Vec::new(),
        search_result_keys: Vec::new(),
        playback_ctx: PlaybackContext::Wave,
        current_key: restored_current_key,
        current_lyrics: LyricsPayload::default(),
        lyrics_track_key: None,
        lyrics_model: Rc::new(VecModel::default()),
        home_lyrics_model: Rc::new(VecModel::default()),
        lyrics_loading: false,
        lyrics_status: String::new(),
        preview_lyrics_track_key: None,
        preview_lyrics: LyricsPayload::default(),
        preview_lyrics_model: Rc::new(VecModel::default()),
        preview_lyrics_loading: false,
        preview_lyrics_status: String::new(),
        preview_lyrics_gen: Arc::new(AtomicU64::new(0)),
        last_karaoke_active_idx: std::cell::Cell::new(None),
        last_karaoke_fill: std::cell::Cell::new(0.0),
        last_karaoke_now_ms: std::cell::Cell::new(0),
        lyrics_offset_ms: 0,
        lyrics_offset_pair: String::new(),
        last_ui_offset_ms: std::cell::Cell::new(None),
        last_ui_time_secs: std::cell::Cell::new(-1),
        last_ui_waveform_key: RefCell::new(String::new()),
        last_ui_waveform_len: std::cell::Cell::new(0),
        cached_cache_bytes: std::cell::Cell::new(0),
        cache_stats_dirty: std::cell::Cell::new(true),
        theme_previews_loaded: std::cell::Cell::new(false),
        current_vocal_env: Vec::new(),
        waveform_gen: Arc::new(AtomicU64::new(0)),
        active_stream_buf: None,
        prefetched_key: None,
        search_gen: Arc::new(AtomicU64::new(0)),
        wave_gen: Arc::new(AtomicU64::new(0)),
        lyrics_gen: Arc::new(AtomicU64::new(0)),
        is_playing: false,
        is_buffering: false,
        buffering_started_at: None,
        like_order,
        saved_session_pinned: HashMap::new(),
        is_shuffle: false,
        is_repeat: false,
        volume: saved_vol,
        is_muted: false,
        window_hidden: false,
        window_focused: true,
        pending_ui_dirty: false,
        auth_gen: Arc::new(AtomicU64::new(0)),
        last_blocked_artist: None,
        active_page: 0,
        nav_history: vec![0],
        nav_index: 0,
        search_query: String::new(),
        searching: false,
        search_error: String::new(),
        wave_loading: false,
        wave_error: String::new(),
        wave_fresh: saved_fresh,
        wave_hide_liked: saved_hide_liked,
        wave_session_id,
        wave_session_seed,
        wave_page: initial_wave_page,
        wave_play_on_ready: false,
        wave_refill_mode: false,
        wave_topup_attempts: 0,
        wave_seen_prev,
        wave_played_keys: HashSet::new(),
        wave_played_pairs: HashSet::new(),
        genre_idx: 0,
        region_idx: 0,
        mood_idx: 0,
        active_wave_id: saved_wave_id,
        active_wave_title: saved_wave_title,
        last_disliked: None,
        media: None,
        last_elapsed_secs_before_switch: 0,
        local_count,
        artist_page: ArtistPageData::default(),
        artist_loading: false,
        artist_error: String::new(),
        album_page: AlbumPageData::default(),
        album_loading: false,
        album_error: String::new(),
        artist_gen: Arc::new(AtomicU64::new(0)),
        album_gen: Arc::new(AtomicU64::new(0)),
        saved_limit: 16,
        history_limit: 80,
        search_limit: 80,
        local_limit: 80,
    }));

    let wave_row1 = vec![
        WaveCategory { id: "ru-top".into(), title: "Популярное в России".into(), subtitle: "Чарт России и ваша волна".into(), proposed: false, accent: Color::from_rgb_u8(244, 63, 94) },
        WaveCategory { id: "world-top".into(), title: "Слушают на западе".into(), subtitle: "Чарт США и западный поп".into(), proposed: false, accent: Color::from_rgb_u8(56, 189, 248) },
        WaveCategory { id: "for-me".into(), title: "Под меня".into(), subtitle: "На основе ваших лайков и вкуса".into(), proposed: false, accent: Color::from_rgb_u8(192, 132, 252) },
        WaveCategory { id: "happy".into(), title: "Весёлое".into(), subtitle: "Светлые подборки по настроению".into(), proposed: false, accent: Color::from_rgb_u8(245, 158, 11) },
        WaveCategory { id: "calm".into(), title: "Спокойное".into(), subtitle: "Эмбиент, инди и ночной чилл".into(), proposed: false, accent: Color::from_rgb_u8(52, 211, 153) },
    ];
    let wave_row2 = vec![
        WaveCategory { id: "gaming".into(), title: "Для игр".into(), subtitle: "Фонк, драйв и высокий темп".into(), proposed: false, accent: Color::from_rgb_u8(244, 63, 94) },
        WaveCategory { id: "weekly-new".into(), title: "Новинки недели".into(), subtitle: "Свежие релизы последних дней".into(), proposed: false, accent: Color::from_rgb_u8(56, 189, 248) },
        WaveCategory { id: "forgotten".into(), title: "Забытое".into(), subtitle: "Давно не слушали из сохранёнок".into(), proposed: false, accent: Color::from_rgb_u8(167, 139, 250) },
        WaveCategory { id: "pop".into(), title: "Поп".into(), subtitle: "Лёгкие мелодичные треки".into(), proposed: false, accent: Color::from_rgb_u8(251, 113, 133) },
        WaveCategory { id: "energetic".into(), title: "Энергичное".into(), subtitle: "Бодрый ритм без просадок".into(), proposed: false, accent: Color::from_rgb_u8(245, 158, 11) },
    ];
    ui.set_wave_categories_row1(ModelRc::new(VecModel::from(wave_row1)));
    ui.set_wave_categories_row2(ModelRc::new(VecModel::from(wave_row2)));
    ui.set_lyrics(ModelRc::from(state.borrow().lyrics_model.clone()));
    ui.set_fs_lyrics(ModelRc::from(state.borrow().lyrics_model.clone()));
    ui.set_home_lyrics(ModelRc::from(state.borrow().home_lyrics_model.clone()));
    ui.global::<Theme>().set_reduced_motion(saved_reduced);

    {
        let mut s = state.borrow_mut();
        s.rebuild_wave_ranking();
        if s.current_key.is_none() {
            s.current_key = s.wave_keys.first().cloned();
        }
        if let Some(init_k) = s.current_key.clone() {
            s.mark_wave_played(&init_k);
        }
        if s.active_wave_id == "world-top" && s.active_wave_title == "Популярное в мире" {
            s.active_wave_title = "Слушают на западе".to_string();
        }
        s.ensure_covers_loaded(ui.as_weak(), &state);
        s.refresh_ui(&ui);
    }
    let init_cur = state.borrow().current_track().cloned();
    if let Some(cur_t) = init_cur {
        trigger_lyrics_fetch(&state, &ui, &cur_t);
    }

    let ui_hk_w = ui.as_weak();
    let hotkey_mgr = Rc::new(GlobalHotkeyManager::start(
        saved_mute_hk,
        saved_prev_hk,
        saved_next_hk,
        move |action| {
            let w = ui_hk_w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(win) = w.upgrade() {
                    match action {
                        HotkeyAction::Mute => win.invoke_toggle_mute(),
                        HotkeyAction::Prev => win.invoke_prev_track(),
                        HotkeyAction::Next => win.invoke_next_track(),
                    }
                }
            });
        },
    ));
    hotkey_mgr.set_enabled(saved_hotkeys_enabled);

    let tray_popup = TrayPopupWindow::new()?;
    let tray_open_flag = Rc::new(RefCell::new(false));
    let tray_opened_at = Rc::new(RefCell::new(None::<Instant>));

    let sync_tray = {
        let st = Rc::clone(&state);
        let tp_w = tray_popup.as_weak();
        Rc::new(move || {
            let Some(tp) = tp_w.upgrade() else { return };
            let s = st.borrow();
            tp.set_is_playing(s.is_playing);
            if let Some(cur) = s.current_track() {
                let (disp, spoofed) = s.sources.display_track(cur);
                tp.set_track_title(SharedString::from(disp.title.as_str()));
                tp.set_track_artist(SharedString::from(disp.artist.as_str()));
                let ck = if spoofed {
                    format!("fck_{}", cur.key)
                } else {
                    cur.key.clone()
                };
                if let Some((cov, _, _)) = s.images.get(&ck).or_else(|| s.images.get(&cur.key)) {
                    tp.set_has_cover(true);
                    tp.set_cover(cov.clone());
                } else {
                    tp.set_has_cover(false);
                }
            } else {
                tp.set_track_title(SharedString::from("FckYandex"));
                tp.set_track_artist(SharedString::from("Ничего не играет"));
                tp.set_has_cover(false);
            }
        })
    };

    let hide_tray_popup = {
        let tp_w = tray_popup.as_weak();
        let tof = Rc::clone(&tray_open_flag);
        let toa = Rc::clone(&tray_opened_at);
        Rc::new(move || {
            *tof.borrow_mut() = false;
            *toa.borrow_mut() = None;
            if let Some(tp) = tp_w.upgrade() {
                let _ = tp.hide();
            }
        })
    };

    let restore_main = {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let htp = Rc::clone(&hide_tray_popup);
        Rc::new(move || {
            htp();
            let Some(w) = ui_w.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                s.window_hidden = false;
                s.ensure_covers_loaded(w.as_weak(), &st);
                s.refresh_ui(&w);
            }
            let _ = w.show();
            w.window().with_winit_window(|ww| {
                ww.set_visible(true);
                ww.set_minimized(false);
                ww.focus_window();
                if let Some(hp) = winit_hwnd_ptr(ww) {
                    apply_window_corners(hp, ww.is_maximized());
                    force_window_repaint(hp);
                }
                ww.request_redraw();
            });
        })
    };

    {
        let rm = Rc::clone(&restore_main);
        tray_popup.on_open_app(move || rm());
    }
    {
        let ui_w = ui.as_weak();
        let sync = Rc::clone(&sync_tray);
        tray_popup.on_prev_track(move || {
            if let Some(w) = ui_w.upgrade() {
                w.invoke_prev_track();
            }
            sync();
        });
    }
    {
        let ui_w = ui.as_weak();
        let sync = Rc::clone(&sync_tray);
        tray_popup.on_play_pause(move || {
            if let Some(w) = ui_w.upgrade() {
                w.invoke_play_pause();
            }
            sync();
        });
    }
    {
        let ui_w = ui.as_weak();
        let sync = Rc::clone(&sync_tray);
        tray_popup.on_next_track(move || {
            if let Some(w) = ui_w.upgrade() {
                w.invoke_next_track();
            }
            sync();
        });
    }
    {
        let st = Rc::clone(&state);
        let htp = Rc::clone(&hide_tray_popup);
        tray_popup.on_quit_app(move || {
            htp();
            st.borrow().audio.send(AudioCmd::Stop);
            let _ = slint::quit_event_loop();
        });
    }
    {
        let htp = Rc::clone(&hide_tray_popup);
        tray_popup.on_dismiss(move || htp());
    }

    let (rgba, iw, ih) = build_tray_icon_rgba();
    let _tray = Icon::from_rgba(rgba, iw, ih).ok().and_then(|icon| {
        TrayIconBuilder::new()
            .with_tooltip("FckYandex")
            .with_icon(icon)
            .build()
            .ok()
    });

    let toast_timer = Rc::new(Timer::default());
    let search_debounce = Rc::new(Timer::default());

    let last_win_geom: Rc<RefCell<(u32, u32, bool)>> = Rc::new(RefCell::new((0, 0, false)));
    let window_icons_applied = Rc::new(std::cell::Cell::new(false));
    let media_attached = Rc::new(std::cell::Cell::new(false));
    let pump_timer = Timer::default();
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tp_w = tray_popup.as_weak();
        let tt = Rc::clone(&toast_timer);
        let rm_pump = Rc::clone(&restore_main);
        let sync_pump = Rc::clone(&sync_tray);
        let htp_pump = Rc::clone(&hide_tray_popup);
        let tof_pump = Rc::clone(&tray_open_flag);
        let toa_pump = Rc::clone(&tray_opened_at);
        let lwg = Rc::clone(&last_win_geom);
        let wia = Rc::clone(&window_icons_applied);
        let mat = Rc::clone(&media_attached);
        let si_pump = Rc::clone(&single_instance);
        let hk_pump = Rc::clone(&hotkey_mgr);
        pump_timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(w) = ui_w.upgrade() else { return };
            let typing = w.get_auth_gate_open()
                || w.get_search_input_focused()
                || w.get_settings_token_focused()
                || w.get_settings_playlist_focused();
            hk_pump.set_suppress_plain(typing && st.borrow().window_focused && !st.borrow().window_hidden);
            if si_pump.poll_activated() {
                rm_pump();
            }
            let mut regained_focus = false;
            if !st.borrow().window_hidden {
                let mut now_focused = true;
                let mut pending_media_hp: Option<*mut std::ffi::c_void> = None;
                w.window().with_winit_window(|ww| {
                    let sz = ww.inner_size();
                    let mx = ww.is_maximized();
                    let cur_g = (sz.width, sz.height, mx);
                    if let Some(hp) = winit_hwnd_ptr(ww) {
                        if !wia.get() {
                            if apply_hwnd_icons(hp, &[], 0, 0) {
                                wia.set(true);
                            }
                            apply_window_corners(hp, mx);
                        }
                        if !mat.get() {
                            pending_media_hp = Some(hp);
                        }
                        if *lwg.borrow() != cur_g && sz.width > 0 && sz.height > 0 {
                            *lwg.borrow_mut() = cur_g;
                            apply_window_corners(hp, mx);
                        }
                        now_focused = is_hwnd_foreground(hp);
                    }
                });
                if let Some(hp) = pending_media_hp {
                    mat.set(true);
                    let uw = w.as_weak();
                    if let Some(media) = MediaSession::new(Some(hp), move |action| {
                        let uw2 = uw.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(win) = uw2.upgrade() {
                                match action {
                                    OsMediaAction::Toggle => win.invoke_play_pause(),
                                    OsMediaAction::Play => {
                                        if !win.get_is_playing() {
                                            win.invoke_play_pause();
                                        }
                                    }
                                    OsMediaAction::Pause => {
                                        if win.get_is_playing() {
                                            win.invoke_play_pause();
                                        }
                                    }
                                    OsMediaAction::Next => win.invoke_next_track(),
                                    OsMediaAction::Prev => win.invoke_prev_track(),
                                }
                            }
                        });
                    }) {
                        st_attach_media(&st, media);
                    }
                }
                let mut s = st.borrow_mut();
                if now_focused && !s.window_focused {
                    regained_focus = true;
                }
                s.window_focused = now_focused;
            }
            if regained_focus {
                st.borrow_mut().ensure_covers_loaded(w.as_weak(), &st);
            }
            let mut dirty = regained_focus;

            let mut ended_auto = false;
            loop {
                let ev = match st.borrow().audio.event_rx.try_recv() {
                    Ok(e) => e,
                    Err(_) => break,
                };
                match ev {
                    AudioEvent::StateChanged { track_key, playing, buffering } => {
                        let mut s = st.borrow_mut();
                        if s.current_key.as_deref() != Some(track_key.as_str()) {
                            continue;
                        }
                        s.is_playing = playing;
                        s.is_buffering = buffering;
                        if buffering {
                            if s.buffering_started_at.is_none() {
                                s.buffering_started_at = Some(Instant::now());
                            }
                        } else {
                            s.buffering_started_at = None;
                        }
                        let pos_ms = s.audio.position_ms();
                        if let Some(m) = &mut s.media {
                            m.update_playback(playing, pos_ms);
                        }
                        dirty = true;
                    }
                    AudioEvent::Duration { track_key, duration_secs } => {
                        let mut s = st.borrow_mut();
                        if let Some(t) = s.tracks.get_mut(&track_key) {
                            t.duration_secs = duration_secs;
                            let clone = t.clone();
                            let _ = s.db.upsert_track(&clone);
                        }
                        dirty = true;
                    }
                    AudioEvent::Waveform { track_key, peaks_48, gain, duration_secs } => {
                        let mut s = st.borrow_mut();
                        if let Some(t) = s.tracks.get_mut(&track_key) {
                            t.waveform_48 = peaks_48.clone();
                            t.waveform_76 = resample_waveform(&peaks_48, 76);
                            t.loudness_gain = gain;
                            if duration_secs > 0 && t.duration_secs == 0 {
                                t.duration_secs = duration_secs;
                            }
                            s.db.update_track_waveform_and_gain(&track_key, &peaks_48, gain, duration_secs);
                        }
                        dirty = true;
                    }
                    AudioEvent::Ended { track_key } => {
                        if st.borrow().current_key.as_deref() == Some(track_key.as_str()) {
                            ended_auto = true;
                        }
                    }
                    AudioEvent::Error { track_key, kind: err_kind, message } => {
                        enum FallbackKind {
                            FckMirror(String),
                            FckToOriginal(String),
                            RetryMp3(String),
                            Fail,
                        }
                        let kind = {
                            let mut s = st.borrow_mut();
                            if s.current_key.as_deref() != Some(track_key.as_str()) {
                                continue;
                            }
                            if let Some(sb) = s.active_stream_buf.take() {
                                sb.cancel();
                            }
                            let is_codec_err = err_kind == AudioErrorKind::Codec;
                            if is_codec_err {
                                if let Some(cp) = s.db.get_cache_file(&track_key) {
                                    let _ = fs::remove_file(&cp);
                                    s.db.remove_cache_entry(&track_key);
                                }
                                if let Some(t) = s.tracks.get_mut(&track_key) {
                                    t.cached = false;
                                }
                            }
                            if s.active_is_fck_replacement && !s.fck_mirror_tried_for_current {
                                s.fck_mirror_tried_for_current = true;
                                if let Some(mirror) = s
                                    .active_fck_url
                                    .as_deref()
                                    .and_then(fckcensor::jsdelivr_mirror_url)
                                {
                                    s.active_fck_url = Some(mirror.clone());
                                    s.is_buffering = true;
                                    s.buffering_started_at = Some(Instant::now());
                                    FallbackKind::FckMirror(mirror)
                                } else if !s.fck_failed_for_current {
                                    s.fck_failed_for_current = true;
                                    s.active_is_fck_replacement = false;
                                    s.is_buffering = true;
                                    s.buffering_started_at = Some(Instant::now());
                                    match s.tracks.get(&track_key).map(|t| t.source_id.clone()) {
                                        Some(sid) if !sid.is_empty() => FallbackKind::FckToOriginal(sid),
                                        _ => FallbackKind::Fail,
                                    }
                                } else {
                                    FallbackKind::Fail
                                }
                            } else if s.active_is_fck_replacement && !s.fck_failed_for_current {
                                s.fck_failed_for_current = true;
                                s.active_is_fck_replacement = false;
                                s.is_buffering = true;
                                s.buffering_started_at = Some(Instant::now());
                                match s.tracks.get(&track_key).map(|t| t.source_id.clone()) {
                                    Some(sid) if !sid.is_empty() => FallbackKind::FckToOriginal(sid),
                                    _ => FallbackKind::Fail,
                                }
                            } else if !s.mp3_fallback_tried_for_current && is_codec_err {
                                let info = s.tracks.get(&track_key).and_then(|t| {
                                    (t.source == "yandex" && !t.source_id.is_empty())
                                        .then(|| t.source_id.clone())
                                });
                                if let Some(sid) = info {
                                    s.mp3_fallback_tried_for_current = true;
                                    let pos = s.audio.position_ms();
                                    s.pending_fallback_seek_ms = (pos > 1500).then_some(pos);
                                    s.is_buffering = true;
                                    s.buffering_started_at = Some(Instant::now());
                                    FallbackKind::RetryMp3(sid)
                                } else {
                                    s.is_buffering = false;
                                    s.buffering_started_at = None;
                                    s.is_playing = false;
                                    let pos_ms = s.audio.position_ms();
                                    if let Some(m) = &mut s.media {
                                        m.update_playback(false, pos_ms);
                                    }
                                    FallbackKind::Fail
                                }
                            } else {
                                s.is_buffering = false;
                                s.buffering_started_at = None;
                                s.is_playing = false;
                                let pos_ms = s.audio.position_ms();
                                if let Some(m) = &mut s.media {
                                    m.update_playback(false, pos_ms);
                                }
                                FallbackKind::Fail
                            }
                        };
                        match kind {
                            FallbackKind::FckMirror(mirror_url) => {
                                let ext = infer_audio_ext_from_url(&mirror_url);
                                begin_remote_stream(&st, &w, track_key.clone(), mirror_url, ext, false);
                            }
                            FallbackKind::FckToOriginal(sid) => {
                                show_toast(&w, &tt, "Подмена FckCensor недоступна — включаю оригинал", false);
                                let (client, rt, pg) = {
                                    let s = st.borrow();
                                    (s.sources.clone(), Arc::clone(&s.rt), s.play_gen.load(Ordering::SeqCst))
                                };
                                let key_c = track_key.clone();
                                rt.spawn(async move {
                                    let res = match tokio::time::timeout(
                                        Duration::from_secs(12),
                                        client.resolve_stream(&sid),
                                    )
                                    .await
                                    {
                                        Ok(r) => r,
                                        Err(_) => Err("Таймаут получения аудиопотока (12 с)".to_string()),
                                    };
                                    let _ = slint::invoke_from_event_loop(move || {
                                        STREAM_RESOLVE_RESULTS.with(|q| q.borrow_mut().push((pg, key_c, res)));
                                    });
                                });
                            }
                            FallbackKind::RetryMp3(sid) => {
                                show_toast(&w, &tt, "Формат не подошёл — переключаю на MP3…", false);
                                let (client, rt, pg) = {
                                    let s = st.borrow();
                                    (s.sources.clone(), Arc::clone(&s.rt), s.play_gen.load(Ordering::SeqCst))
                                };
                                let key_c = track_key.clone();
                                rt.spawn(async move {
                                    let res = match tokio::time::timeout(
                                        Duration::from_secs(12),
                                        client.resolve_stream_mp3(&sid),
                                    )
                                    .await
                                    {
                                        Ok(r) => r,
                                        Err(_) => Err("Таймаут получения MP3-потока (12 с)".to_string()),
                                    };
                                    let _ = slint::invoke_from_event_loop(move || {
                                        STREAM_RESOLVE_RESULTS.with(|q| q.borrow_mut().push((pg, key_c, res)));
                                    });
                                });
                            }
                            FallbackKind::Fail => {
                                show_toast(&w, &tt, &message, false);
                            }
                        }
                        dirty = true;
                    }
                }
            }

            if ended_auto {
                let (repeat, cur_k, next_k, finished_fb) = {
                    let s = st.borrow();
                    let in_wave = s.playback_ctx == PlaybackContext::Wave;
                    let fb = s.current_track().and_then(|t| {
                        (in_wave && t.source == "yandex" && !t.source_id.is_empty()).then(|| {
                            (s.active_wave_id.clone(), t.source_id.clone(), t.duration_secs.max(0) as f32)
                        })
                    });
                    (s.is_repeat, s.current_key.clone(), s.next_track_key(), fb)
                };
                if let Some((cat, sid, secs)) = finished_fb {
                    let s = st.borrow();
                    let src = s.sources.clone();
                    let rt = Arc::clone(&s.rt);
                    rt.spawn(async move {
                        src.send_rotor_feedback(&cat, "trackFinished", Some(&sid), Some(secs)).await;
                    });
                }
                if repeat {
                    if let Some(k) = cur_k {
                        start_playing_track(&st, &w, &tt, k, false, false);
                    }
                } else if let Some(nk) = next_k {
                    start_playing_track(&st, &w, &tt, nk, false, false);
                } else {
                    {
                        let mut s = st.borrow_mut();
                        let cur = s.current_key.clone();
                        s.wave_page = s.wave_page.wrapping_add(1).max(1);
                        s.wave_played_keys.clear();
                        s.wave_played_pairs.clear();
                        if let Some(c) = cur {
                            s.wave_played_keys.insert(c);
                        }
                    }
                    trigger_wave_fetch(&st, &w, true, false);
                }
                return;
            }

            let new_covers: Vec<(String, Option<PathBuf>)> =
                COVER_RESULTS.with(|cr| cr.borrow_mut().drain(..).collect());
            for (k, maybe_p) in new_covers {
                if let Some(p) = maybe_p {
                    if let Some(loaded) = load_image_from_path(&p) {
                        let mut s = st.borrow_mut();
                        s.images.inflight.remove(&k);
                        s.images.insert(k, loaded);
                        s.cache_stats_dirty.set(true);
                        dirty = true;
                        continue;
                    }
                    let _ = fs::remove_file(&p);
                }
                st.borrow_mut().images.inflight.remove(&k);
            }

            let new_cached: Vec<(String, PathBuf)> = CACHE_COMMITS.with(|cc| cc.borrow_mut().drain(..).collect());
            for (k, p) in new_cached {
                let mut s = st.borrow_mut();
                let evicted = s.cache.commit_audio(&s.db, &k, &p);
                for ek in evicted {
                    if let Some(et) = s.tracks.get_mut(&ek) {
                        et.cached = false;
                    }
                }
                if let Some(t) = s.tracks.get_mut(&k) {
                    t.cached = true;
                }
                s.cache_stats_dirty.set(true);
                dirty = true;
            }

            if let Some(scan) = LOCAL_SCAN_RESULTS.with(|lr| lr.borrow_mut().take()) {
                let LocalScanResult {
                    tracks: local_tracks,
                    accessible_roots,
                } = scan;
                let mut s = st.borrow_mut();
                let mut local_keys = Vec::with_capacity(local_tracks.len());
                let mut valid_local_set = HashSet::with_capacity(local_tracks.len());
                for mut t in local_tracks {
                    if let Some(ex) = s.tracks.get(&t.key) {
                        t.liked = ex.liked;
                        t.disliked = ex.disliked;
                        if !ex.waveform_48.is_empty() {
                            t.waveform_48 = ex.waveform_48.clone();
                            t.waveform_76 = ex.waveform_76.clone();
                            t.loudness_gain = ex.loudness_gain;
                        }
                    }
                    let _ = s.db.upsert_track(&t);
                    valid_local_set.insert(t.key.clone());
                    local_keys.push(t.key.clone());
                    s.tracks.insert(t.key.clone(), t);
                }
                if !accessible_roots.is_empty() {
                    s.tracks.retain(|k, t| {
                        let Some(lp) = t.local_path.as_deref() else {
                            return true;
                        };
                        let p = Path::new(lp);
                        let under_accessible = accessible_roots.iter().any(|r| p.starts_with(r));
                        !under_accessible || valid_local_set.contains(k)
                    });
                    s.db.delete_missing_local_tracks_in_roots(&valid_local_set, &accessible_roots);
                }
                s.local_count = s.tracks.values().filter(|t| t.local_path.is_some()).count() as i32;
                if s.wave_keys.is_empty() {
                    s.rebuild_wave_ranking();
                } else if s.playback_ctx == PlaybackContext::Wave {
                    s.append_wave_candidates(local_keys);
                }
                s.ensure_covers_loaded(ui_w.clone(), &st);
                dirty = true;
            }

            let wave_msgs: Vec<(u64, Result<Vec<Track>, String>)> =
                WAVE_RESULTS.with(|wr| wr.borrow_mut().drain(..).collect());
            for (req_gen, res) in wave_msgs {
                let latest = st.borrow().wave_gen.load(Ordering::SeqCst);
                if req_gen == latest {
                    let mut start_key_now: Option<String> = None;
                    let mut need_topup_now = false;
                    {
                        let mut s = st.borrow_mut();
                        s.wave_loading = false;
                        let auto_play = s.wave_play_on_ready;
                        let is_refill = s.wave_refill_mode;
                        s.wave_play_on_ready = false;
                        s.wave_refill_mode = false;
                        match res {
                            Ok(items) => {
                                let got_any = !items.is_empty();
                                let prev_cur = s.current_key.clone();
                                let mut fetched_keys = Vec::with_capacity(items.len());
                                let mut fetched_set = HashSet::with_capacity(items.len());
                                let mut fetched_order = HashMap::with_capacity(items.len());
                                for (idx, mut t) in items.into_iter().enumerate() {
                                    let _ = s.db.upsert_track(&t);
                                    if let Some(ex) = s.tracks.get(&t.key) {
                                        t.liked = ex.liked;
                                        t.disliked = ex.disliked;
                                        t.cached = ex.cached;
                                        if !ex.waveform_48.is_empty() {
                                            t.waveform_48 = ex.waveform_48.clone();
                                            t.waveform_76 = ex.waveform_76.clone();
                                        }
                                    }
                                    fetched_order.entry(t.key.clone()).or_insert(idx);
                                    fetched_keys.push(t.key.clone());
                                    fetched_set.insert(t.key.clone());
                                    s.tracks.insert(t.key.clone(), t);
                                }
                                s.wave_error.clear();
                                if is_refill || (!auto_play && !s.wave_keys.is_empty() && s.wave_played_keys.len() > 1) {
                                    s.wave_fetched_keys.extend(fetched_set);
                                    s.append_wave_candidates(fetched_keys);
                                } else {
                                    if !fetched_set.is_empty() {
                                        s.wave_fetched_keys = fetched_set;
                                        s.wave_fetched_order = fetched_order;
                                    }
                                    s.rebuild_wave_ranking();

                                    let has_unseen = s.wave_keys.iter().any(|k| {
                                        !s.wave_seen_prev.contains(k)
                                            && !s.wave_played_keys.contains(k)
                                    });
                                    if !has_unseen && !s.wave_keys.is_empty() {
                                        let sid = s.wave_session_id.clone();
                                        s.db.clear_old_wave_history(&sid);
                                        s.wave_seen_prev.clear();
                                        s.rebuild_wave_ranking();
                                    }

                                    let sid = s.wave_session_id.clone();
                                    let shown: Vec<String> = s.wave_keys.iter().take(5).cloned().collect();
                                    s.db.record_wave_shown(&sid, &shown);

                                    if auto_play {
                                        start_key_now = s
                                            .wave_keys
                                            .iter()
                                            .find(|k| {
                                                prev_cur.as_deref() != Some(k.as_str())
                                                    && !s.wave_played_keys.contains(*k)
                                            })
                                            .or_else(|| {
                                                s.wave_keys
                                                    .iter()
                                                    .find(|k| prev_cur.as_deref() != Some(k.as_str()))
                                            })
                                            .or_else(|| s.wave_keys.first())
                                            .cloned();
                                    } else if s.current_key.is_none() {
                                        s.current_key = s.wave_keys.first().cloned();
                                        if let Some(init_k) = s.current_key.clone() {
                                            s.mark_wave_played(&init_k);
                                        }
                                    }
                                }
                                s.ensure_covers_loaded(ui_w.clone(), &st);
                                if got_any
                                    && start_key_now.is_none()
                                    && s.playback_ctx == PlaybackContext::Wave
                                    && s.remaining_wave_tracks() < 6
                                    && s.wave_topup_attempts < 2
                                {
                                    s.wave_topup_attempts += 1;
                                    s.wave_page = s.wave_page.wrapping_add(1).max(1);
                                    need_topup_now = true;
                                } else if s.remaining_wave_tracks() >= 6 {
                                    s.wave_topup_attempts = 0;
                                }
                            }
                            Err(e) => {
                                s.wave_error = e;
                            }
                        }
                    }
                    if let Some(nk) = start_key_now {
                        start_playing_track(&st, &w, &tt, nk, false, false);
                        return;
                    }
                    if need_topup_now {
                        trigger_wave_fetch(&st, &w, false, true);
                    }
                    dirty = true;
                }
            }

            let search_msgs: Vec<(u64, String, Result<Vec<Track>, String>)> =
                SEARCH_RESULTS.with(|sr| sr.borrow_mut().drain(..).collect());
            for (req_gen, q, res) in search_msgs {
                let latest = st.borrow().search_gen.load(Ordering::SeqCst);
                if req_gen == latest {
                    let mut s = st.borrow_mut();
                    s.searching = false;
                    match res {
                        Ok(items) => {
                            if items.is_empty() {
                                s.db.set_negative_cache(&normalize_text(&q), 900);
                            }
                            let blocked = s.db.blocked_artists();
                            let mut keys = Vec::new();
                            for mut t in items {
                                let _ = s.db.upsert_track(&t);
                                if let Some(ex) = s.tracks.get(&t.key) {
                                    t.liked = ex.liked;
                                    t.disliked = ex.disliked;
                                    t.cached = ex.cached;
                                    if !ex.waveform_48.is_empty() {
                                        t.waveform_48 = ex.waveform_48.clone();
                                        t.waveform_76 = ex.waveform_76.clone();
                                        t.loudness_gain = ex.loudness_gain;
                                    }
                                }
                                let is_blocked = artist_names_norm(&t.artist)
                                    .iter()
                                    .any(|a| blocked.contains(a));
                                if !is_blocked {
                                    keys.push(t.key.clone());
                                }
                                s.tracks.insert(t.key.clone(), t);
                            }
                            s.search_result_keys = keys;
                            s.search_error.clear();
                            s.ensure_covers_loaded(ui_w.clone(), &st);
                        }
                        Err(e) => {
                            s.search_error = e;
                            s.search_result_keys.clear();
                        }
                    }
                    dirty = true;
                }
            }

            let lyrics_msgs: Vec<(u64, String, Result<Option<LyricsPayload>, String>)> =
                LYRICS_RESULTS.with(|lr| lr.borrow_mut().drain(..).collect());
            for (req_gen, track_key, res) in lyrics_msgs {
                let latest = st.borrow().lyrics_gen.load(Ordering::SeqCst);
                if req_gen == latest {
                    let mut s = st.borrow_mut();
                    if s.lyrics_track_key.as_deref() != Some(track_key.as_str()) {
                        continue;
                    }
                    s.lyrics_loading = false;
                    match res {
                        Ok(Some(payload)) => {
                            let should_apply = payload.has_synced
                                || (!s.current_lyrics.has_synced
                                    && s.current_lyrics.plain_lines.is_empty());
                            if should_apply {
                                if let Some(t) = s.tracks.get(&track_key).cloned() {
                                    let (disp, _) = s.sources.display_track(&t);
                                    let pk = canonical_pair_key(&disp.title, &disp.artist);
                                    s.db.save_cached_lyrics(&pk, &payload);
                                }
                                s.current_lyrics = payload;
                                s.lyrics_status.clear();
                            }
                        }
                        Ok(None) => {
                            if !s.current_lyrics.has_synced && s.current_lyrics.plain_lines.is_empty() {
                                s.current_lyrics = LyricsPayload::default();
                                s.lyrics_status = "Текст для этого трека не найден".to_string();
                            }
                        }
                        Err(e) => {
                            if !s.current_lyrics.has_synced && s.current_lyrics.plain_lines.is_empty() {
                                s.current_lyrics = LyricsPayload::default();
                                s.lyrics_status = format!("Не удалось загрузить текст: {}", e);
                            }
                        }
                    }
                    dirty = true;
                }
            }

            let preview_lyrics_msgs: Vec<(u64, String, Result<Option<LyricsPayload>, String>)> =
                PREVIEW_LYRICS_RESULTS.with(|lr| lr.borrow_mut().drain(..).collect());
            for (req_gen, track_key, res) in preview_lyrics_msgs {
                let latest = st.borrow().preview_lyrics_gen.load(Ordering::SeqCst);
                if req_gen == latest {
                    let mut s = st.borrow_mut();
                    if s.preview_lyrics_track_key.as_deref() != Some(track_key.as_str()) {
                        continue;
                    }
                    s.preview_lyrics_loading = false;
                    match res {
                        Ok(Some(payload)) => {
                            let should_apply = payload.has_synced
                                || (!s.preview_lyrics.has_synced
                                    && s.preview_lyrics.plain_lines.is_empty());
                            if should_apply {
                                if let Some(t) = s.tracks.get(&track_key).cloned() {
                                    let (disp, _) = s.sources.display_track(&t);
                                    let pk = canonical_pair_key(&disp.title, &disp.artist);
                                    s.db.save_cached_lyrics(&pk, &payload);
                                }
                                s.preview_lyrics = payload;
                                s.preview_lyrics_status.clear();
                            }
                        }
                        Ok(None) => {
                            if !s.preview_lyrics.has_synced
                                && s.preview_lyrics.plain_lines.is_empty()
                            {
                                s.preview_lyrics = LyricsPayload::default();
                                s.preview_lyrics_status =
                                    "Текст для этого трека не найден".to_string();
                            }
                        }
                        Err(e) => {
                            if !s.preview_lyrics.has_synced
                                && s.preview_lyrics.plain_lines.is_empty()
                            {
                                s.preview_lyrics = LyricsPayload::default();
                                s.preview_lyrics_status =
                                    format!("Не удалось загрузить текст: {}", e);
                            }
                        }
                    }
                    dirty = true;
                }
            }

            let artist_msgs: Vec<(u64, Result<ArtistPageData, String>)> =
                ARTIST_RESULTS.with(|ar| ar.borrow_mut().drain(..).collect());
            for (req_gen, res) in artist_msgs {
                let latest = st.borrow().artist_gen.load(Ordering::SeqCst);
                if req_gen == latest {
                    let mut s = st.borrow_mut();
                    s.artist_loading = false;
                    match res {
                        Ok(mut data) => {
                            let mut cover_jobs = Vec::new();
                            if !data.artist_id.is_empty() && !data.cover_url.is_empty() {
                                let ak = format!("art_{}", data.artist_id);
                                if s.images.get(&ak).is_none() {
                                    cover_jobs.push((ak, data.cover_url.clone()));
                                }
                            }
                            for t in data.top_tracks.iter_mut() {
                                if let Some(ex) = s.tracks.get(&t.key) {
                                    t.liked = ex.liked;
                                    t.disliked = ex.disliked;
                                    t.cached = ex.cached;
                                    if !ex.waveform_48.is_empty() {
                                        t.waveform_48 = ex.waveform_48.clone();
                                        t.waveform_76 = ex.waveform_76.clone();
                                    }
                                }
                                let _ = s.db.upsert_track(t);
                                s.tracks.insert(t.key.clone(), t.clone());
                                let (disp, spoofed) = s.sources.display_track(t);
                                if !t.artwork_url.is_empty() && s.images.get(&t.key).is_none() {
                                    cover_jobs.push((t.key.clone(), t.artwork_url.clone()));
                                }
                                if spoofed && !disp.artwork_url.is_empty() {
                                    let fk = format!("fck_{}", t.key);
                                    if s.images.get(&fk).is_none() {
                                        cover_jobs.push((fk, disp.artwork_url));
                                    }
                                }
                            }
                            for r in &data.releases {
                                let rk = format!("rel_{}", r.album_id);
                                if !r.artwork_url.is_empty() && s.images.get(&rk).is_none() {
                                    cover_jobs.push((rk, r.artwork_url.clone()));
                                }
                            }
                            let client = s.sources.clone();
                            let cache = s.cache.clone();
                            let mut queued = Vec::new();
                            for (ck, curl) in cover_jobs.into_iter().take(80) {
                                s.queue_cover_key(ck, curl, &mut queued);
                            }
                            for (ck, curl) in queued {
                                let cl = client.clone();
                                let ca = cache.clone();
                                s.rt.spawn(async move {
                                    let p = cl.fetch_and_cache_cover(&ca, &ck, &curl).await;
                                    let _ = slint::invoke_from_event_loop(move || {
                                        COVER_RESULTS.with(|cr| cr.borrow_mut().push((ck, p)));
                                    });
                                });
                            }
                            s.artist_page = data;
                            s.artist_error.clear();
                        }
                        Err(e) => {
                            s.artist_error = e;
                        }
                    }
                    dirty = true;
                }
            }

            let album_msgs: Vec<(u64, Result<AlbumPageData, String>)> =
                ALBUM_RESULTS.with(|ar| ar.borrow_mut().drain(..).collect());
            for (req_gen, res) in album_msgs {
                let latest = st.borrow().album_gen.load(Ordering::SeqCst);
                if req_gen == latest {
                    let mut s = st.borrow_mut();
                    s.album_loading = false;
                    match res {
                        Ok(mut data) => {
                            let mut cover_jobs = Vec::new();
                            let ak = format!("rel_{}", data.album_id);
                            if !data.artwork_url.is_empty() && s.images.get(&ak).is_none() {
                                cover_jobs.push((ak, data.artwork_url.clone()));
                            }
                            for t in data.tracks.iter_mut() {
                                if let Some(ex) = s.tracks.get(&t.key) {
                                    t.liked = ex.liked;
                                    t.disliked = ex.disliked;
                                    t.cached = ex.cached;
                                    if !ex.waveform_48.is_empty() {
                                        t.waveform_48 = ex.waveform_48.clone();
                                        t.waveform_76 = ex.waveform_76.clone();
                                    }
                                }
                                let _ = s.db.upsert_track(t);
                                s.tracks.insert(t.key.clone(), t.clone());
                                let (disp, spoofed) = s.sources.display_track(t);
                                if !t.artwork_url.is_empty() && s.images.get(&t.key).is_none() {
                                    cover_jobs.push((t.key.clone(), t.artwork_url.clone()));
                                }
                                if spoofed && !disp.artwork_url.is_empty() {
                                    let fk = format!("fck_{}", t.key);
                                    if s.images.get(&fk).is_none() {
                                        cover_jobs.push((fk, disp.artwork_url));
                                    }
                                }
                            }
                            let client = s.sources.clone();
                            let cache = s.cache.clone();
                            let mut queued = Vec::new();
                            for (ck, curl) in cover_jobs.into_iter().take(60) {
                                s.queue_cover_key(ck, curl, &mut queued);
                            }
                            for (ck, curl) in queued {
                                let cl = client.clone();
                                let ca = cache.clone();
                                s.rt.spawn(async move {
                                    let p = cl.fetch_and_cache_cover(&ca, &ck, &curl).await;
                                    let _ = slint::invoke_from_event_loop(move || {
                                        COVER_RESULTS.with(|cr| cr.borrow_mut().push((ck, p)));
                                    });
                                });
                            }
                            s.album_page = data;
                            s.album_error.clear();
                        }
                        Err(e) => {
                            s.album_error = e;
                        }
                    }
                    dirty = true;
                }
            }

            let stream_results: Vec<(u64, String, Result<ResolvedStream, String>)> =
                STREAM_RESOLVE_RESULTS.with(|q| q.borrow_mut().drain(..).collect());
            for (req_gen, key, res) in stream_results {
                let latest_gen = st.borrow().play_gen.load(Ordering::SeqCst);
                if req_gen != latest_gen {
                    continue;
                }
                let is_current = st.borrow().current_key.as_deref() == Some(key.as_str());
                if !is_current {
                    continue;
                }
                match res {
                    Ok(r) => {
                        let allow_cache = {
                            let mut s = st.borrow_mut();
                            if let Some(t) = s.tracks.get_mut(&key) {
                                t.codec = r.ext.clone();
                                t.lossless = r.lossless;
                                t.bitrate_kbps = r.bitrate_kbps;
                                let mut db_copy = t.clone();
                                db_copy.stream_url.clear();
                                let _ = s.db.upsert_track(&db_copy);
                            }
                            s.is_buffering = true;
                            if let Some(resume_ms) = s.pending_fallback_seek_ms.take() {
                                s.audio.send(AudioCmd::SeekMs(resume_ms));
                            }
                            s.cache.is_enabled()
                        };
                        begin_remote_stream(&st, &w, key, r.url, r.ext, allow_cache);
                        dirty = true;
                    }
                    Err(e) => {
                        {
                            let mut s = st.borrow_mut();
                            s.is_buffering = false;
                            s.buffering_started_at = None;
                            s.is_playing = false;
                            let pos_ms = s.audio.position_ms();
                            if let Some(m) = &mut s.media {
                                m.update_playback(false, pos_ms);
                            }
                        }
                        show_toast(&w, &tt, &format!("Не удалось получить поток: {}", e), false);
                        dirty = true;
                    }
                }
            }

            let auth_msgs: Vec<AuthResultMsg> =
                AUTH_RESULTS.with(|r| r.borrow_mut().drain(..).collect());
            for msg in auth_msgs {
                let latest_auth = st.borrow().auth_gen.load(Ordering::SeqCst);
                if msg.req_gen != latest_auth {
                    continue;
                }
                match msg.origin {
                    AuthResultOrigin::Gate { save_on_ok } => {
                        w.set_auth_checking(false);
                        match msg.res {
                            Ok(acct) => {
                                if save_on_ok {
                                    save_yandex_token(&msg.token);
                                }
                                let need_fck = {
                                    let mut s = st.borrow_mut();
                                    s.yandex_token = msg.token.clone();
                                    s.sources.set_token(Some(msg.token.clone()));
                                    s.fck_enabled && !s.sources.fck_loaded() && !s.fck_busy
                                };
                                w.set_yandex_token(SharedString::from(msg.token.as_str()));
                                w.set_auth_error("".into());
                                w.set_auth_allow_offline(false);
                                w.set_auth_gate_open(false);
                                st.borrow().refresh_ui(&w);
                                if need_fck {
                                    trigger_fck_refresh(&st, &w);
                                }
                                trigger_wave_fetch(&st, &w, false, false);
                                let plus_tag = if acct.has_plus { " · Плюс" } else { "" };
                                show_toast(
                                    &w,
                                    &tt,
                                    &format!("Вход выполнен: {}{}", acct.login, plus_tag),
                                    false,
                                );
                            }
                            Err(TokenCheckError::Unauthorized(err_msg)) => {
                                w.set_auth_allow_offline(false);
                                w.set_auth_error(SharedString::from(err_msg.as_str()));
                                w.set_auth_gate_open(true);
                            }
                            Err(TokenCheckError::Network(err_msg)) => {
                                w.set_auth_allow_offline(!save_on_ok);
                                w.set_auth_error(SharedString::from(err_msg.as_str()));
                                w.set_auth_gate_open(true);
                            }
                        }
                    }
                    AuthResultOrigin::Settings => match msg.res {
                        Ok(acct) => {
                            save_yandex_token(&msg.token);
                            {
                                let mut s = st.borrow_mut();
                                s.yandex_token = msg.token.clone();
                                s.sources.set_token(Some(msg.token.clone()));
                            }
                            w.set_yandex_token(SharedString::from(msg.token.as_str()));
                            st.borrow().refresh_ui(&w);
                            trigger_wave_fetch(&st, &w, false, false);
                            show_toast(
                                &w,
                                &tt,
                                &format!("Токен подтверждён: {}", acct.login),
                                false,
                            );
                        }
                        Err(e) => {
                            show_toast(&w, &tt, e.message(), false);
                        }
                    },
                }
            }

            let wf_msgs: Vec<(String, Vec<f32>, Vec<f32>, i32)> =
                WAVEFORM_RESULTS.with(|wr| wr.borrow_mut().drain(..).collect());
            for (wk, peaks_48, vocal_env, dur) in wf_msgs {
                let mut s = st.borrow_mut();
                if let Some(t) = s.tracks.get_mut(&wk) {
                    t.waveform_48 = peaks_48.clone();
                    t.waveform_76 = resample_waveform(&peaks_48, 76);
                    if dur > 0 && t.duration_secs == 0 {
                        t.duration_secs = dur;
                    }
                    let gain = t.loudness_gain;
                    s.db.update_track_waveform_and_gain(&wk, &peaks_48, gain, dur);
                }
                if s.current_key.as_deref() == Some(wk.as_str()) {
                    if !vocal_env.is_empty() {
                        s.current_vocal_env = vocal_env;
                    }
                    dirty = true;
                }
            }

            let pl_msgs: Vec<Result<(String, Vec<Track>), String>> =
                PLAYLIST_IMPORT_RESULTS.with(|r| r.borrow_mut().drain(..).collect());
            for res in pl_msgs {
                w.set_playlist_import_busy(false);
                match res {
                    Ok((title, tracks)) => {
                        let mut added = 0usize;
                        let total = tracks.len();
                        {
                            let mut s = st.borrow_mut();
                            let base_order = s.db.next_like_order();
                            let now_ts = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs() as i64)
                                .unwrap_or(0);
                            for (idx, mut tr) in tracks.into_iter().enumerate() {
                                let order = base_order + idx as i64;
                                tr.liked = true;
                                tr.disliked = false;
                                let was_liked = s
                                    .tracks
                                    .get(&tr.key)
                                    .map(|ex| ex.liked)
                                    .unwrap_or(false);
                                if let Some(ex) = s.tracks.get_mut(&tr.key) {
                                    ex.liked = true;
                                    ex.disliked = false;
                                } else {
                                    let _ = s.db.upsert_track(&tr);
                                    s.tracks.insert(tr.key.clone(), tr.clone());
                                }
                                if !was_liked {
                                    let _ = s.db.set_like_ordered(
                                        &tr.key,
                                        &tr.artist,
                                        &tr.genre,
                                        order,
                                        1,
                                        true,
                                    );
                                    s.like_order.insert(tr.key.clone(), (1, order, now_ts));
                                    added += 1;
                                }
                            }
                            s.ensure_covers_loaded(w.as_weak(), &st);
                        }
                        let msg = if total == 0 {
                            format!("Плейлист «{title}» пуст или недоступен")
                        } else {
                            format!("Импортировано «{title}»: +{added} новых (всего {total})")
                        };
                        w.set_playlist_import_status(SharedString::from(msg.as_str()));
                        show_toast(&w, &tt, &msg, false);
                        dirty = true;
                    }
                    Err(e) => {
                        w.set_playlist_import_status(SharedString::from(e.as_str()));
                        show_toast(&w, &tt, &e, false);
                    }
                }
            }

            let fck_msgs: Vec<(u64, Result<(), String>)> =
                FCK_RESULTS.with(|r| r.borrow_mut().drain(..).collect());
            for (req_gen, res) in fck_msgs {
                let latest = st.borrow().fck_gen.load(Ordering::SeqCst);
                if req_gen == latest {
                    let (toast_msg, reload_covers) = {
                        let mut s = st.borrow_mut();
                        s.fck_busy = false;
                        match res {
                            Ok(()) => {
                                let status = s.sources.fck_status();
                                s.fck_status = status;
                                ("Список FckCensor обновлён".to_string(), true)
                            }
                            Err(e) => {
                                s.fck_status = format!("Ошибка загрузки: {}", e);
                                (format!("FckCensor: {}", e), false)
                            }
                        }
                    };
                    if reload_covers {
                        st.borrow_mut().ensure_covers_loaded(w.as_weak(), &st);
                    }
                    show_toast(&w, &tt, &toast_msg, false);
                    dirty = true;
                }
            }

            while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                match ev {
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } => {
                        rm_pump();
                    }
                    TrayIconEvent::Click {
                        button: MouseButton::Right,
                        button_state: MouseButtonState::Up,
                        ..
                    } => {
                        if *tof_pump.borrow() {
                            htp_pump();
                        } else if let Some(tp) = tp_w.upgrade() {
                            sync_pump();
                            *tof_pump.borrow_mut() = true;
                            *toa_pump.borrow_mut() = Some(Instant::now());
                            let _ = tp.show();
                            tp.window().with_winit_window(|ww| {
                                ww.set_visible(true);
                                ww.focus_window();
                                if let Some(hp) = winit_hwnd_ptr(ww) {
                                    position_tray_popup_win32(hp, 280, 184);
                                    apply_window_corners(hp, false);
                                }
                                ww.request_redraw();
                            });
                        }
                    }
                    _ => {}
                }
            }

            if *tof_pump.borrow() {
                let past_grace = toa_pump
                    .borrow()
                    .map(|t| t.elapsed() >= Duration::from_millis(280))
                    .unwrap_or(true);
                if past_grace {
                    let focused = tp_w
                        .upgrade()
                        .map(|tp| {
                            let mut fg = true;
                            tp.window().with_winit_window(|ww| {
                                if let Some(hp) = winit_hwnd_ptr(ww) {
                                    fg = is_hwnd_foreground(hp);
                                }
                            });
                            fg
                        })
                        .unwrap_or(false);
                    if !focused {
                        htp_pump();
                    }
                }
            }

            let buf_timeout = {
                let mut s = st.borrow_mut();
                if s.is_buffering && s.audio.position_ms() > 0 {
                    s.is_buffering = false;
                    s.buffering_started_at = None;
                    dirty = true;
                    false
                } else if s.is_buffering
                    && s.buffering_started_at
                        .map(|t| t.elapsed() >= Duration::from_secs(18))
                        .unwrap_or(false)
                {
                    if let Some(sb) = s.active_stream_buf.take() {
                        sb.cancel();
                    }
                    s.audio.send(AudioCmd::Stop);
                    s.is_buffering = false;
                    s.buffering_started_at = None;
                    s.is_playing = false;
                    if let Some(m) = &mut s.media {
                        m.update_playback(false, 0);
                    }
                    dirty = true;
                    true
                } else {
                    false
                }
            };
            if buf_timeout {
                show_toast(&w, &tt, "Таймаут буферизации — попробуйте другой трек", false);
            }

            if dirty && *tof_pump.borrow() {
                sync_pump();
            }
            let (win_hidden, win_focused, pending_dirty) = {
                let s = st.borrow();
                (s.window_hidden, s.window_focused, s.pending_ui_dirty)
            };
            if dirty || pending_dirty {
                if !win_hidden && win_focused {
                    st.borrow_mut().pending_ui_dirty = false;
                    st.borrow().refresh_ui(&w);
                    if regained_focus {
                        w.window().with_winit_window(|ww| {
                            ww.request_redraw();
                        });
                    }
                } else {
                    st.borrow_mut().pending_ui_dirty = true;
                }
            }
        });
    }

    let progress_timer = Timer::default();
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        progress_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let Some(w) = ui_w.upgrade() else { return };
            let s = st.borrow();
            if s.window_hidden || !s.window_focused || !s.is_playing {
                return;
            }
            if w.get_fullscreen_open() && w.get_fullscreen_mode() == 2 {
                return;
            }
            if let Some(cur) = s.current_track() {
                let dur_ms = (cur.duration_secs.max(1) as u64) * 1000;
                let pos_ms = s.audio.position_ms();
                w.set_progress((pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0));
                let pos_s = (pos_ms / 1000) as i32;
                if s.last_ui_time_secs.get() != pos_s {
                    s.last_ui_time_secs.set(pos_s);
                    w.set_current_time(SharedString::from(format_time(pos_s)));
                }
            }
        });
    }

    let karaoke_timer = Timer::default();
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        karaoke_timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
            let Some(w) = ui_w.upgrade() else { return };
            let in_fs_karaoke = w.get_fullscreen_open() && w.get_fullscreen_mode() == 2;
            let in_home_karaoke = !w.get_fullscreen_open() && w.get_active_page() == 0 && w.get_home_karaoke_open();
            if !in_fs_karaoke && !in_home_karaoke {
                return;
            }
            let s = st.borrow();
            if s.window_hidden || !s.window_focused || !s.is_playing {
                return;
            }
            if !in_home_karaoke && s.preview_lyrics_track_key.is_some() {
                return;
            }
            if let Some(cur) = s.current_track() {
                let dur_ms = (cur.duration_secs.max(1) as u64) * 1000;
                let pos_ms = s.audio.position_ms();
                let reduced = w.global::<Theme>().get_reduced_motion();
                if reduced {
                    w.set_vocal_energy(0.0);
                    w.set_vocal_onset(0.0);
                    w.set_bass_energy(0.0);
                    w.set_karaoke_gap_active(false);
                } else {
                    let vt = s.audio.vocal_telemetry();
                    w.set_vocal_energy(vt.vocal_energy);
                    w.set_vocal_onset(vt.vocal_onset);
                    w.set_bass_energy(vt.bass_energy);
                }
                w.set_progress((pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0));
                let pos_s = (pos_ms / 1000) as i32;
                if s.last_ui_time_secs.get() != pos_s {
                    s.last_ui_time_secs.set(pos_s);
                    w.set_current_time(SharedString::from(format_time(pos_s)));
                }
                s.sync_lyrics_models(&w, false);
            }
        });
    }

    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_navigate(move |page| {
            let mut s = st.borrow_mut();
            s.navigate_to(page);
            if let Some(w) = ui_w.upgrade() {
                if s.active_page == 6 {
                    s.ensure_theme_previews_loaded(&w);
                    s.cache_stats_dirty.set(true);
                }
                s.ensure_covers_loaded(w.as_weak(), &st);
                s.refresh_ui(&w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_nav_back(move || {
            let mut s = st.borrow_mut();
            if s.nav_index > 0 {
                s.nav_index -= 1;
                s.active_page = s.nav_history[s.nav_index];
                if let Some(w) = ui_w.upgrade() {
                    if s.active_page == 6 {
                        s.ensure_theme_previews_loaded(&w);
                        s.cache_stats_dirty.set(true);
                    }
                    s.ensure_covers_loaded(w.as_weak(), &st);
                    s.refresh_ui(&w);
                }
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_nav_forward(move || {
            let mut s = st.borrow_mut();
            if s.nav_index + 1 < s.nav_history.len() {
                s.nav_index += 1;
                s.active_page = s.nav_history[s.nav_index];
                if let Some(w) = ui_w.upgrade() {
                    if s.active_page == 6 {
                        s.ensure_theme_previews_loaded(&w);
                        s.cache_stats_dirty.set(true);
                    }
                    s.ensure_covers_loaded(w.as_weak(), &st);
                    s.refresh_ui(&w);
                }
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_play_pause(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let (has_engine_playing, cur_key, is_playing) = {
                let s = st.borrow();
                (s.audio.is_playing(), s.current_key.clone(), s.is_playing)
            };
            if is_playing {
                st.borrow().audio.send(AudioCmd::Pause);
                st.borrow_mut().is_playing = false;
                w.set_is_playing(false);
            } else if st.borrow().audio.has_active_track() || has_engine_playing {
                st.borrow().audio.send(AudioCmd::Resume);
                st.borrow_mut().is_playing = true;
                w.set_is_playing(true);
            } else if let Some(k) = cur_key {
                start_playing_track(&st, &w, &tt, k, false, false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_next_track(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let nk = st.borrow().next_track_key();
            if let Some(k) = nk {
                start_playing_track(&st, &w, &tt, k, false, true);
            } else {
                {
                    let mut s = st.borrow_mut();
                    let cur = s.current_key.clone();
                    s.wave_page = s.wave_page.wrapping_add(1).max(1);
                    s.wave_played_keys.clear();
                    s.wave_played_pairs.clear();
                    if let Some(c) = cur {
                        s.wave_played_keys.insert(c);
                    }
                }
                trigger_wave_fetch(&st, &w, true, false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_prev_track(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let pk = st.borrow().prev_track_key();
            if let Some(k) = pk {
                start_playing_track(&st, &w, &tt, k, false, false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_toggle_shuffle(move || {
            let mut s = st.borrow_mut();
            s.is_shuffle = !s.is_shuffle;
            let v = s.is_shuffle;
            drop(s);
            if let Some(w) = ui_w.upgrade() {
                w.set_is_shuffle(v);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_toggle_repeat(move || {
            let mut s = st.borrow_mut();
            s.is_repeat = !s.is_repeat;
            let v = s.is_repeat;
            drop(s);
            if let Some(w) = ui_w.upgrade() {
                w.set_is_repeat(v);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_toggle_like_current(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let Some(k) = s.current_key.clone() else { return };
            let Some((title, artist, genre, now_liked)) = s.tracks.get_mut(&k).map(|t| {
                t.liked = !t.liked;
                if t.liked {
                    t.disliked = false;
                }
                (t.title.clone(), t.artist.clone(), t.genre.clone(), t.liked)
            }) else {
                return;
            };
            for ct in s.artist_page.top_tracks.iter_mut() {
                if ct.key == k {
                    ct.liked = now_liked;
                    if now_liked {
                        ct.disliked = false;
                    }
                }
            }
            for ct in s.album_page.tracks.iter_mut() {
                if ct.key == k {
                    ct.liked = now_liked;
                    if now_liked {
                        ct.disliked = false;
                    }
                }
            }
            let _ = s.db.set_like(&k, &artist, &genre, now_liked);
            if now_liked {
                s.like_order = s.db.load_like_order();
                if s.playback_ctx == PlaybackContext::Wave {
                    if let Some(t) = s.tracks.get(&k) {
                        if t.source == "yandex" && !t.source_id.is_empty() {
                            let cat = s.active_wave_id.clone();
                            let sid = t.source_id.clone();
                            let src = s.sources.clone();
                            let rt = Arc::clone(&s.rt);
                            rt.spawn(async move {
                                src.send_rotor_feedback(&cat, "like", Some(&sid), None).await;
                            });
                        }
                    }
                }
            } else {
                s.like_order.remove(&k);
            }
            s.refresh_ui(&w);
            show_toast(
                &w,
                &tt,
                &if now_liked {
                    format!("«{}» сохранено", title)
                } else {
                    format!("«{}» убрано из сохранённого", title)
                },
                false,
            );
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_dislike_current(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let result = {
                let mut s = st.borrow_mut();
                let Some(k) = s.current_key.clone() else { return };
                let was_disliked = s.tracks.get(&k).map(|t| t.disliked).unwrap_or(false);
                if was_disliked {
                    let Some((title, artist, genre)) = s.tracks.get_mut(&k).map(|t| {
                        t.disliked = false;
                        (t.title.clone(), t.artist.clone(), t.genre.clone())
                    }) else {
                        return;
                    };
                    for ct in s.artist_page.top_tracks.iter_mut() {
                        if ct.key == k {
                            ct.disliked = false;
                        }
                    }
                    for ct in s.album_page.tracks.iter_mut() {
                        if ct.key == k {
                            ct.disliked = false;
                        }
                    }
                    let _ = s.db.set_dislike(&k, &artist, &genre, false);
                    s.refresh_ui(&w);
                    Ok(title)
                } else {
                    let was_liked = s.tracks.get(&k).map(|t| t.liked).unwrap_or(false);
                    let Some((title, artist, genre)) = s.tracks.get_mut(&k).map(|t| {
                        t.disliked = true;
                        t.liked = false;
                        (t.title.clone(), t.artist.clone(), t.genre.clone())
                    }) else {
                        return;
                    };
                    for ct in s.artist_page.top_tracks.iter_mut() {
                        if ct.key == k {
                            ct.disliked = true;
                            ct.liked = false;
                        }
                    }
                    for ct in s.album_page.tracks.iter_mut() {
                        if ct.key == k {
                            ct.disliked = true;
                            ct.liked = false;
                        }
                    }
                    let prev_ord = s.like_order.remove(&k);
                    if s.active_page == 3 && was_liked {
                        s.saved_session_pinned.insert(k.clone(), prev_ord.unwrap_or((0, 0, 0)));
                    }
                    let _ = s.db.set_dislike(&k, &artist, &genre, true);
                    if s.playback_ctx == PlaybackContext::Wave {
                        if let Some(t) = s.tracks.get(&k) {
                            if t.source == "yandex" && !t.source_id.is_empty() {
                                let cat = s.active_wave_id.clone();
                                let sid = t.source_id.clone();
                                let src = s.sources.clone();
                                let rt = Arc::clone(&s.rt);
                                rt.spawn(async move {
                                    src.send_rotor_feedback(&cat, "dislike", Some(&sid), None).await;
                                });
                            }
                        }
                    }
                    s.last_blocked_artist = None;
                    s.last_disliked = Some((k.clone(), Some(k.clone())));
                    s.remove_from_wave(&k, Some(&artist));
                    s.refresh_ui(&w);
                    Err(title)
                }
            };
            match result {
                Ok(title) => {
                    show_toast(&w, &tt, &format!("«{}» убрано из «Не нравится»", title), false);
                }
                Err(title) => {
                    show_toast(&w, &tt, &format!("«{}» скрыт из «Моей волны»", title), true);
                }
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_toast_undo(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let (blocked_undo, dislike_undo) = {
                let mut s = st.borrow_mut();
                if let Some((artist_name, was_cur)) = s.last_blocked_artist.take() {
                    let _ = s.db.unblock_artist(&artist_name);
                    s.refresh_ui(&w);
                    (Some((artist_name, was_cur)), None)
                } else if let Some((dk, was_cur)) = s.last_disliked.take() {
                    if let Some(t) = s.tracks.get_mut(&dk) {
                        t.disliked = false;
                        let (artist, genre) = (t.artist.clone(), t.genre.clone());
                        let _ = s.db.set_dislike(&dk, &artist, &genre, false);
                    }
                    for ct in s.artist_page.top_tracks.iter_mut() {
                        if ct.key == dk {
                            ct.disliked = false;
                        }
                    }
                    for ct in s.album_page.tracks.iter_mut() {
                        if ct.key == dk {
                            ct.disliked = false;
                        }
                    }
                    s.refresh_ui(&w);
                    (None, Some((dk, was_cur)))
                } else {
                    (None, None)
                }
            };
            w.set_toast_visible(false);
            if let Some((_, Some(cur_k))) = blocked_undo {
                start_playing_track(&st, &w, &tt, cur_k, false, false);
            } else if let Some((dk, Some(_))) = dislike_undo {
                start_playing_track(&st, &w, &tt, dk, false, false);
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_toast_dismiss(move || {
            if let Some(w) = ui_w.upgrade() {
                w.set_toast_visible(false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_toggle_like_track(move |key| {
            let k = key.to_string();
            let toast_msg = {
                let mut s = st.borrow_mut();
                if !s.tracks.contains_key(&k) {
                    let cat = s
                        .artist_page
                        .top_tracks
                        .iter()
                        .chain(s.album_page.tracks.iter())
                        .find(|t| t.key == k)
                        .cloned();
                    if let Some(c) = cat {
                        let _ = s.db.upsert_track(&c);
                        s.tracks.insert(k.clone(), c);
                    }
                }
                let was_disliked = s.tracks.get(&k).map(|t| t.disliked).unwrap_or(false);
                let res = s.tracks.get_mut(&k).map(|t| {
                    t.liked = !t.liked;
                    if t.liked {
                        t.disliked = false;
                    }
                    (t.title.clone(), t.artist.clone(), t.genre.clone(), t.liked)
                });
                if let Some((title, artist, genre, now_liked)) = res {
                    let _ = s.db.set_like(&k, &artist, &genre, now_liked);
                    if now_liked {
                        if was_disliked {
                            let _ = s.db.set_dislike(&k, &artist, &genre, false);
                        }
                        s.like_order = s.db.load_like_order();
                        if s.playback_ctx == PlaybackContext::Wave {
                            if let Some(t) = s.tracks.get(&k) {
                                if t.source == "yandex" && !t.source_id.is_empty() {
                                    let cat = s.active_wave_id.clone();
                                    let sid = t.source_id.clone();
                                    let src = s.sources.clone();
                                    let rt = Arc::clone(&s.rt);
                                    rt.spawn(async move {
                                        src.send_rotor_feedback(&cat, "like", Some(&sid), None).await;
                                    });
                                }
                            }
                        }
                    } else {
                        s.like_order.remove(&k);
                    }
                    for ct in s.artist_page.top_tracks.iter_mut() {
                        if ct.key == k {
                            ct.liked = now_liked;
                            if now_liked {
                                ct.disliked = false;
                            }
                        }
                    }
                    for ct in s.album_page.tracks.iter_mut() {
                        if ct.key == k {
                            ct.liked = now_liked;
                            if now_liked {
                                ct.disliked = false;
                            }
                        }
                    }
                    Some(if now_liked {
                        format!("«{}» сохранено", title)
                    } else {
                        format!("«{}» убрано из сохранённого", title)
                    })
                } else {
                    None
                }
            };
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
                if let Some(msg) = toast_msg {
                    show_toast(&w, &tt, &msg, false);
                }
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_dislike_track(move |key| {
            let Some(w) = ui_w.upgrade() else { return };
            let k = key.to_string();
            let result = {
                let mut s = st.borrow_mut();
                if !s.tracks.contains_key(&k) {
                    let cat = s
                        .artist_page
                        .top_tracks
                        .iter()
                        .chain(s.album_page.tracks.iter())
                        .find(|t| t.key == k)
                        .cloned();
                    if let Some(c) = cat {
                        let _ = s.db.upsert_track(&c);
                        s.tracks.insert(k.clone(), c);
                    }
                }
                let was_disliked = s.tracks.get(&k).map(|t| t.disliked).unwrap_or(false);
                if was_disliked {
                    let Some((title, artist, genre)) = s.tracks.get_mut(&k).map(|t| {
                        t.disliked = false;
                        (t.title.clone(), t.artist.clone(), t.genre.clone())
                    }) else {
                        return;
                    };
                    for ct in s.artist_page.top_tracks.iter_mut() {
                        if ct.key == k {
                            ct.disliked = false;
                        }
                    }
                    for ct in s.album_page.tracks.iter_mut() {
                        if ct.key == k {
                            ct.disliked = false;
                        }
                    }
                    let _ = s.db.set_dislike(&k, &artist, &genre, false);
                    s.refresh_ui(&w);
                    Ok(title)
                } else {
                    let is_cur = s.current_key.as_deref() == Some(k.as_str());
                    let was_liked = s.tracks.get(&k).map(|t| t.liked).unwrap_or(false);
                    let Some((title, artist, genre)) = s.tracks.get_mut(&k).map(|t| {
                        t.disliked = true;
                        t.liked = false;
                        (t.title.clone(), t.artist.clone(), t.genre.clone())
                    }) else {
                        return;
                    };
                    for ct in s.artist_page.top_tracks.iter_mut() {
                        if ct.key == k {
                            ct.disliked = true;
                            ct.liked = false;
                        }
                    }
                    for ct in s.album_page.tracks.iter_mut() {
                        if ct.key == k {
                            ct.disliked = true;
                            ct.liked = false;
                        }
                    }
                    let prev_ord = s.like_order.remove(&k);
                    if s.active_page == 3 && was_liked {
                        s.saved_session_pinned.insert(k.clone(), prev_ord.unwrap_or((0, 0, 0)));
                    }
                    let _ = s.db.set_dislike(&k, &artist, &genre, true);
                    if s.playback_ctx == PlaybackContext::Wave {
                        if let Some(t) = s.tracks.get(&k) {
                            if t.source == "yandex" && !t.source_id.is_empty() {
                                let cat = s.active_wave_id.clone();
                                let sid = t.source_id.clone();
                                let src = s.sources.clone();
                                let rt = Arc::clone(&s.rt);
                                rt.spawn(async move {
                                    src.send_rotor_feedback(&cat, "dislike", Some(&sid), None).await;
                                });
                            }
                        }
                    }
                    s.last_blocked_artist = None;
                    s.last_disliked = Some((k.clone(), if is_cur { Some(k.clone()) } else { None }));
                    s.remove_from_wave(&k, Some(&artist));
                    s.refresh_ui(&w);
                    Err(title)
                }
            };
            match result {
                Ok(title) => {
                    show_toast(&w, &tt, &format!("«{}» убрано из «Не нравится»", title), false);
                }
                Err(title) => {
                    show_toast(&w, &tt, &format!("«{}» скрыт из «Моей волны»", title), true);
                }
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let _tt = Rc::clone(&toast_timer);
        ui.on_open_track_lyrics(move |key, _mode| {
            let Some(w) = ui_w.upgrade() else { return };
            let k = key.to_string();
            let (ensure_track, is_current) = {
                let mut s = st.borrow_mut();
                if !s.tracks.contains_key(&k) {
                    let cat = s
                        .artist_page
                        .top_tracks
                        .iter()
                        .chain(s.album_page.tracks.iter())
                        .find(|t| t.key == k)
                        .cloned();
                    if let Some(c) = cat {
                        let _ = s.db.upsert_track(&c);
                        s.tracks.insert(k.clone(), c);
                    }
                }
                let is_cur = s.current_key.as_deref() == Some(k.as_str());
                (s.tracks.get(&k).cloned(), is_cur)
            };
            if let Some(tr) = ensure_track {
                if is_current {
                    st.borrow_mut().clear_lyrics_preview_state();
                    trigger_lyrics_fetch(&st, &w, &tr);
                } else {
                    trigger_preview_lyrics_fetch(&st, &w, &tr);
                    st.borrow_mut().ensure_covers_loaded(w.as_weak(), &st);
                }
                st.borrow().refresh_ui(&w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_clear_lyrics_preview(move || {
            let had_preview = {
                let mut s = st.borrow_mut();
                if s.preview_lyrics_track_key.is_some() {
                    s.clear_lyrics_preview_state();
                    true
                } else {
                    false
                }
            };
            if had_preview {
                if let Some(w) = ui_w.upgrade() {
                    st.borrow().refresh_ui(&w);
                }
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_play_lyrics_preview(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let target = {
                let mut s = st.borrow_mut();
                let pk = s.preview_lyrics_track_key.clone();
                if pk.is_some() {
                    s.clear_lyrics_preview_state();
                }
                pk
            };
            if let Some(k) = target {
                start_playing_track(&st, &w, &tt, k, false, false);
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_copy_track_text(move |text| {
            let ok = copy_text_to_clipboard(text.as_str());
            if let Some(w) = ui_w.upgrade() {
                show_toast(
                    &w,
                    &tt,
                    if ok {
                        "Скопировано в буфер обмена"
                    } else {
                        "Не удалось скопировать"
                    },
                    false,
                );
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_restore_disliked(move |key| {
            let k = key.to_string();
            let mut s = st.borrow_mut();
            let mut title = String::new();
            if let Some(t) = s.tracks.get_mut(&k) {
                t.disliked = false;
                title = t.title.clone();
                let (artist, genre) = (t.artist.clone(), t.genre.clone());
                let _ = s.db.set_dislike(&k, &artist, &genre, false);
            }
            drop(s);
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
                show_toast(&w, &tt, &format!("«{}» возвращён в волну", title), false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_unblock_artist(move |artist_name| {
            let name = artist_name.trim().to_string();
            if name.is_empty() {
                return;
            }
            {
                let mut s = st.borrow_mut();
                let _ = s.db.unblock_artist(&name);
                if s.last_blocked_artist
                    .as_ref()
                    .map(|(n, _)| n.eq_ignore_ascii_case(&name))
                    .unwrap_or(false)
                {
                    s.last_blocked_artist = None;
                }
            }
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
                show_toast(&w, &tt, &format!("«{}» снова в рекомендациях", name), false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_block_track_artist(move |key| {
            let Some(w) = ui_w.upgrade() else { return };
            let k = key.to_string();
            let (artist_label, is_current, next_k) = {
                let mut s = st.borrow_mut();
                if !s.tracks.contains_key(&k) {
                    let cat = s
                        .artist_page
                        .top_tracks
                        .iter()
                        .chain(s.album_page.tracks.iter())
                        .find(|t| t.key == k)
                        .cloned();
                    if let Some(c) = cat {
                        let _ = s.db.upsert_track(&c);
                        s.tracks.insert(k.clone(), c);
                    }
                }
                let Some(tr) = s.tracks.get(&k).cloned() else {
                    return;
                };
                let primary_name = split_artist_chips(&tr.artist, &tr.artist_id)
                    .into_iter()
                    .next()
                    .map(|(n, _, _)| n)
                    .unwrap_or_else(|| tr.artist.clone());
                let primary_clean = {
                    let low = primary_name.to_lowercase();
                    let mut cut = primary_name.len();
                    for sep in [" feat. ", " ft. ", " feat ", " ft ", " x "] {
                        if let Some(pos) = low.find(sep) {
                            cut = cut.min(pos);
                        }
                    }
                    primary_name
                        .get(..cut)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| primary_name.clone())
                };
                let _ = s.db.block_artist(&primary_clean);
                if s.playback_ctx == PlaybackContext::Wave
                    && tr.source == "yandex"
                    && !tr.source_id.is_empty()
                {
                    let cat = s.active_wave_id.clone();
                    let sid = tr.source_id.clone();
                    let src = s.sources.clone();
                    let rt = Arc::clone(&s.rt);
                    rt.spawn(async move {
                        src.send_rotor_feedback(&cat, "dislike", Some(&sid), None).await;
                    });
                }
                let is_cur = s.current_key.as_deref() == Some(k.as_str());
                s.last_disliked = None;
                s.last_blocked_artist = Some((
                    primary_clean.clone(),
                    if is_cur { Some(k.clone()) } else { None },
                ));
                s.remove_from_wave(&k, Some(&primary_clean));
                let nk = if is_cur { s.next_track_key() } else { None };
                (primary_clean, is_cur, nk)
            };
            if is_current {
                if let Some(nk) = next_k {
                    start_playing_track(&st, &w, &tt, nk, false, false);
                } else {
                    st.borrow().audio.send(AudioCmd::Stop);
                    st.borrow_mut().current_key = None;
                    st.borrow_mut().is_playing = false;
                    st.borrow().refresh_ui(&w);
                }
            } else {
                st.borrow().refresh_ui(&w);
            }
            show_toast(
                &w,
                &tt,
                &format!("Больше не рекомендуем: «{}»", artist_label),
                true,
            );
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_play_track(move |key| {
            if let Some(w) = ui_w.upgrade() {
                {
                    let mut s = st.borrow_mut();
                    s.playback_ctx = match s.active_page {
                        3 => PlaybackContext::Saved,
                        2 => {
                            if w.get_history_tab() == 1 {
                                s.history_playlist_keys = s.db.recent_search_played_keys(100);
                                PlaybackContext::HistorySearch
                            } else {
                                s.history_playlist_keys = s.db.recent_listened_keys(100);
                                PlaybackContext::HistoryListened
                            }
                        }
                        5 => PlaybackContext::Search,
                        9 => PlaybackContext::Local,
                        _ => PlaybackContext::Wave,
                    };
                }
                start_playing_track(&st, &w, &tt, key.to_string(), false, true);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_play_track_from_search(move |key| {
            if let Some(w) = ui_w.upgrade() {
                {
                    let mut s = st.borrow_mut();
                    s.playback_ctx = PlaybackContext::Search;
                    let q = s.search_query.clone();
                    s.db.record_search_query(&q);
                }
                start_playing_track(&st, &w, &tt, key.to_string(), true, true);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_open_artist(move |artist_name, artist_id| {
            let name = artist_name.trim().to_string();
            let aid = artist_id.trim().to_string();
            if name.is_empty() {
                return;
            }
            let (req_gen, client, rt) = {
                let mut s = st.borrow_mut();
                let req_gen = s.artist_gen.fetch_add(1, Ordering::SeqCst) + 1;
                s.artist_loading = true;
                s.artist_error.clear();
                s.artist_page = ArtistPageData {
                    artist_id: aid.clone(),
                    name: name.clone(),
                    ..Default::default()
                };
                s.navigate_to(7);
                (req_gen, s.sources.clone(), Arc::clone(&s.rt))
            };
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
            }
            rt.spawn(async move {
                let res = fetch_artist_page(&client, &name, &aid).await;
                let _ = slint::invoke_from_event_loop(move || {
                    ARTIST_RESULTS.with(|ar| ar.borrow_mut().push((req_gen, res)));
                });
            });
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_open_album(move |album_id, title, artist| {
            let aid = album_id.trim().to_string();
            let t = title.trim().to_string();
            let a = artist.trim().to_string();
            if t.is_empty() && aid.is_empty() {
                return;
            }
            let (req_gen, client, rt) = {
                let mut s = st.borrow_mut();
                let req_gen = s.album_gen.fetch_add(1, Ordering::SeqCst) + 1;
                s.album_loading = true;
                s.album_error.clear();
                s.album_page = AlbumPageData {
                    album_id: aid.clone(),
                    title: t.clone(),
                    artist: a.clone(),
                    ..Default::default()
                };
                s.navigate_to(8);
                (req_gen, s.sources.clone(), Arc::clone(&s.rt))
            };
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
            }
            rt.spawn(async move {
                let res = fetch_album_page(&client, &aid, &t, &a).await;
                let _ = slint::invoke_from_event_loop(move || {
                    ALBUM_RESULTS.with(|ar| ar.borrow_mut().push((req_gen, res)));
                });
            });
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_play_catalog_track(move |key| {
            let Some(w) = ui_w.upgrade() else { return };
            let k = key.to_string();
            let maybe_cat = {
                let s = st.borrow();
                s.artist_page
                    .top_tracks
                    .iter()
                    .chain(s.album_page.tracks.iter())
                    .find(|t| t.key == k)
                    .cloned()
            };
            if let Some(cat) = maybe_cat {
                let mut s = st.borrow_mut();
                if !s.tracks.contains_key(&k) {
                    let _ = s.db.upsert_track(&cat);
                    s.tracks.insert(k.clone(), cat);
                }
            }
            {
                let mut s = st.borrow_mut();
                s.playback_ctx = if s.active_page == 7 {
                    PlaybackContext::Artist
                } else if s.active_page == 8 {
                    if s.album_page.tracks.len() <= 1 {
                        PlaybackContext::Wave
                    } else {
                        PlaybackContext::Album
                    }
                } else {
                    s.playback_ctx
                };
            }
            start_playing_track(&st, &w, &tt, k, false, false);
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_seek(move |frac| {
            let Some(w) = ui_w.upgrade() else { return };
            let restart_key = {
                let s = st.borrow();
                let Some(cur) = s.current_track() else { return };
                if cur.duration_secs <= 0 {
                    return;
                }
                let dur_ms = (cur.duration_secs as u64) * 1000;
                let target_ms = ((dur_ms as f32) * frac.clamp(0.0, 1.0)).round() as u64;
                s.audio.send(AudioCmd::SeekMs(target_ms));
                w.set_progress(frac.clamp(0.0, 1.0));
                w.set_current_time(SharedString::from(format_time((target_ms / 1000) as i32)));
                if s.is_playing && !s.is_buffering && !s.audio.has_active_track() {
                    Some(cur.key.clone())
                } else {
                    None
                }
            };
            if let Some(k) = restart_key {
                start_playing_track(&st, &w, &tt, k, false, false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_seek_secs(move |secs| {
            let Some(w) = ui_w.upgrade() else { return };
            let s = st.borrow();
            let Some(cur) = s.current_track() else { return };
            let dur_ms = (cur.duration_secs.max(1) as u64) * 1000;
            let target_ms = ((secs.max(0) as u64) * 1000).min(dur_ms);
            s.audio.send(AudioCmd::SeekMs(target_ms));
            w.set_progress((target_ms as f32 / dur_ms as f32).clamp(0.0, 1.0));
            w.set_current_time(SharedString::from(format_time((target_ms / 1000) as i32)));
        });
    }
    let volume_save_timer = Rc::new(Timer::default());
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let vt = Rc::clone(&volume_save_timer);
        ui.on_set_volume(move |v| {
            let clamped = v.clamp(0.0, 1.0);
            let muted = {
                let mut s = st.borrow_mut();
                s.volume = clamped;
                s.is_muted = clamped < 0.005;
                s.audio.send(AudioCmd::SetVolume(clamped));
                s.audio.send(AudioCmd::SetMuted(s.is_muted));
                s.is_muted
            };
            let st_save = Rc::clone(&st);
            vt.start(TimerMode::SingleShot, Duration::from_millis(350), move || {
                let vol = st_save.borrow().volume;
                st_save.borrow().db.set_setting("volume", &format!("{:.3}", vol));
            });
            if let Some(w) = ui_w.upgrade() {
                w.set_volume(clamped);
                w.set_is_muted(muted);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_toggle_mute(move || {
            let mut s = st.borrow_mut();
            s.is_muted = !s.is_muted;
            let muted = s.is_muted;
            s.audio.send(AudioCmd::SetMuted(muted));
            drop(s);
            if let Some(w) = ui_w.upgrade() {
                w.set_is_muted(muted);
                show_toast(&w, &tt, if muted { "Звук выключен" } else { "Звук включён" }, false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let deb = Rc::clone(&search_debounce);
        ui.on_search_changed(move |q| {
            let query = q.to_string();
            st.borrow_mut().search_query = query.clone();
            let st2 = Rc::clone(&st);
            let uw2 = ui_w.clone();
            deb.start(TimerMode::SingleShot, Duration::from_millis(320), move || {
                if let Some(w) = uw2.upgrade() {
                    trigger_search(&st2, &w, &query);
                }
            });
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_search_submitted(move |q| {
            let query = q.to_string();
            st.borrow_mut().search_query = query.clone();
            st.borrow().db.record_search_query(&query);
            if let Some(w) = ui_w.upgrade() {
                trigger_search(&st, &w, &query);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_clear_search_history(move || {
            st.borrow().db.clear_search_history();
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_refresh_wave(move || {
            let instant_next = {
                let mut s = st.borrow_mut();
                let prev = s.current_key.clone();
                s.playback_ctx = PlaybackContext::Wave;
                s.wave_page = s.wave_page.wrapping_add(1).max(1);
                s.wave_session_seed = s
                    .wave_session_seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                s.rebuild_wave_ranking();
                if s.active_wave_id == "forgotten" {
                    s.wave_keys
                        .iter()
                        .find(|k| prev.as_deref() != Some(k.as_str()))
                        .or_else(|| s.wave_keys.first())
                        .cloned()
                } else {
                    None
                }
            };
            if let Some(w) = ui_w.upgrade() {
                if let Some(nk) = instant_next {
                    start_playing_track(&st, &w, &tt, nk, false, false);
                    show_toast(&w, &tt, "Перемешано «Забытое»", false);
                } else {
                    show_toast(&w, &tt, "Перемешиваем «Мою волну»…", false);
                    trigger_wave_fetch(&st, &w, true, false);
                }
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_select_wave_category(move |id, title| {
            let instant_forgotten = {
                let mut s = st.borrow_mut();
                let prev = s.current_key.clone();
                s.playback_ctx = PlaybackContext::Wave;
                s.active_wave_id = id.to_string();
                s.active_wave_title = title.to_string();
                s.wave_fetched_keys.clear();
                s.wave_page = 1;
                s.wave_session_seed = s
                    .wave_session_seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                s.db.set_setting("active_wave_id", id.as_str());
                s.db.set_setting("active_wave_title", title.as_str());
                s.rebuild_wave_ranking();
                s.navigate_to(0);
                if id.as_str() == "forgotten" {
                    s.wave_keys
                        .iter()
                        .find(|k| prev.as_deref() != Some(k.as_str()))
                        .or_else(|| s.wave_keys.first())
                        .cloned()
                } else {
                    None
                }
            };
            if let Some(w) = ui_w.upgrade() {
                if id.as_str() == "forgotten" {
                    if let Some(nk) = instant_forgotten {
                        start_playing_track(&st, &w, &tt, nk, false, false);
                    } else {
                        st.borrow().refresh_ui(&w);
                    }
                } else {
                    trigger_wave_fetch(&st, &w, true, false);
                }
                show_toast(&w, &tt, &format!("Волна: {}", title), false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_open_artist_photo(move || {
            let mut s = st.borrow_mut();
            let id = s.artist_page.artist_id.clone();
            let url = s.artist_page.cover_url_hq.clone();
            if id.is_empty() || url.is_empty() {
                return;
            }
            let key = format!("art_hq_{}", id);
            if s.images.get(&key).is_some() {
                return;
            }
            let cached_p = s.cache.cover_path(&key);
            if cached_p.exists() {
                if let Some(loaded) = load_image_from_path(&cached_p) {
                    s.images.insert(key, loaded);
                    if let Some(w) = ui_w.upgrade() {
                        s.refresh_ui(&w);
                    }
                    return;
                }
            }
            let client = s.sources.clone();
            let cache = s.cache.clone();
            let rt = Arc::clone(&s.rt);
            rt.spawn(async move {
                let key_bg = key.clone();
                let res = client.fetch_and_cache_cover(&cache, &key_bg, &url).await;
                let _ = slint::invoke_from_event_loop(move || {
                    COVER_RESULTS.with(|cr| cr.borrow_mut().push((key, res)));
                });
            });
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_cycle_wave_genre(move || {
            let next = (st.borrow().genre_idx + 1) % GENRES.len();
            {
                let mut s = st.borrow_mut();
                s.genre_idx = next;
                s.wave_fetched_keys.clear();
                s.wave_fetched_order.clear();
                s.rebuild_wave_ranking();
            }
            if let Some(w) = ui_w.upgrade() {
                trigger_wave_fetch(&st, &w, false, false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_cycle_wave_region(move || {
            let next = (st.borrow().region_idx + 1) % REGIONS.len();
            {
                let mut s = st.borrow_mut();
                s.region_idx = next;
                s.rebuild_wave_ranking();
            }
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_cycle_wave_mood(move || {
            let next = (st.borrow().mood_idx + 1) % MOODS.len();
            {
                let mut s = st.borrow_mut();
                s.mood_idx = next;
                s.rebuild_wave_ranking();
            }
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_toggle_wave_fresh(move |v| {
            let mut s = st.borrow_mut();
            s.wave_fresh = v;
            s.db.set_bool_setting("wave_fresh", v);
            s.rebuild_wave_ranking();
            drop(s);
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_toggle_wave_hide_liked(move |v| {
            let mut s = st.borrow_mut();
            s.wave_hide_liked = v;
            s.db.set_bool_setting("wave_hide_liked", v);
            s.rebuild_wave_ranking();
            drop(s);
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        ui.on_toggle_ambient_backdrop(move |v| {
            st.borrow().db.set_bool_setting("ambient_backdrop", v);
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_toggle_reduced_motion(move |v| {
            st.borrow().db.set_bool_setting("reduced_motion", v);
            if let Some(w) = ui_w.upgrade() {
                w.global::<Theme>().set_reduced_motion(v);
                if v {
                    w.set_vocal_energy(0.0);
                    w.set_vocal_onset(0.0);
                    w.set_bass_energy(0.0);
                    w.set_karaoke_gap_active(false);
                }
                st.borrow().sync_lyrics_models(&w, false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_adjust_lyrics_offset(move |delta_ms| {
            let mut s = st.borrow_mut();
            let new_off = if delta_ms == 0 {
                0
            } else {
                (s.lyrics_offset_ms + delta_ms as i64).clamp(-10_000, 10_000)
            };
            s.lyrics_offset_ms = new_off;
            if s.lyrics_offset_pair.is_empty() {
                if let Some(cur) = s.current_track().cloned() {
                    let (disp, _) = s.sources.display_track(&cur);
                    s.lyrics_offset_pair = canonical_pair_key(&disp.title, &disp.artist);
                }
            }
            if !s.lyrics_offset_pair.is_empty() {
                let k = format!("lyric_offset::{}", s.lyrics_offset_pair);
                s.db.set_setting(&k, &new_off.to_string());
            }
            s.last_karaoke_active_idx.set(None);
            drop(s);
            if let Some(w) = ui_w.upgrade() {
                st.borrow().sync_lyrics_models(&w, false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        ui.on_toggle_close_to_tray(move |v| {
            st.borrow().db.set_bool_setting("close_to_tray", v);
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_open_oauth_guide(move || {
            let ok = open_oauth_guide_in_browser();
            let _ = &st;
            if let Some(w) = ui_w.upgrade() {
                show_toast(
                    &w,
                    &tt,
                    if ok {
                        "Инструкция открыта в браузере"
                    } else {
                        "Не удалось открыть браузер с инструкцией"
                    },
                    false,
                );
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_auth_submit_token(move |raw| {
            let cleaned = sanitize_token(raw.as_str());
            if cleaned.is_empty() {
                if let Some(w) = ui_w.upgrade() {
                    w.set_auth_error("Введите OAuth-токен Яндекс Музыки.".into());
                    w.set_auth_allow_offline(false);
                }
                return;
            }
            if let Some(w) = ui_w.upgrade() {
                w.set_auth_token_input(SharedString::from(cleaned.as_str()));
                w.set_auth_error("".into());
                w.set_auth_allow_offline(false);
                w.set_auth_checking(true);
            }
            trigger_auth_verify(&st, &ui_w, &tt, cleaned, true);
        });
    }
    {
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_auth_paste_token(move || {
            let Some(w) = ui_w.upgrade() else { return };
            if w.get_auth_checking() {
                return;
            }
            if let Some(raw) = read_text_from_clipboard() {
                let cleaned = sanitize_token(&raw);
                if cleaned.is_empty() {
                    show_toast(&w, &tt, "В буфере обмена нет текста токена", false);
                    return;
                }
                w.set_auth_token_input(SharedString::from(cleaned.as_str()));
                w.set_auth_error("".into());
                w.set_auth_allow_offline(false);
                show_toast(&w, &tt, "Вставлено из буфера обмена", false);
            } else {
                show_toast(&w, &tt, "Буфер обмена пуст", false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_auth_retry(move || {
            let input_tok = ui_w
                .upgrade()
                .map(|w| sanitize_token(w.get_auth_token_input().as_str()))
                .unwrap_or_default();
            let saved_tok = st.borrow().yandex_token.clone();
            let (tok, save_on_ok) = if !input_tok.is_empty() && input_tok != saved_tok {
                (input_tok, true)
            } else if !saved_tok.is_empty() {
                (saved_tok, false)
            } else {
                (input_tok, true)
            };
            if tok.is_empty() {
                if let Some(w) = ui_w.upgrade() {
                    w.set_auth_allow_offline(false);
                    w.set_auth_error("Введите OAuth-токен Яндекс Музыки.".into());
                }
                return;
            }
            if let Some(w) = ui_w.upgrade() {
                w.set_auth_checking(true);
                w.set_auth_error("".into());
            }
            trigger_auth_verify(&st, &ui_w, &tt, tok, save_on_ok);
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_auth_continue_offline(move || {
            if let Some(w) = ui_w.upgrade() {
                {
                    let mut s = st.borrow_mut();
                    s.auth_gen.fetch_add(1, Ordering::SeqCst);
                    s.navigate_to(9);
                }
                w.set_auth_gate_open(false);
                w.set_auth_checking(false);
                st.borrow().refresh_ui(&w);
                show_toast(&w, &tt, "Офлайн-режим: доступны локальные песни", false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_paste_search(move || {
            let Some(w) = ui_w.upgrade() else { return };
            if let Some(raw) = read_text_from_clipboard() {
                let cleaned = raw
                    .replace(['\r', '\n', '\t'], " ")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if !cleaned.is_empty() {
                    w.set_fullscreen_open(false);
                    w.set_search_query(SharedString::from(cleaned.as_str()));
                    st.borrow_mut().search_query = cleaned.clone();
                    st.borrow_mut().navigate_to(5);
                    trigger_search(&st, &w, &cleaned);
                }
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_paste_playlist_url(move || {
            let Some(w) = ui_w.upgrade() else { return };
            if let Some(raw) = read_text_from_clipboard() {
                if w.get_settings_token_focused() {
                    let cleaned = sanitize_token(&raw);
                    if !cleaned.is_empty() {
                        w.set_yandex_token(SharedString::from(cleaned.as_str()));
                        show_toast(&w, &tt, "Токен вставлен из буфера", false);
                    }
                } else {
                    w.set_playlist_import_url(SharedString::from(raw.trim()));
                    show_toast(&w, &tt, "Ссылка на плейлист вставлена", false);
                }
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_export_playlist(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let snapshot: Vec<Track> = st
                .borrow()
                .sorted_liked_tracks()
                .into_iter()
                .cloned()
                .collect();
            if snapshot.is_empty() {
                show_toast(&w, &tt, "В «Сохранённом» пока нет треков", false);
                return;
            }
            let Some(dest) = pick_save_playlist_file("FckYandex-playlist.json") else {
                return;
            };
            let payload = serde_json::json!({
                "app": "FckYandex",
                "version": env!("CARGO_PKG_VERSION"),
                "count": snapshot.len(),
                "tracks": snapshot,
            });
            match serde_json::to_string_pretty(&payload)
                .map_err(|e| e.to_string())
                .and_then(|s| fs::write(&dest, s).map_err(|e| e.to_string()))
            {
                Ok(()) => {
                    let msg = format!(
                        "Сохранено {} трек(ов) → {}",
                        snapshot.len(),
                        dest.file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| dest.to_string_lossy().to_string())
                    );
                    show_toast(&w, &tt, &msg, false);
                }
                Err(e) => {
                    show_toast(&w, &tt, &format!("Ошибка сохранения: {}", e), false);
                }
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_import_playlist_file(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let Some(src) = pick_open_playlist_file() else {
                return;
            };
            let meta = match fs::metadata(&src) {
                Ok(m) => m,
                Err(e) => {
                    show_toast(&w, &tt, &format!("Не удалось открыть файл: {e}"), false);
                    return;
                }
            };
            if meta.len() > 50 * 1024 * 1024 {
                show_toast(&w, &tt, "Файл слишком большой (лимит 50 МБ)", false);
                return;
            }
            let raw = match fs::read_to_string(&src) {
                Ok(s) => s,
                Err(e) => {
                    show_toast(&w, &tt, &format!("Ошибка чтения файла: {e}"), false);
                    return;
                }
            };
            let tracks = match parse_playlist_json(&raw) {
                Ok(t) => t,
                Err(e) => {
                    show_toast(&w, &tt, &e, false);
                    return;
                }
            };
            let total = tracks.len();
            if total == 0 {
                show_toast(&w, &tt, "В файле нет треков для импорта", false);
                return;
            }
            let mut added = 0usize;
            {
                let mut s = st.borrow_mut();
                let base_order = s.db.next_like_order();
                let now_ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                for (idx, mut tr) in tracks.into_iter().enumerate() {
                    let order = base_order + idx as i64;
                    let was_liked = s.tracks.get(&tr.key).map(|ex| ex.liked).unwrap_or(false);
                    tr.liked = true;
                    tr.disliked = false;
                    if let Some(ex) = s.tracks.get_mut(&tr.key) {
                        ex.liked = true;
                        ex.disliked = false;
                    } else {
                        let _ = s.db.upsert_track(&tr);
                        s.tracks.insert(tr.key.clone(), tr.clone());
                    }
                    if !was_liked {
                        let _ = s.db.set_like_ordered(
                            &tr.key,
                            &tr.artist,
                            &tr.genre,
                            order,
                            1,
                            true,
                        );
                        s.like_order.insert(tr.key.clone(), (1, order, now_ts));
                        added += 1;
                    }
                }
                s.ensure_covers_loaded(w.as_weak(), &st);
                s.refresh_ui(&w);
            }
            let msg = format!("Импортировано из файла: +{added} новых (всего {total})");
            show_toast(&w, &tt, &msg, false);
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_import_playlist(move |raw_url| {
            let url = raw_url.trim().to_string();
            if url.is_empty() {
                return;
            }
            if let Some(w) = ui_w.upgrade() {
                w.set_playlist_import_busy(true);
                w.set_playlist_import_status("Загружаем треки из плейлиста…".into());
            }
            let (sources, rt) = {
                let s = st.borrow();
                (s.sources.clone(), Arc::clone(&s.rt))
            };
            rt.spawn(async move {
                let res = sources.import_playlist(&url).await;
                let _ = slint::invoke_from_event_loop(move || {
                    PLAYLIST_IMPORT_RESULTS.with(|r| r.borrow_mut().push(res));
                });
            });
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_save_yandex_token(move |token| {
            let cleaned = sanitize_token(token.as_str());
            if cleaned.is_empty() {
                save_yandex_token("");
                {
                    let mut s = st.borrow_mut();
                    s.auth_gen.fetch_add(1, Ordering::SeqCst);
                    if let Some(sb) = s.active_stream_buf.take() {
                        sb.cancel();
                    }
                    s.yandex_token.clear();
                    s.sources.set_token(None);
                    s.audio.send(AudioCmd::Stop);
                    s.is_playing = false;
                }
                if let Some(w) = ui_w.upgrade() {
                    w.set_yandex_token("".into());
                    w.set_auth_token_input("".into());
                    w.set_auth_error("".into());
                    w.set_auth_allow_offline(false);
                    w.set_auth_checking(false);
                    w.set_auth_gate_open(true);
                }
                return;
            }
            let (sources, rt, req_gen) = {
                let s = st.borrow();
                let req_gen = s.auth_gen.fetch_add(1, Ordering::SeqCst) + 1;
                (s.sources.clone(), Arc::clone(&s.rt), req_gen)
            };
            if let Some(w) = ui_w.upgrade() {
                show_toast(&w, &tt, "Проверяем токен…", false);
            }
            let tok_bg = cleaned.clone();
            rt.spawn(async move {
                let res = sources.verify_yandex_token(&tok_bg).await;
                let _ = slint::invoke_from_event_loop(move || {
                    AUTH_RESULTS.with(|r| {
                        r.borrow_mut().push(AuthResultMsg {
                            req_gen,
                            token: tok_bg,
                            origin: AuthResultOrigin::Settings,
                            res,
                        });
                    });
                });
            });
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_toggle_fck_enabled(move |v| {
            save_setting("fckcensor_enabled", if v { "1" } else { "0" });
            let need_load = {
                let mut s = st.borrow_mut();
                s.fck_enabled = v;
                s.sources.set_fck_enabled(v);
                let status = s.sources.fck_status();
                s.fck_status = status;
                v && !s.sources.fck_loaded() && !s.fck_busy
            };
            if let Some(w) = ui_w.upgrade() {
                st.borrow_mut().ensure_covers_loaded(w.as_weak(), &st);
                st.borrow().refresh_ui(&w);
                show_toast(
                    &w,
                    &tt,
                    if v { "FckCensor включён" } else { "FckCensor выключен — возвращён оригинал" },
                    false,
                );
                if need_load {
                    trigger_fck_refresh(&st, &w);
                }
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_refresh_fck_list(move || {
            if let Some(w) = ui_w.upgrade() {
                trigger_fck_refresh(&st, &w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_clear_cache(move || {
            let mut s = st.borrow_mut();
            s.cache.clear_all(&s.db);
            s.cache_stats_dirty.set(true);
            s.images.clear();
            for t in s.tracks.values_mut() {
                t.cached = false;
            }
            drop(s);
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
                show_toast(&w, &tt, "Кэш очищен", false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_rescan_local_music(move || {
            trigger_local_scan(&st);
            if let Some(w) = ui_w.upgrade() {
                show_toast(&w, &tt, "Сканирую папку «Музыка»…", false);
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_open_local_folder(move || {
            if let Some(dir) = ensure_default_music_folder() {
                let _ = std::process::Command::new("explorer").arg(dir).spawn();
            } else if let Some(w) = ui_w.upgrade() {
                show_toast(&w, &tt, "Не удалось определить папку «Музыка»", false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_set_cache_limit_gb(move |gb| {
            let clamped = (gb as u32).clamp(1, 10);
            save_setting("cache_limit_gb", &clamped.to_string());
            let mut s = st.borrow_mut();
            s.cache.set_limit_gb(clamped);
            s.cache_stats_dirty.set(true);
            let evicted = s.cache.evict_lru_to_fit(&s.db, 0, None);
            for ek in evicted {
                if let Some(et) = s.tracks.get_mut(&ek) {
                    et.cached = false;
                }
            }
            drop(s);
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_toggle_cache_enabled(move |v| {
            save_setting("cache_enabled", if v { "1" } else { "0" });
            st.borrow().cache.set_enabled(v);
            st.borrow().cache_stats_dirty.set(true);
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
                show_toast(
                    &w,
                    &tt,
                    if v { "Кэширование включено" } else { "Кэш выключен — только стриминг" },
                    false,
                );
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_select_bg_theme(move |id| {
            let theme_id = id.to_string();
            save_setting("bg_theme", &theme_id);
            if let Some(w) = ui_w.upgrade() {
                if theme_id == "sugar-cloud" {
                    w.set_sugar_cloud_bg(decode_embedded_image(THEME_SUGAR_SKY_WEBP));
                } else {
                    w.set_sugar_cloud_bg(Image::default());
                }
                w.set_bg_theme(id);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_clear_playback_ctx(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let (title, is_forgotten, instant_next) = {
                let mut s = st.borrow_mut();
                let prev = s.current_key.clone();
                s.playback_ctx = PlaybackContext::Wave;
                s.wave_page = s.wave_page.wrapping_add(1).max(1);
                s.wave_session_seed = s
                    .wave_session_seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                s.rebuild_wave_ranking();
                let is_forg = s.active_wave_id == "forgotten";
                let nk = if is_forg {
                    s.wave_keys
                        .iter()
                        .find(|k| prev.as_deref() != Some(k.as_str()))
                        .or_else(|| s.wave_keys.first())
                        .cloned()
                } else {
                    None
                };
                (s.active_wave_title.clone(), is_forg, nk)
            };
            if is_forgotten {
                if let Some(nk) = instant_next {
                    start_playing_track(&st, &w, &tt, nk, false, false);
                } else {
                    st.borrow().refresh_ui(&w);
                }
            } else {
                trigger_wave_fetch(&st, &w, true, false);
            }
            show_toast(&w, &tt, &format!("Волна: {}", title), false);
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_ensure_current_lyrics(move || {
            let (cur, already_checked) = {
                let mut s = st.borrow_mut();
                if s.preview_lyrics_track_key.is_some() {
                    s.clear_lyrics_preview_state();
                }
                let tr = s.current_track().cloned();
                let done = tr
                    .as_ref()
                    .map(|t| {
                        s.lyrics_track_key.as_deref() == Some(t.key.as_str()) && !s.lyrics_loading
                    })
                    .unwrap_or(false);
                (tr, done)
            };
            if let (Some(w), Some(tr)) = (ui_w.upgrade(), cur) {
                if !already_checked {
                    trigger_lyrics_fetch(&st, &w, &tr);
                }
                let s = st.borrow();
                s.sync_lyrics_models(&w, true);
                s.refresh_ui(&w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(&toast_timer);
        ui.on_play_album(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let first_key = {
                let mut s = st.borrow_mut();
                let Some(first) = s.album_page.tracks.first().cloned() else { return };
                let k = first.key.clone();
                if !s.tracks.contains_key(&k) {
                    let _ = s.db.upsert_track(&first);
                    s.tracks.insert(k.clone(), first);
                }
                s.playback_ctx = if s.album_page.tracks.len() <= 1 {
                    PlaybackContext::Wave
                } else {
                    PlaybackContext::Album
                };
                k
            };
            start_playing_track(&st, &w, &tt, first_key, false, false);
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_load_more_saved(move || {
            st.borrow_mut().saved_limit += 16;
            if let Some(w) = ui_w.upgrade() {
                let mut s = st.borrow_mut();
                s.ensure_covers_loaded(w.as_weak(), &st);
                s.refresh_ui(&w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_load_more_history(move || {
            st.borrow_mut().history_limit += 80;
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_load_more_search(move || {
            st.borrow_mut().search_limit += 80;
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_load_more_local(move || {
            st.borrow_mut().local_limit += 80;
            if let Some(w) = ui_w.upgrade() {
                st.borrow().refresh_ui(&w);
            }
        });
    }
    let hk_recorder = Rc::new(RefCell::new(HotkeyRecorder::new()));
    let hk_record_timer = Rc::new(Timer::default());
    {
        let ui_w = ui.as_weak();
        let rec = Rc::clone(&hk_recorder);
        let rt_timer = Rc::clone(&hk_record_timer);
        let hk = Rc::clone(&hotkey_mgr);
        let tt = Rc::clone(&toast_timer);
        ui.on_toggle_record_hotkey(move |slot| {
            let Some(w) = ui_w.upgrade() else { return };
            let cur = w.get_recording_hotkey_slot();
            if cur == slot {
                rec.borrow_mut().cancel();
                hk.set_paused(false);
                rt_timer.stop();
                w.set_recording_hotkey_slot(SharedString::from(""));
                w.set_recording_hotkey_label(SharedString::from(""));
                return;
            }
            hk.set_paused(true);
            rec.borrow_mut().begin();
            w.set_recording_hotkey_slot(slot);
            w.set_recording_hotkey_label(SharedString::from(""));
            let ui_t = ui_w.clone();
            let rec_t = Rc::clone(&rec);
            let hk_t = Rc::clone(&hk);
            let tt_t = Rc::clone(&tt);
            let timer_t = Rc::clone(&rt_timer);
            rt_timer.start(TimerMode::Repeated, Duration::from_millis(25), move || {
                let Some(win) = ui_t.upgrade() else {
                    timer_t.stop();
                    return;
                };
                let slot_s = win.get_recording_hotkey_slot().to_string();
                if slot_s.is_empty() {
                    rec_t.borrow_mut().cancel();
                    hk_t.set_paused(false);
                    win.set_recording_hotkey_label(SharedString::from(""));
                    timer_t.stop();
                    return;
                }
                let ev = rec_t.borrow_mut().poll();
                match ev {
                    HotkeyRecordEvent::Idle => {}
                    HotkeyRecordEvent::Pending(lbl) => {
                        win.set_recording_hotkey_label(SharedString::from(lbl.as_str()));
                    }
                    HotkeyRecordEvent::Canceled => {
                        hk_t.set_paused(false);
                        win.set_recording_hotkey_slot(SharedString::from(""));
                        win.set_recording_hotkey_label(SharedString::from(""));
                        timer_t.stop();
                    }
                    HotkeyRecordEvent::Cleared => {
                        let act = match slot_s.as_str() {
                            "prev" => HotkeyAction::Prev,
                            "next" => HotkeyAction::Next,
                            _ => HotkeyAction::Mute,
                        };
                        save_hotkey(&slot_s, None);
                        hk_t.set(act, None);
                        hk_t.set_paused(false);
                        match act {
                            HotkeyAction::Mute => win.set_mute_hotkey_label(SharedString::from("Не задано")),
                            HotkeyAction::Prev => win.set_prev_hotkey_label(SharedString::from("Не задано")),
                            HotkeyAction::Next => win.set_next_hotkey_label(SharedString::from("Не задано")),
                        }
                        win.set_recording_hotkey_slot(SharedString::from(""));
                        win.set_recording_hotkey_label(SharedString::from(""));
                        timer_t.stop();
                        show_toast(&win, &tt_t, "Не задано", false);
                    }
                    HotkeyRecordEvent::Finished(spec) => {
                        let (act, title) = match slot_s.as_str() {
                            "prev" => (HotkeyAction::Prev, "Предыдущий трек"),
                            "next" => (HotkeyAction::Next, "Следующий трек"),
                            _ => (HotkeyAction::Mute, "Выключение звука"),
                        };
                        let ok = hk_t.set(act, Some(spec.clone()));
                        hk_t.set_paused(false);
                        win.set_recording_hotkey_slot(SharedString::from(""));
                        win.set_recording_hotkey_label(SharedString::from(""));
                        timer_t.stop();
                        if ok {
                            save_hotkey(&slot_s, Some(&spec));
                            match act {
                                HotkeyAction::Mute => win.set_mute_hotkey_label(SharedString::from(spec.label.as_str())),
                                HotkeyAction::Prev => win.set_prev_hotkey_label(SharedString::from(spec.label.as_str())),
                                HotkeyAction::Next => win.set_next_hotkey_label(SharedString::from(spec.label.as_str())),
                            }
                            show_toast(&win, &tt_t, &format!("{}: {}", title, spec.label), false);
                        } else {
                            show_toast(
                                &win,
                                &tt_t,
                                &format!("Клавиша {} уже занята другой программой", spec.label),
                                false,
                            );
                        }
                    }
                }
            });
        });
    }
    {
        let ui_w = ui.as_weak();
        let hk = Rc::clone(&hotkey_mgr);
        let tt = Rc::clone(&toast_timer);
        ui.on_toggle_hotkeys_enabled(move |on| {
            hk.set_enabled(on);
            save_setting("hotkeys_enabled", if on { "true" } else { "false" });
            if let Some(w) = ui_w.upgrade() {
                w.set_hotkeys_enabled(on);
                show_toast(
                    &w,
                    &tt,
                    if on {
                        "Горячие клавиши включены"
                    } else {
                        "Горячие клавиши выключены"
                    },
                    false,
                );
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        let hk = Rc::clone(&hotkey_mgr);
        let tt = Rc::clone(&toast_timer);
        ui.on_clear_hotkey(move |slot| {
            let slot_s = slot.to_string();
            let act = match slot_s.as_str() {
                "prev" => HotkeyAction::Prev,
                "next" => HotkeyAction::Next,
                _ => HotkeyAction::Mute,
            };
            save_hotkey(&slot_s, None);
            hk.set(act, None);
            if let Some(w) = ui_w.upgrade() {
                match act {
                    HotkeyAction::Mute => w.set_mute_hotkey_label(SharedString::from("Не задано")),
                    HotkeyAction::Prev => w.set_prev_hotkey_label(SharedString::from("Не задано")),
                    HotkeyAction::Next => w.set_next_hotkey_label(SharedString::from("Не задано")),
                }
                w.set_recording_hotkey_slot(SharedString::from(""));
                w.set_recording_hotkey_label(SharedString::from(""));
                show_toast(&w, &tt, "Сочетание клавиш сброшено", false);
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        let hk = Rc::clone(&hotkey_mgr);
        let tt = Rc::clone(&toast_timer);
        ui.on_capture_hotkey(move |slot, text, ctrl, alt, shift| {
            let (hw_ctrl, hw_alt, hw_shift) = win_modifiers_held();
            let eff_ctrl = ctrl || hw_ctrl;
            let eff_alt = alt || hw_alt;
            let eff_shift = shift || hw_shift;
            let Some(spec) = spec_from_slint_key(text.as_str(), eff_ctrl, eff_alt, eff_shift) else {
                return;
            };
            let slot_s = slot.to_string();
            let (act, title) = match slot_s.as_str() {
                "prev" => (HotkeyAction::Prev, "Предыдущий трек"),
                "next" => (HotkeyAction::Next, "Следующий трек"),
                _ => (HotkeyAction::Mute, "Выключение звука"),
            };
            let ok = hk.set(act, Some(spec.clone()));
            if let Some(w) = ui_w.upgrade() {
                w.set_recording_hotkey_slot(SharedString::from(""));
                if ok {
                    save_hotkey(&slot_s, Some(&spec));
                    match act {
                        HotkeyAction::Mute => w.set_mute_hotkey_label(SharedString::from(spec.label.as_str())),
                        HotkeyAction::Prev => w.set_prev_hotkey_label(SharedString::from(spec.label.as_str())),
                        HotkeyAction::Next => w.set_next_hotkey_label(SharedString::from(spec.label.as_str())),
                    }
                    show_toast(&w, &tt, &format!("{}: {}", title, spec.label), false);
                } else {
                    show_toast(
                        &w,
                        &tt,
                        &format!("Клавиша {} уже занята другой программой", spec.label),
                        false,
                    );
                }
            }
        });
    }

    {
        let ui_w = ui.as_weak();
        ui.on_window_drag(move || {
            if let Some(w) = ui_w.upgrade() {
                w.window().with_winit_window(|ww| {
                    if ww.is_maximized() {
                        ww.set_maximized(false);
                        w.set_window_maximized(false);
                        if let Some(hp) = winit_hwnd_ptr(ww) {
                            apply_window_corners(hp, false);
                        }
                    }
                    let _ = ww.drag_window();
                });
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_window_toggle_maximize(move || {
            if let Some(w) = ui_w.upgrade() {
                w.window().with_winit_window(|ww| {
                    let next = !ww.is_maximized();
                    ww.set_maximized(next);
                    w.set_window_maximized(next);
                    if let Some(hp) = winit_hwnd_ptr(ww) {
                        apply_window_corners(hp, next);
                    }
                });
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_window_minimize(move || {
            if let Some(w) = ui_w.upgrade() {
                w.window().with_winit_window(|ww| {
                    ww.set_minimized(true);
                });
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.on_window_close_requested(move || {
            if let Some(w) = ui_w.upgrade() {
                if w.get_close_to_tray() {
                    {
                        let mut s = st.borrow_mut();
                        s.window_hidden = true;
                        let mut keep = HashSet::new();
                        if let Some(cur) = s.current_track() {
                            keep.insert(cur.key.clone());
                            keep.insert(format!("fck_{}", cur.key));
                        }
                        s.images.shrink_for_tray(&keep);
                        s.db.checkpoint_wal();
                        s.db.shrink_memory();
                    }
                    let _ = w.hide();
                    trim_process_memory();
                } else {
                    st.borrow().db.checkpoint_wal();
                    st.borrow().audio.send(AudioCmd::Stop);
                    let _ = slint::quit_event_loop();
                }
            }
        });
    }
    {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        ui.window().on_close_requested(move || {
            if let Some(w) = ui_w.upgrade() {
                if w.get_close_to_tray() {
                    {
                        let mut s = st.borrow_mut();
                        s.window_hidden = true;
                        let mut keep = HashSet::new();
                        if let Some(cur) = s.current_track() {
                            keep.insert(cur.key.clone());
                            keep.insert(format!("fck_{}", cur.key));
                        }
                        s.images.shrink_for_tray(&keep);
                        s.db.checkpoint_wal();
                        s.db.shrink_memory();
                    }
                    let _ = w.hide();
                    trim_process_memory();
                    return slint::CloseRequestResponse::KeepWindowShown;
                }
            }
            st.borrow().db.checkpoint_wal();
            st.borrow().audio.send(AudioCmd::Stop);
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
    }

    ui.show()?;
    ui.window().with_winit_window(|ww| {
        let (irgba, w, h) = build_tray_icon_rgba();
        if let Ok(icon) = slint::winit_030::winit::window::Icon::from_rgba(irgba.clone(), w, h) {
            ww.set_window_icon(Some(icon));
        }

        let hwnd_ptr = winit_hwnd_ptr(ww);
        if let Some(hp) = hwnd_ptr {
            if apply_hwnd_icons(hp, &irgba, w, h) {
                window_icons_applied.set(true);
            }
            apply_window_corners(hp, ww.is_maximized());
        }
        let uw = ui.as_weak();
        if let Some(media) = MediaSession::new(hwnd_ptr, move |action| {
            let uw2 = uw.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(win) = uw2.upgrade() {
                    match action {
                        OsMediaAction::Toggle => win.invoke_play_pause(),
                        OsMediaAction::Play => {
                            if !win.get_is_playing() {
                                win.invoke_play_pause();
                            }
                        }
                        OsMediaAction::Pause => {
                            if win.get_is_playing() {
                                win.invoke_play_pause();
                            }
                        }
                        OsMediaAction::Next => win.invoke_next_track(),
                        OsMediaAction::Prev => win.invoke_prev_track(),
                    }
                }
            });
        }) {
            media_attached.set(true);
            st_attach_media(&state, media);
        }
    });

    trigger_local_scan(&state);
    let initial_token = state.borrow().yandex_token.clone();
    if !initial_token.is_empty() {
        ui.set_auth_checking(true);
        ui.set_auth_allow_offline(false);
        ui.set_auth_error("".into());
        trigger_auth_verify(&state, &ui.as_weak(), &toast_timer, initial_token, false);
    }

    slint::run_event_loop_until_quit()?;
    Ok(())
}

fn open_oauth_guide_in_browser() -> bool {
    let mut target: Option<PathBuf> = None;
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let installed_copy = dir.join("assets").join("oauth-guide.html");
            if installed_copy.exists() {
                target = Some(installed_copy);
            }
        }
    }
    if target.is_none() {
        let ad_assets = app_data_dir().join("assets");
        let _ = fs::create_dir_all(&ad_assets);
        let fallback = ad_assets.join("oauth-guide.html");
        if fs::write(&fallback, OAUTH_GUIDE_HTML).is_ok() {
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

fn format_monthly_listeners(n: i64) -> String {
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

fn trigger_auth_verify(
    st: &Rc<RefCell<AppState>>,
    _ui_w: &slint::Weak<MainWindow>,
    _tt: &Rc<Timer>,
    token: String,
    save_on_ok: bool,
) {
    let (sources, rt, req_gen) = {
        let s = st.borrow();
        let req_gen = s.auth_gen.fetch_add(1, Ordering::SeqCst) + 1;
        (s.sources.clone(), Arc::clone(&s.rt), req_gen)
    };
    rt.spawn(async move {
        let res = sources.verify_yandex_token(&token).await;
        let _ = slint::invoke_from_event_loop(move || {
            AUTH_RESULTS.with(|r| {
                r.borrow_mut().push(AuthResultMsg {
                    req_gen,
                    token,
                    origin: AuthResultOrigin::Gate { save_on_ok },
                    res,
                });
            });
        });
    });
}

fn st_attach_media(st: &Rc<RefCell<AppState>>, media: MediaSession) {
    st.borrow_mut().media = Some(media);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_artist_norm_extracts_collab_lead() {
        assert_eq!(AppState::primary_artist_norm("VILLIAN, Aarne"), "villian");
        assert_eq!(AppState::primary_artist_norm("VILLIAN, madk1d"), "villian");
        assert_eq!(AppState::primary_artist_norm("MACAN feat. Полка"), "macan");
    }

    #[test]
    fn remaining_wave_tracks_zero_when_current_missing() {
        let wave = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let cur = Some("missing".to_string());
        let rem = cur
            .as_deref()
            .and_then(|c| wave.iter().position(|k| k == c))
            .map(|p| wave.len().saturating_sub(p + 1))
            .unwrap_or(0);
        assert_eq!(rem, 0);
    }

    #[test]
    fn next_wave_key_falls_back_on_single_ctx_and_never_repeats_current() {
        let ctx = vec!["k1".to_string()];
        let wave = vec!["k1".to_string(), "k1_dup".to_string(), "k2".to_string()];
        let mut tracks = HashMap::new();
        let make = |key: &str, title: &str, artist: &str| Track {
            key: key.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            version: String::new(),
            duration_secs: 180,
            source: "yandex".to_string(),
            source_id: key.to_string(),
            stream_url: String::new(),
            artwork_url: String::new(),
            page_url: String::new(),
            bitrate_kbps: 320,
            codec: "mp3".to_string(),
            lossless: false,
            explicit: false,
            cache_allowed: true,
            local_path: None,
            genre: String::new(),
            region: String::new(),
            availability: String::new(),
            release_year: 2025,
            album: String::new(),
            album_type: String::new(),
            label: String::new(),
            artist_id: String::new(),
            album_id: String::new(),
            waveform_48: Vec::new(),
            waveform_76: Vec::new(),
            loudness_gain: 1.0,
            liked: false,
            disliked: false,
            cached: false,
        };
        tracks.insert("k1".to_string(), make("k1", "Song A", "Artist"));
        tracks.insert("k1_dup".to_string(), make("k1_dup", "Song A", "Artist"));
        tracks.insert("k2".to_string(), make("k2", "Song B", "Other"));

        let played = HashSet::from(["k1".to_string()]);
        let pairs = HashSet::new();
        assert_eq!(
            pick_next_from_wave(&ctx, &wave, &tracks, Some("k1"), &played, &pairs),
            Some("k2".to_string())
        );

        let only_self = vec!["k1".to_string(), "k1_dup".to_string()];
        assert_eq!(
            pick_next_from_wave(&ctx, &only_self, &tracks, Some("k1"), &played, &pairs),
            None
        );
    }
}
