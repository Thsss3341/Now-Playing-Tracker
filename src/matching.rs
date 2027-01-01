//! Finding the played song in iTunes Search API results (no Windows APIs here).
//!
//! Search is tried from most to least specific. Apple's search can miss long Japanese
//! (or other non-spaced) titles, so the later searches fetch a whole album's or artist's
//! song list and the title is matched here instead.

use serde_json::Value;

pub struct Request {
    pub key: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Full artist text as reported (may contain "Artist — Album", or only one of them).
    pub raw_artist: String,
    pub duration_sec: Option<f64>,
    pub country: String,
}

#[derive(Clone, Debug, Default)]
pub struct Match {
    pub artist: String,
    pub album: String,
    pub track_number: Option<u32>,
    pub track_count: Option<u32>,
    pub disc_number: Option<u32>,
    pub disc_count: Option<u32>,
    pub duration_sec: Option<f64>,
    pub genre: String,
    pub release_year: Option<i32>,
    pub track_url: Option<String>,
    pub album_url: Option<String>,
    pub track_id: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub m: Match,
    pub score: u32,
    /// The result is from the album Apple Music reported (or the album isn't known).
    /// When false, it's the same song on another release (single, compilation, …), so
    /// its track number and album don't describe what was played.
    pub same_album: bool,
}

