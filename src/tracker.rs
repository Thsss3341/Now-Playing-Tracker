//! Listens to Windows' media sessions (the feed behind the volume/media flyout) and keeps
//! the record of what Apple Music is playing up to date.
//!
//! WinRT event handlers only post a small message to the tracker thread; that thread
//! reads the session, updates `Core` under a short lock, and saves. Between events it
//! sleeps, waking every 15 s while music plays to save the current position.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use windows::Foundation::{EventRegistrationToken, TypedEventHandler};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

use crate::lookup::{self, Response};
use crate::matching::Request;
use crate::model::{NowPlaying, PlayState, RawMedia, TrackInfo};
use crate::musicdb::{LibTrack, Library};
use crate::settings::Settings;
use crate::store::Store;
use crate::util::{self, local_now_string, lock, log_debug, log_error, now_ticks, TICKS_PER_SEC};

pub enum Ev {
    Sessions,
    Media,
    Playback,
    Timeline,
    /// Re-read everything (after resuming tracking, changing settings, …).
    Refresh,
    Lookup(Box<Response>),
    Quit,
}

const SAVE_EVERY_WHILE_PLAYING: Duration = Duration::from_secs(15);
const IDLE_WAIT: Duration = Duration::from_secs(3600);
const DEBOUNCE: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Default)]
struct Timeline {
    position: i64,   // ticks
    end: i64,        // ticks, 0 = unknown
    updated_at: i64, // ticks since 1601 UTC, when `position` was true
}

/// Everything the UI and the tracker thread share.
pub struct Core {
    /// The song Apple Music has loaded.
    pub now: Option<NowPlaying>,
    /// `now` has actually played. A song Apple Music merely loads (its stale queue at
    /// start-up, or "next" pressed while paused) doesn't replace the last played song.
    pub now_played: bool,
    /// The last song that actually played: shown in the tray, also right after a restart.
    pub last: Option<NowPlaying>,
    /// `last` came from now_playing.json at start-up (the previous session).
    pub last_from_file: bool,
    pub settings: Settings,
    pub settings_path: std::path::PathBuf,
    pub store: Store,
    pub tracking_paused: bool,
    /// How the library file is doing, for the tray menu ("1185 songs", "not found", …).
    pub library_status: String,
    key: Option<String>,
    timeline: Timeline,
    playing: bool,
}

pub type Shared = Arc<Mutex<Core>>;

impl Core {
    pub fn new(store: Store, settings: Settings, settings_path: std::path::PathBuf) -> Core {
        let last = store.read_now();
        Core {
            now: None,
            now_played: false,
            last_from_file: last.is_some(),
            last,
            settings,
            settings_path,
            store,
            tracking_paused: false,
            library_status: String::new(),
            key: None,
            timeline: Timeline::default(),
            playing: false,
        }
    }

    /// Where the song is now, extrapolated from the last timeline report.
    fn position_sec(&self) -> f64 {
        let t = self.timeline;
        let mut pos = t.position;
        if self.playing && t.updated_at > 0 {
            let elapsed = now_ticks() - t.updated_at;
            if elapsed > 0 {
                pos += elapsed;
            }
        }
        if t.end > 0 {
            pos = pos.min(t.end);
        }
        pos.max(0) as f64 / TICKS_PER_SEC
    }

    /// Current position of the last played song, for the tray (kept fresh between saves).
    pub fn last_position_line(&self) -> Option<String> {
        let mut np = self.last.clone()?;
        if self.now_played && !self.last_from_file {
            np.set_position(self.position_sec());
        }
        Some(np.position_line())
    }

    /// Pin the extrapolated position, for when playback stops or the app goes away.
    fn freeze_position(&mut self) {
        self.timeline.position = (self.position_sec() * TICKS_PER_SEC) as i64;
        self.timeline.updated_at = now_ticks();
        self.playing = false;
    }

    /// The song is being left for the next one: record whether it finished or was skipped.
    fn mark_left(&mut self) {
        let pos = self.position_sec();
        let Some(np) = self.now.as_mut() else { return };
        if np.state == PlayState::Playing {
            let finished = np.track.duration_sec.is_some_and(|d| pos >= d - 3.0);
            np.state = if finished {
                PlayState::Finished
            } else {
                PlayState::Skipped
            };
        }
    }

