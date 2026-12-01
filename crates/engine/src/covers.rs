//! Covers looked up on the web for albums that have none, when the person turns it on.
//!
//! Only the album's artist and title are sent, to MusicBrainz and the Cover Art Archive
//! ([`musiccraft_services::coverart`]). A picture is taken only when exactly one album there has
//! the same names. What was found, and what was not, is kept in this computer's data folder, so
//! an album is asked about once; a failed request is not kept and is tried again later.

use musiccraft_library::names::{first_artist, plain_title, words};
use musiccraft_services::ServiceError;
use musiccraft_services::coverart::{self, Candidate, Endpoints};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// After this long an album without a cover on the web is asked about again.
const FORGET_MISSING: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const MAX_PICTURE: u64 = 8 * 1024 * 1024;

/// An album to look up, and the data folder its answer is kept in.
#[derive(Clone, Debug)]
pub struct Lookup {
    pub artist: String,
    pub album: String,
    pub dir: PathBuf,
}

impl Lookup {
    fn stem(&self) -> PathBuf {
        self.dir.join("covers").join(key(&self.artist, &self.album))
    }

    /// The cover found earlier, if any. One that cannot be shown is put away, so that it is looked
    /// up again.
    pub fn cached(&self) -> Option<Vec<u8>> {
        let path = self.stem().with_extension("img");
        let bytes = read_capped(&path)?;
        if shows(&bytes) {
            return Some(bytes);
        }
        std::fs::remove_file(&path).ok();
        None
    }

    /// The cover, from the data folder or else from the web; `None` when the album has none. An
    /// error, when the services could not be reached, is not kept: the album is asked about again.
    pub fn find(&self, ep: &Endpoints) -> Result<Option<Vec<u8>>, ServiceError> {
        self.find_with(|a, b| coverart::search(ep, a, b), |id| coverart::front(ep, id))
    }

    fn find_with(
        &self,
        search: impl FnOnce(&str, &str) -> Result<Vec<Candidate>, ServiceError>,
        front: impl FnOnce(&str) -> Result<Option<Vec<u8>>, ServiceError>,
    ) -> Result<Option<Vec<u8>>, ServiceError> {
        if let Some(bytes) = self.cached() {
            return Ok(Some(bytes));
        }
        let stem = self.stem();
        let none = stem.with_extension("none");
        let fresh = |p: &Path| {
            let age = std::fs::metadata(p).and_then(|m| m.modified()).ok()?;
            SystemTime::now().duration_since(age).ok().map(|d| d < FORGET_MISSING)
        };
        if fresh(&none) == Some(true) {
            return Ok(None);
        }
        let artist = first_artist(&self.artist).to_owned();
        let album = without_disc(&self.album);
        let found = search(&artist, &album)?;
        let Some(id) = clear_match(&found, &self.artist, &self.album) else {
            keep(&none, b"");
            return Ok(None);
        };
        match front(id)? {
            // Only a picture that can be shown is kept.
            Some(bytes) if shows(&bytes) => {
                keep(&stem.with_extension("img"), &bytes);
                std::fs::remove_file(&none).ok();
                Ok(Some(bytes))
            }
            _ => {
                keep(&none, b"");
                Ok(None)
            }
        }
    }
}

/// The one album among `found` with the same artist and title, if there is exactly one.
pub fn clear_match<'a>(found: &'a [Candidate], artist: &str, album: &str) -> Option<&'a str> {
    let title = album_words(album);
    let who = words(first_artist(artist));
    if title.is_empty() || who.is_empty() {
        return None;
    }
    let mut same = found.iter().filter(|c| album_words(&c.title) == title && words(first_artist(&c.artist)) == who);
    let one = same.next()?;
    if same.next().is_some() {
        return None;
    }
    Some(&one.id)
}

fn album_words(album: &str) -> Vec<String> {
    words(&plain_title(&without_disc(album)))
}

/// An album title without the disc it is on: "Opere (Disc 2)", "Opere [CD 1]", "Opere - Disc 2".
pub fn without_disc(album: &str) -> String {
    let is_disc = |part: &str| {
        let w = words(part);
        match w.as_slice() {
            [d, n] => matches!(d.as_str(), "disc" | "disk" | "cd") && n.chars().all(|c| c.is_ascii_digit()),
            [d] => ["disc", "disk", "cd"]
                .iter()
                .any(|p| d.strip_prefix(p).is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))),
            _ => false,
        }
    };
    let mut out = album.trim().to_owned();
    loop {
        let trimmed = out.trim_end();
        let cut = if let Some(open) = trimmed.rfind(['(', '['])
            && trimmed.ends_with([')', ']'])
            && trimmed.get(open..).is_some_and(is_disc)
        {
            Some(open)
        } else if let Some((head, tail)) = trimmed.rsplit_once(" - ")
            && is_disc(tail)
        {
            Some(head.len())
        } else {
            None
        };
        match cut.and_then(|n| trimmed.get(..n)) {
            Some(head) if !head.trim().is_empty() => out = head.trim_end().to_owned(),
            _ => return trimmed.to_owned(),
        }
    }
}

