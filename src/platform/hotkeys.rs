
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    Mute,
    Prev,
    Next,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotkeySpec {
    pub mods: u32,
    pub vk: u32,
    pub vk2: u32,
    pub label: String,
}

pub enum HotkeyRecordEvent {
    Idle,
    Pending(String),
    Finished(HotkeySpec),
    Cleared,
    Canceled,
}

pub struct HotkeyRecorder {
    active: bool,
    seen_any: bool,
    seen_ctrl: bool,
    seen_alt: bool,
    seen_shift: bool,
    keys: Vec<u32>,
    last_label: String,
}

impl Default for HotkeyRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl HotkeyRecorder {
    pub fn new() -> Self {
        Self {
            active: false,
            seen_any: false,
            seen_ctrl: false,
            seen_alt: false,
            seen_shift: false,
            keys: Vec::new(),
            last_label: String::new(),
        }
    }

    pub fn begin(&mut self) {
        self.active = true;
        self.seen_any = false;
        self.seen_ctrl = false;
        self.seen_alt = false;
        self.seen_shift = false;
        self.keys.clear();
        self.last_label.clear();
    }

    pub fn cancel(&mut self) {
        self.active = false;
        self.seen_any = false;
        self.keys.clear();
        self.last_label.clear();
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn feed_state(&mut self, ctrl: bool, alt: bool, shift: bool, esc: bool, down_keys: &[u32]) -> HotkeyRecordEvent {
        if !self.active {
            return HotkeyRecordEvent::Idle;
        }
        if esc {
            self.cancel();
            return HotkeyRecordEvent::Canceled;
        }
        let any_down = ctrl || alt || shift || !down_keys.is_empty();
        if any_down {
            self.seen_any = true;
            if ctrl {
                self.seen_ctrl = true;
            }
            if alt {
                self.seen_alt = true;
            }
            if shift {
                self.seen_shift = true;
            }
            for &vk in down_keys {
                if self.keys.len() >= 2 {
                    break;
                }
                if !self.keys.contains(&vk) {
                    self.keys.push(vk);
                }
            }
            let lbl = format_hotkey_label(self.seen_ctrl, self.seen_alt, self.seen_shift, &self.keys, true);
            self.last_label = lbl.clone();
            return HotkeyRecordEvent::Pending(lbl);
        }
        if !self.seen_any {
            return HotkeyRecordEvent::Idle;
        }
        let spec = if self.keys.is_empty() {
            None
        } else {
            Some(build_hotkey_spec(self.seen_ctrl, self.seen_alt, self.seen_shift, &self.keys))
        };
        self.active = false;
        self.seen_any = false;
        self.keys.clear();
        self.last_label.clear();
        match spec {
            Some(s) => HotkeyRecordEvent::Finished(s),
            None => HotkeyRecordEvent::Cleared,
        }
    }

    pub fn poll(&mut self) -> HotkeyRecordEvent {
        if !self.active {
            return HotkeyRecordEvent::Idle;
        }
        let (ctrl, alt, shift) = win_modifiers_held();
        let esc = is_vk_down(0x1B);
        let down = currently_down_keys();
        self.feed_state(ctrl, alt, shift, esc, &down)
    }
}

pub fn is_vk_down(vk: u32) -> bool {
    #[cfg(windows)]
    unsafe {
        (win::GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = vk;
        false
    }
}

fn currently_down_keys() -> Vec<u32> {
    let mut out = Vec::new();
    for &vk in RECORDABLE_VKS {
        if is_vk_down(vk) {
            out.push(vk);
        }
    }
    out
}

const RECORDABLE_VKS: &[u32] = &[
    0x14, 0xC0,
    0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D,
    0x4E, 0x4F, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A,
    0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39,
    0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x7B,
    0x20, 0x09, 0x08, 0x0D, 0x13, 0x21, 0x22, 0x23, 0x24,
    0x25, 0x26, 0x27, 0x28, 0x2D, 0x2E, 0x90, 0x91,
    0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6A, 0x6B, 0x6D, 0x6E, 0x6F,
    0xBA, 0xBB, 0xBC, 0xBD, 0xBE, 0xBF, 0xDB, 0xDC, 0xDD, 0xDE,
];

pub fn vk_label(vk: u32) -> String {
    match vk {
        0x14 => "CapsLock".into(),
        0xC0 => "`".into(),
        0x20 => "Space".into(),
        0x09 => "Tab".into(),
        0x08 => "Backspace".into(),
        0x0D => "Enter".into(),
        0x13 => "Pause".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x90 => "NumLock".into(),
        0x91 => "ScrollLock".into(),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        0x6A => "Num*".into(),
        0x6B => "Num+".into(),
        0x6D => "Num-".into(),
        0x6E => "Num.".into(),
        0x6F => "Num/".into(),
        0x70..=0x7B => format!("F{}", vk - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => ((vk as u8) as char).to_string(),
        0xBA => ";".into(),
        0xBB => "=".into(),
        0xBC => ",".into(),
        0xBD => "-".into(),
        0xBE => ".".into(),
        0xBF => "/".into(),
        0xDB => "[".into(),
        0xDC => "\\".into(),
        0xDD => "]".into(),
        0xDE => "'".into(),
        _ => format!("0x{:X}", vk),
    }
}

pub fn format_hotkey_label(ctrl: bool, alt: bool, shift: bool, keys: &[u32], pending: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if ctrl {
        parts.push("Ctrl".into());
    }
    if alt {
        parts.push("Alt".into());
    }
    if shift {
        parts.push("Shift".into());
    }
    for &vk in keys {
        parts.push(vk_label(vk));
    }
    if pending && keys.is_empty() && !parts.is_empty() {
        format!("{}+…", parts.join("+"))
    } else {
        parts.join("+")
    }
}

pub fn build_hotkey_spec(ctrl: bool, alt: bool, shift: bool, keys: &[u32]) -> HotkeySpec {
    #[cfg(windows)]
    let mut mods = win::MOD_NOREPEAT;
    #[cfg(not(windows))]
    let mut mods = 0u32;

    if ctrl {
        #[cfg(windows)]
        { mods |= win::MOD_CONTROL; }
    }
    if alt {
        #[cfg(windows)]
        { mods |= win::MOD_ALT; }
    }
    if shift {
        #[cfg(windows)]
        { mods |= win::MOD_SHIFT; }
    }
    let vk = keys.first().copied().unwrap_or(0);
    let vk2 = keys.get(1).copied().unwrap_or(0);
    HotkeySpec {
        mods,
        vk,
        vk2,
        label: format_hotkey_label(ctrl, alt, shift, keys, false),
    }
}

#[cfg(windows)]
mod win {
    pub const MOD_ALT: u32 = 0x0001;
    pub const MOD_CONTROL: u32 = 0x0002;
    pub const MOD_SHIFT: u32 = 0x0004;
    pub const MOD_NOREPEAT: u32 = 0x4000;

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn GetAsyncKeyState(v_key: i32) -> i16;
    }
}

pub fn app_data_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        PathBuf::from(appdata).join("FckYandex")
    } else {
        PathBuf::from("FckYandex")
    }
}