    /// Write now_playing.json (and the history row when `history` is set).
    /// Songs that haven't played yet are not written.
    pub fn save(&mut self, reason: &str, history: bool) {
        let pos = self.position_sec();
        if let (Some(np), true) = (self.now.as_mut(), self.now_played) {
            np.set_position(pos);
            np.updated_at = local_now_string();
            np.saved_because = reason.to_string();
            self.store.write_now(np);
            if history {
                self.store.update_row(np.csv_row());
            }
            self.last = Some(np.clone());
            self.last_from_file = false;
        }
        self.store.flush();
    }

    /// The loaded song started playing: from now on it's the last played song.
    fn mark_played(&mut self) {
        let Some(np) = self.now.as_mut() else { return };
        np.started_at = local_now_string();
        self.store.start_row(np.csv_row());
        self.now_played = true;
    }

    /// Called from the UI thread on shutdown, sleep, or exit.
    pub fn final_save(&mut self, reason: &str) {
        self.save(reason, true);
        log_debug(&format!("final save: {reason}"));
    }

    fn apply(&mut self, snap: Snapshot) -> Option<Request> {
        let mut reason: Option<&str> = None;
        let mut started = false;
        let Snapshot {
            aumid,
            media,
            status,
            timeline,
            library,
        } = snap;

        let Some(aumid) = aumid else {
            // Apple Music is gone: keep the last song, mark it closed.
            if self
                .now
                .as_ref()
                .is_some_and(|np| np.state != PlayState::Closed)
            {
                self.freeze_position();
                if let Some(np) = self.now.as_mut() {
                    np.state = PlayState::Closed;
                }
                self.save("app closed", true);
            }
            return None;
        };

        if let Some(raw) = media {
            let key = raw.key();
            if raw.is_placeholder() {
                // nothing loaded in Apple Music
            } else if self.key.as_deref() == Some(key.as_str()) {
                // Same song: use the library if it only now has a match (file just
                // updated, library switched on, or a different file chosen).
                if let (Some(Ok(l)), Some(np)) = (&library, self.now.as_mut()) {
                    if !np.track.is_from_library() {
                        np.track.set_from_library(l);
                        np.sync_from_track();
                        reason = Some("library");
                    }
                }
            } else {
                // Finish the previous song with the position it reached.
                if self.now.is_some() && self.now_played {
                    self.mark_left();
                    self.save("track change", true);
                }
                let mut track = TrackInfo::from_raw(raw);
                match &library {
                    Some(Ok(l)) => track.set_from_library(l),
                    Some(Err(why)) => track.library = why.clone(),
                    None => track.library = "off".into(),
                }
                track.lookup = if self.settings.online_lookup {
                    "pending".into()
                } else {
                    "off".into()
                };
                let np = NowPlaying::new(track, aumid.clone(), local_now_string());
                self.now = Some(np);
                self.now_played = false;
                self.playing = false;
                self.key = Some(key);
                self.timeline = Timeline {
                    updated_at: now_ticks(),
                    ..Default::default()
                };
                reason = Some("track change");
            }
        }

        if let Some(t) = timeline {
            self.timeline = t;
            if let Some(np) = self.now.as_mut() {
                if t.end > 0 {
                    np.track.duration_sec = Some(t.end as f64 / TICKS_PER_SEC);
                }
            }
        }

        if let Some(status) = status {
            let state = match status {
                Status::Playing => PlayState::Playing,
                Status::Paused => PlayState::Paused,
                Status::Changing | Status::Opened => {
                    self.now.as_ref().map_or(PlayState::Stopped, |n| n.state)
                }
                _ => PlayState::Stopped,
            };
            if self.playing && state != PlayState::Playing {
                self.freeze_position();
            }
            self.playing = state == PlayState::Playing;
            if let Some(np) = self.now.as_mut() {
                if np.state != state {
                    np.state = state;
                    reason.get_or_insert(state.label());
                }
            }
        }

        if self.playing && !self.now_played && self.now.is_some() {
            self.mark_played();
            started = true;
            reason.get_or_insert("started playing");
        }
        if let Some(r) = reason {
            self.save(r, true);
        }
        // Asked after the timeline was read, so the song length can help pick the match.
        if started {
            self.lookup_request()
        } else {
            None
        }
    }

    fn lookup_request(&self) -> Option<Request> {
        if !self.settings.online_lookup {
            return None;
        }
        let np = self.now.as_ref()?;
        let t = &np.track;
        Some(Request {
            key: self.key.clone()?,
            title: t.title.clone(),
            artist: t.artist.clone(),
            album: t.album.clone(),
            raw_artist: t.raw.artist.clone(),
            duration_sec: t.duration_sec,
            country: self.settings.effective_country(),
        })
    }

