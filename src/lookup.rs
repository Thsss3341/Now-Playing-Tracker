//! Optional online lookup on the public iTunes Search API, to fill in what Windows
//! doesn't report: track number, disc number, year, and a music.apple.com link.
//! Runs on its own thread so a slow network never delays saving.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::HSTRING;
use windows::Foundation::{AsyncStatus, Uri};
use windows::Web::Http::HttpClient;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

use crate::matching::{best_match, url_encode, Match, Request};
use crate::tracker::Ev;
use crate::util::{log_debug, log_error};

pub struct Response {
    pub key: String,
    /// Ok(None) = nothing matched well enough.
    pub result: Result<Option<Match>, String>,
}

const MIN_GAP: Duration = Duration::from_secs(3); // the API allows ~20 requests/minute
const TIMEOUT: Duration = Duration::from_secs(10);

pub fn spawn(rx: Receiver<Request>, reply: Sender<Ev>) {
    thread::Builder::new()
        .name("lookup".into())
        .spawn(move || run(rx, reply))
        .ok();
}

fn run(rx: Receiver<Request>, reply: Sender<Ev>) {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    let client = match HttpClient::new() {
        Ok(c) => c,
        Err(e) => {
            log_error(&format!("lookup disabled, HttpClient failed: {e}"));
            return;
        }
    };
    let mut cache: HashMap<String, Option<Match>> = HashMap::new();
    let mut last = Instant::now() - MIN_GAP;

    while let Ok(mut req) = rx.recv() {
        // Songs skipped quickly: only the newest request matters.
        while let Ok(newer) = rx.try_recv() {
            req = newer;
        }
        let cache_key = format!("{}|{}", req.country, req.key);
        let result = if let Some(hit) = cache.get(&cache_key) {
            Ok(hit.clone())
        } else {
            let wait = MIN_GAP.saturating_sub(last.elapsed());
            thread::sleep(wait);
            last = Instant::now();
            let r = find(&client, &req);
            if let Ok(m) = &r {
                cache.insert(cache_key, m.clone());
            }
            r
        };
        if reply
            .send(Ev::Lookup(Box::new(Response {
                key: req.key,
                result,
            })))
            .is_err()
        {
            return;
        }
    }
}

fn find(client: &HttpClient, req: &Request) -> Result<Option<Match>, String> {
    // Try the most specific search first, then a looser one.
    let mut terms = vec![format!("{} {}", req.title, req.artist)];
    if !req.album.is_empty() {
        terms.insert(0, format!("{} {} {}", req.title, req.artist, req.album));
    }
    let mut last_err = None;
    for term in terms {
        let url = format!(
            "https://itunes.apple.com/search?media=music&entity=song&limit=25&country={}&term={}",
            req.country,
            url_encode(term.trim())
        );
        log_debug(&format!("lookup: {url}"));
        match http_get(client, &url) {
            Ok(body) => {
                if let Some(m) = best_match(&body, req) {
                    return Ok(Some(m));
                }
            }
            Err(e) => last_err = Some(e),
        }
    }
    match last_err {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

fn http_get(client: &HttpClient, url: &str) -> Result<String, String> {
    let e = |e: windows::core::Error| e.message().to_string();
    let uri = Uri::CreateUri(&HSTRING::from(url)).map_err(e)?;
    let op = client.GetStringAsync(&uri).map_err(e)?;
    let start = Instant::now();
    loop {
        match op.Status().map_err(e)? {
            AsyncStatus::Started => {
                if start.elapsed() > TIMEOUT {
                    let _ = op.Cancel();
                    return Err("timed out".into());
                }
                thread::sleep(Duration::from_millis(100));
            }
            AsyncStatus::Completed => return op.GetResults().map(|s| s.to_string()).map_err(e),
            _ => {
                let code = op.ErrorCode().map(|c| c.message()).unwrap_or_default();
                return Err(format!("request failed {code}"));
            }
        }
    }
}