fn settings_file() -> PathBuf {
    app_data_dir().join("settings.ini")
}

pub fn token_file() -> PathBuf {
    app_data_dir().join("token.crypt")
}

pub fn win_modifiers_held() -> (bool, bool, bool) {
    #[cfg(windows)]
    unsafe {
        let ctrl = (win::GetAsyncKeyState(0x11) as u16 & 0x8000) != 0;
        let alt = (win::GetAsyncKeyState(0x12) as u16 & 0x8000) != 0;
        let shift = (win::GetAsyncKeyState(0x10) as u16 & 0x8000) != 0;
        (ctrl, alt, shift)
    }
    #[cfg(not(windows))]
    {
        (false, false, false)
    }
}

pub fn spec_from_slint_key(text: &str, ctrl: bool, alt: bool, shift: bool) -> Option<HotkeySpec> {
    let (vk, key_label) = match text {
        " " => (0x20u32, "Space".to_string()),
        "\t" => (0x09, "Tab".into()),
        "\u{0008}" => (0x08, "Backspace".into()),
        "\u{f700}" => (0x26, "Up".into()),
        "\u{f701}" => (0x28, "Down".into()),
        "\u{f702}" => (0x25, "Left".into()),
        "\u{f703}" => (0x27, "Right".into()),
        "\u{f704}" => (0x70, "F1".into()),
        "\u{f705}" => (0x71, "F2".into()),
        "\u{f706}" => (0x72, "F3".into()),
        "\u{f707}" => (0x73, "F4".into()),
        "\u{f708}" => (0x74, "F5".into()),
        "\u{f709}" => (0x75, "F6".into()),
        "\u{f70a}" => (0x76, "F7".into()),
        "\u{f70b}" => (0x77, "F8".into()),
        "\u{f70c}" => (0x78, "F9".into()),
        "\u{f70d}" => (0x79, "F10".into()),
        "\u{f70e}" => (0x7A, "F11".into()),
        "\u{f70f}" => (0x7B, "F12".into()),
        "\u{f72b}" => (0x24, "Home".into()),
        "\u{f729}" => (0x23, "End".into()),
        "\u{f72c}" => (0x21, "PageUp".into()),
        "\u{f72d}" => (0x22, "PageDown".into()),
        "\u{f727}" => (0x2D, "Insert".into()),
        "\u{f728}" | "\u{007f}" => (0x2E, "Delete".into()),
        "\u{f730}" => (0x13, "Pause".into()),
        s if s.chars().count() == 1 => {
            let ch = s.chars().next()?;
            if matches!(ch as u32, 0x01..=0x1a) {
                let letter = (b'A' + (ch as u8 - 1)) as char;
                (letter as u32, letter.to_string())
            } else {
                let low = ch.to_lowercase().next().unwrap_or(ch);
                match low {
                    'a'..='z' => {
                        let up = ch.to_ascii_uppercase();
                        (up as u32, up.to_string())
                    }
                    '0'..='9' => (ch as u32, ch.to_string()),
                    '`' | '~' | 'ё' => (0xC0, "`".to_string()),
                    '-' | '_' => (0xBD, "-".to_string()),
                    '=' | '+' => (0xBB, "=".to_string()),
                    '[' | '{' | 'х' => (0xDB, "[".to_string()),
                    ']' | '}' | 'ъ' => (0xDD, "]".to_string()),
                    '\\' | '|' => (0xDC, "\\".to_string()),
                    ';' | ':' | 'ж' => (0xBA, ";".to_string()),
                    '\'' | '"' | 'э' => (0xDE, "'".to_string()),
                    ',' | '<' | 'б' => (0xBC, ",".to_string()),
                    '.' | '>' | 'ю' => (0xBE, ".".to_string()),
                    '/' | '?' => (0xBF, "/".to_string()),
                    '!' => (b'1' as u32, "1".to_string()),
                    '@' => (b'2' as u32, "2".to_string()),
                    '#' | '№' => (b'3' as u32, "3".to_string()),
                    '$' => (b'4' as u32, "4".to_string()),
                    '%' => (b'5' as u32, "5".to_string()),
                    '^' => (b'6' as u32, "6".to_string()),
                    '&' => (b'7' as u32, "7".to_string()),
                    '*' => (b'8' as u32, "8".to_string()),
                    '(' => (b'9' as u32, "9".to_string()),
                    ')' => (b'0' as u32, "0".to_string()),
                    'ф' => (b'A' as u32, "A".to_string()),
                    'и' => (b'B' as u32, "B".to_string()),
                    'с' => (b'C' as u32, "C".to_string()),
                    'в' => (b'D' as u32, "D".to_string()),
                    'у' => (b'E' as u32, "E".to_string()),
                    'а' => (b'F' as u32, "F".to_string()),
                    'п' => (b'G' as u32, "G".to_string()),
                    'р' => (b'H' as u32, "H".to_string()),
                    'ш' => (b'I' as u32, "I".to_string()),
                    'о' => (b'J' as u32, "J".to_string()),
                    'л' => (b'K' as u32, "K".to_string()),
                    'д' => (b'L' as u32, "L".to_string()),
                    'ь' => (b'M' as u32, "M".to_string()),
                    'т' => (b'N' as u32, "N".to_string()),
                    'щ' => (b'O' as u32, "O".to_string()),
                    'з' => (b'P' as u32, "P".to_string()),
                    'й' => (b'Q' as u32, "Q".to_string()),
                    'к' => (b'R' as u32, "R".to_string()),
                    'ы' => (b'S' as u32, "S".to_string()),
                    'е' => (b'T' as u32, "T".to_string()),
                    'г' => (b'U' as u32, "U".to_string()),
                    'м' => (b'V' as u32, "V".to_string()),
                    'ц' => (b'W' as u32, "W".to_string()),
                    'ч' => (b'X' as u32, "X".to_string()),
                    'н' => (b'Y' as u32, "Y".to_string()),
                    'я' => (b'Z' as u32, "Z".to_string()),
                    _ => return None,
                }
            }
        }
        _ => return None,
    };

    #[cfg(windows)]
    let mut mods = win::MOD_NOREPEAT;
    #[cfg(not(windows))]
    let mut mods = 0u32;

    let mut parts = Vec::new();
    if ctrl {
        #[cfg(windows)]
        { mods |= win::MOD_CONTROL; }
        parts.push("Ctrl");
    }
    if alt {
        #[cfg(windows)]
        { mods |= win::MOD_ALT; }
        parts.push("Alt");
    }
    if shift {
        #[cfg(windows)]
        { mods |= win::MOD_SHIFT; }
        parts.push("Shift");
    }
    parts.push(&key_label);

    Some(HotkeySpec {
        mods,
        vk,
        vk2: 0,
        label: parts.join("+"),
    })
}

