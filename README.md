# Now Playing Tracker

A tiny tray app for Windows that keeps a running record of what **Apple Music for Windows** is playing, so you can find your place again after a crash, a forced shutdown or a power cut. Apple Music itself only saves its queue when it closes normally.

- **No installer.** It's one `.exe` of about 0.5 MB. Put it in any folder and run it.
- **Light.** It waits for Windows to announce a change rather than checking constantly. It uses about 0% CPU when idle and a few MB of memory.
- **Saves as it goes.** Each song is written to disk the moment it starts. While music plays, the position is saved every 15 seconds. It saves again on pause, on song change, when Apple Music closes, and when Windows shuts down, signs out or goes to sleep.

## Getting it

Download `now-playing-tracker.exe` from the latest [Actions build](../../actions/workflows/build.yml) (open the newest run → *Artifacts*) or from *Releases*. Put it in a folder of its own, for example `Documents\NowPlayingTracker`, and double-click it. A music-note icon appears in the notification area (system tray). You may need to click the `^` arrow to see it.

Windows SmartScreen may warn about an unsigned app the first time. Choose *More info → Run anyway*.

## Using it

**After a restart, the last played song is right there.** When the app starts, it shows a Windows notification with the song you were listening to: title, artist, album, track number and where it stopped, e.g. *Stopped at 2:31 / 4:05*. The tray icon's tooltip and menu show the same until you play something new, marked "Last played before restart".

A song only counts once it actually plays. When Apple Music starts, it often loads an old song from its own out-of-date queue; that doesn't replace your real last song unless you play it.

Hover over the tray icon to see the last played song. Click it for the menu:

| Menu item | What it does |
|---|---|
| ♪ Song — Artist | The last played song (the current one while playing), with album, track number, genre and position |
| Copy title + artist | Copies text to paste into Apple Music's search box |
| Open song on music.apple.com | Opens the exact song page (needs online lookup) |
| Open history | Opens `history.csv` (works in Excel) |
| Open last song details | Opens `now_playing.json` in Notepad |
| Open data folder | Opens the folder holding the files |
| Use my library edits | Reads your own tags (track #, disc, genre, year, composer) from Apple Music's library file. The label shows the library status |
| Choose library file… | Pick `Library.musicdb` yourself, if it isn't found automatically |
| Show last song at startup | Turns the start-up notification on or off |
| Online lookup | Turns the store lookup (music.apple.com link) on or off |
| Start with Windows | Runs the app when you sign in (per-user, no admin needed) |
| Pause tracking | Stops recording until you switch it back on |
| Debug log | Writes everything Windows reports to `debug.log` |
| Exit | Saves and quits |

## Files it writes

All files go in the same folder as the `.exe`. If that folder isn't writable, for example under `Program Files`, they go in `%LOCALAPPDATA%\NowPlayingTracker`.

**`now_playing.json`**: the current or last song. It is replaced atomically, so a power cut can't leave half a file.

```json
{
  "title": "Shake It Off",
  "artist": "Taylor Swift",
  "album": "1989 (Deluxe Edition)",
  "state": "playing",
  "position": "2:31",
  "duration": "3:39",
  "started_at": "2027-01-01 21:14:05",
  "updated_at": "2027-01-01 21:16:36",
  "saved_because": "shutdown",
  "search_text": "Shake It Off Taylor Swift",
  "track": {
    "track_number": 6, "track_count": 19, "disc_number": 1, "release_year": 2014,
    "apple_music_url": "https://music.apple.com/us/album/shake-it-off/1440935467?i=1440935808",
    "lookup": "matched", "raw": { "...": "exactly what Windows reported" }
  }
}
```

**`history.csv`**: one row per song. Columns: played at, title, artist, album, album artist, track #, tracks on album, disc #, duration, last position, last state, genre, year, Apple Music link. *Last state* is `finished` or `skipped` for songs you moved past, or `playing` / `paused` / `closed` for the last one. The newest row is updated as you listen. If the file is open in Excel, new rows wait in memory and are written once it's closed.

**`settings.ini`**: the menu toggles, plus:
- `startup_notification=`: show the last played song in a notification when the app starts.
- `library_path=`: the full path of `Library.musicdb`. Leave it empty to look in `Music\Apple Music\Apple Music Library.musiclibrary\` in your Music folder.
- `country=`: the store country for the lookup (`us`, `gb`, `jp`, `tw`, …). Leave it empty to use your Windows region.
- `app_filter=`: which media app to follow. The default is `AppleMusic`.

**`debug.log`**: errors, plus everything Windows reports if *Debug log* is on. It rotates at 1 MB.

## How it works

Apple Music reports what it's playing to Windows' media controls, the same feed behind the volume/media pop-up and the lock screen. This feed is exposed through the *System Media Transport Controls* API. The app subscribes to that feed's change events for Apple Music's session and reads title, artist, album, play state and position.

- Apple Music has been seen putting `Artist — Album` into the artist field and leaving the album empty. The app splits that apart and keeps the original text under `track.raw`.
- Apple Music sends Windows your edited title, artist and album, but never the track number, disc, genre or year. So the app reads those from Apple Music's library file, `Library.musicdb`:
  - The file is read-only to this app. It is re-read only when it changes on disk, which takes a fraction of a second.
  - The playing song is matched by title, the reported "Artist — Album" text, and length.
  - When a song matches, your tags replace what Windows reported. For example, a song with no artist shows the album instead of a wrongly split artist. `track.library` says `matched`, or why not.
  - The file is encrypted and compressed in an undocumented format, which others worked out for the Mac app. A future Apple Music update could change it. The app then shows "couldn't read" and carries on without it.
  - Apple Music may not save edits to the file straight away, so a just-edited song can show the old tags until the file is updated.
  - Only song fields are read; the account details the file also holds are ignored.
- Without a library match, with **online lookup** on, each new song is looked up on Apple's public iTunes Search API to get the track number, disc, year and a direct link. Only the song title, artist and album are sent. Turn it off in the menu to stay fully offline.
  - If a search by title misses, for example with long Japanese titles, the app fetches the album's or the artist's song list and finds the title there.
  - The album Apple Music reports is always kept. If the store only has the song on a different release, such as a single instead of a soundtrack, you still get the song link, but not that release's track number. `track.lookup` then says `song found on another release: …`.
- When nothing is loaded, Apple Music reports the title "Not Playing". That placeholder is ignored.
- A hidden window receives Windows' shutdown, sign-out and sleep notices, and the app writes a final save before it is stopped.

## Limitations

- **The upcoming queue isn't available.** Windows only exposes the current song, so the app records what *has played*.
- If songs show up with wrong or missing fields, turn on **Debug log**, play a couple of songs and look at `debug.log` to see exactly what Apple Music reports.

## Building

The app is written in Rust using Microsoft's `windows` crate.

```bash
cargo build --release
```

On Windows this produces `target/release/now-playing-tracker.exe`. The GitHub Actions workflow builds and tests it on `windows-latest` for every push. To cross-compile from Linux:

```bash
rustup target add x86_64-pc-windows-gnu && sudo apt install gcc-mingw-w64-x86-64
```

```bash
cargo build --release --target x86_64-pc-windows-gnu
```

`cargo test` runs the platform-independent tests (song parsing, library file reading, CSV/JSON storage, lookup matching, settings) on any OS. To check against a real library file:

```bash
NPT_LIBRARY=/path/to/Library.musicdb cargo test real_library -- --ignored --nocapture
```
