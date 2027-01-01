//! Small helpers: logging, time formatting, locking.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
static DEBUG: AtomicBool = AtomicBool::new(false);
static LOG_LOCK: Mutex<()> = Mutex::new(());

const LOG_MAX_BYTES: u64 = 1024 * 1024;

pub fn init_log(path: PathBuf) {
    let _ = LOG_PATH.set(path);
}

pub fn set_debug(on: bool) {
    DEBUG.store(on, Ordering::Relaxed);
}

pub fn debug_enabled() -> bool {
    DEBUG.load(Ordering::Relaxed)
}

/// Written only when "Debug log" is switched on.
pub fn log_debug(msg: &str) {
    if debug_enabled() {
        write_log("DEBUG", msg);
    }
}

/// Always written (errors are rare, and useful to see).
pub fn log_error(msg: &str) {
    write_log("ERROR", msg);
}

fn write_log(level: &str, msg: &str) {
    let Some(path) = LOG_PATH.get() else { return };
    let _guard = LOG_LOCK.lock();
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > LOG_MAX_BYTES {
            let _ = fs::rename(path, path.with_file_name("debug.old.log"));
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} [{}] {}", local_now_string(), level, msg);
    }
}

/// Local wall-clock time as `YYYY-MM-DD HH:MM:SS`.
#[cfg(windows)]
pub fn local_now_string() -> String {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

/// Current UTC time in 100-ns ticks since 1601 (same clock as WinRT `DateTime`).
#[cfg(windows)]
pub fn now_ticks() -> i64 {
    let ft = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
    ((ft.dwHighDateTime as i64) << 32) | ft.dwLowDateTime as i64
}

/// Stand-in so the portable modules build (and test) off Windows.
#[cfg(not(windows))]
pub fn local_now_string() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("unix time {secs}")
}

pub const TICKS_PER_SEC: f64 = 10_000_000.0;

/// `m:ss`, or `h:mm:ss` for long tracks.
pub fn fmt_duration(sec: f64) -> String {
    let total = if sec.is_finite() && sec > 0.0 {
        sec.round() as u64
    } else {
        0
    };
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Lock a mutex, recovering the data even if another thread panicked while holding it.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Truncate to at most `max` UTF-16 units (for fixed-size Win32 buffers), adding "…" if cut.
pub fn truncate_utf16(s: &str, max: usize) -> Vec<u16> {
    let mut out: Vec<u16> = s.encode_utf16().collect();
    if out.len() > max {
        out.truncate(max.saturating_sub(1));
        // Don't leave half a surrogate pair at the end.
        if matches!(out.last(), Some(c) if (0xD800..0xDC00).contains(c)) {
            out.pop();
        }
        out.push('…' as u16);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(fmt_duration(0.0), "0:00");
        assert_eq!(fmt_duration(151.4), "2:31");
        assert_eq!(fmt_duration(3725.0), "1:02:05");
        assert_eq!(fmt_duration(f64::NAN), "0:00");
    }

    #[test]
    fn utf16_truncation() {
        assert_eq!(truncate_utf16("abc", 10).len(), 3);
        let t = truncate_utf16("abcdef", 4);
        assert_eq!(String::from_utf16(&t).unwrap(), "abc…");
        // "😀" is a surrogate pair; must not be split.
        let t = truncate_utf16("ab😀cd", 4);
        assert_eq!(String::from_utf16(&t).unwrap(), "ab…");
    }
}
