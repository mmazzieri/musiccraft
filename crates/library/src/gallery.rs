//! The pictures of an album that are on this computer: the one inside its songs' files and the
//! image files beside them (front, back, booklet pages), for looking at them large.

use std::path::{Path, PathBuf};

/// Pictures listed for one album, at most.
pub const MAX_PICTURES: usize = 64;
/// A picture file larger than this is left out.
pub const MAX_BYTES: u64 = 40 * 1024 * 1024;
/// Entries read from one folder, at most, so a huge folder cannot hold the window up.
const MAX_ENTRIES: usize = 4_000;
/// Subfolders of an album's folder that often hold its scans; looked in one level down.
const SUBFOLDERS: [&str; 7] = ["scans", "scan", "artwork", "booklet", "covers", "images", "art"];

/// What a picture shows, guessed from its file name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The picture inside a song's file.
    Embedded,
    Front,
    Back,
    /// Any other picture: booklet pages, the disc, the inlay.
    Booklet,
}

/// One picture of an album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picture {
    /// Inside this song's file.
    Embedded(PathBuf),
    /// An image file.
    File { kind: Kind, path: PathBuf },
}

impl Picture {
    pub fn kind(&self) -> Kind {
        match self {
            Picture::Embedded(_) => Kind::Embedded,
            Picture::File { kind, .. } => *kind,
        }
    }

    /// The file it is read from.
    pub fn path(&self) -> &Path {
        match self {
            Picture::Embedded(p) | Picture::File { path: p, .. } => p,
        }
    }

    /// The file's name, as shown under the picture.
    pub fn name(&self) -> String {
        self.path().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// The picture's bytes, read now; `None` when it is not on this computer any more, is only
    /// in the cloud, or is too large.
    pub fn bytes(&self) -> Option<Vec<u8>> {
        let meta = std::fs::metadata(self.path()).ok()?;
        if crate::cloud::online_only(&meta) {
            return None;
        }
        match self {
            Picture::Embedded(p) => crate::tags::embedded_picture(p),
            Picture::File { path, .. } => {
                if meta.len() > MAX_BYTES {
                    return None;
                }
                std::fs::read(path).ok()
            }
        }
    }
}

/// The pictures found for an album.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    pub pictures: Vec<Picture>,
    /// False when a folder, or an entry in one, could not be read: pictures may be missing.
    pub whole: bool,
}

/// The pictures of an album whose songs are `songs` (files on this computer): the picture inside
/// one of its first songs, when they have one, then the image files in the songs' folders, front first, then
/// back, then the rest by name.
pub fn list(songs: &[PathBuf]) -> Listing {
    let mut whole = true;
    let mut out = Vec::new();
    if let Some(song) = songs.iter().take(3).find(|s| here(s) && crate::tags::embedded_picture(s).is_some()) {
        out.push(Picture::Embedded(song.clone()));
    }
    let mut folders: Vec<PathBuf> = Vec::new();
    for song in songs {
        if let Some(dir) = song.parent()
            && !folders.iter().any(|f| f == dir)
        {
            folders.push(dir.to_owned());
        }
        if folders.len() >= 16 {
            break;
        }
    }
    let mut files: Vec<(Kind, String, PathBuf)> = Vec::new();
    for dir in &folders {
        for (path, is_dir) in entries(dir, &mut whole) {
            if is_dir {
                let named = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
                if SUBFOLDERS.contains(&named.as_str()) {
                    files.extend(
                        entries(&path, &mut whole).into_iter().filter(|(_, d)| !d).filter_map(|(p, _)| image(p)),
                    );
                }
            } else if let Some(found) = image(path) {
                files.push(found);
            }
        }
    }
    // A folder can be reached twice (songs in an album's folder and in its Scans): each file once.
    let mut seen = std::collections::HashSet::new();
    files.retain(|f| seen.insert(f.2.clone()));
    files.sort_by_cached_key(|f| (f.0, natural(&f.1)));
    out.extend(files.into_iter().map(|(kind, _, path)| Picture::File { kind, path }));
    out.truncate(MAX_PICTURES);
    Listing { pictures: out, whole }
}

fn here(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !crate::cloud::online_only(&m))
}