pub fn load_saved_hotkey(prefix: &str) -> Option<HotkeySpec> {
    let raw = fs::read_to_string(settings_file()).ok()?;
    let k_mods = format!("{}_mods=", prefix);
    let k_vk = format!("{}_vk=", prefix);
    let k_vk2 = format!("{}_vk2=", prefix);
    let k_label = format!("{}_label=", prefix);
    let mut mods = None;
    let mut vk = None;
    let mut vk2 = 0u32;
    let mut label = None;
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix(&k_mods) {
            mods = v.trim().parse::<u32>().ok();
        } else if let Some(v) = line.strip_prefix(&k_vk) {
            vk = v.trim().parse::<u32>().ok();
        } else if let Some(v) = line.strip_prefix(&k_vk2) {
            vk2 = v.trim().parse::<u32>().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix(&k_label) {
            let s = v.trim();
            if !s.is_empty() {
                label = Some(s.to_string());
            }
        }
    }
    match (mods, vk, label) {
        (Some(m), Some(k), Some(l)) => Some(HotkeySpec { mods: m, vk: k, vk2, label: l }),
        _ => None,
    }
}

static SETTINGS_LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
static SETTINGS_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn settings_lock() -> std::sync::MutexGuard<'static, ()> {
    SETTINGS_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn write_bytes_atomic(dest: &std::path::Path, data: &[u8]) -> bool {
    let dir = dest
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(app_data_dir);
    let _ = fs::create_dir_all(&dir);
    let seq = SETTINGS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "data.bin".to_string());
    let tmp = dir.join(format!("{}.{}.{}.tmp", name, std::process::id(), seq));
    if fs::write(&tmp, data).is_err() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(
                lp_existing_file_name: *const u16,
                lp_new_file_name: *const u16,
                dw_flags: u32,
            ) -> i32;
        }
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        let src_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let dst_w: Vec<u16> = dest.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            ) != 0
        };
        if !ok {
            let _ = fs::remove_file(&tmp);
        }
        ok
    }
    #[cfg(not(windows))]
    {
        let ok = fs::rename(&tmp, dest).is_ok();
        if !ok {
            let _ = fs::remove_file(&tmp);
        }
        ok
    }
}

