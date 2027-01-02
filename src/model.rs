//! What gets recorded about a song.

use serde::{Deserialize, Serialize};

use crate::musicdb::LibTrack;
use crate::util::fmt_duration;

/// Fields exactly as Windows reported them, kept for troubleshooting.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RawMedia {
    pub title: String,
    pub artist: String,
    pub album_title: String,
    pub album_artist: String,
    pub subtitle: String,
    pub track_number: i32,
    pub album_track_count: i32,
    pub genres: Vec<String>,
}

impl RawMedia {
    /// Identity of a song as reported; a change means a new song started.
    /// Nothing loaded: Apple Music then reports the title "Not Playing" and no artist.
    pub fn is_placeholder(&self) -> bool {
        let title = self.title.trim();
        title.is_empty() || (title == "Not Playing" && self.artist.trim().is_empty())
    }

    pub fn key(&self) -> String {
        format!(
            "{}\u{1f}{}\u{1f}{}",
            self.title, self.artist, self.album_title
        )
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackInfo {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub track_number: Option<u32>,
    pub track_count: Option<u32>,
    pub disc_number: Option<u32>,
    pub disc_count: Option<u32>,
    pub duration_sec: Option<f64>,
    pub genre: String,
    pub composer: String,
    pub release_year: Option<i32>,
    pub apple_music_url: Option<String>,
    pub album_url: Option<String>,
    pub store_track_id: Option<u64>,
    /// Your library entry: "matched", "not in library", "off", or why it couldn't be read.
    pub library: String,
    /// Online store lookup: "off", "pending", "matched", "not found" or "error: …"
    pub lookup: String,
    /// True when artist and album were separated from a combined "Artist — Album" field.
    pub artist_album_split: bool,
    pub raw: RawMedia,
}

/// Apple Music for Windows has been seen putting "Artist — Album" into the artist field
/// and leaving the album empty. Split it when that happens.
pub fn split_artist_album(artist: &str, album: &str) -> (String, String, bool) {
    if album.trim().is_empty() {
        for sep in [" \u{2014} ", " \u{2013} "] {
            if let Some((a, b)) = artist.split_once(sep) {
                if !a.trim().is_empty() && !b.trim().is_empty() {
                    return (a.trim().to_string(), b.trim().to_string(), true);
                }
            }
        }
    }
    (artist.trim().to_string(), album.trim().to_string(), false)
}

impl TrackInfo {
    pub fn from_raw(raw: RawMedia) -> TrackInfo {
        let (artist, album, split) = split_artist_album(&raw.artist, &raw.album_title);
        let pos = |n: i32| (n > 0).then_some(n as u32);
        TrackInfo {
            title: raw.title.trim().to_string(),
            artist,
            album,
            // The album artist field comes combined the same way.
            album_artist: if split {
                split_artist_album(&raw.album_artist, "").0
            } else {
                raw.album_artist.trim().to_string()
            },
            track_number: pos(raw.track_number),
            track_count: pos(raw.album_track_count),
            genre: raw.genres.first().cloned().unwrap_or_default(),
            artist_album_split: split,
            raw,
            ..Default::default()
        }
    }

    /// Use your own library details; they describe the song as you tagged it.
    pub fn set_from_library(&mut self, l: &LibTrack) {
        let nz = |n: u32| (n > 0).then_some(n);
        self.library = "matched".into();
        self.title = l.title.clone();
        self.artist = l.artist.clone();
        self.album = l.album.clone();
        self.album_artist = l.album_artist.clone();
        self.genre = l.genre.clone();
        self.composer = l.composer.clone();
        self.track_number = nz(l.track_number);
        self.disc_number = nz(l.disc_number);
        self.release_year = nz(l.year).map(|y| y as i32);
        if self.duration_sec.is_none() && l.duration_ms > 0 {
            self.duration_sec = Some(l.duration_ms as f64 / 1000.0);
        }
    }

    pub fn is_from_library(&self) -> bool {
        self.library == "matched"
    }

    /// Text to paste into Apple Music's search box.
    pub fn search_text(&self) -> String {
        let other = if self.artist.is_empty() {
            &self.album
        } else {
            &self.artist
        };
        if other.is_empty() {
            self.title.clone()
        } else {
            format!("{} {}", self.title, other)
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlayState {
    Playing,
    Paused,
    #[default]
    Stopped,
    /// Apple Music closed (or its media session disappeared).
    Closed,
    /// Left for the next song after playing to the end.
    Finished,
    /// Left for the next song before the end.
    Skipped,
}

impl PlayState {
    pub fn label(self) -> &'static str {
        match self {
            PlayState::Playing => "playing",
            PlayState::Paused => "paused",
            PlayState::Stopped => "stopped",
            PlayState::Closed => "closed",
            PlayState::Finished => "finished",
            PlayState::Skipped => "skipped",
        }
    }
}

/// Contents of now_playing.json.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NowPlaying {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub state: PlayState,
    pub position: String,
    pub duration: String,
    pub position_sec: f64,
    pub started_at: String,
    pub updated_at: String,
    /// Why this version of the file was written: "track change", "paused", "periodic", "shutdown", …
    pub saved_because: String,
    pub search_text: String,
    pub source_app: String,
    pub track: TrackInfo,
}

impl NowPlaying {
    pub fn new(track: TrackInfo, source_app: String, started_at: String) -> NowPlaying {
        NowPlaying {
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            state: PlayState::Stopped,
            position: String::new(),
            duration: String::new(),
            position_sec: 0.0,
            updated_at: started_at.clone(),
            started_at,
            saved_because: String::new(),
            search_text: track.search_text(),
            source_app,
            track,
        }
    }

    /// Refresh the copied top-level fields after `track` was changed.
    pub fn sync_from_track(&mut self) {
        self.title = self.track.title.clone();
        self.artist = self.track.artist.clone();
        self.album = self.track.album.clone();
        self.search_text = self.track.search_text();
    }

    pub fn set_position(&mut self, sec: f64) {
        self.position_sec = (sec * 10.0).round() / 10.0;
        self.position = fmt_duration(sec);
        self.duration = self
            .track
            .duration_sec
            .map(fmt_duration)
            .unwrap_or_default();
    }

    /// One-line summary for the tray tooltip / menu.
    pub fn summary(&self) -> String {
        let other = if self.artist.is_empty() {
            &self.album
        } else {
            &self.artist
        };
        if other.is_empty() {
            self.title.clone()
        } else {
            format!("{} \u{2014} {}", self.title, other)
        }
    }

    /// "Album · disc 2 track 5 · Genre" for the tray menu and notification.
    pub fn details_line(&self) -> String {
        let t = &self.track;
        let mut parts = Vec::new();
        // Show the album here unless the summary line already shows it (no artist).
        if !t.album.is_empty() && !self.artist.is_empty() {
            parts.push(t.album.clone());
        }
        if let Some(n) = t.track_number {
            parts.push(match t.disc_number {
                Some(d) if d > 1 => format!("disc {d} track {n}"),
                _ => format!("track {n}"),
            });
        }
        if !t.genre.is_empty() {
            parts.push(t.genre.clone());
        }
        parts.join(" \u{00B7} ")
    }

    /// "2:31 / 4:05" (or just "2:31" when the length is unknown).
    pub fn position_line(&self) -> String {
        match self.track.duration_sec {
            Some(d) => format!("{} / {}", fmt_duration(self.position_sec), fmt_duration(d)),
            None => fmt_duration(self.position_sec),
        }
    }

    /// Row for history.csv (see `CSV_HEADER`).
    pub fn csv_row(&self) -> String {
        let t = &self.track;
        let num = |n: Option<u32>| n.map(|v| v.to_string()).unwrap_or_default();
        let fields = [
            self.started_at.clone(),
            t.title.clone(),
            t.artist.clone(),
            t.album.clone(),
            t.album_artist.clone(),
            num(t.track_number),
            num(t.track_count),
            num(t.disc_number),
            t.duration_sec.map(fmt_duration).unwrap_or_default(),
            self.position.clone(),
            self.state.label().to_string(),
            t.genre.clone(),
            t.release_year.map(|y| y.to_string()).unwrap_or_default(),
            t.apple_music_url.clone().unwrap_or_default(),
        ];
        let mut row = fields
            .iter()
            .map(|f| csv_field(f))
            .collect::<Vec<_>>()
            .join(",");
        row.push_str("\r\n");
        row
    }
}

pub const CSV_HEADER: &str =
    "Played at,Title,Artist,Album,Album artist,Track #,Tracks on album,Disc #,\
Duration,Last position,Last state,Genre,Year,Apple Music link\r\n";

/// Quote a CSV field when needed. A leading = + - @ would make Excel treat the
/// text as a formula (e.g. "- Interlude -"), so such fields get a leading space.
pub fn csv_field(s: &str) -> String {
    let s = s.replace(['\r', '\n'], " ");
    let s = if s.starts_with(['=', '+', '-', '@']) {
        format!(" {s}")
    } else {
        s
    };
    if s.contains([',', '"']) || s.starts_with(' ') || s.ends_with(' ') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_combined_artist() {
        let (a, b, s) = split_artist_album("Taylor Swift \u{2014} 1989 (Taylor's Version)", "");
        assert_eq!(
            (a.as_str(), b.as_str(), s),
            ("Taylor Swift", "1989 (Taylor's Version)", true)
        );
        // Album already present: leave alone.
        let (a, b, s) = split_artist_album("A \u{2014} B", "Real Album");
        assert_eq!(
            (a.as_str(), b.as_str(), s),
            ("A \u{2014} B", "Real Album", false)
        );
        // Plain hyphen is not treated as a separator.
        let (a, _, s) = split_artist_album("Jay-Z - Something", "");
        assert_eq!((a.as_str(), s), ("Jay-Z - Something", false));
    }

    #[test]
    fn placeholder_and_album_artist() {
        let idle = RawMedia {
            title: "Not Playing".into(),
            ..Default::default()
        };
        assert!(idle.is_placeholder());
        let song = RawMedia {
            title: "Not Playing".into(),
            artist: "Some Band".into(),
            ..Default::default()
        };
        assert!(!song.is_placeholder());

        let combined = "never young beach \u{2014} サイダーのように言葉が湧き上がる".to_string();
        let raw = RawMedia {
            title: "シティサイド・ラプソディ".into(),
            artist: combined.clone(),
            album_artist: combined,
            ..Default::default()
        };
        let t = TrackInfo::from_raw(raw);
        assert_eq!(t.artist, "never young beach");
        assert_eq!(t.album, "サイダーのように言葉が湧き上がる");
        assert_eq!(t.album_artist, "never young beach");
    }

    #[test]
    fn library_details_replace_reported_ones() {
        // Windows reported only the album (the song has no artist).
        let raw = RawMedia {
            title: "Best Party".into(),
            artist: "Fantastic Days".into(),
            ..Default::default()
        };
        let mut t = TrackInfo::from_raw(raw);
        assert_eq!(t.artist, "Fantastic Days");
        t.set_from_library(&LibTrack {
            title: "Best Party".into(),
            album: "Fantastic Days".into(),
            genre: "Anime".into(),
            track_number: 5,
            disc_number: 1,
            ..Default::default()
        });
        assert!(t.is_from_library());
        assert_eq!(
            (t.artist.as_str(), t.album.as_str(), t.genre.as_str()),
            ("", "Fantastic Days", "Anime")
        );
        assert_eq!(
            (t.track_number, t.disc_number, t.release_year),
            (Some(5), Some(1), None)
        );
        assert_eq!(t.search_text(), "Best Party Fantastic Days");
    }

    #[test]
    fn saved_file_reads_back() {
        let raw = RawMedia {
            title: "Feel".into(),
            artist: "Hitsujibungaku \u{2014} Silent Witch".into(),
            ..Default::default()
        };
        let mut t = TrackInfo::from_raw(raw);
        t.track_number = Some(1);
        t.genre = "Anime".into();
        t.duration_sec = Some(245.0);
        let mut np = NowPlaying::new(t, "app".into(), "2027-01-01 22:44:14".into());
        np.state = PlayState::Paused;
        np.set_position(151.0);
        let back: NowPlaying = serde_json::from_str(&serde_json::to_string(&np).unwrap()).unwrap();
        assert_eq!(back.summary(), "Feel \u{2014} Hitsujibungaku");
        assert_eq!(
            back.details_line(),
            "Silent Witch \u{00B7} track 1 \u{00B7} Anime"
        );
        assert_eq!(back.position_line(), "2:31 / 4:05");
        assert_eq!(back.state, PlayState::Paused);
        // Older or partial files still load.
        let old: NowPlaying =
            serde_json::from_str(r#"{"title":"X","state":"playing","track":{"title":"X"}}"#)
                .unwrap();
        assert_eq!(old.title, "X");
    }

    #[test]
    fn csv_quoting() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a, b"), "\"a, b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("- Interlude -"), "\" - Interlude -\"");
        assert_eq!(csv_field("line\nbreak"), "line break");
    }

    #[test]
    fn row_has_header_column_count() {
        let raw = RawMedia {
            title: "T, 1".into(),
            artist: "A \u{2014} B".into(),
            ..Default::default()
        };
        let mut np = NowPlaying::new(
            TrackInfo::from_raw(raw),
            "app".into(),
            "2027-01-01 10:00:00".into(),
        );
        np.set_position(12.0);
        let row = np.csv_row();
        let cols = |s: &str| {
            let mut n = 1;
            let mut q = false;
            for c in s.chars() {
                match c {
                    '"' => q = !q,
                    ',' if !q => n += 1,
                    _ => {}
                }
            }
            n
        };
        assert_eq!(cols(row.trim_end()), cols(CSV_HEADER.trim_end()));
        assert!(row.contains("\"T, 1\",A,B,"));
    }
}
