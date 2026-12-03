//! Album pictures, read and reduced in the background and kept in memory.

use crate::covers::Lookup;
use crate::lock;
use musiccraft_services::coverart::Endpoints;
use musiccraft_services::http;
use musiccraft_services::subsonic::Server;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Side of a kept picture, in pixels.
pub const SIDE: u32 = 320;
/// Side of a picture looked at large, in pixels.
pub const LARGE: u32 = 1600;
/// Keys of pictures looked at large start with this.
pub const VIEW: &str = "view:";
const KEEP: usize = 600;
/// Large pictures kept at once: each takes some megabytes.
const KEEP_LARGE: usize = 6;
const WORKERS: usize = 2;
/// After a failed look-up on the web, the album is asked about again after this long.
const RETRY: Duration = Duration::from_secs(5 * 60);

/// Where a picture comes from.
#[derive(Clone)]
pub enum From {
    File(PathBuf),
    Server(Server, String),
    Web(String),
    /// A song's file, if one is here, and when it has no picture, the album's cover looked up on
    /// the web.
    Album(Option<PathBuf>, Lookup),
    /// One of an album's pictures, read whole to be looked at large.
    Large(musiccraft_library::gallery::Picture),
}

/// A picture as RGBA.
#[derive(Debug)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

enum Slot {
    Waiting,
    Done(Option<Arc<Picture>>),
    /// The web could not be reached; asked again from this moment.
    Failed(Instant),
}

#[derive(Default)]
struct Inner {
    slots: HashMap<String, (Slot, u64)>,
    /// Newest last; the newest is read first, because it is on screen.
    jobs: Vec<(String, From, u64)>,
    clock: u64,
    started: bool,
    generation: u64,
    /// Albums to look up on the web, newest last; one at a time, apart from the files' pictures.
    web: Vec<(String, Lookup, u64)>,
    web_started: bool,
    /// Grows when everything is forgotten; work started before brings nothing back.
    epoch: u64,
    /// Stops the requests of this epoch, even one waiting its turn.
    stop: Arc<AtomicBool>,
    /// The look-up the web worker is making.
    asking: bool,
    /// Covers found on the web since looking was turned on, and albums the web has none for.
    found: usize,
    missing: usize,
    /// Why the last look-up that failed did.
    failure: Option<String>,
    /// Grows each time the viewer closes; large pictures are asked for under it, so one read for
    /// an earlier viewer never answers a later one.
    large_round: u64,
}

/// How far looking for covers on the web has gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebProgress {
    /// Albums still to look up.
    pub waiting: usize,
    pub found: usize,
    pub missing: usize,
    /// Why the last look-up that could not reach the services failed; it is tried again later.
    pub failure: Option<String>,
}

#[derive(Clone, Default)]
pub struct Art(Arc<(Mutex<Inner>, Condvar)>);

impl Art {
    /// The picture for `key`, if it has been read; otherwise asks for it. `from` is called only
    /// the first time.
    pub fn get(&self, key: &str, from: impl FnOnce() -> Option<From>) -> Option<Arc<Picture>> {
        let mut inner = lock(&self.0.0);
        inner.clock += 1;
        let clock = inner.clock;
        if let Some((slot, used)) = inner.slots.get_mut(key) {
            *used = clock;
            match slot {
                Slot::Done(p) => return p.clone(),
                Slot::Waiting => return None,
                Slot::Failed(at) if *at > Instant::now() => return None,
                Slot::Failed(_) => {}
            }
        }
        let Some(from) = from() else {
            inner.slots.insert(key.to_owned(), (Slot::Done(None), clock));
            return None;
        };
        inner.slots.insert(key.to_owned(), (Slot::Waiting, clock));
        let epoch = inner.epoch;
        inner.jobs.push((key.to_owned(), from, epoch));
        if !inner.started {
            inner.started = true;
            for _ in 0..WORKERS {
                let art = self.clone();
                // Without a thread there are no pictures, and nothing else changes.
                crate::spawn("artwork", move || art.work()).ok();
            }
        }
        drop(inner);
        // File and web workers wait on the same signal.
        self.0.1.notify_all();
        None
    }

