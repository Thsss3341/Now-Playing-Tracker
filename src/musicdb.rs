//! Reads Apple Music's library file (`Library.musicdb`) to get the song details *you*
//! edited (track number, disc, year, genre, composer), which Apple Music doesn't send
//! to Windows' media controls.
//!
//! File layout (not documented by Apple; worked out by the community for the Mac app
//! and confirmed against a Windows library):
//! * an `hfma` header (length at byte 4, size of the encrypted part at byte 84),
//! * then data whose first part is AES-128-ECB encrypted with a fixed key,
//! * which, decrypted, is zlib-compressed,
//! * which, decompressed, is a list of `hsma` sections. The `ltma` section lists songs
//!   as `itma` records: numbers in the record header, text in `boma` blocks after it.
//!
//! Only the fields below are read; account details stored in the file are skipped.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes128;

use crate::matching::norm;

const KEY: &[u8; 16] = b"BHUILuilfghuila3";
const MAX_DECOMPRESSED: usize = 512 * 1024 * 1024;

// Song record (`itma`) header offsets.
const HDR_DISC: usize = 84; // u16
const HDR_TRACK: usize = 160; // u32
const HDR_YEAR: usize = 168; // u32
                             // `boma` block subtypes.
const B_NUMBERS: u32 = 0x1; // duration in ms at byte 176
const B_TITLE: u32 = 0x2;
const B_ALBUM: u32 = 0x3;
const B_ARTIST: u32 = 0x4;
const B_GENRE: u32 = 0x5;
const B_COMPOSER: u32 = 0xc;
const B_ALBUM_ARTIST: u32 = 0x1b;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LibTrack {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub genre: String,
    pub composer: String,
    pub track_number: u32,
    pub disc_number: u32,
    pub year: u32,
    pub duration_ms: u32,
}

fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(o..o + 2)?.try_into().ok()?))
}

fn u32_at(d: &[u8], o: usize) -> Option<usize> {
    Some(u32::from_le_bytes(d.get(o..o + 4)?.try_into().ok()?) as usize)
}

fn tag_at(d: &[u8], o: usize) -> &[u8] {
    d.get(o..o + 4).unwrap_or(&[])
}

/// Decrypt and decompress a library file's bytes.
pub fn decode(file: &[u8]) -> Result<Vec<u8>, String> {
    if tag_at(file, 0) != b"hfma" {
        return Err("not an Apple Music library file".into());
    }
    let header = u32_at(file, 4).ok_or("file too short")?;
    let crypt = u32_at(file, 84).ok_or("file too short")?;
    let mut data = file.get(header..).ok_or("file too short")?.to_vec();
    let n = crypt.min(data.len()) & !15;
    let cipher = Aes128::new(GenericArray::from_slice(KEY));
    for block in data[..n].as_chunks_mut::<16>().0 {
        cipher.decrypt_block(GenericArray::from_mut_slice(block));
    }
    miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&data, MAX_DECOMPRESSED)
        .map_err(|e| format!("could not decompress ({:?})", e.status))
}

/// Pull the song list out of decoded library data.
pub fn parse(d: &[u8]) -> Result<Vec<LibTrack>, String> {
    let mut p = 0;
    while tag_at(d, p) == b"hsma" {
        let header = u32_at(d, p + 4).ok_or("bad section")?;
        let len = u32_at(d, p + 16).ok_or("bad section")?;
        if len <= header {
            break;
        }
        let end = (p + len).min(d.len());
        if tag_at(d, p + header) == b"ltma" {
            return Ok(parse_songs(d, p + header, end));
        }
        p += len;
    }
    Err("no song list in the file".into())
}

fn parse_songs(d: &[u8], start: usize, end: usize) -> Vec<LibTrack> {
    let mut songs = Vec::new();
    let (Some(header), Some(count)) = (u32_at(d, start + 4), u32_at(d, start + 8)) else {
        return songs;
    };
    let mut p = start + header;
    for _ in 0..count {
        if tag_at(d, p) != b"itma" {
            break;
        }
        let (Some(hl), Some(total), Some(blocks)) =
            (u32_at(d, p + 4), u32_at(d, p + 8), u32_at(d, p + 12))
        else {
            break;
        };
        if total < hl || p + total > end {
            break;
        }
        if let Some(song) = parse_song(&d[p..p + total], hl, blocks) {
            songs.push(song);
        }
        p += total;
    }
    songs
}