fn write_settings_atomic(content: &str) {
    let dest = settings_file();
    let _ = write_bytes_atomic(&dest, content.as_bytes());
}

fn strip_legacy_token_from_settings_locked() {
    let path = settings_file();
    let Ok(raw) = fs::read_to_string(&path) else {
        return;
    };
    let mut changed = false;
    let mut kept = Vec::new();
    for line in raw.lines() {
        let is_token = line
            .split_once('=')
            .map(|(k, _)| k.trim() == "yandex_token")
            .unwrap_or(false);
        if is_token {
            changed = true;
        } else {
            kept.push(line.to_string());
        }
    }
    if changed {
        let content = if kept.is_empty() {
            String::new()
        } else {
            kept.join("\n") + "\n"
        };
        write_settings_atomic(&content);
    }
}

#[cfg(test)]
fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            b'=' | b' ' | b'\r' | b'\n' => continue,
            _ => return None,
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

#[cfg(windows)]
fn dpapi_protect(plaintext: &[u8]) -> Option<Vec<u8>> {
    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }
    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut std::ffi::c_void,
            p_prompt_struct: *mut std::ffi::c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    let in_blob = DataBlob {
        cb_data: plaintext.len() as u32,
        pb_data: plaintext.as_ptr() as *mut u8,
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0x01,
            &mut out_blob,
        ) != 0
    };
    if !ok || out_blob.pb_data.is_null() {
        return None;
    }
    let res = unsafe {
        std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize).to_vec()
    };
    unsafe {
        let _ = LocalFree(out_blob.pb_data as *mut std::ffi::c_void);
    }
    Some(res)
}

