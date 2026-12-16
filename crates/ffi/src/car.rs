//! What a car's screen browses: the library as a tree of lists, with only the songs whose file is on
//! the phone, since a car's list cannot explain a song that would not play.
//!
//! Ids name where an item was found, so that choosing a song plays the list around it:
//! - lists: `playlists`, `albums`, `artists`, `songs` (the tabs), `playlist/<id>`, `album/<key>`,
//!   `artist/<name>`, `search/<text>`;
//! - songs: `<list>|<place>:<song id>`, where `<place>` is the song's place in its list, so that a
//!   song a playlist holds twice plays from the place it was chosen.

use musiccraft_library::model::{Presence, Track};
use musiccraft_library::query::{self, Search, Sort};
use musiccraft_library::{Library, Playlist};
use serde::Serialize;

/// How many rows a page has when the request does not say.
pub(crate) const PAGE: usize = 500;
/// At most this many songs found by a search, or put in the queue.
const MAX_SONGS: usize = 2_000;

/// One row of a car's list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Node {
    pub id: String,
    /// Empty when the library does not know it: the app writes "Unknown album" or the like.
    pub title: String,
    pub subtitle: String,
    /// A song, that plays when chosen; otherwise a list, that opens.
    pub playable: bool,
}

/// A page of a list's rows, and how many rows the whole list has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Page {
    pub nodes: Vec<Node>,
    pub total: usize,
}

/// What a choice plays: songs in order and the one to start from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Queue {
    pub songs: Vec<String>,
    pub start: usize,
}

fn here(t: &&Track) -> bool {
    t.presence == Presence::Here
}

fn song_nodes(list: &str, songs: Vec<&Track>) -> Vec<Node> {
    songs
        .into_iter()
        .enumerate()
        .map(|(place, t)| Node {
            id: format!("{list}|{place}:{}", t.id),
            title: t.info.title.clone(),
            subtitle: t.info.artist.clone(),
            playable: true,
        })
        .collect()
}

/// The songs of a list, in the order it plays them; `None` when there is no such list.
fn songs_of<'a>(lib: &'a Library, list: &str) -> Option<Vec<&'a Track>> {
    let (kind, name) = list.split_once('/').unwrap_or((list, ""));
    let mut out: Vec<&Track> = match kind {
        "songs" => {
            let mut all: Vec<&Track> = lib.tracks().filter(here).collect();
            query::sort(&mut all, Sort::Artist, false);
            all
        }
        "album" => {
            let mut all: Vec<&Track> = lib.tracks().filter(|t| here(t) && t.album_key() == name).collect();
            query::sort(&mut all, Sort::Album, false);
            all
        }
        "playlist" => crate::session::playlist_songs(lib, lib.playlist(name)?),
        "search" => {
            let search = Search::new(name);
            let mut all: Vec<&Track> = lib.tracks().filter(|t| here(t) && search.matches(t)).collect();
            query::sort(&mut all, Sort::Artist, false);
            all.truncate(MAX_SONGS);
            all
        }
        _ => return None,
    };
    out.retain(here);
    Some(out)
}

fn playlist_has_songs(lib: &Library, p: &Playlist) -> bool {
    crate::session::playlist_songs(lib, p).iter().any(here)
}

/// The rows of a list, from `page * page_size`.
pub fn children(lib: &Library, parent: &str, page: usize, page_size: usize) -> Option<Page> {
    let all: Vec<Node> = match parent {
        "playlists" => lib
            .playlists()
            .iter()
            .filter(|p| playlist_has_songs(lib, p))
            .map(|p| Node {
                id: format!("playlist/{}", p.id),
                title: p.name.clone(),
                subtitle: String::new(),
                playable: false,
            })
            .collect(),
        "albums" => albums(lib, None),
        "artists" => {
            let mut names: Vec<String> =
                query::albums(lib.tracks().filter(here)).into_iter().map(|a| a.artist).collect();
            names.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b)));
            names.dedup();
            names
                .into_iter()
                .map(|n| Node { id: format!("artist/{n}"), title: n, subtitle: String::new(), playable: false })
                .collect()
        }
        _ => match parent.split_once('/') {
            Some(("artist", name)) => albums(lib, Some(name)),
            _ => song_nodes(parent, songs_of(lib, parent)?),
        },
    };
    let size = page_size.max(1);
    let total = all.len();
    let nodes = all.into_iter().skip(page.saturating_mul(size)).take(size).collect();
    Some(Page { nodes, total })
}

fn albums(lib: &Library, artist: Option<&str>) -> Vec<Node> {
    query::albums(lib.tracks().filter(here))
        .into_iter()
        .filter(|a| artist.is_none_or(|n| a.artist == n))
        .map(|a| {
            let subtitle = if artist.is_some() && a.year > 0 { a.year.to_string() } else { a.artist };
            Node { id: format!("album/{}", a.key), title: a.title, subtitle, playable: false }
        })
        .collect()
}

/// The songs a search finds, as rows that play the search's songs.
pub fn search(lib: &Library, text: &str) -> Vec<Node> {
    let list = format!("search/{}", text.trim());
    song_nodes(&list, songs_of(lib, &list).unwrap_or_default())
}

/// What choosing the song row `id` plays: the songs of its list, from that song.
pub fn queue(lib: &Library, id: &str) -> Option<Queue> {
    let (list, song) = id.rsplit_once('|')?;
    let (place, song) = song.split_once(':')?;
    let songs = songs_of(lib, list)?;
    // The place first; if the list changed since the row was shown, the song wherever it is now.
    let start = match place.parse::<usize>().ok().filter(|&i| songs.get(i).is_some_and(|t| t.id == song)) {
        Some(i) => i,
        None => songs.iter().position(|t| t.id == song)?,
    };
    cut(songs, start)
}

/// What a whole list plays, from its first song.
pub fn queue_list(lib: &Library, list: &str) -> Option<Queue> {
    cut(songs_of(lib, list)?, 0)
}

/// A long list is cut around the chosen song, so that it stays in the queue.
fn cut(songs: Vec<&Track>, start: usize) -> Option<Queue> {
    let from = start.saturating_sub(MAX_SONGS / 2);
    let songs: Vec<String> = songs.into_iter().skip(from).take(MAX_SONGS).map(|t| t.id.clone()).collect();
    if songs.is_empty() {
        return None;
    }
    Some(Queue { songs, start: start.saturating_sub(from) })
}