/// Search URLs to try, most specific first.
pub fn search_urls(req: &Request) -> Vec<String> {
    let base = format!(
        "https://itunes.apple.com/search?media=music&entity=song&country={}",
        req.country
    );
    // With no "Artist — Album" split, the single field may be either one.
    let album_or_raw = if req.album.is_empty() {
        &req.raw_artist
    } else {
        &req.album
    };
    let (t, a, al) = (req.title.trim(), req.artist.trim(), req.album.trim());
    let mut tries: Vec<(String, &str, u32)> = Vec::new();
    if !al.is_empty() {
        tries.push((format!("{t} {a} {al}"), "", 25));
    }
    tries.push((format!("{t} {a}"), "", 25));
    tries.push((album_or_raw.trim().to_string(), "&attribute=albumTerm", 200));
    tries.push((a.to_string(), "&attribute=artistTerm", 200));
    tries.push((t.to_string(), "", 50));

    let mut urls: Vec<String> = Vec::new();
    for (term, attr, limit) in tries {
        let term = term.trim();
        if term.is_empty() {
            continue;
        }
        let url = format!("{base}&limit={limit}{attr}&term={}", url_encode(term));
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Lowercase letters and digits only, so punctuation and spacing differences don't matter.
pub fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn similarity(a: &str, b: &str, full: u32, partial: u32) -> u32 {
    let (a, b) = (norm(a), norm(b));
    if a.is_empty() || b.is_empty() {
        0
    } else if a == b {
        full
    } else if a.contains(&b) || b.contains(&a) {
        partial
    } else {
        0
    }
}

/// `partial` points when `value` appears inside the raw reported text.
fn in_raw(raw: &str, value: &str, partial: u32) -> u32 {
    let (raw, value) = (norm(raw), norm(value));
    if !value.is_empty() && raw.contains(&value) {
        partial
    } else {
        0
    }
}

pub fn best_match(body: &str, req: &Request) -> Option<Candidate> {
    let v: Value = serde_json::from_str(body).ok()?;
    let results = v.get("results")?.as_array()?;
    let mut best: Option<(bool, u32, &Value)> = None;
    for r in results {
        let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("");
        let title = similarity(&req.title, s("trackName"), 50, 30);
        if title == 0 {
            continue;
        }
        let artist = similarity(&req.artist, s("artistName"), 25, 15).max(in_raw(
            &req.raw_artist,
            s("artistName"),
            15,
        ));
        let album = similarity(&req.album, s("collectionName"), 20, 10)
            .max(similarity(&req.raw_artist, s("collectionName"), 10, 10))
            .max(in_raw(&req.raw_artist, s("collectionName"), 10));
        let duration = match (
            req.duration_sec,
            r.get("trackTimeMillis").and_then(Value::as_f64),
        ) {
            (Some(d), Some(ms)) if (d - ms / 1000.0).abs() <= 2.0 => 10,
            (Some(d), Some(ms)) if (d - ms / 1000.0).abs() <= 5.0 => 5,
            _ => 0,
        };
        let score = title + artist + album + duration;
        let same_album =
            req.album.is_empty() || similarity(&req.album, s("collectionName"), 1, 1) > 0;
        // Prefer the reported album over a higher-scoring other release.
        if score >= 65 && best.is_none_or(|(sa, b, _)| (same_album, score) > (sa, b)) {
            best = Some((same_album, score, r));
        }
    }
    let (same_album, score, r) = best?;
    let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let n = |k: &str| {
        r.get(k)
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
            .map(|v| v as u32)
    };
    let url = |k: &str, keep_query: bool| {
        let u = s(k).replace("&uo=4", "");
        let u = if keep_query {
            u
        } else {
            u.split('?').next().unwrap_or("").to_string()
        };
        Some(u).filter(|u| !u.is_empty())
    };
    Some(Candidate {
        m: Match {
            artist: s("artistName"),
            album: s("collectionName"),
            track_number: n("trackNumber"),
            track_count: n("trackCount"),
            disc_number: n("discNumber"),
            disc_count: n("discCount"),
            duration_sec: r
                .get("trackTimeMillis")
                .and_then(Value::as_f64)
                .map(|ms| ms / 1000.0),
            genre: s("primaryGenreName"),
            release_year: s("releaseDate").get(..4).and_then(|y| y.parse().ok()),
            track_url: url("trackViewUrl", true),
            album_url: url("collectionViewUrl", false),
            track_id: r.get("trackId").and_then(Value::as_u64),
        },
        score,
        same_album,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(title: &str, artist: &str, album: &str) -> Request {
        Request {
            key: String::new(),
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            raw_artist: if album.is_empty() {
                artist.into()
            } else {
                format!("{artist} \u{2014} {album}")
            },
            duration_sec: Some(200.0),
            country: "us".into(),
        }
    }

    const BODY: &str = r#"{"resultCount":2,"results":[
      {"trackName":"Shake It Off","artistName":"Someone Else","collectionName":"Covers","trackNumber":1,"trackTimeMillis":180000},
      {"trackName":"Shake It Off","artistName":"Taylor Swift","collectionName":"1989 (Deluxe Edition)","trackNumber":6,"trackCount":19,
       "discNumber":1,"discCount":1,"trackTimeMillis":219200,"releaseDate":"2014-08-18T07:00:00Z","primaryGenreName":"Pop",
       "trackViewUrl":"https://music.apple.com/us/album/shake-it-off/1440935467?i=1440935808&uo=4",
       "collectionViewUrl":"https://music.apple.com/us/album/shake-it-off/1440935467?i=1440935808&uo=4","trackId":1440935808}]}"#;

    #[test]
    fn picks_the_right_song() {
        let c = best_match(
            BODY,
            &req("Shake It Off", "Taylor Swift", "1989 (Deluxe Edition)"),
        )
        .unwrap();
        assert!(c.same_album);
        assert_eq!(c.m.artist, "Taylor Swift");
        assert_eq!(c.m.track_number, Some(6));
        assert_eq!(c.m.release_year, Some(2014));
        assert_eq!(
            c.m.track_url.as_deref(),
            Some("https://music.apple.com/us/album/shake-it-off/1440935467?i=1440935808")
        );
        assert_eq!(
            c.m.album_url.as_deref(),
            Some("https://music.apple.com/us/album/shake-it-off/1440935467")
        );
    }

    #[test]
    fn rejects_weak_matches() {
        assert!(best_match(BODY, &req("Different Song", "Taylor Swift", "")).is_none());
        assert!(best_match(BODY, &req("Shake It Off", "Nobody", "")).is_none());
    }

    #[test]
    fn other_release_is_flagged() {
        // Reported album is a compilation; the store only has the single.
        let body = r#"{"results":[{"trackName":"Feel","artistName":"Hitsujibungaku",
            "collectionName":"Feel / mild days - Single","trackNumber":1,"trackTimeMillis":245000}]}"#;
        let mut r = req(
            "Feel",
            "Hitsujibungaku",
            "サイレント・ウィッチ 沈黙の魔女の隠しごと",
        );
        r.duration_sec = Some(245.0);
        let c = best_match(body, &r).unwrap();
        assert!(!c.same_album);
    }

    #[test]
    fn prefers_reported_album() {
        let body = r#"{"results":[
            {"trackName":"Song","artistName":"Band","collectionName":"Song - Single","trackNumber":1,"trackTimeMillis":200000},
            {"trackName":"Song","artistName":"Band","collectionName":"The Album","trackNumber":7,"trackTimeMillis":230000}]}"#;
        let c = best_match(body, &req("Song", "Band", "The Album")).unwrap();
        assert!(c.same_album);
        assert_eq!(c.m.track_number, Some(7));
    }

    #[test]
    fn japanese_titles_match_through_punctuation() {
        let body = r#"{"results":[{"trackName":"シティサイド・ラプソディ","artistName":"never young beach",
            "collectionName":"サイダーのように言葉が湧き上がる - Single","trackNumber":2,"trackTimeMillis":221000}]}"#;
        let mut r = req(
            "シティサイド・ラプソディ",
            "never young beach",
            "サイダーのように言葉が湧き上がる",
        );
        r.duration_sec = Some(221.0);
        let c = best_match(body, &r).unwrap();
        assert!(c.same_album);
        assert_eq!(c.m.track_number, Some(2));
    }

    #[test]
    fn single_field_may_be_the_album() {
        // No "Artist — Album" split: the one field held the album (game) name.
        let body = r#"{"results":[{"trackName":"Best Party","artistName":"Various Artists",
            "collectionName":"この素晴らしい世界に祝福を！ファンタスティックデイズ Original Soundtrack","trackNumber":12,"trackTimeMillis":162000}]}"#;
        let mut r = req(
            "Best Party",
            "この素晴らしい世界に祝福を！ファンタスティックデイズ",
            "",
        );
        r.duration_sec = Some(162.0);
        let c = best_match(body, &r).unwrap();
        assert!(c.same_album);
        assert_eq!(c.m.track_number, Some(12));
    }

    #[test]
    fn search_order_and_fallbacks() {
        let urls = search_urls(&req(
            "シティサイド・ラプソディ",
            "never young beach",
            "サイダー",
        ));
        assert_eq!(urls.len(), 5);
        assert!(urls[2].contains("attribute=albumTerm") && urls[2].contains("limit=200"));
        assert!(
            urls[3].contains("attribute=artistTerm") && urls[3].ends_with("term=never+young+beach")
        );
        // Without an album, the raw field is tried as an album name.
        let urls = search_urls(&req("Best Party", "Game Title", ""));
        assert!(urls
            .iter()
            .any(|u| u.contains("albumTerm") && u.ends_with("term=Game+Title")));
    }

    #[test]
    fn encodes_urls() {
        assert_eq!(url_encode("a b&c"), "a+b%26c");
        assert_eq!(url_encode("é"), "%C3%A9");
    }
}
