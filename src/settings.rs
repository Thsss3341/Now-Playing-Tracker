//! Where files live, and the small `settings.ini` next to them.

use std::fs;
use std::path::{Path, PathBuf};

use crate::util::log_error;

#[derive(Clone, Debug)]
pub struct Settings {
    /// Look each new song up on the iTunes Search API for track number, disc, year and link.
    pub online_lookup: bool,
    /// Write every raw media update to debug.log.
    pub debug_log: bool,
    /// Two-letter store country for the lookup (e.g. "us", "gb", "tw"). Empty = from Windows region.
    pub country: String,
    /// Media sessions whose app id contains this text (case-insensitive) are tracked.
    pub app_filter: String,
    /// Read your edited details (track number, genre, year, …) from Apple Music's library file.
    pub read_library: bool,
    /// Full path of Library.musicdb. Empty = look in the usual place.
    pub library_path: String,
    /// Show a Windows notification with the last played song when the app starts.
    pub startup_notification: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            online_lookup: true,
            debug_log: false,
            country: String::new(),
            app_filter: "AppleMusic".into(),
            read_library: true,
            library_path: String::new(),
            startup_notification: true,
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Settings {
        let mut s = Settings::default();
        let Ok(text) = fs::read_to_string(path) else {
            // First run: write the defaults so the file is there to edit.
            s.save(path);
            return s;
        };
        s.apply_ini(&text);
        s
    }

    fn apply_ini(&mut self, text: &str) {
        for line in text.lines() {
            let line = line.trim().trim_start_matches('\u{feff}');
            if line.is_empty()
                || line.starts_with('#')
                || line.starts_with(';')
                || line.starts_with('[')
            {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            let b = matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
            match k.as_str() {
                "online_lookup" => self.online_lookup = b,
                "debug_log" => self.debug_log = b,
                "country" => self.country = v.to_ascii_lowercase(),
                "app_filter" if !v.is_empty() => self.app_filter = v.to_string(),
                "read_library" => self.read_library = b,
                "library_path" => self.library_path = v.trim_matches('"').to_string(),
                "startup_notification" => self.startup_notification = b,
                _ => {}
            }
        }
    }

    pub fn save(&self, path: &Path) {
        let text = format!(
            "; Now Playing Tracker settings. Edit while the app is closed, or use the tray menu.\r\n\
             \r\n\
             ; Look songs up online (iTunes Search API) for track number, disc number, year and an Apple Music link.\r\n\
             online_lookup={}\r\n\
             \r\n\
             ; Log every raw update from Windows to debug.log (for troubleshooting).\r\n\
             debug_log={}\r\n\
             \r\n\
             ; Store country for the lookup, two letters (us, gb, jp, tw, hk, ...). Empty = your Windows region.\r\n\
             country={}\r\n\
             \r\n\
             ; Track media sessions whose app id contains this text.\r\n\
             app_filter={}\r\n\
             \r\n\
             ; Read your own edits (track number, disc, genre, year, composer) from Apple Music's library file.\r\n\
             read_library={}\r\n\
             \r\n\
             ; Full path of Library.musicdb. Empty = Music\\Apple Music\\...\\Library.musicdb in your Music folder.\r\n\
             library_path={}\r\n\
             \r\n\
             ; Show a Windows notification with the last played song when the app starts.\r\n\
             startup_notification={}\r\n",
            self.online_lookup,
            self.debug_log,
            self.country,
            self.app_filter,
            self.read_library,
            self.library_path,
            self.startup_notification
        );
        if let Err(e) = fs::write(path, text) {
            log_error(&format!("could not save settings: {e}"));
        }
    }

    /// Country code for the store lookup.
    pub fn effective_country(&self) -> String {
        if self.country.len() == 2 {
            return self.country.clone();
        }
        #[cfg(windows)]
        let (buf, n) = {
            let mut buf = [0u16; 16];
            let n = unsafe { windows::Win32::Globalization::GetUserDefaultGeoName(&mut buf) };
            (buf, n)
        };
        #[cfg(not(windows))]
        let (buf, n) = ([0u16; 16], 0);
        if n > 1 {
            let code = String::from_utf16_lossy(&buf[..(n as usize - 1)]).to_ascii_lowercase();
            if code.len() == 2 && code.chars().all(|c| c.is_ascii_alphabetic()) {
                return code;
            }
        }
        "us".into()
    }
}

impl Settings {
    /// Where Apple Music's library file is: the configured path, else the usual place.
    pub fn library_file(&self) -> Option<PathBuf> {
        if !self.library_path.is_empty() {
            return Some(PathBuf::from(&self.library_path));
        }
        let base = music_folder()?.join("Apple Music");
        let usual = base
            .join("Apple Music Library.musiclibrary")
            .join("Library.musicdb");
        if usual.is_file() {
            return Some(usual);
        }
        // A library with another name: any *.musiclibrary folder holding Library.musicdb.
        fs::read_dir(&base)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("musiclibrary"))
            })
            .map(|p| p.join("Library.musicdb"))
            .find(|p| p.is_file())
    }
}

/// The user's Music folder, wherever it has been moved to.
#[cfg(windows)]
fn music_folder() -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Music, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG};
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Music, KNOWN_FOLDER_FLAG(0), None) {
            let path = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const _));
            if let Some(path) = path {
                return Some(PathBuf::from(path));
            }
        }
    }
    std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("Music"))
}

#[cfg(not(windows))]
fn music_folder() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Music"))
}

/// Folder for all files: next to the .exe (portable), or `%LOCALAPPDATA%\NowPlayingTracker`
/// when that folder isn't writable (for example inside Program Files).
pub fn data_dir(exe: &Path) -> PathBuf {
    if let Some(dir) = exe.parent() {
        let probe = dir.join(".npt_write_test");
        if fs::write(&probe, b"ok").is_ok() {
            let _ = fs::remove_file(&probe);
            return dir.to_path_buf();
        }
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("NowPlayingTracker");
    let _ = fs::create_dir_all(&dir);
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ini() {
        let mut s = Settings::default();
        s.apply_ini(
            "\u{feff}; c\r\nonline_lookup = off\r\nDEBUG_LOG=1\r\ncountry=TW\r\napp_filter=\r\njunk\r\n\
             read_library=no\r\nlibrary_path=\"C:\\x\\Library.musicdb\"\r\n",
        );
        assert!(!s.read_library);
        assert_eq!(s.library_path, "C:\\x\\Library.musicdb");
        assert!(!s.online_lookup);
        assert!(s.debug_log);
        assert_eq!(s.country, "tw");
        assert_eq!(s.app_filter, "AppleMusic");
    }
}