    fn apply_lookup(&mut self, resp: Response) {
        if self.key.as_deref() != Some(resp.key.as_str()) {
            return; // song already changed
        }
        let Some(np) = self.now.as_mut() else { return };
        let t = &mut np.track;
        match resp.result {
            Ok(Some(c)) => {
                let m = c.m;
                t.apple_music_url = m.track_url;
                t.store_track_id = m.track_id;
                if t.duration_sec.is_none() {
                    t.duration_sec = m.duration_sec;
                }
                if t.is_from_library() {
                    // Your own tags win; the store only adds the link.
                    t.lookup = if c.same_album {
                        "matched".into()
                    } else {
                        format!("song found on another release: {}", m.album)
                    };
                    if c.same_album {
                        t.album_url = m.album_url;
                    }
                } else if c.same_album {
                    if t.genre.is_empty() {
                        t.genre = m.genre;
                    }
                    t.lookup = "matched".into();
                    t.track_number = m.track_number.or(t.track_number);
                    t.track_count = m.track_count.or(t.track_count);
                    t.disc_number = m.disc_number;
                    t.disc_count = m.disc_count;
                    t.release_year = m.release_year;
                    t.album_url = m.album_url;
                    // Only fill gaps: what Apple Music reported is what was played.
                    if t.album.is_empty() {
                        t.album = m.album;
                        t.artist = m.artist;
                    }
                } else {
                    // Same song, different release: its track number would mislead.
                    t.lookup = format!("song found on another release: {}", m.album);
                }
            }
            Ok(None) => t.lookup = "not found".into(),
            Err(e) => t.lookup = format!("error: {e}"),
        }
        np.sync_from_track();
        self.save("lookup", true);
    }

    /// For a track whose lookup was off or failed, try again (e.g. after it was switched on).
    fn retry_lookup(&mut self) -> Option<Request> {
        let np = self.now.as_mut()?;
        if !self.now_played
            || !self.settings.online_lookup
            || np.track.lookup == "matched"
            || np.track.lookup == "not found"
            || np.track.lookup.starts_with("song found")
        {
            return None;
        }
        np.track.lookup = "pending".into();
        self.lookup_request()
    }
}

/// What was read from the media session, outside the lock.
#[derive(Default)]
struct Snapshot {
    /// None = no matching session (Apple Music not running).
    aumid: Option<String>,
    media: Option<RawMedia>,
    status: Option<Status>,
    timeline: Option<Timeline>,
    /// Your library entry for the reported song, or why there is none.
    library: Option<Result<LibTrack, String>>,
}

#[derive(Default, Clone, Copy)]
struct Need {
    sessions: bool,
    media: bool,
    playback: bool,
    timeline: bool,
}

impl Need {
    fn all() -> Need {
        Need {
            sessions: true,
            media: true,
            playback: true,
            timeline: true,
        }
    }
    fn add(&mut self, ev: &Ev) {
        match ev {
            Ev::Sessions | Ev::Refresh => *self = Need::all(),
            Ev::Media => {
                self.media = true;
                self.playback = true;
                self.timeline = true;
            }
            Ev::Playback => {
                self.playback = true;
                self.timeline = true;
            }
            Ev::Timeline => self.timeline = true,
            Ev::Lookup(_) | Ev::Quit => {}
        }
    }
}

struct Watched {
    session: Session,
    tokens: [EventRegistrationToken; 3],
}

impl Drop for Watched {
    fn drop(&mut self) {
        let _ = self.session.RemoveMediaPropertiesChanged(self.tokens[0]);
        let _ = self.session.RemovePlaybackInfoChanged(self.tokens[1]);
        let _ = self.session.RemoveTimelinePropertiesChanged(self.tokens[2]);
    }
}

/// Start the tracker thread; it restarts itself if anything goes badly wrong.
pub fn spawn(shared: Shared, tx: Sender<Ev>, rx: Receiver<Ev>, on_change: fn()) {
    thread::Builder::new()
        .name("tracker".into())
        .spawn(move || {
            unsafe {
                let _ = RoInitialize(RO_INIT_MULTITHREADED);
            }
            let (ltx, lrx) = mpsc::channel::<Request>();
            lookup::spawn(lrx, tx.clone());
            let mut t = Tracker {
                shared,
                tx,
                rx,
                ltx,
                on_change,
                watched: Vec::new(),
                library: Library::default(),
            };
            t.run();
        })
        .ok();
}

