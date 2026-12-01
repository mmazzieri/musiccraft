//! Looks for music files below `Music/`. Reads the tags only of files that are new or changed
//! since the last scan on this computer, and never of files that are still only in the cloud.

use crate::model::{Info, Presence};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::SystemTime;
use unicode_normalization::UnicodeNormalization;

const MAX_DEPTH: usize = 24;

/// Size and time of each file at its last reading, kept on this computer only.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Cache(HashMap<String, (u64, u64)>);

#[derive(Debug, Default)]
pub struct ScanResult {
    /// Every file found.
    pub presence: HashMap<String, Presence>,
    /// New or changed records.
    pub read: Vec<Info>,
    /// Stars another player wrote in the files just read, by path below `Music/`.
    pub ratings: HashMap<String, u8>,
    /// Files whose name on disk is not in the composed Unicode form the library uses.
    pub aliases: HashMap<String, PathBuf>,
    pub cache: Cache,
    /// Files that could not be read, with the reason.
    pub failed: Vec<(String, String)>,
    /// Songs in the folders this computer keeps in place, outside `Music/`.
    pub outside: Vec<Outside>,
    /// What is kept of those folders that could not be listed.
    pub carried: Kept,
}

/// A song file in a folder kept in place, outside `Music/`. It is known to this computer only.
#[derive(Debug, Clone)]
pub struct Outside {
    pub path: PathBuf,
    /// Its tags; its `path` is not used, since the song has no file in `Music/`.
    pub info: Info,
    /// Only in the cloud: its tags were not read, so as not to download it.
    pub cloud: bool,
    /// The song it was at the last scan.
    pub id: Option<String>,
    /// Its tags were read now, not taken from the last scan.
    pub fresh: bool,
    /// Stars another player wrote in it, when its tags were read now.
    pub rating: Option<u8>,
    size: u64,
    time: u64,
}

/// What the last scan of the folders kept in place found, kept on this computer only.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Kept(HashMap<String, Seen>);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Seen {
    size: u64,
    time: u64,
    info: Info,
    id: String,
}

impl Kept {
    /// Remembers what each song file turned out to be: `ids` are in the order of `found`.
    /// `carried` is what is kept of folders that could not be listed.
    pub fn new(found: &[Outside], ids: &[Option<String>], carried: Kept) -> Kept {
        let pairs = found.iter().zip(ids).filter_map(|(o, id)| {
            let seen = Seen { size: o.size, time: o.time, info: o.info.clone(), id: id.clone()? };
            Some((o.path.to_string_lossy().into_owned(), seen))
        });
        let mut all = carried.0;
        all.extend(pairs);
        Kept(all)
    }
}

/// Lets another thread watch a scan and stop it.
#[derive(Debug, Default)]
pub struct Progress {
    pub found: AtomicUsize,
    pub read: AtomicUsize,
    pub stop: AtomicBool,
}

struct Found {
    rel: String,
    path: PathBuf,
    size: u64,
    time: u64,
    cloud: bool,
}

/// Scans `music`. `known` holds the library's records by path. Returns nothing when the folder
/// cannot be listed, so an unplugged or unmounted folder never looks like an empty one.
pub fn run(music: &Path, known: &HashMap<String, Info>, cache: &Cache, progress: &Progress) -> Option<ScanResult> {
    let mut files = Vec::new();
    let mut out = ScanResult::default();
    std::fs::read_dir(music).ok()?;
    walk(music, "", 0, &mut files, &mut out, progress);
    for f in files {
        if progress.stop.load(Ordering::Relaxed) {
            return None;
        }
        out.presence.insert(f.rel.clone(), if f.cloud { Presence::Cloud } else { Presence::Here });
        let old = known.get(&f.rel);
        if f.cloud {
            if old.is_none() {
                let mut info = crate::tags::from_path(&f.rel);
                info.size = f.size;
                out.read.push(info);
            }
        } else if old.is_some_and(|o| !o.guessed) && cache.0.get(&f.rel) == Some(&(f.size, f.time)) {
            out.cache.0.insert(f.rel.clone(), (f.size, f.time));
        } else {
            match crate::tags::read_rated(&f.path, &f.rel) {
                Ok((info, stars)) => {
                    out.cache.0.insert(f.rel.clone(), (f.size, f.time));
                    if let Some(stars) = stars {
                        out.ratings.insert(f.rel.clone(), stars);
                    }
                    out.read.push(info);
                }
                Err(e) => {
                    out.presence.remove(&f.rel);
                    out.failed.push((f.rel.clone(), e));
                }
            }
            progress.read.fetch_add(1, Ordering::Relaxed);
        }
        let composed = crate::store::resolve(music.parent().unwrap_or(music), &f.rel);
        if composed.as_ref() != Some(&f.path) {
            out.aliases.insert(f.rel, f.path);
        }
    }
    Some(out)
}

