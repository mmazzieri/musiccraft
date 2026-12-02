//! Album covers looked up on the web, only when the person turns it on: MusicBrainz
//! (<https://musicbrainz.org>) finds the album, the Cover Art Archive
//! (<https://coverartarchive.org>) gives its front picture. Both are open to any program; the
//! pictures are their uploaders', offered for personal use.
//!
//! Only the artist's and the album's names are sent. Requests are one a second at most, as
//! MusicBrainz asks, and carry the program's name, version and web page, nothing of the person.

use crate::ServiceError;
use crate::http::{self, text};
use serde_json::Value;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// The largest cover taken.
const MAX_PICTURE: u64 = 8 * 1024 * 1024;
/// Redirects followed to reach a picture.
const MAX_HOPS: usize = 5;
/// Albums asked for at once; a longer list than this is not taken as a clear answer.
const MAX_CANDIDATES: usize = 100;
/// Tries of a request the service answers as busy, and the first pause before another.
const BUSY_TRIES: usize = 4;
const BUSY_PAUSE: Duration = Duration::from_secs(2);
/// The longest wait a busy service's Retry-After is followed for, in seconds.
const MAX_RETRY_AFTER: u64 = 30;
/// The least time between two requests.
pub const PACE: Duration = Duration::from_secs(1);
const AGENT: &str = concat!("MusicCraft/", env!("CARGO_PKG_VERSION"), " ( https://github.com/mmazzieri/musiccraft )");

/// Where the requests go; tests point it at a stand-in.
#[derive(Debug, Clone)]
pub struct Endpoints {
    /// The MusicBrainz web service, up to `/ws/2`.
    pub search: String,
    /// The Cover Art Archive.
    pub covers: String,
    /// Hosts a picture may be fetched from, after redirects.
    pub hosts: Vec<String>,
    /// Whether plain `http` is accepted; only for a stand-in on this computer.
    pub plain: bool,
    /// Set when the person turns looking on the web off: no request goes out after it, not even
    /// one that was waiting its turn.
    pub stop: Arc<AtomicBool>,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            search: "https://musicbrainz.org/ws/2".to_owned(),
            covers: "https://coverartarchive.org".to_owned(),
            hosts: vec!["coverartarchive.org".to_owned(), "archive.org".to_owned()],
            plain: false,
            stop: Arc::default(),
        }
    }
}

/// An album MusicBrainz lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The release group's id.
    pub id: String,
    pub title: String,
    pub artist: String,
}

/// Albums whose title and artist match the names, as MusicBrainz ranks them. When MusicBrainz has
/// more than can be listed at once, none: a clear match cannot be told from a partial list.
pub fn search(ep: &Endpoints, artist: &str, album: &str) -> Result<Vec<Candidate>, ServiceError> {
    let quoted = |s: &str| format!("\"{}\"", s.replace(['\\', '"'], " "));
    let query = format!("releasegroup:{} AND artist:{}", quoted(album), quoted(artist));
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    let limit = MAX_CANDIDATES.to_string();
    q.extend_pairs([("query", query.as_str()), ("fmt", "json"), ("limit", limit.as_str())]);
    let address = format!("{}/release-group/?{}", ep.search, q.finish());
    let v = http::json(call(ep, &address, Site::Search)?)?;
    let list = v.get("release-groups").and_then(Value::as_array).cloned().unwrap_or_default();
    // Without the count, the list may be partial.
    let count = v
        .get("count")
        .and_then(Value::as_u64)
        .ok_or_else(|| ServiceError::Answer("MusicBrainz did not say how many albums it found".to_owned()))?;
    if list.len() > MAX_CANDIDATES || usize::try_from(count).map_or(true, |n| n > list.len()) {
        // A full page: more albums have these names than can be listed, and that will not change.
        // A shorter list than counted is an answer cut short, asked again later.
        if list.len() < MAX_CANDIDATES {
            return Err(ServiceError::Answer("MusicBrainz listed fewer albums than it counted".to_owned()));
        }
        return Ok(Vec::new());
    }
    Ok(list.iter().map(candidate).filter(|c| !c.id.is_empty()).collect())
}

