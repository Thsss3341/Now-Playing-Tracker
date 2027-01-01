//! Picking the right song out of iTunes Search API results (no Windows APIs here).

use serde_json::Value;

pub struct Request {
    pub key: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Full artist text as reported (may contain "Artist — Album").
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
fn norm(s: &str) -> String {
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

pub fn best_match(body: &str, req: &Request) -> Option<Match> {
    let v: Value = serde_json::from_str(body).ok()?;
    let results = v.get("results")?.as_array()?;
    let mut best: Option<(u32, &Value)> = None;
    for r in results {
        let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("");
        let title = similarity(&req.title, s("trackName"), 50, 30);
        if title == 0 {
            continue;
        }
        let artist = similarity(&req.artist, s("artistName"), 25, 15).max(
            if norm(&req.raw_artist).contains(&norm(s("artistName"))) && !s("artistName").is_empty()
            {
                15
            } else {
                0
            },
        );
        let album = similarity(&req.album, s("collectionName"), 20, 10).max(
            if norm(&req.raw_artist).contains(&norm(s("collectionName")))
                && !s("collectionName").is_empty()
            {
                10
            } else {
                0
            },
        );
        let duration = match (
            req.duration_sec,
            r.get("trackTimeMillis").and_then(Value::as_f64),
        ) {
            (Some(d), Some(ms)) if (d - ms / 1000.0).abs() <= 2.0 => 10,
            (Some(d), Some(ms)) if (d - ms / 1000.0).abs() <= 5.0 => 5,
            _ => 0,
        };
        let score = title + artist + album + duration;
        if score >= 65 && best.is_none_or(|(b, _)| score > b) {
            best = Some((score, r));
        }
    }
    let (_, r) = best?;
    let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let n = |k: &str| {
        r.get(k)
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
            .map(|v| v as u32)
    };
    Some(Match {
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
        track_url: Some(s("trackViewUrl").replace("&uo=4", "")).filter(|u| !u.is_empty()),
        album_url: Some(s("collectionViewUrl").replace("&uo=4", "")).filter(|u| !u.is_empty()),
        track_id: r.get("trackId").and_then(Value::as_u64),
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
            raw_artist: artist.into(),
            duration_sec: Some(200.0),
            country: "us".into(),
        }
    }

    const BODY: &str = r#"{"resultCount":2,"results":[
      {"trackName":"Shake It Off","artistName":"Someone Else","collectionName":"Covers","trackNumber":1,"trackTimeMillis":180000},
      {"trackName":"Shake It Off","artistName":"Taylor Swift","collectionName":"1989 (Deluxe Edition)","trackNumber":6,"trackCount":19,
       "discNumber":1,"discCount":1,"trackTimeMillis":219200,"releaseDate":"2014-08-18T07:00:00Z","primaryGenreName":"Pop",
       "trackViewUrl":"https://music.apple.com/us/album/shake-it-off/1440935467?i=1440935808&uo=4","trackId":1440935808}]}"#;

    #[test]
    fn picks_the_right_song() {
        let m = best_match(
            BODY,
            &req("Shake It Off", "Taylor Swift", "1989 (Deluxe Edition)"),
        )
        .unwrap();
        assert_eq!(m.artist, "Taylor Swift");
        assert_eq!(m.track_number, Some(6));
        assert_eq!(m.release_year, Some(2014));
        assert_eq!(
            m.track_url.as_deref(),
            Some("https://music.apple.com/us/album/shake-it-off/1440935467?i=1440935808")
        );
    }

    #[test]
    fn rejects_weak_matches() {
        assert!(best_match(BODY, &req("Different Song", "Taylor Swift", "")).is_none());
        assert!(best_match(BODY, &req("Shake It Off", "Nobody", "")).is_none());
    }

    #[test]
    fn encodes_urls() {
        assert_eq!(url_encode("a b&c"), "a+b%26c");
        assert_eq!(url_encode("é"), "%C3%A9");
    }
}