#[cfg(windows)]
fn dpapi_unprotect(cipher: &[u8]) -> Option<Vec<u8>> {
    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }
    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut std::ffi::c_void,
            p_prompt_struct: *mut std::ffi::c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    let in_blob = DataBlob {
        cb_data: cipher.len() as u32,
        pb_data: cipher.as_ptr() as *mut u8,
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0x01,
            &mut out_blob,
        ) != 0
    };
    if !ok || out_blob.pb_data.is_null() {
        return None;
    }
    let res = unsafe {
        std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize).to_vec()
    };
    unsafe {
        let _ = LocalFree(out_blob.pb_data as *mut std::ffi::c_void);
    }
    Some(res)
}

#[cfg(not(windows))]
fn dpapi_protect(plaintext: &[u8]) -> Option<Vec<u8>> {
    Some(plaintext.to_vec())
}

#[cfg(not(windows))]
fn dpapi_unprotect(cipher: &[u8]) -> Option<Vec<u8>> {
    Some(cipher.to_vec())
}

pub fn save_yandex_token(token: &str) {
    let _guard = settings_lock();
    let clean = sanitize_token(token);
    let tf = token_file();
    if clean.is_empty() {
        let _ = fs::remove_file(&tf);
        strip_legacy_token_from_settings_locked();
        return;
    }
    if let Some(enc) = dpapi_protect(clean.as_bytes()) {
        if write_bytes_atomic(&tf, &enc) {
            strip_legacy_token_from_settings_locked();
        }
    }
}

pub fn save_hotkey(prefix: &str, spec: Option<&HotkeySpec>) {
    let _guard = settings_lock();
    let k_mods = format!("{}_mods=", prefix);
    let k_vk = format!("{}_vk=", prefix);
    let k_vk2 = format!("{}_vk2=", prefix);
    let k_label = format!("{}_label=", prefix);
    let mut lines: Vec<String> = fs::read_to_string(settings_file())
        .unwrap_or_default()
        .lines()
        .filter(|l| {
            !l.starts_with(&k_mods)
                && !l.starts_with(&k_vk)
                && !l.starts_with(&k_vk2)
                && !l.starts_with(&k_label)
        })
        .map(|l| l.to_string())
        .collect();
    match spec {
        Some(s) => {
            lines.push(format!("{}{}", k_mods, s.mods));
            lines.push(format!("{}{}", k_vk, s.vk));
            lines.push(format!("{}{}", k_vk2, s.vk2));
            lines.push(format!("{}{}", k_label, s.label));
        }
        None => {
            lines.push(k_mods);
            lines.push(k_vk);
            lines.push(k_vk2);
            lines.push(k_label);
        }
    }
    write_settings_atomic(&(lines.join("\n") + "\n"));
}

