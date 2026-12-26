#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod models;
mod net;
mod platform;
mod storage;

use net::{catalog, fckcensor, lyrics, sources, yandex};
use platform::{hotkeys, media};
use storage::{cache, db, local};

slint::include_modules!();

#[path = "main/mod.rs"]
mod app;

#[cfg(windows)]
mod win_gpu {
    use std::ffi::OsString;
    use std::fs;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    const HKEY_CURRENT_USER: isize = -2147483647;
    const HKEY_LOCAL_MACHINE: isize = -2147483646;
    const KEY_READ: u32 = 0x20019;
    const REG_DWORD: u32 = 4;
    const REG_SZ: u32 = 1;
    const REG_MULTI_SZ: u32 = 7;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            h_key: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegCloseKey(h_key: isize) -> i32;
        fn RegEnumKeyExW(
            h_key: isize,
            dw_index: u32,
            lp_name: *mut u16,
            lpcch_name: *mut u32,
            lp_reserved: *mut u32,
            lp_class: *mut u16,
            lpcch_class: *mut u32,
            lpft_last_write_time: *mut u64,
        ) -> i32;
        fn RegEnumValueW(
            h_key: isize,
            dw_index: u32,
            lp_value_name: *mut u16,
            lpcch_value_name: *mut u32,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegQueryValueExW(
            h_key: isize,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
    }

    fn wide_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn os_from_utf16_z(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        OsString::from_wide(&buf[..end]).to_string_lossy().into_owned()
    }

    fn key_has_non_empty_value(hkey: isize, value_name: &str) -> bool {
        let name = wide_z(value_name);
        let mut val_type: u32 = 0;
        let mut data_len: u32 = 0;
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut val_type,
                std::ptr::null_mut(),
                &mut data_len,
            )
        };
        if rc != 0 || data_len < 4 {
            return false;
        }
        if val_type != REG_SZ && val_type != REG_MULTI_SZ {
            return false;
        }
        let mut data = vec![0u8; data_len as usize];
        let rc2 = unsafe {
            RegQueryValueExW(
                hkey,
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut val_type,
                data.as_mut_ptr(),
                &mut data_len,
            )
        };
        if rc2 != 0 {
            return false;
        }
        let units: Vec<u16> = data
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        !os_from_utf16_z(&units).trim().is_empty()
    }

    fn enum_enabled_value_names(root: isize, subkey: &str) -> Vec<String> {
        let mut out = Vec::new();
        let sk = wide_z(subkey);
        let mut hkey: isize = 0;
        if unsafe { RegOpenKeyExW(root, sk.as_ptr(), 0, KEY_READ, &mut hkey) } != 0 {
            return out;
        }
        let mut idx: u32 = 0;
        loop {
            let mut name_buf = vec![0u16; 1024];
            let mut name_len = name_buf.len() as u32;
            let mut val_type: u32 = 0;
            let mut data = [0u8; 4];
            let mut data_len: u32 = 4;
            let rc = unsafe {
                RegEnumValueW(
                    hkey,
                    idx,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null_mut(),
                    &mut val_type,
                    data.as_mut_ptr(),
                    &mut data_len,
                )
            };
            if rc != 0 && rc != 234 {
                break;
            }
            let enabled = if val_type == REG_DWORD && data_len >= 4 {
                u32::from_le_bytes(data) == 0
            } else {
                true
            };
            if enabled {
                let s = OsString::from_wide(&name_buf[..name_len as usize])
                    .to_string_lossy()
                    .into_owned();
                if !s.is_empty() {
                    out.push(s);
                }
            }
            idx += 1;
        }
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        out
    }

    fn has_vulkan_icd() -> bool {
        let sys32 = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("System32");
        if !sys32.join("vulkan-1.dll").exists() {
            return false;
        }
        for p in enum_enabled_value_names(HKEY_LOCAL_MACHINE, r"SOFTWARE\Khronos\Vulkan\Drivers") {
            if PathBuf::from(&p).exists() {
                return true;
            }
        }
        let class_path =
            wide_z(r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}");
        let mut hclass: isize = 0;
        if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, class_path.as_ptr(), 0, KEY_READ, &mut hclass) }
            != 0
        {
            return false;
        }
        let mut found = false;
        let mut idx: u32 = 0;
        loop {
            let mut sub_buf = [0u16; 64];
            let mut sub_len = sub_buf.len() as u32;
            let rc = unsafe {
                RegEnumKeyExW(
                    hclass,
                    idx,
                    sub_buf.as_mut_ptr(),
                    &mut sub_len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc != 0 {
                break;
            }
            let sub_name = OsString::from_wide(&sub_buf[..sub_len as usize])
                .to_string_lossy()
                .into_owned();
            if sub_name.len() == 4 && sub_name.bytes().all(|b| b.is_ascii_digit()) {
                let sub_z = wide_z(&sub_name);
                let mut hsub: isize = 0;
                if unsafe { RegOpenKeyExW(hclass, sub_z.as_ptr(), 0, KEY_READ, &mut hsub) } == 0 {
                    if key_has_non_empty_value(hsub, "VulkanDriverName")
                        || key_has_non_empty_value(hsub, "VulkanDriverNameWoW")
                    {
                        found = true;
                    }
                    unsafe {
                        let _ = RegCloseKey(hsub);
                    }
                }
            }
            if found {
                break;
            }
            idx += 1;
        }
        unsafe {
            let _ = RegCloseKey(hclass);
        }
        found
    }

    pub fn select_gpu_backend() -> &'static str {
        if has_vulkan_icd() {
            return "vulkan";
        }
        let sys32 = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("System32");
        if sys32.join("d3d12.dll").exists() {
            "dx12"
        } else {
            "vulkan"
        }
    }

    pub unsafe fn disable_vulkan_implicit_layers() {
        unsafe {
            if std::env::var_os("VK_LOADER_LAYERS_DISABLE").is_none() {
                std::env::set_var("VK_LOADER_LAYERS_DISABLE", "~implicit~");
            }
            for k in [
                "DISABLE_CAPFRAMEX_VULKAN_LAYER",
                "DISABLE_RTSS_LAYER",
                "DISABLE_VULKAN_OBS_CAPTURE",
                "DISABLE_VK_LAYER_VALVE_steam_overlay_1",
                "DISABLE_VK_LAYER_VALVE_steam_fossilize_1",
            ] {
                if std::env::var_os(k).is_none() {
                    std::env::set_var(k, "1");
                }
            }
            for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
                for path_str in
                    enum_enabled_value_names(root, r"SOFTWARE\Khronos\Vulkan\ImplicitLayers")
                {
                    let path = PathBuf::from(path_str);
                    let Ok(meta) = fs::metadata(&path) else { continue };
                    if meta.len() > 65_536 {
                        continue;
                    }
                    let Ok(raw) = fs::read_to_string(&path) else { continue };
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else { continue };
                    let Some(disable_map) = val
                        .get("layer")
                        .and_then(|l| l.get("disable_environment"))
                        .and_then(|d| d.as_object())
                    else {
                        continue;
                    };
                    for (env_k, env_v) in disable_map {
                        if std::env::var_os(env_k).is_none() {
                            if let Some(s) = env_v.as_str() {
                                std::env::set_var(env_k, s);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn main() -> Result<(), slint::PlatformError> {
    #[cfg(windows)]
    unsafe {
        let backend = std::env::var("WGPU_BACKEND")
            .ok()
            .unwrap_or_else(|| win_gpu::select_gpu_backend().to_string());
        if std::env::var_os("WGPU_BACKEND").is_none() {
            std::env::set_var("WGPU_BACKEND", &backend);
        }
        if backend.eq_ignore_ascii_case("vulkan") {
            win_gpu::disable_vulkan_implicit_layers();
        } else if backend.eq_ignore_ascii_case("dx12")
            && std::env::var_os("WGPU_DX12_COMPILER").is_none()
        {
            std::env::set_var("WGPU_DX12_COMPILER", "fxc");
        }
        if std::env::var_os("WGPU_POWER_PREF").is_none() {
            std::env::set_var("WGPU_POWER_PREF", "low");
        }
        if std::env::var_os("SLINT_DESTROY_WINDOW_ON_HIDE").is_none() {
            std::env::set_var("SLINT_DESTROY_WINDOW_ON_HIDE", "1");
        }
    }
    app::run()
}
