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

use crate::matching::{best_match, search_urls, Candidate, Request};
use crate::tracker::Ev;
use crate::util::{log_debug, log_error};

pub struct Response {
    pub key: String,
    /// Ok(None) = nothing matched well enough.
    pub result: Result<Option<Candidate>, String>,
}

const MIN_GAP: Duration = Duration::from_secs(3); // the API allows ~20 requests/minute
const TIMEOUT: Duration = Duration::from_secs(10);

pub fn spawn(rx: Receiver<Request>, reply: Sender<Ev>) {
    thread::Builder::new()
        .name("lookup".into())
        .spawn(move || run(rx, reply))
        .ok();
}

enum Outcome {
    Done(Result<Option<Candidate>, String>),
    /// A newer song came in; drop this one.
    Superseded(Request),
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
    let mut cache: HashMap<String, Option<Candidate>> = HashMap::new();
    let mut last = Instant::now() - MIN_GAP;
    let mut next: Option<Request> = None;

    loop {
        let mut req = match next.take() {
            Some(r) => r,
            None => match rx.recv() {
                Ok(r) => r,
                Err(_) => return,
            },
        };
        // Songs skipped quickly: only the newest request matters.
        while let Ok(newer) = rx.try_recv() {
            req = newer;
        }
        let cache_key = format!("{}|{}", req.country, req.key);
        let result = if let Some(hit) = cache.get(&cache_key) {
            Ok(hit.clone())
        } else {
            match find(&client, &req, &rx, &mut last) {
                Outcome::Superseded(newer) => {
                    next = Some(newer);
                    continue;
                }
                Outcome::Done(r) => {
                    if let Ok(c) = &r {
                        cache.insert(cache_key, c.clone());
                    }
                    r
                }
            }
        };
        let resp = Response {
            key: req.key,
            result,
        };
        if reply.send(Ev::Lookup(Box::new(resp))).is_err() {
            return;
        }
    }
}

/// Try each search until one finds the song on the reported album. If only other
/// releases turn up, the best of those is returned.
fn find(client: &HttpClient, req: &Request, rx: &Receiver<Request>, last: &mut Instant) -> Outcome {
    let mut best: Option<Candidate> = None;
    let mut last_err = None;
    for url in search_urls(req) {
        if let Ok(mut newer) = rx.try_recv() {
            while let Ok(n) = rx.try_recv() {
                newer = n;
            }
            return Outcome::Superseded(newer);
        }
        thread::sleep(MIN_GAP.saturating_sub(last.elapsed()));
        *last = Instant::now();
        log_debug(&format!("lookup: {url}"));
        match http_get(client, &url) {
            Ok(body) => {
                if let Some(c) = best_match(&body, req) {
                    log_debug(&format!(
                        "lookup candidate: {} / {} (score {}, same album: {})",
                        c.m.artist, c.m.album, c.score, c.same_album
                    ));
                    if c.same_album {
                        return Outcome::Done(Ok(Some(c)));
                    }
                    if best.as_ref().is_none_or(|b| c.score > b.score) {
                        best = Some(c);
                    }
                }
            }
            Err(e) => {
                log_debug(&format!("lookup failed: {e}"));
                last_err = Some(e);
            }
        }
    }
    match (best, last_err) {
        (None, Some(e)) => Outcome::Done(Err(e)),
        (best, _) => Outcome::Done(Ok(best)),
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