    /// Forgets one picture, after its song was edited.
    pub fn forget(&self, key: &str) {
        lock(&self.0.0).slots.remove(key);
    }

    /// Whether the picture for `key` was read and nothing could be made of it.
    pub fn unreadable(&self, key: &str) -> bool {
        matches!(lock(&self.0.0).slots.get(key), Some((Slot::Done(None), _)))
    }

    /// Forgets the pictures looked at large, when the viewer closes. A large picture still being
    /// read then is not kept when it arrives.
    pub fn forget_large(&self) {
        let mut inner = lock(&self.0.0);
        inner.slots.retain(|k, _| !k.starts_with(VIEW));
        inner.jobs.retain(|(k, _, _)| !k.starts_with(VIEW));
        inner.large_round += 1;
    }

    /// The key under which a large picture is asked for by the viewer open now.
    pub fn large_key(&self, name: &str) -> String {
        format!("{VIEW}{}:{name}", lock(&self.0.0).large_round)
    }

    /// Forgets every picture read and every look-up not yet made, after the person turned looking
    /// on the web on or off.
    pub fn forget_all(&self) {
        let mut inner = lock(&self.0.0);
        inner.slots.clear();
        inner.jobs.clear();
        inner.web.clear();
        inner.stop.store(true, Ordering::SeqCst);
        inner.stop = Arc::default();
        inner.found = 0;
        inner.missing = 0;
        inner.failure = None;
        inner.epoch += 1;
        inner.generation += 1;
    }

    /// Albums being looked up on the web, and what came of the others; `None` when nothing is
    /// waiting and the last look-up did not fail.
    pub fn web_progress(&self) -> Option<WebProgress> {
        let inner = lock(&self.0.0);
        let waiting = inner.web.iter().filter(|(_, _, e)| *e == inner.epoch).count() + usize::from(inner.asking);
        // A failure stays to be read when nothing is waiting any more.
        (waiting > 0 || inner.failure.is_some()).then(|| WebProgress {
            waiting,
            found: inner.found,
            missing: inner.missing,
            failure: inner.failure.clone(),
        })
    }

    /// Grows when a picture arrives.
    pub fn generation(&self) -> u64 {
        lock(&self.0.0).generation
    }

    pub fn is_busy(&self) -> bool {
        lock(&self.0.0).slots.values().any(|(s, _)| matches!(s, Slot::Waiting))
    }

    fn work(&self) {
        loop {
            let (key, from, epoch) = {
                let mut inner = lock(&self.0.0);
                loop {
                    match inner.jobs.pop() {
                        Some(j) => break j,
                        None => inner = self.0.1.wait(inner).unwrap_or_else(PoisonError::into_inner),
                    }
                }
            };
            let picture = load(&from).map(Arc::new);
            if picture.is_none()
                && let From::Album(_, lookup) = from
            {
                self.look_up(key, lookup, epoch);
                continue;
            }
            self.done(key, picture, epoch);
        }
    }

    /// Hands an album without a picture to the one worker that asks the web.
    fn look_up(&self, key: String, lookup: Lookup, epoch: u64) {
        let mut inner = lock(&self.0.0);
        if inner.epoch != epoch {
            return;
        }
        inner.web.push((key, lookup, epoch));
        if !inner.web_started {
            inner.web_started = true;
            let art = self.clone();
            crate::spawn("covers", move || art.work_web()).ok();
        }
        drop(inner);
        self.0.1.notify_all();
    }

