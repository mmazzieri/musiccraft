//! Files opened from the system while a window is already open go to that window.
//!
//! The open window keeps a mark in this computer's data folder (`open/window`), rewritten every
//! second. A second start that is given files writes them as a request beside it and waits for
//! the window to take it; when no window takes it, the second start opens its own window. Nothing
//! listens on the network: the folder is the computer's own, outside the shared library.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// A window whose mark is older than this is taken to be gone.
const FRESH: Duration = Duration::from_secs(4);
/// How long a second start waits for the window to take its files.
const WAIT: Duration = Duration::from_secs(3);
/// A request larger than this is not read.
const MAX_REQUEST: u64 = 1 << 20;
/// Files a request may name.
pub const MAX_FILES: usize = 10_000;

fn folder(data: &Path) -> PathBuf {
    data.join("open")
}

fn mark(data: &Path) -> PathBuf {
    folder(data).join("window")
}

/// Hands `paths` to the window open on this computer. True when it took them.
pub fn hand_over(data: &Path, paths: &[PathBuf]) -> bool {
    let fresh = std::fs::metadata(mark(data))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < FRESH);
    if !fresh {
        return false;
    }
    // A request the window would not read is not written: this start plays the files itself.
    if paths.len() > MAX_FILES {
        return false;
    }
    let Ok(text) = serde_json::to_string(paths) else { return false };
    if text.len() as u64 > MAX_REQUEST {
        return false;
    }
    let name = uuid::Uuid::new_v4().simple().to_string();
    let request = folder(data).join(format!("{name}.json"));
    let partial = folder(data).join(format!("{name}.part"));
    if std::fs::write(&partial, text).is_err() || std::fs::rename(&partial, &request).is_err() {
        std::fs::remove_file(&partial).ok();
        return false;
    }
    let start = Instant::now();
    while start.elapsed() < WAIT {
        if !request.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // Not taken: this start plays the files itself. If the window took it just now, the files
    // play twice rather than not at all.
    std::fs::remove_file(&request).is_err()
}

/// The open window's side: says it is there and takes the requests written since.
pub struct Listener {
    data: PathBuf,
    beat: Option<Instant>,
}

impl Listener {
    pub fn new(data: &Path) -> Listener {
        Listener { data: data.to_owned(), beat: None }
    }

    /// Renews the mark at most once a second and returns the files of the requests found, in
    /// the order they were written.
    pub fn take(&mut self) -> Vec<PathBuf> {
        if self.beat.is_some_and(|b| b.elapsed() < Duration::from_secs(1)) {
            return Vec::new();
        }
        self.beat = Some(Instant::now());
        let dir = folder(&self.data);
        if std::fs::create_dir_all(&dir).is_err() || std::fs::write(mark(&self.data), b"").is_err() {
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { return Vec::new() };
        let mut requests: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .take(64)
            .map(|p| (std::fs::metadata(&p).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH), p))
            .collect();
        requests.sort();
        let mut files: Vec<PathBuf> = Vec::new();
        for (_, p) in requests {
            let small = std::fs::metadata(&p).is_ok_and(|m| m.len() <= MAX_REQUEST);
            let list = if small { std::fs::read(&p).ok() } else { None }
                .and_then(|b| serde_json::from_slice::<Vec<PathBuf>>(&b).ok());
            // A request that would take the files past the limit waits for the next pickup.
            if let Some(list) = &list
                && !files.is_empty()
                && files.len().saturating_add(list.len()) > MAX_FILES
            {
                break;
            }
            // Taken away first, so the second start knows the window has it.
            if std::fs::remove_file(&p).is_err() {
                continue;
            }
            if let Some(list) = list {
                files.extend(list);
            }
        }
        // Only a request written by hand can name more on its own.
        files.truncate(MAX_FILES);
        files
    }

    /// Takes the mark away when the window closes, so a later start does not wait for it.
    pub fn close(&self) {
        std::fs::remove_file(mark(&self.data)).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::{Listener, MAX_FILES, hand_over};
    use std::path::PathBuf;

    /// Without a window nothing is handed over; with one, the files reach it in their order and
    /// the request is gone.
    #[test]
    fn files_reach_the_open_window() {
        let dir = tempfile::tempdir().unwrap();
        let files = vec![PathBuf::from("/music/b.flac"), PathBuf::from("/music/a.mp3")];
        assert!(!hand_over(dir.path(), &files));
        let mut window = Listener::new(dir.path());
        assert!(window.take().is_empty());
        let data = dir.path().to_owned();
        let sent = files.clone();
        let second = std::thread::spawn(move || hand_over(&data, &sent));
        let mut got = Vec::new();
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(60));
            got.extend(window.take());
            if !got.is_empty() {
                break;
            }
        }
        assert!(second.join().unwrap());
        assert_eq!(got, files);
        window.close();
        assert!(!hand_over(dir.path(), &files));
    }

    /// Requests that together name more files than a pickup takes are not cut short: the last
    /// waits for the next pickup, and a start with too many files keeps them.
    #[test]
    fn a_pickup_never_drops_files_of_a_request() {
        let dir = tempfile::tempdir().unwrap();
        let mut window = Listener::new(dir.path());
        assert!(window.take().is_empty());
        let many: Vec<PathBuf> = (0..MAX_FILES).map(|n| PathBuf::from(format!("/m/{n}.mp3"))).collect();
        assert!(!hand_over(dir.path(), &[many.clone(), vec![PathBuf::from("/m/x.mp3")]].concat()));
        let open = dir.path().join("open");
        std::fs::write(open.join("a.json"), serde_json::to_string(&many).unwrap()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(open.join("b.json"), r#"["/m/last.mp3"]"#).unwrap();
        let mut all = Vec::new();
        let mut pickups = 0;
        loop {
            window.beat = None;
            let got = window.take();
            if got.is_empty() {
                break;
            }
            assert!(got.len() <= MAX_FILES);
            pickups += 1;
            all.extend(got);
        }
        assert_eq!(pickups, 2, "the second request waited for a pickup of its own");
        all.sort();
        let mut want = [many, vec![PathBuf::from("/m/last.mp3")]].concat();
        want.sort();
        assert_eq!(all, want);
    }
}
