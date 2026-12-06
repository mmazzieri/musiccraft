//! Adds files to the library by copying them into `Music/<Album artist>/<Album>/`.

use crate::model::Info;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The most files one addition lists, so that a huge or looping tree cannot fill the memory.
pub const MOST_FILES: usize = 500_000;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub copied: usize,
    /// Already in the library, byte for byte.
    pub duplicates: usize,
    pub failed: Vec<(PathBuf, String)>,
    /// Playable files found in what was given.
    pub found: usize,
    /// Stopped before the end.
    pub stopped: bool,
}

/// Every playable file in `paths`; folders are searched.
pub fn collect(paths: &[PathBuf]) -> Vec<PathBuf> {
    collect_counting(paths, &AtomicUsize::new(0), &AtomicBool::new(false))
}

/// Every playable file in `paths`, telling `found` how many so far and ending early when `stop`
/// is set; at most `MOST_FILES`. A slow folder (a network or synced one) can take long to list,
/// so this runs away from the window.
pub fn collect_counting(paths: &[PathBuf], found: &AtomicUsize, stop: &AtomicBool) -> Vec<PathBuf> {
    fn add(path: &Path, depth: usize, out: &mut Vec<PathBuf>, found: &AtomicUsize, stop: &AtomicBool) {
        if out.len() >= MOST_FILES || stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else { return };
        if meta.is_dir() && depth < 24 {
            let Ok(entries) = std::fs::read_dir(path) else { return };
            let mut children = Vec::new();
            for entry in entries.flatten() {
                // A huge folder on a slow disk takes long to read: Stop is heard during it.
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                children.push(entry.path());
            }
            children.sort();
            for c in children {
                add(&c, depth + 1, out, found, stop);
            }
        } else if meta.is_file() && path.file_name().and_then(|n| n.to_str()).is_some_and(crate::is_audio) {
            out.push(path.to_owned());
            found.store(out.len(), Ordering::Relaxed);
        }
    }
    let mut out = Vec::new();
    for p in paths {
        add(p, 0, &mut out, found, stop);
    }
    out
}

/// Copies `files` into the music folder. `progress` is told after each file; `stop` ends it
/// between two files.
pub fn copy_in(music: &Path, files: &[PathBuf], stop: &AtomicBool, mut progress: impl FnMut(usize)) -> Report {
    let mut report = Report { found: files.len(), ..Report::default() };
    for (i, file) in files.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            report.stopped = true;
            break;
        }
        if file.starts_with(music) {
            report.duplicates += 1;
        } else {
            match place(music, file) {
                Ok((_, true)) => report.copied += 1,
                Ok((_, false)) => report.duplicates += 1,
                Err(e) => report.failed.push((file.clone(), e)),
            }
        }
        progress(i + 1);
    }
    // A file that is only in the cloud can fail while it downloads; by now it may be here.
    if !report.stopped && !stop.load(Ordering::Relaxed) {
        let failed = std::mem::take(&mut report.failed);
        for (file, first) in failed {
            if stop.load(Ordering::Relaxed) {
                report.failed.push((file, first));
                continue;
            }
            match place(music, &file) {
                Ok((_, true)) => report.copied += 1,
                Ok((_, false)) => report.duplicates += 1,
                Err(e) => report.failed.push((file, e)),
            }
        }
    }
    report
}

/// Copies one file into the music folder. Gives back where it is there, and whether it is new.
pub fn place(music: &Path, file: &Path) -> Result<(PathBuf, bool), String> {
    if file.starts_with(music) {
        return Ok((file.to_owned(), false));
    }
    let name = file.file_name().and_then(|n| n.to_str()).ok_or("the file name is not valid text")?;
    let info = crate::tags::read(file, name)?;
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
    let dir = music.join(album_folder(&info));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let base = file_stem(&info);
    for n in 1..1000u32 {
        let target = dir.join(if n == 1 { format!("{base}.{ext}") } else { format!("{base} ({n}).{ext}") });
        if target.exists() {
            if same_bytes(file, &target).unwrap_or(false) {
                copy_lyrics(file, &target);
                return Ok((target, false));
            }
            continue;
        }
        // Copied under a name the scan ignores, so a half-copied file is never listed.
        let part = dir.join(format!(".{base}.part"));
        let done = std::fs::copy(file, &part).and_then(|_| std::fs::rename(&part, &target));
        if let Err(e) = done {
            // The copy failed; nothing else uses the partial file.
            std::fs::remove_file(&part).ok();
            return Err(e.to_string());
        }
        copy_lyrics(file, &target);
        return Ok((target, true));
    }
    Err("too many files with this name".to_owned())
}