/// A folder's entries, at most [`MAX_ENTRIES`], with whether each is a folder.
/// Gives back `None` when the folder could not be read, and leaves out an entry that could not.
fn entries(dir: &Path, whole: &mut bool) -> Vec<(PathBuf, bool)> {
    let Ok(read) = std::fs::read_dir(dir) else {
        *whole = false;
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in read.take(MAX_ENTRIES) {
        match entry.and_then(|e| Ok((e.path(), e.file_type()?.is_dir()))) {
            Ok(found) => out.push(found),
            Err(_) => *whole = false,
        }
    }
    out
}

/// An image file that can be shown, with what it shows and its name in lower case.
fn image(path: PathBuf) -> Option<(Kind, String, PathBuf)> {
    let ext = path.extension()?.to_string_lossy().to_lowercase();
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "png") {
        return None;
    }
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES || meta.len() == 0 || crate::cloud::online_only(&meta) {
        return None;
    }
    let name = path.file_stem()?.to_string_lossy().to_lowercase();
    Some((kind(&name), name, path))
}

/// What a picture shows, by the words in its name.
fn kind(stem: &str) -> Kind {
    let words: Vec<&str> = stem.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let has = |names: &[&str]| words.iter().any(|w| names.contains(w));
    if has(&["back", "rear", "retro", "inlay", "tray"]) && !has(&["front", "fronte"]) {
        Kind::Back
    } else if has(&["front", "cover", "folder", "copertina", "fronte", "albumart"]) {
        Kind::Front
    } else {
        Kind::Booklet
    }
}

/// A name sorted with its numbers as numbers, so "page 2" comes before "page 10".
fn natural(name: &str) -> Vec<(u64, String)> {
    let mut parts = Vec::new();
    let mut digits = String::new();
    let mut text = String::new();
    for c in name.chars() {
        if c.is_ascii_digit() {
            if !text.is_empty() {
                parts.push((0, std::mem::take(&mut text)));
            }
            digits.push(c);
        } else {
            if !digits.is_empty() {
                parts.push((digits.parse().unwrap_or(u64::MAX), String::new()));
                digits.clear();
            }
            text.push(c);
        }
    }
    if !digits.is_empty() {
        parts.push((digits.parse().unwrap_or(u64::MAX), String::new()));
    }
    if !text.is_empty() {
        parts.push((0, text));
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::{Kind, MAX_PICTURES, list};
    use std::fs;

    #[test]
    fn front_then_back_then_pages_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let album = dir.path().join("Album");
        fs::create_dir_all(album.join("Scans")).unwrap();
        let song = album.join("01 Song.mp3");
        fs::write(&song, b"not really music").unwrap();
        for name in ["Page 10.jpg", "page 2.png", "Back Cover.jpg", "notes.txt", "folder.jpg", "empty.jpg"] {
            let bytes: &[u8] = if name == "empty.jpg" { b"" } else { b"x" };
            fs::write(album.join(name), bytes).unwrap();
        }
        fs::write(album.join("Scans").join("front.jpeg"), b"x").unwrap();
        let found = list(&[song.clone(), song]).pictures;
        let names: Vec<String> = found.iter().map(super::Picture::name).collect();
        assert_eq!(names, ["folder.jpg", "front.jpeg", "Back Cover.jpg", "page 2.png", "Page 10.jpg"]);
        let kinds: Vec<Kind> = found.iter().map(super::Picture::kind).collect();
        assert!(kinds.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(found[2].kind(), Kind::Back);
        assert_eq!(found[0].bytes().as_deref(), Some(&b"x"[..]));
    }

    /// Songs both in an album's folder and in its Scans folder: each picture is listed once.
    #[test]
    fn a_folder_reached_twice_lists_its_pictures_once() {
        let dir = tempfile::tempdir().unwrap();
        let scans = dir.path().join("Scans");
        fs::create_dir_all(&scans).unwrap();
        let (a, b) = (dir.path().join("01.mp3"), scans.join("bonus.mp3"));
        for f in [&a, &b] {
            fs::write(f, b"x").unwrap();
        }
        fs::write(dir.path().join("page 1.jpg"), b"x").unwrap();
        fs::write(scans.join("page 1.jpg"), b"x").unwrap();
        let found = list(&[a, b]);
        assert!(found.whole);
        assert_eq!(found.pictures.len(), 2);
    }

    #[test]
    fn a_crowded_folder_gives_a_bounded_list() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("song.flac");
        fs::write(&song, b"x").unwrap();
        for i in 0..(MAX_PICTURES + 10) {
            fs::write(dir.path().join(format!("{i}.png")), b"x").unwrap();
        }
        assert_eq!(list(&[song]).pictures.len(), MAX_PICTURES);
        let gone = list(&[dir.path().join("gone").join("song.mp3")]);
        assert!(gone.pictures.is_empty() && !gone.whole);
    }
}