fn candidate(v: &Value) -> Candidate {
    let credits = v.get("artist-credit").and_then(Value::as_array).cloned().unwrap_or_default();
    // The name as credited, or else the artist's own.
    let name = |c: &Value| match text(c, "name") {
        n if n.is_empty() => c.get("artist").map(|a| text(a, "name")).unwrap_or_default(),
        n => n,
    };
    let artist: String = credits.iter().map(|c| format!("{}{}", name(c), text(c, "joinphrase"))).collect();
    Candidate { id: text(v, "id"), title: text(v, "title"), artist: artist.trim().to_owned() }
}

/// The front picture of a release group, about 500 pixels wide; `None` when it has none.
pub fn front(ep: &Endpoints, id: &str) -> Result<Option<Vec<u8>>, ServiceError> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Ok(None);
    }
    let mut address = format!("{}/release-group/{id}/front-500", ep.covers);
    for _ in 0..=MAX_HOPS {
        let mut response = call(ep, &address, Site::Picture)?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let next = response.headers().get("location").and_then(|l| l.to_str().ok()).unwrap_or("").to_owned();
            address = url::Url::parse(&address)
                .and_then(|base| base.join(&next))
                .map(|u| u.to_string())
                .map_err(|_| ServiceError::Answer("the cover moved to an address that is not understood".to_owned()))?;
            continue;
        }
        if status == 404 {
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            return http::bytes(response).map(|_| None);
        }
        let mut bytes = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_PICTURE + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| ServiceError::Network(e.to_string()))?;
        if u64::try_from(bytes.len()).map_or(true, |n| n > MAX_PICTURE) || !is_picture(&bytes) {
            return Err(ServiceError::Answer("the cover is not a picture that can be shown".to_owned()));
        }
        return Ok(Some(bytes));
    }
    Err(ServiceError::Answer("the cover moved too many times".to_owned()))
}

/// A JPEG or PNG picture, by its own bytes: the kinds the program can show.
pub fn is_picture(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xD8, 0xFF]) || bytes.starts_with(b"\x89PNG\r\n\x1a\n")
}

/// Which service a request is for: each goes only to its own sites.
#[derive(Clone, Copy)]
enum Site {
    /// MusicBrainz's web service.
    Search,
    /// The Cover Art Archive, or a host it sends a picture from.
    Picture,
}

/// One request, after the pause the services ask for, to an address they allow.
fn call(ep: &Endpoints, address: &str, site: Site) -> Result<http::Response, ServiceError> {
    if !allowed(ep, address, site) {
        return Err(ServiceError::Answer("the cover is on a site that is not allowed".to_owned()));
    }
    // MusicBrainz answers 503 when it is busy, often: a few more tries, further apart.
    let mut pause = Duration::ZERO;
    for _ in 0..BUSY_TRIES {
        std::thread::sleep(pause);
        let mut turn = wait_turn();
        if ep.stop.load(Ordering::SeqCst) {
            return Err(ServiceError::Other("looking for covers on the web was turned off".to_owned()));
        }
        // The program's name is the agent's own setting, and a search asks for JSON: without
        // both, MusicBrainz counts the request among those it turns away first when busy.
        let request = agent().get(address);
        let response = match site {
            Site::Search => request.header("Accept", "application/json").call(),
            Site::Picture => request.call(),
        };
        *turn = Some(Instant::now());
        drop(turn);
        let response = response.map_err(http::network)?;
        if response.status().as_u16() != 503 {
            return Ok(response);
        }
        // The service may say how long to wait; never more than a while.
        let asked = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|n| Duration::from_secs(n.min(MAX_RETRY_AFTER)))
            .unwrap_or_default();
        pause = (pause * 2).max(BUSY_PAUSE).max(asked);
    }
    Err(ServiceError::Network("the service is busy".to_owned()))
}

fn allowed(ep: &Endpoints, address: &str, site: Site) -> bool {
    let Ok(u) = url::Url::parse(address) else { return false };
    let scheme = u.scheme() == "https" || (ep.plain && u.scheme() == "http");
    let base = match site {
        Site::Search => &ep.search,
        Site::Picture => &ep.covers,
    };
    let ours = url::Url::parse(base).is_ok_and(|b| b.origin() == u.origin());
    let host = u.host_str().unwrap_or("");
    let listed =
        matches!(site, Site::Picture) && ep.hosts.iter().any(|h| host == h || host.ends_with(&format!(".{h}")));
    scheme && (ours || listed)
}

/// Redirects are followed here, one at a time, so that each address is checked.
fn agent() -> &'static ureq::Agent {
    static CLIENT: OnceLock<ureq::Agent> = OnceLock::new();
    CLIENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .timeout_connect(Some(Duration::from_secs(10)))
            .http_status_as_error(false)
            .max_redirects(0)
            .user_agent(AGENT)
            .build()
            .into()
    })
}