/// Timed lyrics beside the song go with it, also when the song was copied before them, and never
/// over lyrics that are there already. Only as much is copied as is ever read of it, however big
/// the file is or grows during the copy. Without them the song still plays, so a failure is let go.
fn copy_lyrics(file: &Path, target: &Path) {
    use std::io::Read;
    let to = target.with_extension("lrc");
    let Some(lrc) = crate::tags::lrc_sidecar(file) else { return };
    if std::fs::symlink_metadata(&to).is_ok() {
        return;
    }
    let mut bytes = Vec::new();
    let read = std::fs::File::open(&lrc).and_then(|f| f.take(crate::lrc::MAX_TEXT as u64).read_to_end(&mut bytes));
    if read.is_ok() {
        std::fs::write(&to, &bytes).ok();
    }
}

/// The path below the music folder, as the library writes it.
pub fn below(music: &Path, file: &Path) -> Option<String> {
    use unicode_normalization::UnicodeNormalization;
    let parts: Option<Vec<String>> = file
        .strip_prefix(music)
        .ok()?
        .components()
        .map(|c| Some(c.as_os_str().to_str()?.nfc().collect::<String>()))
        .collect();
    parts.map(|p| p.join("/")).filter(|p| !p.is_empty())
}

fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    let (ma, mb) = (std::fs::metadata(a)?, std::fs::metadata(b)?);
    if ma.len() != mb.len() || crate::cloud::online_only(&mb) {
        return Ok(false);
    }
    let (mut fa, mut fb) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let (mut ba, mut bb) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let n = fa.read(&mut ba)?;
        if n == 0 {
            return Ok(true);
        }
        let (Some(x), Some(y)) = (ba.get(..n), bb.get_mut(..n)) else { return Ok(false) };
        fb.read_exact(y)?;
        if x != &*y {
            return Ok(false);
        }
    }
}

fn album_folder(info: &Info) -> PathBuf {
    let artist = if info.album_artist.is_empty() { &info.artist } else { &info.album_artist };
    let mut p = PathBuf::from(safe(artist, "Unknown Artist"));
    p.push(safe(&info.album, "Unknown Album"));
    p
}

fn file_stem(info: &Info) -> String {
    let title = safe(&info.title, "Untitled");
    match (info.disc, info.track) {
        (_, 0) => title,
        (0 | 1, t) => format!("{t:02} {title}"),
        (d, t) => format!("{d}-{t:02} {title}"),
    }
}

/// A file or folder name every system and sync service accepts.
pub fn safe(name: &str, otherwise: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let mapped: String =
        name.nfc().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).take(80).collect();
    let s = mapped.trim().trim_matches('.').trim();
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    match (s.is_empty(), reserved) {
        (true, _) => otherwise.to_owned(),
        (_, true) => format!("_{s}"),
        _ => s.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{collect_counting, copy_in, safe};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Listing tells how many files it has found so far, and Stop ends both the listing and the
    /// copying.
    #[test]
    fn adding_counts_as_it_lists_and_stops_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..5 {
            std::fs::write(dir.path().join(format!("{n}.mp3")), b"not really").unwrap();
        }
        std::fs::write(dir.path().join("cover.jpg"), b"").unwrap();
        let (found, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
        let files = collect_counting(&[dir.path().to_owned()], &found, &stop);
        assert_eq!(found.load(Ordering::Relaxed), files.len());
        assert!(files.len() > 1);
        stop.store(true, Ordering::Relaxed);
        assert!(collect_counting(&[dir.path().to_owned()], &AtomicUsize::new(0), &stop).is_empty());
        let music = tempfile::tempdir().unwrap();
        let r = copy_in(music.path(), &files, &stop, |_| {});
        assert!(r.stopped);
        assert_eq!(r.copied + r.duplicates + r.failed.len(), 0);
    }

    /// Names from tags become names Windows and the sync services accept.
    #[test]
    fn names_are_safe_everywhere() {
        assert_eq!(safe("AC/DC: Live?", "x"), "AC_DC_ Live_");
        assert_eq!(safe("..", "x"), "x");
        assert_eq!(safe("con.mp3", "x"), "_con.mp3");
        assert_eq!(safe("  ", "x"), "x");
        assert!(safe(&"é".repeat(500), "x").chars().count() <= 80);
    }
}