pub fn sanitize_token(raw: &str) -> String {
    let t = raw.trim();
    if let Some(pos) = t.to_ascii_lowercase().find("access_token=") {
        let after = &t[pos + "access_token=".len()..];
        let end = after
            .find(|c: char| c == '&' || c == '#' || c.is_whitespace())
            .unwrap_or(after.len());
        let extracted = after[..end].trim();
        if !extracted.is_empty() {
            return extracted.to_string();
        }
    }
    let t = t
        .strip_prefix("OAuth ")
        .or_else(|| t.strip_prefix("oauth "))
        .or_else(|| t.strip_prefix("Bearer "))
        .or_else(|| t.strip_prefix("bearer "))
        .unwrap_or(t);
    t.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::{sanitize_token, spec_from_slint_key};

    #[test]
    fn sanitize_token_extracts_from_redirect_url_and_prefix() {
        assert_eq!(
            sanitize_token("https://music.yandex.ru/#access_token=y0_AgAAAA1234567890&token_type=bearer&expires_in=31535999"),
            "y0_AgAAAA1234567890"
        );
        assert_eq!(sanitize_token("OAuth y0_TEST_TOKEN_12345"), "y0_TEST_TOKEN_12345");
        assert_eq!(sanitize_token("  y0_PLAIN_TOKEN_12345  "), "y0_PLAIN_TOKEN_12345");
        assert_eq!(sanitize_token(""), "");
    }

    #[test]
    fn spec_supports_backtick_russian_shifted_and_ctrl_codes() {
        let bt = spec_from_slint_key("`", false, false, false).unwrap();
        assert_eq!(bt.vk, 0xC0);
        assert_eq!(bt.label, "`");

        let yo = spec_from_slint_key("Ё", false, true, true).unwrap();
        assert_eq!(yo.vk, 0xC0);
        assert_eq!(yo.label, "Alt+Shift+`");

        let tilde = spec_from_slint_key("~", false, false, true).unwrap();
        assert_eq!(tilde.vk, 0xC0);
        assert_eq!(tilde.label, "Shift+`");

        let bang = spec_from_slint_key("!", false, false, true).unwrap();
        assert_eq!(bang.vk, b'1' as u32);
        assert_eq!(bang.label, "Shift+1");

        let ctrl_a = spec_from_slint_key("\u{0001}", true, false, false).unwrap();
        assert_eq!(ctrl_a.vk, b'A' as u32);
        assert_eq!(ctrl_a.label, "Ctrl+A");

        let alt_q = spec_from_slint_key("й", false, true, false).unwrap();
        assert_eq!(alt_q.vk, b'Q' as u32);
        assert_eq!(alt_q.label, "Alt+Q");
    }

    #[test]
    fn recorder_supports_capslock_chords_and_modifier_only_clears() {
        let mut rec = super::HotkeyRecorder::new();
        rec.begin();
        assert!(matches!(
            rec.feed_state(false, false, true, false, &[]),
            super::HotkeyRecordEvent::Pending(ref s) if s == "Shift+…"
        ));
        assert!(matches!(
            rec.feed_state(false, false, false, false, &[]),
            super::HotkeyRecordEvent::Cleared
        ));

        rec.begin();
        assert!(matches!(
            rec.feed_state(false, false, true, false, &[b'S' as u32]),
            super::HotkeyRecordEvent::Pending(ref s) if s == "Shift+S"
        ));
        assert!(matches!(
            rec.feed_state(false, false, true, false, &[b'S' as u32, b'P' as u32]),
            super::HotkeyRecordEvent::Pending(ref s) if s == "Shift+S+P"
        ));
        match rec.feed_state(false, false, false, false, &[]) {
            super::HotkeyRecordEvent::Finished(spec) => {
                assert_eq!(spec.vk, b'S' as u32);
                assert_eq!(spec.vk2, b'P' as u32);
                assert_eq!(spec.label, "Shift+S+P");
            }
            _ => panic!("expected Finished chord"),
        }

        rec.begin();
        let _ = rec.feed_state(false, false, false, false, &[0x14]);
        match rec.feed_state(false, false, false, false, &[]) {
            super::HotkeyRecordEvent::Finished(spec) => {
                assert_eq!(spec.vk, 0x14);
                assert_eq!(spec.vk2, 0);
                assert_eq!(spec.label, "CapsLock");
            }
            _ => panic!("expected Finished CapsLock"),
        }
    }

    #[test]
    fn match_slots_allows_extra_held_keys_and_prefers_more_specific() {
        let backtick = super::build_hotkey_spec(false, false, false, &[0xC0]);
        let shift_backtick = super::build_hotkey_spec(false, false, true, &[0xC0]);
        let slots = [Some(backtick), Some(shift_backtick), None];

        let r1 = super::match_hotkey_slots(&slots, true, false, false, |vk| vk == 0xC0);
        assert_eq!(r1, [true, false, false]);

        let r2 = super::match_hotkey_slots(&slots, false, false, true, |vk| vk == 0xC0);
        assert_eq!(r2, [false, true, false]);

        let r3 = super::match_hotkey_slots(&slots, true, false, true, |vk| vk == 0xC0);
        assert_eq!(r3, [false, true, false]);

        let only_plain = [Some(super::build_hotkey_spec(false, false, false, &[0xC0])), None, None];
        let r4 = super::match_hotkey_slots(&only_plain, true, false, true, |vk| vk == 0xC0);
        assert_eq!(r4, [true, false, false]);
    }

    #[test]
    fn dpapi_and_base64_roundtrip() {
        let raw = b"y0_test_token_123456";
        let enc_b64 = super::b64_encode(raw);
        assert_eq!(super::b64_decode(&enc_b64).unwrap(), raw);
        let prot = super::dpapi_protect(raw).unwrap();
        let unprot = super::dpapi_unprotect(&prot).unwrap();
        assert_eq!(unprot, raw);
    }

    #[test]
    fn token_file_uses_crypt_extension_and_atomic_write() {
        let tf = super::token_file();
        assert_eq!(tf.file_name().and_then(|n| n.to_str()), Some("token.crypt"));
        assert_ne!(tf, super::settings_file());
    }
}