fn parse_song(rec: &[u8], header_len: usize, blocks: usize) -> Option<LibTrack> {
    let hdr = rec.get(..header_len)?;
    let sane = |v: Option<usize>| v.filter(|&n| n < 10_000).unwrap_or(0) as u32;
    let mut t = LibTrack {
        track_number: sane(u32_at(hdr, HDR_TRACK)),
        disc_number: sane(u16_at(hdr, HDR_DISC).map(usize::from)),
        year: sane(u32_at(hdr, HDR_YEAR)),
        ..Default::default()
    };
    let mut p = header_len;
    for _ in 0..blocks {
        if tag_at(rec, p) != b"boma" {
            break;
        }
        let len = u32_at(rec, p + 8)?;
        let sub = u32_at(rec, p + 12)? as u32;
        if len < 16 || p + len > rec.len() {
            break;
        }
        let b = &rec[p..p + len];
        match sub {
            B_NUMBERS if t.duration_ms == 0 => {
                t.duration_ms = u32_at(b, 176).unwrap_or(0) as u32;
            }
            B_TITLE => t.title = text(b),
            B_ALBUM => t.album = text(b),
            B_ARTIST => t.artist = text(b),
            B_GENRE => t.genre = text(b),
            B_COMPOSER => t.composer = text(b),
            B_ALBUM_ARTIST => t.album_artist = text(b),
            _ => {}
        }
        p += len;
    }
    (!t.title.is_empty()).then_some(t)
}

/// Text block: encoding at byte 20 (1 = UTF-16LE, 2 = UTF-8), byte length at 24, text from 36.
fn text(b: &[u8]) -> String {
    let (Some(enc), Some(n)) = (u32_at(b, 20), u32_at(b, 24)) else {
        return String::new();
    };
    let Some(bytes) = b.get(36..(36 + n).min(b.len())) else {
        return String::new();
    };
    let s = match enc {
        1 => {
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .collect();
            String::from_utf16_lossy(&units)
        }
        2 => String::from_utf8_lossy(bytes).into_owned(),
        _ => String::new(),
    };
    s.trim_end_matches('\0').trim().to_string()
}

/// Songs indexed by title for quick matching.
pub struct Index {
    songs: Vec<LibTrack>,
    by_title: HashMap<String, Vec<usize>>,
}

impl Index {
    pub fn new(songs: Vec<LibTrack>) -> Index {
        let mut by_title: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, s) in songs.iter().enumerate() {
            by_title.entry(norm(&s.title)).or_default().push(i);
        }
        Index { songs, by_title }
    }

    pub fn len(&self) -> usize {
        self.songs.len()
    }

    /// Find the library entry for what Windows reported.
    ///
    /// Apple Music reports your (edited) title, and puts "Artist — Album" in the artist
    /// field: just the album when the artist is empty, just the artist when the album is.
    /// That combined text, plus the song length, picks the entry.
    pub fn find(
        &self,
        title: &str,
        reported_artist: &str,
        duration_sec: Option<f64>,
    ) -> Option<&LibTrack> {
        let reported = norm(reported_artist);
        let mut best: Option<(i32, &LibTrack)> = None;
        for &i in self.by_title.get(&norm(title))? {
            let s = &self.songs[i];
            let mut score = 0;
            if !reported.is_empty() && reported == norm(&format!("{}{}", s.artist, s.album)) {
                score += 100;
            } else {
                for (field, points) in [(&s.album, 30), (&s.artist, 30), (&s.album_artist, 20)] {
                    let f = norm(field);
                    if !f.is_empty() && reported.contains(&f) {
                        score += points;
                    }
                }
            }
            if let (Some(d), true) = (duration_sec, s.duration_ms > 0) {
                let diff = (d - s.duration_ms as f64 / 1000.0).abs();
                score += if diff <= 2.0 {
                    20
                } else if diff <= 5.0 {
                    10
                } else if diff > 10.0 {
                    -100
                } else {
                    0
                };
            }
            if score >= 20 && best.is_none_or(|(b, _)| score > b) {
                best = Some((score, s));
            }
        }
        best.map(|(_, s)| s)
    }
}

/// The library file, re-read whenever it changes on disk.
#[derive(Default)]
pub struct Library {
    path: Option<PathBuf>,
    stamp: Option<(SystemTime, u64)>,
    index: Option<Index>,
    /// Shown in the tray menu, e.g. "1185 songs" or "not found".
    pub status: String,
}