/// Looks for songs in the folders this computer keeps in place. Reads the tags only of files that
/// are new or changed since `kept` was written, and never of files that are only in the cloud. A
/// folder that cannot be listed (unplugged, unmounted) is said in `failed`, and its songs are not
/// found, so they become songs without a file until it is back. At most `MOST_FILES` files.
/// What was known of the files of a folder that cannot be listed now is given back in the third
/// place, to be kept, so that its songs are the same songs when it is back.
pub fn outside(dirs: &[PathBuf], kept: &Kept, progress: &Progress) -> (Vec<Outside>, Vec<(String, String)>, Kept) {
    let mut listed = ScanResult::default();
    let mut files = Vec::new();
    let mut carried = Kept::default();
    for dir in dirs {
        if std::fs::read_dir(dir).is_err() {
            listed.failed.push((dir.display().to_string(), "the folder cannot be read".to_owned()));
            let away = kept.0.iter().filter(|(p, _)| Path::new(p.as_str()).starts_with(dir));
            carried.0.extend(away.map(|(p, s)| (p.clone(), s.clone())));
            continue;
        }
        let before = listed.failed.len();
        walk(dir, "", 0, &mut files, &mut listed, progress);
        // A folder inside it that could not be listed keeps what was known of its files too.
        for (rel, _) in listed.failed.iter_mut().skip(before) {
            let sub = dir.join(rel.as_str());
            let away = kept.0.iter().filter(|(p, _)| Path::new(p.as_str()).starts_with(&sub));
            carried.0.extend(away.map(|(p, s)| (p.clone(), s.clone())));
            *rel = sub.display().to_string();
        }
    }
    let mut failed = listed.failed;
    if files.len() > crate::import::MOST_FILES {
        files.truncate(crate::import::MOST_FILES);
        failed.push((String::new(), format!("only the first {} files are taken", crate::import::MOST_FILES)));
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for f in files {
        if progress.stop.load(Ordering::Relaxed) {
            break;
        }
        // Folders that hold one another list a file twice.
        if !seen.insert(f.path.clone()) {
            continue;
        }
        let before = kept.0.get(f.path.to_string_lossy().as_ref());
        let same = before.filter(|b| (b.size, b.time) == (f.size, f.time));
        let (info, fresh, rating) = match same {
            Some(b) if f.cloud || !b.info.guessed => (b.info.clone(), false, None),
            _ if f.cloud => {
                let mut info = crate::tags::from_path(&f.rel);
                info.size = f.size;
                (info, true, None)
            }
            _ => match crate::tags::read_rated(&f.path, &f.rel) {
                Ok((info, stars)) => (info, true, stars),
                Err(e) => {
                    // Its song stays its song until it can be read again.
                    if let Some(b) = before {
                        carried.0.insert(f.path.to_string_lossy().into_owned(), b.clone());
                    }
                    failed.push((f.path.display().to_string(), e));
                    continue;
                }
            },
        };
        progress.read.fetch_add(usize::from(fresh), Ordering::Relaxed);
        let id = before.map(|b| b.id.clone());
        out.push(Outside { path: f.path, info, cloud: f.cloud, id, fresh, rating, size: f.size, time: f.time });
    }
    (out, failed, carried)
}

fn walk(dir: &Path, rel: &str, depth: usize, files: &mut Vec<Found>, out: &mut ScanResult, progress: &Progress) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        out.failed.push((rel.to_owned(), "the folder cannot be read".to_owned()));
        return;
    };
    for entry in entries.flatten() {
        if progress.stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(name) = entry.file_name().into_string() else { continue };
        if name.starts_with('.') {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_symlink() {
            continue;
        }
        let composed: String = name.nfc().collect();
        let child = if rel.is_empty() { composed } else { format!("{rel}/{composed}") };
        if meta.is_dir() {
            if depth < MAX_DEPTH {
                walk(&entry.path(), &child, depth + 1, files, out, progress);
            }
        } else if crate::is_audio(&name) {
            let time = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            progress.found.fetch_add(1, Ordering::Relaxed);
            files.push(Found {
                rel: child,
                path: entry.path(),
                size: meta.len(),
                time,
                cloud: crate::cloud::online_only(&meta),
            });
        }
    }
}