struct Tracker {
    shared: Shared,
    tx: Sender<Ev>,
    rx: Receiver<Ev>,
    ltx: Sender<Request>,
    on_change: fn(),
    watched: Vec<Watched>,
    library: Library,
}

impl Tracker {
    fn run(&mut self) {
        let manager = loop {
            match Manager::RequestAsync().and_then(|op| op.get()) {
                Ok(m) => break m,
                Err(e) => {
                    log_error(&format!("media session manager unavailable, retrying: {e}"));
                    if matches!(self.rx.recv_timeout(Duration::from_secs(10)), Ok(Ev::Quit)) {
                        return;
                    }
                }
            }
        };
        let tx = self.tx.clone();
        let _ = manager.SessionsChanged(&TypedEventHandler::new(move |_, _| {
            let _ = tx.send(Ev::Sessions);
            Ok(())
        }));

        let mut need = Need::all();
        loop {
            if need.sessions {
                self.rescan(&manager);
            }
            if need.sessions || need.media || need.playback || need.timeline {
                self.refresh(need);
                (self.on_change)();
            }
            need = Need::default();

            let (playing, dirty) = {
                let core = lock(&self.shared);
                (core.playing && !core.tracking_paused, core.store.is_dirty())
            };
            let wait = if playing || dirty {
                SAVE_EVERY_WHILE_PLAYING
            } else {
                IDLE_WAIT
            };
            match self.rx.recv_timeout(wait) {
                Ok(ev) => {
                    if !self.handle(ev, &mut need) {
                        return;
                    }
                    // Events come in bursts on a song change; collect them, then read once.
                    thread::sleep(DEBOUNCE);
                    while let Ok(ev) = self.rx.try_recv() {
                        if !self.handle(ev, &mut need) {
                            return;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    let mut core = lock(&self.shared);
                    if playing {
                        core.save("periodic", false);
                    } else {
                        core.store.flush();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// Returns false when the thread should stop.
    fn handle(&mut self, ev: Ev, need: &mut Need) -> bool {
        match ev {
            Ev::Quit => return false,
            Ev::Lookup(resp) => {
                lock(&self.shared).apply_lookup(*resp);
                (self.on_change)();
            }
            Ev::Refresh => {
                need.add(&ev);
                if let Some(req) = lock(&self.shared).retry_lookup() {
                    let _ = self.ltx.send(req);
                }
            }
            other => need.add(&other),
        }
        true
    }

    /// Re-list media sessions and subscribe to the ones from Apple Music.
    fn rescan(&mut self, manager: &Manager) {
        self.watched.clear();
        let filter = lock(&self.shared).settings.app_filter.to_lowercase();
        let Ok(sessions) = manager.GetSessions() else {
            return;
        };
        let count = sessions.Size().unwrap_or(0);
        for i in 0..count {
            let Ok(s) = sessions.GetAt(i) else { continue };
            let id = s
                .SourceAppUserModelId()
                .map(|h| h.to_string())
                .unwrap_or_default();
            log_debug(&format!("media session: {id}"));
            if !id.to_lowercase().contains(&filter) {
                continue;
            }
            match self.watch(s) {
                Ok(w) => self.watched.push(w),
                Err(e) => log_error(&format!("could not subscribe to {id}: {e}")),
            }
        }
    }

    fn watch(&self, s: Session) -> windows::core::Result<Watched> {
        let (a, b, c) = (self.tx.clone(), self.tx.clone(), self.tx.clone());
        let t0 = s.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
            let _ = a.send(Ev::Media);
            Ok(())
        }))?;
        let t1 = s.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
            let _ = b.send(Ev::Playback);
            Ok(())
        }))?;
        let t2 = s.TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
            let _ = c.send(Ev::Timeline);
            Ok(())
        }))?;
        Ok(Watched {
            session: s,
            tokens: [t0, t1, t2],
        })
    }

    /// The Apple Music session to follow: the playing one if there are several.
    fn pick(&self) -> Option<&Session> {
        let playing = self.watched.iter().find(|w| {
            w.session
                .GetPlaybackInfo()
                .and_then(|p| p.PlaybackStatus())
                .is_ok_and(|s| s == Status::Playing)
        });
        playing.or(self.watched.first()).map(|w| &w.session)
    }

    fn refresh(&mut self, need: Need) {
        if lock(&self.shared).tracking_paused {
            return;
        }
        let mut snap = match self.pick() {
            None => Snapshot::default(),
            Some(s) => read_session(s, need),
        };
        if let Some(raw) = &snap.media {
            let duration = snap.timeline.map(|t| t.end as f64 / TICKS_PER_SEC);
            snap.library = Some(self.library_entry(raw, duration));
        }
        let req = lock(&self.shared).apply(snap);
        if let Some(req) = req {
            let _ = self.ltx.send(req);
        }
    }
}

