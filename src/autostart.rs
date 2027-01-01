//! "Start with Windows" through the per-user Run key (no admin rights, no installer).

use std::path::Path;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE: PCWSTR = w!("NowPlayingTracker");

fn command_for(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

fn current_value() -> Option<String> {
    let mut buf = vec![0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if rc != ERROR_SUCCESS {
        return None;
    }
    let len = (size as usize / 2).saturating_sub(1);
    Some(String::from_utf16_lossy(&buf[..len.min(buf.len())]))
}

pub fn is_enabled() -> bool {
    current_value().is_some()
}

pub fn set(exe: &Path, enable: bool) -> bool {
    unsafe {
        if enable {
            let cmd = HSTRING::from(command_for(exe));
            let bytes = (cmd.len() + 1) * 2;
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                VALUE,
                REG_SZ.0,
                Some(cmd.as_ptr().cast()),
                bytes as u32,
            ) == ERROR_SUCCESS
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE) == ERROR_SUCCESS
        }
    }
}

/// If autostart is on but points at an old location (the .exe was moved), update it.
pub fn refresh_path(exe: &Path) {
    if let Some(v) = current_value() {
        if !v.eq_ignore_ascii_case(&command_for(exe)) {
            set(exe, true);
        }
    }
}