    fn work_web(&self) {
        loop {
            let (key, lookup, epoch, stop) = {
                let mut inner = lock(&self.0.0);
                loop {
                    match inner.web.pop() {
                        Some((k, l, e)) if e == inner.epoch => {
                            inner.asking = true;
                            break (k, l, e, inner.stop.clone());
                        }
                        Some(_) => {}
                        None => inner = self.0.1.wait(inner).unwrap_or_else(PoisonError::into_inner),
                    }
                }
            };
            let ep = Endpoints { stop, ..Endpoints::default() };
            let found = lookup.find(&ep);
            {
                let mut inner = lock(&self.0.0);
                inner.asking = false;
                if inner.epoch == epoch {
                    match &found {
                        Ok(Some(_)) => {
                            inner.found += 1;
                            inner.failure = None;
                        }
                        Ok(None) => {
                            inner.missing += 1;
                            inner.failure = None;
                        }
                        Err(e) => {
                            // Shown in the window's status line.
                            inner.failure = Some(e.to_string());
                        }
                    }
                }
            }
            match found {
                Ok(bytes) => self.done(key, bytes.and_then(|b| decode(&b)).map(Arc::new), epoch),
                Err(_) => self.failed(key, epoch),
            }
        }
    }

    /// Marks a look-up that could not reach the web, to be tried again later.
    fn failed(&self, key: String, epoch: u64) {
        let mut inner = lock(&self.0.0);
        if inner.epoch == epoch {
            let clock = inner.clock;
            inner.slots.insert(key, (Slot::Failed(Instant::now() + RETRY), clock));
        }
    }

    /// Keeps what was read, unless everything was forgotten meanwhile (looking on the web was
    /// turned off, say).
    fn done(&self, key: String, picture: Option<Arc<Picture>>, epoch: u64) {
        {
            let mut inner = lock(&self.0.0);
            if inner.epoch != epoch {
                return;
            }
            let large = |k: &str| k.starts_with(VIEW);
            // A large picture asked for by a viewer that has closed since is not kept.
            if large(&key) && !matches!(inner.slots.get(&key), Some((Slot::Waiting, _))) {
                return;
            }
            let clock = inner.clock;
            inner.slots.insert(key, (Slot::Done(picture), clock));
            inner.generation += 1;
            let mut kept: Vec<(u64, String)> = inner
                .slots
                .iter()
                .filter(|(k, (s, _))| large(k) && !matches!(s, Slot::Waiting))
                .map(|(k, (_, u))| (*u, k.clone()))
                .collect();
            if kept.len() > KEEP_LARGE {
                kept.sort_unstable();
                let extra = kept.len().saturating_sub(KEEP_LARGE);
                for (_, k) in kept.into_iter().take(extra) {
                    inner.slots.remove(&k);
                }
            }
            if inner.slots.len() > KEEP {
                let mut ages: Vec<u64> = inner.slots.values().map(|(_, u)| *u).collect();
                ages.sort_unstable();
                let limit = ages.get(KEEP / 4).copied().unwrap_or(0);
                inner.slots.retain(|_, (s, u)| *u > limit || matches!(s, Slot::Waiting));
            }
        }
    }
}

fn load(from: &From) -> Option<Picture> {
    let bytes = match from {
        From::Large(p) => return decode_to(&p.bytes()?, LARGE),
        From::Album(None, _) => return None,
        From::File(p) | From::Album(Some(p), _) => {
            let meta = std::fs::metadata(p).ok()?;
            if musiccraft_library::cloud::online_only(&meta) {
                return None;
            }
            musiccraft_library::tags::picture(p)?
        }
        From::Server(s, id) => s.cover(id).ok()?,
        From::Web(url) => {
            if !url.starts_with("https://") {
                return None;
            }
            http::bytes(http::get(url).ok()?).ok()?
        }
    };
    decode(&bytes)
}

/// Decodes a PNG or JPEG and reduces it. Sizes are limited before any pixel is allocated.
pub fn decode(bytes: &[u8]) -> Option<Picture> {
    decode_to(bytes, SIDE)
}

/// Decodes a PNG or JPEG and reduces it to fit in `side` pixels.
fn decode_to(bytes: &[u8], side: u32) -> Option<Picture> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(12_000);
    limits.max_image_height = Some(12_000);
    limits.max_alloc = Some(512 * 1024 * 1024);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    let img = match side {
        _ if img.width() <= side && img.height() <= side => img,
        SIDE => img.thumbnail(side, side),
        // Large pictures are read with text in them: smoother than a thumbnail.
        _ => img.resize(side, side, image::imageops::FilterType::Triangle),
    };
    let rgba = img.to_rgba8();
    Some(Picture { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw() })
}