impl Tracker {
    /// Look the reported song up in your library file (re-read if it changed).
    fn library_entry(
        &mut self,
        raw: &RawMedia,
        duration_sec: Option<f64>,
    ) -> Result<LibTrack, String> {
        let (enabled, path) = {
            let core = lock(&self.shared);
            (core.settings.read_library, core.settings.library_file())
        };
        if !enabled {
            lock(&self.shared).library_status = "off".into();
            return Err("off".into());
        }
        self.library.refresh(path);
        lock(&self.shared).library_status = self.library.status.clone();
        if !self.library.is_loaded() {
            return Err(format!("library {}", self.library.status));
        }
        let found = self.library.find(&raw.title, &raw.artist, duration_sec);
        log_debug(&match &found {
            Some(l) => format!(
                "library match: {:?} / {:?} / {:?}, track {}, disc {}, year {}, genre {:?}",
                l.title, l.artist, l.album, l.track_number, l.disc_number, l.year, l.genre
            ),
            None => format!("library: no entry for {:?}", raw.title),
        });
        found.ok_or_else(|| "not in library".to_string())
    }
}

fn read_session(s: &Session, need: Need) -> Snapshot {
    let mut snap = Snapshot {
        aumid: Some(
            s.SourceAppUserModelId()
                .map(|h| h.to_string())
                .unwrap_or_default(),
        ),
        ..Default::default()
    };
    if need.media {
        match s.TryGetMediaPropertiesAsync().and_then(|op| op.get()) {
            Ok(p) => {
                let text = |r: windows::core::Result<windows::core::HSTRING>| {
                    r.map(|h| h.to_string()).unwrap_or_default()
                };
                let mut genres = Vec::new();
                if let Ok(g) = p.Genres() {
                    for i in 0..g.Size().unwrap_or(0) {
                        if let Ok(x) = g.GetAt(i) {
                            genres.push(x.to_string());
                        }
                    }
                }
                let raw = RawMedia {
                    title: text(p.Title()),
                    artist: text(p.Artist()),
                    album_title: text(p.AlbumTitle()),
                    album_artist: text(p.AlbumArtist()),
                    subtitle: text(p.Subtitle()),
                    track_number: p.TrackNumber().unwrap_or(0),
                    album_track_count: p.AlbumTrackCount().unwrap_or(0),
                    genres,
                };
                if util::debug_enabled() {
                    log_debug(&format!("media properties: {raw:?}"));
                }
                snap.media = Some(raw);
            }
            Err(e) => log_debug(&format!("media properties unavailable: {e}")),
        }
    }
    if need.playback {
        if let Ok(st) = s.GetPlaybackInfo().and_then(|p| p.PlaybackStatus()) {
            log_debug(&format!("playback status: {}", st.0));
            snap.status = Some(st);
        }
    }
    if need.timeline {
        if let Ok(t) = s.GetTimelineProperties() {
            let start = t.StartTime().map(|d| d.Duration).unwrap_or(0);
            let end = t.EndTime().map(|d| d.Duration).unwrap_or(0);
            let pos = t.Position().map(|d| d.Duration).unwrap_or(0);
            let mut updated = t.LastUpdatedTime().map(|d| d.UniversalTime).unwrap_or(0);
            let now = now_ticks();
            if updated <= 0 || updated > now {
                updated = now;
            }
            log_debug(&format!(
                "timeline: position {:.1}s of {:.1}s, updated {:.1}s ago",
                (pos - start) as f64 / TICKS_PER_SEC,
                (end - start) as f64 / TICKS_PER_SEC,
                (now - updated) as f64 / TICKS_PER_SEC
            ));
            // No end time means the app doesn't report a timeline; keep our own estimate then.
            if end > start {
                snap.timeline = Some(Timeline {
                    position: pos - start,
                    end: end - start,
                    updated_at: updated,
                });
            }
        }
    }
    snap
}