/// The moment the last request was answered, held while a request is on its way.
static LAST: Mutex<Option<Instant>> = Mutex::new(None);

/// Waits until a request may go, and holds the turn: the caller writes when its request ended,
/// answered or not, so the next one is paced from then.
fn wait_turn() -> MutexGuard<'static, Option<Instant>> {
    let last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    std::thread::sleep(wait_after(*last, Instant::now()));
    last
}

/// The pause that keeps requests [`PACE`] apart.
fn wait_after(last: Option<Instant>, now: Instant) -> Duration {
    last.map_or(Duration::ZERO, |l| (l + PACE).saturating_duration_since(now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    type Seen = Arc<Mutex<Vec<String>>>;
    /// Status, headers and body.
    type Answer = (u16, Vec<(String, String)>, Vec<u8>);

    /// A stand-in for both services on this computer: answers each path with what `answer` gives,
    /// and keeps the request lines and agents it saw.
    fn stand_in(answer: fn(&str, &str) -> Answer) -> (Endpoints, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen: Seen = Arc::default();
        let log = seen.clone();
        let origin = base.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let (mut agent, mut agents, mut accept) = (String::new(), 0, String::new());
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    let line = line.to_ascii_lowercase();
                    if let Some(v) = line.strip_prefix("user-agent:") {
                        agent = v.trim().to_owned();
                        agents += 1;
                    }
                    if let Some(v) = line.strip_prefix("accept:") {
                        accept = v.trim().to_owned();
                    }
                }
                let path = first.split(' ').nth(1).unwrap_or("").to_owned();
                log.lock().unwrap().push(format!("{path} {agent} agents={agents} accept={accept}"));
                let (status, headers, body) = answer(&path, &origin);
                let mut out = stream;
                write!(out, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n", body.len()).unwrap();
                for (k, v) in headers {
                    write!(out, "{k}: {v}\r\n").unwrap();
                }
                write!(out, "\r\n").unwrap();
                out.write_all(&body).unwrap();
            }
        });
        let ep = Endpoints {
            search: format!("{base}/ws/2"),
            covers: base,
            hosts: vec![],
            plain: true,
            stop: Arc::default(),
        };
        (ep, seen)
    }

    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0, 0];

    fn services(path: &str, origin: &str) -> Answer {
        if path.starts_with("/ws/2/release-group/") {
            let body = r#"{"count":1,"release-groups":[{"id":"0a1b-22","title":"Blue Train","artist-credit":[{"artist":{"name":"John Coltrane"},"joinphrase":""}]}]}"#;
            (200, vec![], body.as_bytes().to_vec())
        } else if path == "/release-group/0a1b-22/front-500" {
            (307, vec![("Location".to_owned(), format!("{origin}/images/front.jpg"))], vec![])
        } else if path == "/images/front.jpg" {
            (200, vec![], JPEG.to_vec())
        } else if path.starts_with("/release-group/") {
            (404, vec![], vec![])
        } else {
            (307, vec![("Location".to_owned(), "https://elsewhere.example/x.jpg".to_owned())], vec![])
        }
    }

    /// The album is found by its names, its front picture is followed through the redirect, and
    /// every request says which program asks and nothing else.
    #[test]
    fn a_cover_is_found_and_fetched() {
        let (ep, seen) = stand_in(services);
        let found = search(&ep, "John Coltrane", "Blue \"Train\"").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "Blue Train");
        assert_eq!(found[0].artist, "John Coltrane");
        assert_eq!(front(&ep, &found[0].id).unwrap().as_deref(), Some(JPEG));
        assert_eq!(front(&ep, "ffff").unwrap(), None, "an album without a cover");
        let seen = seen.lock().unwrap();
        assert!(seen.iter().all(|r| r.contains("musiccraft/") && r.contains("github.com/mmazzieri/musiccraft")));
        assert!(seen.first().is_some_and(|r| r.contains("Coltrane") && r.contains("fmt=json")));
        // One name, and a search that asks for JSON: MusicBrainz turns other requests away first.
        assert!(seen.iter().all(|r| r.contains("agents=1")));
        assert!(seen.first().is_some_and(|r| r.contains("accept=application/json")));
    }

    /// A redirect to a site that is not the archive's is not followed, and an id that is not one
    /// is not asked for.
    #[test]
    fn covers_come_only_from_the_archive() {
        let (ep, seen) = stand_in(|path, origin| {
            if path.starts_with("/release-group/") {
                (307, vec![("Location".to_owned(), "https://elsewhere.example/x.jpg".to_owned())], vec![])
            } else {
                services(path, origin)
            }
        });
        assert!(front(&ep, "0a1b-22").is_err());
        assert_eq!(front(&ep, "../../etc").unwrap(), None);
        assert_eq!(seen.lock().unwrap().len(), 1);
        let d = Endpoints::default();
        let picture = |a: &str| allowed(&d, a, Site::Picture);
        assert!(!picture("http://coverartarchive.org/x"), "plain http");
        assert!(picture("https://ia800.us.archive.org/x.jpg"));
        assert!(!picture("https://archive.org.example/x.jpg"));
        assert!(!picture("https://coverartarchive.org.example/x.jpg"), "a look-alike host");
        assert!(!picture("https://musicbrainz.org/x.jpg"), "a picture never comes from the search service");
        assert!(allowed(&d, "https://musicbrainz.org/ws/2/release-group", Site::Search));
        assert!(!allowed(&d, "https://musicbrainz.org.example/ws/2", Site::Search));
        assert!(!allowed(&d, "https://archive.org/ws/2", Site::Search), "a search goes only to MusicBrainz");
    }

    /// What comes back must be a picture.
    #[test]
    fn only_pictures_are_taken() {
        let (ep, _) = stand_in(|path, origin| {
            if path == "/images/front.jpg" { (200, vec![], b"<html>".to_vec()) } else { services(path, origin) }
        });
        assert!(front(&ep, "0a1b-22").is_err());
        assert!(is_picture(b"\x89PNG\r\n\x1a\n...."));
        assert!(!is_picture(b"GIF89a"));
    }

    /// A partial list is no clear answer, and nothing goes out once looking is turned off.
    #[test]
    fn partial_lists_and_turning_off() {
        let (ep, seen) = stand_in(|path, origin| {
            if path.starts_with("/ws/2/") {
                let body = r#"{"count":7,"release-groups":[{"id":"0a1b-22","title":"Blue Train","artist-credit":[]}]}"#;
                (200, vec![], body.as_bytes().to_vec())
            } else {
                services(path, origin)
            }
        });
        assert!(search(&ep, "John Coltrane", "Blue Train").is_err(), "a list cut short");
        let (no_count, _) = stand_in(|path, origin| {
            if path.starts_with("/ws/2/") {
                (200, vec![], br#"{"release-groups":[{"id":"0a1b-22","title":"Blue Train"}]}"#.to_vec())
            } else {
                services(path, origin)
            }
        });
        assert!(search(&no_count, "John Coltrane", "Blue Train").is_err(), "a list without its count");
        // Turned off while the request waits its turn: it never goes out.
        let waiting = ep.clone();
        let asked = std::thread::spawn(move || front(&waiting, "0a1b-22"));
        std::thread::sleep(PACE / 4);
        ep.stop.store(true, Ordering::SeqCst);
        assert!(asked.join().unwrap().is_err());
        assert!(front(&ep, "0a1b-22").is_err());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// A busy service is asked again, and a service that stays busy is a failure, not "no cover".
    #[test]
    fn a_busy_service_is_asked_again() {
        static CALLS: Mutex<usize> = Mutex::new(0);
        let (ep, _) = stand_in(|path, origin| {
            if path.starts_with("/ws/2/") {
                let mut n = CALLS.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    return (503, vec![], b"{}".to_vec());
                }
            }
            services(path, origin)
        });
        assert_eq!(search(&ep, "John Coltrane", "Blue Train").unwrap().len(), 1);
        let (busy, seen) = stand_in(|_, _| (503, vec![], b"{}".to_vec()));
        assert!(search(&busy, "John Coltrane", "Blue Train").is_err());
        assert_eq!(seen.lock().unwrap().len(), BUSY_TRIES);
    }

    /// Requests close together wait their turn; one after a long pause does not.
    #[test]
    fn requests_keep_their_pace() {
        let now = Instant::now();
        assert_eq!(wait_after(None, now), Duration::ZERO);
        assert!(wait_after(Some(now), now) > Duration::ZERO);
        assert!(wait_after(Some(now), now + PACE * 2).is_zero());
    }
}