impl Library {
    /// Load (or reload) `path` if it changed since the last read.
    pub fn refresh(&mut self, path: Option<PathBuf>) {
        let Some(path) = path else {
            self.path = None;
            self.stamp = None;
            self.index = None;
            self.status = "not found".into();
            return;
        };
        let stamp = fs::metadata(&path)
            .ok()
            .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()));
        if stamp.is_none() {
            self.status = format!("not found at {}", path.display());
            self.index = None;
            self.stamp = None;
            self.path = Some(path);
            return;
        }
        if self.path.as_ref() == Some(&path) && self.stamp == stamp && self.index.is_some() {
            return;
        }
        match load(&path) {
            Ok(index) => {
                self.status = format!("{} songs", index.len());
                self.index = Some(index);
                self.stamp = stamp;
            }
            // Keep the previous copy (e.g. the file was mid-write); try again next time.
            Err(e) => self.status = format!("couldn't read: {e}"),
        }
        self.path = Some(path);
    }

    pub fn is_loaded(&self) -> bool {
        self.index.is_some()
    }

    pub fn find(
        &self,
        title: &str,
        reported_artist: &str,
        duration_sec: Option<f64>,
    ) -> Option<LibTrack> {
        self.index
            .as_ref()?
            .find(title, reported_artist, duration_sec)
            .cloned()
    }
}

