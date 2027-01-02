//! Writing now_playing.json and history.csv safely.
//!
//! * now_playing.json is written to a temp file, flushed to disk, then renamed over the
//!   old one, so a power cut leaves either the old or the new file, never half of one.
//! * history.csv gets one row per song. The newest row is rewritten in place as its
//!   position/state changes. If the file is locked (open in Excel), rows wait in memory
//!   and are written on the next attempt.

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::model::{NowPlaying, CSV_HEADER};
use crate::util::log_error;

pub struct Store {
    now_path: PathBuf,
    tmp_path: PathBuf,
    history_path: PathBuf,
    /// Finished rows not yet written.
    backlog: Vec<String>,
    /// Latest version of the newest row.
    current: Option<String>,
    /// File offset where the newest row starts, if it's already in the file.
    current_at: Option<u64>,
    /// File length right after our last write (to notice outside edits).
    expected_len: Option<u64>,
    dirty: bool,
    reported_lock: bool,
}

impl Store {
    pub fn new(dir: &Path) -> Store {
        Store {
            now_path: dir.join("now_playing.json"),
            tmp_path: dir.join("now_playing.json.tmp"),
            history_path: dir.join("history.csv"),
            backlog: Vec::new(),
            current: None,
            current_at: None,
            expected_len: None,
            dirty: false,
            reported_lock: false,
        }
    }

    pub fn history_path(&self) -> &Path {
        &self.history_path
    }

    /// The song saved by the previous run (after a restart), if any.
    pub fn read_now(&self) -> Option<NowPlaying> {
        let bytes = fs::read(&self.now_path).ok()?;
        let np: NowPlaying = serde_json::from_slice(&bytes)
            .map_err(|e| log_error(&format!("could not read now_playing.json: {e}")))
            .ok()?;
        (!np.title.is_empty()).then_some(np)
    }

    pub fn write_now(&self, np: &NowPlaying) {
        let result = (|| -> std::io::Result<()> {
            let json = serde_json::to_vec_pretty(np)?;
            let mut f = File::create(&self.tmp_path)?;
            f.write_all(&json)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&self.tmp_path, &self.now_path)
        })();
        if let Err(e) = result {
            log_error(&format!("could not write now_playing.json: {e}"));
        }
    }

    /// A new song started: the previous row is final, `row` becomes the newest row.
    pub fn start_row(&mut self, row: String) {
        if let Some(prev) = self.current.take() {
            self.backlog.push(prev);
        }
        self.current = Some(row);
        self.dirty = true;
    }

    /// Replace the newest row (position or details changed).
    pub fn update_row(&mut self, row: String) {
        if self.current.as_deref() != Some(row.as_str()) {
            self.current = Some(row);
            self.dirty = true;
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn flush(&mut self) {
        if !self.dirty {
            return;
        }
        match self.try_flush() {
            Ok(()) => {
                self.dirty = false;
                self.reported_lock = false;
            }
            Err(e) => {
                // Usually "file in use" because it's open in Excel; retried later.
                if !self.reported_lock {
                    log_error(&format!("could not write history.csv (will retry): {e}"));
                    self.reported_lock = true;
                }
            }
        }
    }

    fn try_flush(&mut self) -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.history_path)?;
        let len = f.metadata()?.len();
        let mut buf = String::new();
        if len == 0 {
            // UTF-8 BOM so Excel shows non-English titles correctly.
            buf.push('\u{feff}');
            buf.push_str(CSV_HEADER);
        } else if let (Some(at), Some(expected)) = (self.current_at, self.expected_len) {
            // Remove our previous copy of the newest row so it can be rewritten,
            // but only if nobody else changed the file since our last write.
            if expected == len && at <= len {
                f.set_len(at)?;
            }
        }
        f.seek(SeekFrom::End(0))?;
        for row in &self.backlog {
            buf.push_str(row);
        }
        let start = f.stream_position()?;
        let current_at = start + buf.len() as u64;
        if let Some(cur) = &self.current {
            buf.push_str(cur);
        }
        f.write_all(buf.as_bytes())?;
        f.sync_data()?;
        self.expected_len = Some(start + buf.len() as u64);
        self.current_at = self.current.as_ref().map(|_| current_at);
        self.backlog.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("npt_test_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn rewrites_newest_row_in_place() {
        let dir = temp_dir("rows");
        let mut s = Store::new(&dir);
        s.start_row("a,1\r\n".into());
        s.flush();
        s.update_row("a,2\r\n".into());
        s.flush();
        s.start_row("b,1\r\n".into());
        s.update_row("b,2\r\n".into());
        s.flush();
        let text = fs::read_to_string(s.history_path()).unwrap();
        assert_eq!(text, format!("\u{feff}{CSV_HEADER}a,2\r\nb,2\r\n"));
    }

    #[test]
    fn outside_edit_is_not_truncated() {
        let dir = temp_dir("edit");
        let mut s = Store::new(&dir);
        s.start_row("a,1\r\n".into());
        s.flush();
        // Someone appends to the file behind our back.
        let mut f = OpenOptions::new()
            .append(true)
            .open(s.history_path())
            .unwrap();
        f.write_all(b"note\r\n").unwrap();
        drop(f);
        s.update_row("a,2\r\n".into());
        s.flush();
        let text = fs::read_to_string(s.history_path()).unwrap();
        assert_eq!(text, format!("\u{feff}{CSV_HEADER}a,1\r\nnote\r\na,2\r\n"));
    }
}