/// The name an album's answer is kept under: the same for the same names, on every computer.
fn key(artist: &str, album: &str) -> String {
    let text = format!("{}\u{1f}{}", words(first_artist(artist)).join(" "), album_words(album).join(" "));
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Writes through a file of its own and a rename, so a half-written picture is never read.
/// Best effort: without it the album is only asked about again.
fn keep(path: &Path, bytes: &[u8]) {
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let part = path.with_extension("part");
    let written = std::fs::File::create(&part).and_then(|mut f| f.write_all(bytes));
    if written.is_err() || std::fs::rename(&part, path).is_err() {
        std::fs::remove_file(&part).ok();
    }
}

fn shows(bytes: &[u8]) -> bool {
    coverart::is_picture(bytes) && crate::art::decode(bytes).is_some()
}

fn read_capped(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_PICTURE {
        return None;
    }
    std::fs::read(path).ok().filter(|b| coverart::is_picture(b))
}

/// Puts the cover found on the web in the album's folder, beside its songs, as `cover.jpg` (or
/// `.png`, `.webp`). An existing file is never replaced.
pub fn save_beside(lookup: &Lookup, folder: &Path) -> Result<PathBuf, String> {
    let bytes = lookup.cached().ok_or("No cover was found on the web for this album")?;
    let ext = if bytes.starts_with(b"\x89PNG") {
        "png"
    } else if bytes.get(8..12) == Some(b"WEBP") {
        "webp"
    } else {
        "jpg"
    };
    for name in ["cover.jpg", "cover.png", "cover.webp", "folder.jpg", "front.jpg"] {
        if folder.join(name).exists() {
            return Err("The album folder already has a cover".to_owned());
        }
    }
    let path = folder.join(format!("cover.{ext}"));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e| e.to_string())?;
    if let Err(e) = file.write_all(&bytes) {
        drop(file);
        std::fs::remove_file(&path).ok();
        return Err(e.to_string());
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn c(id: &str, title: &str, artist: &str) -> Candidate {
        Candidate { id: id.into(), title: title.into(), artist: artist.into() }
    }

    /// A real picture, two pixels by two.
    fn jpeg() -> Vec<u8> {
        let mut out = Vec::new();
        let img = image::RgbImage::from_pixel(2, 2, image::Rgb([200, 40, 40]));
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Jpeg).unwrap();
        out
    }

    /// The same names, written differently, are a match; another album, another artist or two
    /// albums with the same names are not.
    #[test]
    fn only_a_clear_match_is_taken() {
        let one = [c("a", "Mare d'inverno", "Lia Rossi"), c("b", "Mare d'inverno (Live)", "Lia Rossi")];
        assert_eq!(clear_match(&one, "Lia Rossi feat. Ugo", "Mare D’Inverno [Disc 1]"), Some("a"));
        assert_eq!(clear_match(&one, "Lia Rossi", "Mare d'inverno - CD2"), Some("a"));
        assert_eq!(clear_match(&one, "Ugo Neri", "Mare d'inverno"), None);
        assert_eq!(clear_match(&one, "Lia Rossi", "Mare"), None);
        let two = [c("a", "Mare d'inverno", "Lia Rossi"), c("b", "Mare d’inverno", "Lia Rossi")];
        assert_eq!(clear_match(&two, "Lia Rossi", "Mare d'inverno"), None);
        assert_eq!(clear_match(&one, "", ""), None);
        assert_eq!(without_disc("Disc 1"), "Disc 1", "a title that is only a disc stays");
    }

    /// An answer, found or not, is kept, so the album is asked about once; a failure is not kept.
    #[test]
    fn answers_are_kept_and_failures_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let l = Lookup { artist: "Lia Rossi".into(), album: "Mare d'inverno".into(), dir: dir.path().into() };
        let asked = Cell::new(0);
        let search = |_: &str, _: &str| {
            asked.set(asked.get() + 1);
            Ok(vec![c("a", "Mare d'inverno", "Lia Rossi")])
        };
        let jpeg = jpeg();
        let down = |_: &str, _: &str| Err(ServiceError::Network("down".into()));
        assert!(l.find_with(down, |_| Ok(Some(jpeg.clone()))).is_err());
        let broken = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];
        assert_eq!(l.find_with(search, |_| Ok(Some(broken))).unwrap(), None, "not a picture that shows");
        std::fs::remove_dir_all(dir.path().join("covers")).unwrap();
        assert_eq!(l.find_with(search, |_| Ok(Some(jpeg.clone()))).unwrap(), Some(jpeg.clone()));
        assert_eq!(l.find_with(search, |_| Ok(None)).unwrap(), Some(jpeg.clone()));
        assert_eq!(asked.get(), 2);

        let other = Lookup { album: "Altro".into(), ..l.clone() };
        assert_eq!(other.find_with(search, |_| Ok(Some(jpeg.clone()))).unwrap(), None, "no clear match");
        assert_eq!(other.find_with(search, |_| Ok(Some(jpeg.clone()))).unwrap(), None);
        assert_eq!(asked.get(), 3, "an album without a match is not asked about again");
    }

    /// The cover goes beside the songs only where there is none.
    #[test]
    fn a_saved_cover_never_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let l = Lookup { artist: "Lia Rossi".into(), album: "Mare".into(), dir: dir.path().into() };
        assert!(save_beside(&l, folder.path()).is_err(), "nothing found yet");
        keep(&l.stem().with_extension("img"), &jpeg());
        let saved = save_beside(&l, folder.path()).unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), jpeg());
        std::fs::write(&saved, b"mine").unwrap();
        assert!(save_beside(&l, folder.path()).is_err());
        assert_eq!(std::fs::read(&saved).unwrap(), b"mine");
    }
}