fn load(path: &Path) -> Result<Index, String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let songs = parse(&decode(&bytes)?)?;
    Ok(Index::new(songs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncrypt;

    fn boma_text(sub: u32, s: &str) -> Vec<u8> {
        let t: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let mut b = b"boma".to_vec();
        for v in [
            0x14u32,
            (36 + t.len()) as u32,
            sub,
            0,
            1,
            t.len() as u32,
            0,
            0,
        ] {
            b.extend(v.to_le_bytes());
        }
        b.extend(t);
        b
    }

    fn boma_numbers(duration_ms: u32) -> Vec<u8> {
        let mut b = vec![0u8; 384];
        b[..4].copy_from_slice(b"boma");
        b[4..8].copy_from_slice(&0x14u32.to_le_bytes());
        b[8..12].copy_from_slice(&384u32.to_le_bytes());
        b[12..16].copy_from_slice(&B_NUMBERS.to_le_bytes());
        b[176..180].copy_from_slice(&duration_ms.to_le_bytes());
        b
    }

    fn song(t: &LibTrack) -> Vec<u8> {
        let mut blocks = vec![boma_numbers(t.duration_ms), boma_text(B_TITLE, &t.title)];
        for (sub, s) in [
            (B_ARTIST, &t.artist),
            (B_ALBUM, &t.album),
            (B_GENRE, &t.genre),
        ] {
            if !s.is_empty() {
                blocks.push(boma_text(sub, s));
            }
        }
        // Something we must skip: account e-mail (subtype 0x3b).
        blocks.push(boma_text(0x3b, "someone@example.com"));
        let mut hdr = vec![0u8; 376];
        hdr[..4].copy_from_slice(b"itma");
        hdr[4..8].copy_from_slice(&376u32.to_le_bytes());
        let total = 376 + blocks.iter().map(Vec::len).sum::<usize>();
        hdr[8..12].copy_from_slice(&(total as u32).to_le_bytes());
        hdr[12..16].copy_from_slice(&(blocks.len() as u32).to_le_bytes());
        hdr[HDR_DISC..HDR_DISC + 2].copy_from_slice(&(t.disc_number as u16).to_le_bytes());
        hdr[HDR_TRACK..HDR_TRACK + 4].copy_from_slice(&t.track_number.to_le_bytes());
        hdr[HDR_YEAR..HDR_YEAR + 4].copy_from_slice(&t.year.to_le_bytes());
        hdr.extend(blocks.concat());
        hdr
    }

    fn section(kind: u32, inner: Vec<u8>) -> Vec<u8> {
        let mut s = b"hsma".to_vec();
        for v in [56u32, 0, kind, (56 + inner.len()) as u32] {
            s.extend(v.to_le_bytes());
        }
        s.resize(56, 0);
        s.extend(inner);
        s
    }

    /// Build a library file the way Apple Music writes it.
    fn library_file(songs: &[LibTrack]) -> Vec<u8> {
        let mut plma = b"plma".to_vec();
        plma.resize(64, 0);
        let mut ltma = b"ltma".to_vec();
        for v in [92u32, songs.len() as u32] {
            ltma.extend(v.to_le_bytes());
        }
        ltma.resize(92, 0);
        for s in songs {
            ltma.extend(song(s));
        }
        let data = [section(6, plma), section(1, ltma)].concat();
        let mut payload = miniz_oxide::deflate::compress_to_vec_zlib(&data, 6);
        let crypt = 102_400usize;
        let n = crypt.min(payload.len()) & !15;
        let cipher = Aes128::new(GenericArray::from_slice(KEY));
        for block in payload[..n].as_chunks_mut::<16>().0 {
            cipher.encrypt_block(GenericArray::from_mut_slice(block));
        }
        let mut file = vec![0u8; 160];
        file[..4].copy_from_slice(b"hfma");
        file[4..8].copy_from_slice(&160u32.to_le_bytes());
        file[84..88].copy_from_slice(&(crypt as u32).to_le_bytes());
        file.extend(payload);
        file
    }

    fn sample() -> Vec<LibTrack> {
        let t =
            |title: &str, artist: &str, album: &str, genre: &str, track, disc, year, ms| LibTrack {
                title: title.into(),
                artist: artist.into(),
                album: album.into(),
                genre: genre.into(),
                track_number: track,
                disc_number: disc,
                year,
                duration_ms: ms,
                ..Default::default()
            };
        vec![
            t(
                "Feel",
                "Hitsujibungaku",
                "サイレント・ウィッチ 沈黙の魔女の隠しごと",
                "Anime",
                1,
                1,
                2025,
                245_883,
            ),
            t(
                "Feel",
                "Someone Else",
                "Other Album",
                "Pop",
                3,
                1,
                2010,
                200_000,
            ),
            t(
                "Best Party",
                "",
                "この素晴らしい世界に祝福を！ファンタスティックデイズ",
                "Anime",
                5,
                1,
                0,
                162_072,
            ),
            t("Opening", "Band", "Live 2020", "Rock", 1, 2, 2020, 300_000),
        ]
    }

    #[test]
    fn decodes_and_parses_a_library_file() {
        let file = library_file(&sample());
        let songs = parse(&decode(&file).unwrap()).unwrap();
        assert_eq!(songs, sample());
    }

    #[test]
    fn matches_what_windows_reports() {
        let idx = Index::new(sample());
        // Artist and album: "Artist — Album".
        let s = idx
            .find(
                "Feel",
                "Hitsujibungaku \u{2014} サイレント・ウィッチ 沈黙の魔女の隠しごと",
                Some(245.0),
            )
            .unwrap();
        assert_eq!(
            (s.track_number, s.genre.as_str(), s.year),
            (1, "Anime", 2025)
        );
        // No artist: only the album is reported.
        let s = idx
            .find(
                "Best Party",
                "この素晴らしい世界に祝福を！ファンタスティックデイズ",
                Some(162.0),
            )
            .unwrap();
        assert_eq!((s.track_number, s.artist.as_str()), (5, ""));
        // Disc number comes through.
        assert_eq!(
            idx.find("Opening", "Band \u{2014} Live 2020", None)
                .unwrap()
                .disc_number,
            2
        );
        // Unknown song, or a same-titled song of a very different length: no match.
        assert!(idx.find("Nope", "Band", Some(100.0)).is_none());
        assert!(idx.find("Opening", "Somebody", Some(120.0)).is_none());
    }

    /// `NPT_LIBRARY=path/to/Library.musicdb cargo test real_library -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_library() {
        let path = std::env::var("NPT_LIBRARY").expect("set NPT_LIBRARY");
        let songs = parse(&decode(&fs::read(path).unwrap()).unwrap()).unwrap();
        let idx = Index::new(songs);
        println!("{} songs", idx.len());
        for (title, reported, secs) in [
            (
                "Feel",
                "Hitsujibungaku \u{2014} サイレント・ウィッチ 沈黙の魔女の隠しごと",
                245.0,
            ),
            (
                "Best Party",
                "この素晴らしい世界に祝福を！ファンタスティックデイズ",
                162.0,
            ),
            (
                "わが人生最良の日",
                "この素晴らしい世界に祝福を！ファンタスティックデイズ",
                150.0,
            ),
            (
                "101匹目の羊",
                "この素晴らしい世界に祝福を！ -この欲深いゲームに審判を！-",
                158.0,
            ),
            (
                "サイダーのように言葉が湧き上がる",
                "never young beach \u{2014} サイダーのように言葉が湧き上がる",
                206.0,
            ),
            (
                "シティサイド・ラプソディ",
                "never young beach \u{2014} サイダーのように言葉が湧き上がる",
                221.0,
            ),
        ] {
            match idx.find(title, reported, Some(secs)) {
                Some(s) => println!(
                    "{title}: artist {:?}, album {:?}, genre {:?}, track {}, disc {}, year {}",
                    s.artist, s.album, s.genre, s.track_number, s.disc_number, s.year
                ),
                None => println!("{title}: NOT FOUND"),
            }
        }
    }

    #[test]
    fn rejects_other_files() {
        assert!(decode(b"not a library").is_err());
        let mut file = library_file(&sample());
        file.truncate(400);
        assert!(decode(&file).is_err());
    }
}