pub fn load_yandex_token() -> Option<String> {
    if let Ok(bytes) = fs::read(token_file()) {
        if !bytes.is_empty() {
            if let Some(plain) = dpapi_unprotect(&bytes) {
                if let Ok(s) = String::from_utf8(plain) {
                    let tok = sanitize_token(&s);
                    if !tok.is_empty() {
                        let _guard = settings_lock();
                        strip_legacy_token_from_settings_locked();
                        return Some(tok);
                    }
                }
            }
        }
    }
    let raw = fs::read_to_string(settings_file()).ok()?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else { continue };
        if k.trim() == "yandex_token" {
            let val_raw = v.trim();
            let extracted = if let Some(b64) = val_raw.strip_prefix("dpapi:") {
                b64_decode(b64)
                    .and_then(|cipher| dpapi_unprotect(&cipher))
                    .and_then(|plain| String::from_utf8(plain).ok())
                    .map(|s| sanitize_token(&s))
            } else {
                Some(sanitize_token(val_raw))
            };
            if let Some(tok) = extracted.filter(|t| !t.is_empty()) {
                save_yandex_token(&tok);
                return Some(tok);
            } else {
                let _guard = settings_lock();
                strip_legacy_token_from_settings_locked();
            }
        }
    }
    None
}

pub fn load_fck_enabled() -> bool {
    let Ok(raw) = fs::read_to_string(settings_file()) else {
        return true;
    };
    let mut found = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else { continue };
        if k.trim() == "fckcensor_enabled" {
            let val = v.trim().to_ascii_lowercase();
            found = Some(matches!(val.as_str(), "1" | "true" | "on" | "yes" | "вкл"));
        }
    }
    found.unwrap_or(true)
}

pub fn load_setting(key: &str) -> Option<String> {
    let raw = fs::read_to_string(settings_file()).ok()?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else { continue };
        if k.trim() == key {
            let val = v.trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

pub fn load_cache_limit_gb() -> u32 {
    load_setting("cache_limit_gb")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(3)
        .clamp(1, 10)
}

pub fn load_cache_enabled() -> bool {
    match load_setting("cache_enabled") {
        Some(v) => matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes" | "вкл"),
        None => true,
    }
}

pub fn load_hotkeys_enabled() -> bool {
    match load_setting("hotkeys_enabled") {
        Some(v) => matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes" | "вкл"),
        None => true,
    }
}

pub fn load_bg_theme() -> String {
    load_setting("bg_theme").unwrap_or_else(|| "none".to_string())
}

pub fn save_setting(key: &str, value: &str) {
    let _guard = settings_lock();
    let mut lines: Vec<String> = fs::read_to_string(settings_file())
        .unwrap_or_default()
        .lines()
        .filter(|l| {
            l.split_once('=')
                .map(|(k, _)| k.trim() != key)
                .unwrap_or(true)
        })
        .map(|l| l.to_string())
        .collect();
    lines.push(format!("{}={}", key, value.trim()));
    write_settings_atomic(&(lines.join("\n") + "\n"));
}

pub struct GlobalHotkeyManager {
    tx: Sender<(HotkeyAction, Option<HotkeySpec>)>,
    paused: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    suppress_plain: Arc<AtomicBool>,
}

fn hotkey_slot(action: HotkeyAction) -> usize {
    match action {
        HotkeyAction::Mute => 0,
        HotkeyAction::Prev => 1,
        HotkeyAction::Next => 2,
    }
}

fn slot_action(slot: usize) -> HotkeyAction {
    match slot {
        1 => HotkeyAction::Prev,
        2 => HotkeyAction::Next,
        _ => HotkeyAction::Mute,
    }
}

pub fn match_hotkey_slots<F>(
    slots: &[Option<HotkeySpec>; 3],
    ctrl: bool,
    alt: bool,
    shift: bool,
    is_down: F,
) -> [bool; 3]
where
    F: Fn(u32) -> bool,
{
    let mut scores = [0u8; 3];
    let mut matched = [false; 3];
    let mut max_score = 0u8;
    for (i, slot) in slots.iter().enumerate() {
        let Some(spec) = slot.as_ref() else {
            continue;
        };
        #[cfg(windows)]
        let (want_ctrl, want_alt, want_shift) = (
            (spec.mods & win::MOD_CONTROL) != 0,
            (spec.mods & win::MOD_ALT) != 0,
            (spec.mods & win::MOD_SHIFT) != 0,
        );
        #[cfg(not(windows))]
        let (want_ctrl, want_alt, want_shift) = (
            (spec.mods & 0x0002) != 0,
            (spec.mods & 0x0001) != 0,
            (spec.mods & 0x0004) != 0,
        );
        let mods_ok = (!want_ctrl || ctrl) && (!want_alt || alt) && (!want_shift || shift);
        let keys_ok = spec.vk != 0 && is_down(spec.vk) && (spec.vk2 == 0 || is_down(spec.vk2));
        if mods_ok && keys_ok {
            let score = (want_ctrl as u8) + (want_alt as u8) + (want_shift as u8) + ((spec.vk2 != 0) as u8);
            matched[i] = true;
            scores[i] = score;
            if score > max_score {
                max_score = score;
            }
        }
    }
    let mut out = [false; 3];
    for i in 0..3 {
        if matched[i] && scores[i] == max_score {
            out[i] = true;
        }
    }
    out
}

impl GlobalHotkeyManager {
    pub fn start<F>(
        initial_mute: Option<HotkeySpec>,
        initial_prev: Option<HotkeySpec>,
        initial_next: Option<HotkeySpec>,
        on_trigger: F,
    ) -> Self
    where
        F: Fn(HotkeyAction) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<(HotkeyAction, Option<HotkeySpec>)>();
        let paused = Arc::new(AtomicBool::new(false));
        let enabled = Arc::new(AtomicBool::new(true));
        let suppress_plain = Arc::new(AtomicBool::new(false));
        let slots: Arc<Mutex<[Option<HotkeySpec>; 3]>> = Arc::new(Mutex::new([
            initial_mute,
            initial_prev,
            initial_next,
        ]));
        let trigger_cb: Arc<dyn Fn(HotkeyAction) + Send + Sync> = {
            let cb_mutex = Mutex::new(on_trigger);
            Arc::new(move |act| {
                if let Ok(g) = cb_mutex.lock() {
                    g(act);
                }
            })
        };

        let slots_poll = Arc::clone(&slots);
        let cb_poll = Arc::clone(&trigger_cb);
        let paused_bg = Arc::clone(&paused);
        let enabled_bg = Arc::clone(&enabled);
        let suppress_plain_bg = Arc::clone(&suppress_plain);

        thread::spawn(move || {
            let mut prev_active = [false; 3];
            loop {
                loop {
                    match rx.try_recv() {
                        Ok((act, next)) => {
                            let idx = hotkey_slot(act);
                            let is_down_now = next.as_ref().map(|s| is_vk_down(s.vk)).unwrap_or(false);
                            if let Ok(mut sg) = slots_poll.lock() {
                                sg[idx] = next;
                            }
                            prev_active[idx] = is_down_now;
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return,
                    }
                }
                if !enabled_bg.load(Ordering::Relaxed) {
                    prev_active = [false; 3];
                    thread::sleep(std::time::Duration::from_millis(80));
                    continue;
                }
                if paused_bg.load(Ordering::Relaxed) {
                    prev_active = [true; 3];
                    thread::sleep(std::time::Duration::from_millis(25));
                    continue;
                }
                let snapshot = slots_poll.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let any_set = snapshot.iter().any(|s| s.is_some());
                if !any_set {
                    prev_active = [false; 3];
                    thread::sleep(std::time::Duration::from_millis(120));
                    continue;
                }
                #[cfg(windows)]
                {
                    let (ctrl, alt, shift) = win_modifiers_held();
                    let active_slots = match_hotkey_slots(&snapshot, ctrl, alt, shift, is_vk_down);
                    let sup = suppress_plain_bg.load(Ordering::Relaxed);
                    for i in 0..3 {
                        let is_plain = snapshot[i].as_ref().map(|s| s.mods == 0).unwrap_or(false);
                        let trigger_ok = active_slots[i] && !(sup && is_plain);
                        if trigger_ok && !prev_active[i] {
                            cb_poll(slot_action(i));
                        }
                        prev_active[i] = active_slots[i];
                    }
                }
                thread::sleep(std::time::Duration::from_millis(10));
            }
        });

        Self { tx, paused, enabled, suppress_plain }
    }

    pub fn set_suppress_plain(&self, s: bool) {
        self.suppress_plain.store(s, Ordering::Relaxed);
    }

    pub fn set_enabled(&self, e: bool) {
        self.enabled.store(e, Ordering::Relaxed);
    }

    pub fn set_paused(&self, p: bool) {
        self.paused.store(p, Ordering::Relaxed);
    }

    pub fn set(&self, action: HotkeyAction, spec: Option<HotkeySpec>) -> bool {
        self.tx.send((action, spec)).is_ok()
    }
}
