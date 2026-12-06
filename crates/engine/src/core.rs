//! The engine: one value that holds everything and is driven by [`Engine::run`] and
//! [`Engine::tick`].

use crate::art::{Art, From as ArtFrom};
use crate::command::{Command, TagEdit};
use crate::exported::{self, Exported};
use crate::matching::Account;
use crate::pages::{Page, PageState, Pages, Via};
use crate::queue::{Place, Queue, Repeat, ShuffleMode};
use crate::remote::{self, Remote};
use crate::service::{SITES, Service};
use crate::settings::{ServerAccount, Settings, device_name};
use musiccraft_library::import::Report;
use musiccraft_library::model::{Info, Link, Presence};
use musiccraft_library::query::{self, Search};
use musiccraft_library::scan::{self, Cache, Kept, Progress, ScanResult};
use musiccraft_library::smart::Rules;
use musiccraft_library::{Item, Library, Meta, Source, Track, m3u, now_ms, tags};
use musiccraft_player::{Input, Player, Status};
use musiccraft_services::soloist::{self, Soloist};
use musiccraft_services::spotify::{self, Hosts, Spotify};
use musiccraft_services::subsonic::Server;
use musiccraft_services::{Entry, radio, secrets};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const SAVE_AFTER: Duration = Duration::from_millis(1500);
const LOOK_EVERY: Duration = Duration::from_secs(5);
const SCAN_EVERY: Duration = Duration::from_secs(900);
/// Folders added without copying, at most.
const MOST_FOLDERS: usize = 64;
/// The next song is made ready this long before the current one ends.
const PRELOAD_MS: u64 = 8_000;
/// An endless mix adds songs when fewer than this are waiting…
const MIX_LOW: usize = 5;
/// …this many at a time…
const MIX_MORE: usize = 10;
/// …and none of the songs played this many songs ago or less, while others are left.
const MIX_RECENT: usize = 50;
const SIGN_IN_WAIT: Duration = Duration::from_secs(300);
/// A song that was not found is looked for again after this long.
const FORGET_MS: u64 = 30 * 24 * 3600 * 1000;
/// Between two searches of a long list, so the service is not pressed.
const SEARCH_PACE: Duration = Duration::from_millis(350);
/// How many songs in a row are passed over because they cannot be played.
const MAX_PASSED: usize = 20;

/// Says how many files an addition could not take in; `Engine::not_added` lists them.
pub const NOT_ADDED: &str = "Files not added: {}";
/// The same for an exported library, whose songs are added without the files.
pub const NOT_COPIED: &str = "Files not copied, whose songs were added without them: {}";

/// Says that the output chosen is not connected, so the default one plays.
pub const STANDING_IN: &str = "Not connected, so the default output plays: {}";
/// The longest output name taken.
const MOST_OUTPUT_NAME: usize = 512;

/// Why a file far shorter than its song cannot be played.
pub const DAMAGED: &str = "the file is damaged: it is much shorter than the song";
const MAX_LIST: u64 = 64 * 1024 * 1024;
const SOLOIST_KEY: &str = "soloist-key";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NowStatus {
    #[default]
    Stopped,
    Loading,
    Playing,
    Paused,
    /// Opened in the service's own app, where MusicCraft cannot follow it.
    Elsewhere,
    Failed,
}

/// What is playing.
#[derive(Debug, Clone, Default)]
pub struct Now {
    pub item: Option<Item>,
    pub meta: Meta,
    pub status: NowStatus,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub live: bool,
    /// The service it plays from, when it is not a file.
    pub via: String,
    pub stream_title: String,
    pub error: String,
    /// While loading: the song waits, paused, once it is open.
    pub opens_paused: bool,
}

impl Now {
    /// Playing, or about to: what Play/Pause would pause.
    pub fn running(&self) -> bool {
        match self.status {
            NowStatus::Playing => true,
            NowStatus::Loading => !self.opens_paused,
            _ => false,
        }
    }
}

/// A message for the person. `error` ones stay until dismissed.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub text: String,
    /// What the text's `{}` stands for.
    pub detail: String,
    pub error: bool,
    /// What the detail is about, such as a song's title, shown before it; never translated.
    pub subject: String,
}

impl Notice {
    /// What stands for the text's `{}`: the subject, then `detail`, which may be translated.
    pub fn detail_with(&self, detail: &str) -> String {
        if self.subject.is_empty() { detail.to_owned() } else { format!("{}: {detail}", self.subject) }
    }

    /// The notice in English.
    pub fn english(&self) -> String {
        self.text.replacen("{}", &self.detail_with(&self.detail), 1)
    }
}

enum Event {
    Scan(Option<ScanResult>),
    Import(Report),
    Resolved(u64, Result<String, String>),
    SignedIn(String, Result<(Arc<Spotify>, String), String>),
    ServerChecked(ServerAccount, String, Result<(), String>),
    ExportedRead(PathBuf, Result<Exported, String>),
    Exported(Box<Taken>),
    /// What a song is on a service, or nothing when it is not there.
    Found {
        id: String,
        service: String,
        result: Result<Option<Entry>, String>,
    },
    /// A search of the whole library ended, with the reason when it stopped early.
    FoundAll(Option<String>),
}

/// An exported library whose files are in place, waiting to be put in the catalogue.
struct Taken {
    exported: Exported,
    /// Where each song's file is below the music folder, by the song's number.
    places: HashMap<u64, String>,
    copied: usize,
    /// Files that could not be copied, with the reason.
    failed: Vec<(PathBuf, String)>,
}

/// A song's file is in the music folder, at `to`; `new` when it was copied now.
fn took(copied: &mut usize, places: &mut HashMap<u64, String>, music: &Path, number: u64, (to, new): (PathBuf, bool)) {
    *copied += usize::from(new);
    if let Some(rel) = musiccraft_library::import::below(music, &to) {
        places.insert(number, rel);
    }
}

/// What an exported library holds, for the person to see before it is taken in.
#[derive(Debug, Clone, PartialEq)]
pub struct Incoming {
    pub path: PathBuf,
    pub songs: usize,
    pub files: usize,
    pub bytes: u64,
    pub playlists: usize,
    pub others: usize,
}

/// How a library song or a service's song is played now.
enum Way {
    /// On this computer, or on a Spotify device.
    Play(Item),
    /// The service in use has to be asked first.
    Search(Service),
    /// In the service's own app.
    Open(String, &'static str),
}

struct Playing {
    /// What the person chose.
    item: Item,
    /// What is played for it: the item itself, or the same song on a service.
    play: Item,
    /// Opened elsewhere, with the service's name.
    elsewhere: Option<&'static str>,
    meta: Meta,
    remote: bool,
    /// The player's number for it; 0 before it is known.
    number: u64,
    counted: bool,
    /// Shown but not opened yet; playing starts it.
    held: bool,
    /// The queue came to it by itself, so a failure passes on to the next song.
    auto: bool,
}

pub struct Engine {
    dir: PathBuf,
    pub settings: Settings,
    lib: Option<Library>,
    player: Player,
    pub queue: Queue,
    playing: Option<Playing>,
    /// The player's number, the queue's item and what is played for it.
    preloaded: Option<(u64, Item, Item)>,
    /// The smart playlist an endless mix keeps adding songs from.
    mix: Option<String>,
    /// The songs that started last, oldest first, at most `MIX_RECENT`: what an endless mix keeps
    /// back, whatever the person did to the queue.
    played: Vec<Item>,
    /// Library revision, queue length and position, and the minute, when the mix last found
    /// nothing to add: rules on days since added or played change their answer with time alone.
    mix_tried: Option<(u64, usize, usize, u64)>,
    /// The song to start when its search ends, and whether the queue came to it by itself.
    waiting: Option<(String, String, bool)>,
    searching: HashSet<(String, String)>,
    find: Option<Arc<Progress>>,
    find_total: usize,
    passed: usize,
    /// Pages to open in the browser or in the service's app.
    pub to_open: Vec<String>,
    remote: Option<Remote>,
    spotify: Option<Arc<Spotify>>,
    spotify_looked: bool,
    pub spotify_name: String,
    /// The sign-in page, while the browser is expected back.
    pub sign_in_page: Option<String>,
    soloist: Option<Soloist>,
    servers: HashMap<String, Option<Server>>,
    pub pages: Pages,
    pub art: Art,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    scan: Option<Arc<Progress>>,
    scan_again: bool,
    /// A folder was added without copying: the scan that follows says how many songs it brought.
    announce: bool,
    import: Option<Arc<Progress>>,
    import_total: usize,
    reading: bool,
    /// An exported library that was read, until it is shown.
    pub incoming: Option<Incoming>,
    taken: Option<Box<Taken>>,
    checking: usize,
    resolving: u64,
    /// Whether the station being looked up waits, paused, once found.
    resolving_paused: bool,
    pub notices: Vec<Notice>,
    dirty_since: Option<Instant>,
    looked: Instant,
    scanned: Instant,
    /// Files the last scan could not read.
    pub unreadable: Vec<(String, String)>,
    /// The files the last addition could not take in, with the reason.
    pub not_added: Vec<(PathBuf, String)>,
    /// The player was last seen standing in the default output for the one chosen.
    fallback_said: bool,
    /// The sound outputs, read at most every few seconds, since the system can be slow to list them.
    outputs: Option<(Instant, Vec<musiccraft_player::Output>)>,
    /// Test libraries read nothing from the credential store.
    use_secrets: bool,
    /// Takes the files that a second start hands to this window.
    listener: Option<crate::handoff::Listener>,
    /// Files were handed to this window: it comes to the front.
    pub raise: bool,
}

fn data(v: impl serde::Serialize) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// A picture looked at large.
pub enum Large {
    Ready(Arc<crate::art::Picture>),
    /// Read in the background; the window draws again when it arrives.
    Reading,
    /// Gone, damaged, or too large to read.
    Unreadable,
}

impl Engine {
    /// `dir` is this computer's data folder.
    pub fn new(dir: &Path) -> Engine {
        let settings = Settings::load(dir);
        Self::with(dir, settings, true)
    }

    /// An engine for a demonstration: nothing of the person's is read or changed.
    pub fn isolated(dir: &Path, library: Option<PathBuf>) -> Engine {
        let settings = Settings { library, ..Settings::default() };
        Self::with(dir, settings, false)
    }

    /// An engine for an agent: no account, no stored password and no setting of the person's, but,
    /// unlike a demonstration, the same computer id each time, kept in `dir`.
    pub fn confined(dir: &Path, library: &Path) -> Result<Engine, String> {
        let device = Settings::load(dir).device;
        let settings = Settings { device, library: Some(library.to_owned()), ..Settings::default() };
        settings.save(dir)?;
        Ok(Self::with(dir, settings, false))
    }

    fn with(dir: &Path, settings: Settings, use_secrets: bool) -> Engine {
        let (tx, rx) = channel();
        let player = Player::new();
        player.set_volume(f32::from(settings.volume.min(100)) / 100.0);
        player.set_even(settings.even_volume);
        player.set_output(settings.output.clone());
        let mut e = Engine {
            dir: dir.to_owned(),
            queue: Queue::new(settings.shuffle_mode(), settings.repeat),
            settings,
            lib: None,
            player,
            playing: None,
            preloaded: None,
            mix: None,
            played: Vec::new(),
            mix_tried: None,
            waiting: None,
            searching: HashSet::new(),
            find: None,
            find_total: 0,
            passed: 0,
            to_open: Vec::new(),
            remote: None,
            spotify: None,
            spotify_looked: false,
            spotify_name: String::new(),
            sign_in_page: None,
            soloist: None,
            servers: HashMap::new(),
            pages: Pages::default(),
            art: Art::default(),
            tx,
            rx,
            scan: None,
            scan_again: false,
            announce: false,
            import: None,
            import_total: 0,
            reading: false,
            incoming: None,
            taken: None,
            checking: 0,
            resolving: 0,
            resolving_paused: false,
            notices: Vec::new(),
            dirty_since: None,
            looked: Instant::now(),
            scanned: Instant::now(),
            unreadable: Vec::new(),
            not_added: Vec::new(),
            fallback_said: false,
            outputs: None,
            use_secrets,
            listener: None,
            raise: false,
        };
        if let Some(path) = e.settings.library.clone()
            && let Err(err) = e.open_library(&path)
        {
            e.error("The library could not be opened: {}", &err);
        }
        e
    }

    /// Lets a second start of the program hand its files to this window.
    pub fn listen_for_files(&mut self) {
        self.listener = Some(crate::handoff::Listener::new(&self.dir));
    }

    /// This computer's data folder.
    pub fn data_dir(&self) -> &Path {
        &self.dir
    }

    pub fn error(&mut self, text: &str, detail: &str) {
        self.notice(text, detail, true);
    }

    fn notice(&mut self, text: &str, detail: &str, error: bool) {
        self.say(Notice { text: text.to_owned(), detail: detail.to_owned(), error, subject: String::new() });
    }

    /// The sound outputs of this computer, read again when the list is a few seconds old.
    pub fn outputs(&mut self) -> &[musiccraft_player::Output] {
        let stale = self.outputs.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(3));
        if stale {
            self.outputs = Some((Instant::now(), musiccraft_player::outputs()));
        }
        self.outputs.as_ref().map_or(&[], |(_, list)| list.as_slice())
    }

    /// Plays on another output, carrying on with the song where it was.
    fn set_output(&mut self, name: Option<String>) -> Result<(), String> {
        let name = name.map(|n| n.trim().to_owned()).filter(|n| !n.is_empty());
        if name.as_ref().is_some_and(|n| n.len() > MOST_OUTPUT_NAME) {
            return Err("the output's name is too long".to_owned());
        }
        if name == self.settings.output {
            return Ok(());
        }
        // The next song may have just taken over from the one the engine knows: catch up first.
        self.follow_playback();
        let mut s = self.player.state();
        if self.preloaded.as_ref().is_some_and(|(n, _, _)| *n == s.current) {
            self.follow_playback();
            s = self.player.state();
        }
        // What is playing goes on at the new output: its input is made ready first, so that a song
        // that can no longer be opened goes on where it is, and the output stays as it was.
        let mut reload = None;
        if let Some(p) = &self.playing
            && !(p.remote || p.held || p.elsewhere.is_some() || p.number == 0 || s.current != p.number)
        {
            let paused = match s.status {
                Status::Playing => Some(false),
                Status::Loading => Some(s.opens_paused),
                Status::Paused => Some(true),
                Status::Stopped | Status::Ended | Status::Failed => None,
            };
            if let Some(paused) = paused {
                let play = p.play.clone();
                // A station's playlist file is read again for its stream.
                let station = play.source == Source::Radio && radio::is_playlist(&play.id);
                reload =
                    Some(if station { (None, play.id, paused) } else { (Some(self.input(&play)?), play.id, paused) });
            }
        }
        self.player.set_output(name.clone());
        self.change_settings(|st| st.output = name);
        self.fallback_said = false;
        if reload.is_some() {
            // The song made ready ahead went with the old output.
            self.preloaded = None;
        }
        match reload {
            Some((Some(input), _, paused)) => {
                let n = self.player.load(input, Some(tags::leveling), s.position, paused);
                if let Some(p) = &mut self.playing {
                    p.number = n;
                }
            }
            Some((None, url, paused)) => {
                self.player.stop();
                self.resolve(url, paused);
            }
            None => {}
        }
        Ok(())
    }

    /// Keeps the files an addition left out, and lets go of the notices about an earlier list.
    fn set_not_added(&mut self, files: Vec<(PathBuf, String)>) {
        self.notices.retain(|n| !(n.error && [NOT_ADDED, NOT_COPIED].contains(&n.text.as_str())));
        self.not_added = files;
    }

    /// The first error said, in English, with every file an addition left out when it is about
    /// them: for the command line and agents, which have no list to open.
    pub fn failure(&self) -> Option<String> {
        let errors: Vec<&Notice> = self.notices.iter().filter(|n| n.error).collect();
        let mut text = errors.iter().map(|n| n.english()).collect::<Vec<_>>().join("\n");
        if text.is_empty() {
            return None;
        }
        if errors.iter().any(|n| [NOT_ADDED, NOT_COPIED].contains(&n.text.as_str())) {
            for (path, why) in &self.not_added {
                text.push_str(&format!("\n{}: {why}", path.display()));
            }
        }
        Some(text)
    }

    fn say(&mut self, n: Notice) {
        if self.notices.last() != Some(&n) {
            self.notices.push(n);
        }
        let extra = self.notices.len().saturating_sub(5);
        self.notices.drain(..extra);
    }

    pub fn library(&self) -> Option<&Library> {
        self.lib.as_ref()
    }

    fn lib_mut(&mut self) -> Result<&mut Library, String> {
        self.lib.as_mut().ok_or_else(|| "no library is open".to_owned())
    }

    fn open_library(&mut self, path: &Path) -> Result<(), String> {
        self.save_now();
        let key: String = path.to_string_lossy().chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect();
        let keep: String = key.chars().rev().take(80).collect::<Vec<_>>().into_iter().rev().collect();
        let local = self.dir.join("libraries").join(keep);
        let lib = Library::open(path, &local, &self.settings.device, &device_name()).map_err(text)?;
        // Another library has other playlists.
        self.mix = None;
        self.lib = Some(lib);
        self.settings.library = Some(path.to_owned());
        self.save_settings();
        self.start_scan();
        Ok(())
    }

    fn cache_path(&self) -> PathBuf {
        self.dir.join("scan-cache.json")
    }

    fn save_settings(&mut self) {
        if !self.use_secrets {
            return;
        }
        if let Err(e) = self.settings.save(&self.dir) {
            self.error("The settings could not be saved: {}", &e);
        }
    }

    /// Changes a setting of this computer and saves it.
    pub fn change_settings(&mut self, change: impl FnOnce(&mut Settings)) {
        change(&mut self.settings);
        self.save_settings();
    }

    /// Writes unsaved changes at once; for closing.
    /// The window closes: a later start no longer hands its files here.
    pub fn stop_listening(&mut self) {
        if let Some(l) = self.listener.take() {
            l.close();
        }
    }

    pub fn save_now(&mut self) {
        self.dirty_since = None;
        if let Some(lib) = &mut self.lib
            && let Err(e) = lib.save()
        {
            self.error("The library could not be saved: {}", &e.to_string());
        }
    }

    // ---- background work ----

    fn start_scan(&mut self) {
        let Some(lib) = &self.lib else { return };
        if self.scan.is_some() {
            self.scan_again = true;
            return;
        }
        let progress = Arc::new(Progress::default());
        let (music, known, tx, p, cache) =
            (lib.music_dir(), lib.known(), self.tx.clone(), progress.clone(), self.cache_path());
        let (folders, kept) = (self.settings.folders.clone(), lib.kept_path());
        let started = crate::spawn("scan", move || {
            let cache: Cache =
                std::fs::read(cache).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            let mut result = scan::run(&music, &known, &cache, &p);
            if let Some(r) = &mut result
                && !folders.is_empty()
            {
                let kept: Kept =
                    std::fs::read(kept).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
                let (found, failed, carried) = scan::outside(&folders, &kept, &p);
                r.outside = found;
                r.carried = carried;
                r.failed.extend(failed);
            }
            tx.send(Event::Scan(result)).ok();
        });
        self.scanned = Instant::now();
        match started {
            Ok(()) => self.scan = Some(progress),
            Err(e) => self.error("The music folder could not be read: {}", &e),
        }
    }

    /// Files found and read by the scan under way.
    pub fn scan_progress(&self) -> Option<(usize, usize)> {
        self.scan.as_ref().map(|p| (p.found.load(Ordering::Relaxed), p.read.load(Ordering::Relaxed)))
    }

    /// Files copied, of how many, by the import under way.
    pub fn import_progress(&self) -> Option<(usize, usize)> {
        self.import.as_ref().map(|p| {
            let total = if self.import_total > 0 { self.import_total } else { p.found.load(Ordering::Relaxed) };
            (p.read.load(Ordering::Relaxed), total)
        })
    }

    /// Whether something runs in the background.
    pub fn is_busy(&self) -> bool {
        self.scan.is_some()
            || self.import.is_some()
            || self.checking > 0
            || self.reading
            || !self.searching.is_empty()
            || self.find.is_some()
            || self.sign_in_page.is_some()
            || self.resolving > 0
            || self.pages.is_busy()
            || self.art.is_busy()
    }

    fn event(&mut self, e: Event) {
        match e {
            Event::Scan(result) => {
                self.scan = None;
                let cache_path = self.cache_path();
                let mut brought = None;
                match (result, &mut self.lib) {
                    (Some(mut r), Some(lib)) => {
                        self.unreadable = std::mem::take(&mut r.failed);
                        let cache = std::mem::take(&mut r.cache);
                        let outside = std::mem::take(&mut r.outside);
                        let carried = std::mem::take(&mut r.carried);
                        lib.apply_scan(r);
                        let (added, ids) = lib.apply_outside(&outside);
                        brought = Some(added);
                        if let Ok(bytes) = serde_json::to_vec(&cache) {
                            // Without the cache the next scan only reads more.
                            craft_atomic::atomic_write(&cache_path, &bytes).ok();
                        }
                        if let Ok(bytes) = serde_json::to_vec(&Kept::new(&outside, &ids, carried)) {
                            craft_atomic::atomic_write(&lib.kept_path(), &bytes).ok();
                        }
                    }
                    (None, Some(_)) => self.error("The music folder could not be read: {}", ""),
                    _ => {}
                }
                // Said once the scan that saw the new folder is done.
                if let Some(added) = brought.filter(|_| self.announce && !self.scan_again) {
                    self.announce = false;
                    self.notice("Songs added from the folder: {}", &added.to_string(), false);
                }
                if std::mem::take(&mut self.scan_again) {
                    self.start_scan();
                } else if let Some(t) = self.taken.take() {
                    self.catalogue(*t);
                }
            }
            Event::Import(r) => {
                self.import = None;
                self.set_not_added(Vec::new());
                if r.found == 0 && !r.stopped && r.failed.is_empty() {
                    self.error("Some files could not be added: {}", "no music files were found there");
                    return;
                }
                let detail = format!("{} / {}", r.copied, r.duplicates);
                self.notice("Songs added / already there: {}", &detail, false);
                // Said last, so that it is the one in view.
                self.set_not_added(r.failed);
                if !self.not_added.is_empty() {
                    self.error(NOT_ADDED, &self.not_added.len().to_string());
                }
                self.start_scan();
            }
            Event::ExportedRead(path, result) => {
                self.reading = false;
                match result {
                    Ok(e) => {
                        let files = e.songs.iter().filter_map(|s| s.file.as_ref());
                        let bytes = files.filter_map(|f| std::fs::metadata(f).ok()).map(|m| m.len()).sum();
                        self.incoming = Some(Incoming {
                            path,
                            songs: e.songs.len(),
                            files: e.songs.iter().filter(|s| s.file.is_some()).count(),
                            bytes,
                            playlists: e.lists.len(),
                            others: e.others,
                        });
                    }
                    Err(e) => self.error("The library file could not be read: {}", &e),
                }
            }
            Event::Exported(taken) => {
                self.import = None;
                // The files are read first, so that each song finds its own.
                self.taken = Some(taken);
                self.start_scan();
            }
            Event::Resolved(token, url) => {
                if self.resolving != token {
                    return;
                }
                self.resolving = 0;
                match url {
                    Ok(url) => {
                        let paused = self.resolving_paused;
                        let n = self.player.load(Input::Url { url, live: true }, None, Duration::ZERO, paused);
                        if let Some(p) = &mut self.playing {
                            p.number = n;
                        }
                    }
                    Err(e) => {
                        self.playing = None;
                        self.error("The station cannot be played: {}", &e);
                    }
                }
            }
            Event::SignedIn(client_id, result) => {
                self.sign_in_page = None;
                match result {
                    Ok((account, name)) => {
                        self.settings.spotify_client_id = client_id;
                        self.save_settings();
                        self.spotify = Some(account);
                        self.spotify_looked = true;
                        self.spotify_name = name;
                        self.remote = None;
                        self.pages.clear();
                        self.notice("Signed in to Spotify.", "", false);
                    }
                    Err(e) => self.error("The Spotify sign-in did not work: {}", &e),
                }
            }
            Event::Found { id, service, result } => self.found(&id, &service, result),
            Event::FoundAll(stopped) => {
                self.find = None;
                match stopped {
                    Some(why) => self.error("The search of the library stopped: {}", &why),
                    None => self.notice("The search of the library is complete.", "", false),
                }
            }
            Event::ServerChecked(account, password, result) => {
                self.checking = self.checking.saturating_sub(1);
                let kept = result.and_then(|()| secrets::set(&account.secret(), &password).map_err(text));
                match kept {
                    Ok(()) => {
                        self.servers.clear();
                        self.settings.servers.retain(|s| s.name != account.name);
                        self.notice("The server was added: {}", &account.name, false);
                        self.settings.servers.push(account);
                        self.save_settings();
                    }
                    Err(e) => self.error("The server could not be added: {}", &e),
                }
            }
        }
    }

    /// Does what is due. Call it a few times a second.
    pub fn tick(&mut self) {
        while let Ok(e) = self.rx.try_recv() {
            self.event(e);
        }
        self.top_up();
        self.follow_playback();
        let handed = self.listener.as_mut().map(crate::handoff::Listener::take).unwrap_or_default();
        if !handed.is_empty() {
            self.raise = true;
            if let Err(e) = self.run(Command::PlayFiles { paths: handed }) {
                self.error("{}", &e);
            }
        }
        if let Some(s) = &mut self.soloist
            && let Some(why) = s.ended()
        {
            self.soloist = None;
            self.error("{}", &why);
        }
        if self.looked.elapsed() > LOOK_EVERY {
            self.looked = Instant::now();
            let changed = self.lib.as_mut().is_some_and(Library::refresh);
            if changed || self.scanned.elapsed() > SCAN_EVERY {
                self.start_scan();
            }
        }
        if self.lib.as_ref().is_some_and(Library::is_dirty) {
            let since = *self.dirty_since.get_or_insert_with(Instant::now);
            if since.elapsed() > SAVE_AFTER {
                self.save_now();
            }
        }
    }

    /// Ticks until the background work is done; for the command line.
    pub fn settle(&mut self, limit: Duration) {
        let until = Instant::now() + limit;
        loop {
            self.tick();
            if !self.is_busy() || Instant::now() > until {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.save_now();
    }

    // ---- services ----

    pub fn server(&mut self, name: &str) -> Option<Server> {
        if !self.servers.contains_key(name) {
            if !self.use_secrets {
                return None;
            }
            let account = self.settings.servers.iter().find(|s| s.name == name)?.clone();
            let server =
                secrets::get(&account.secret()).and_then(|p| Server::new(&account.url, &account.user, &p).ok());
            self.servers.insert(name.to_owned(), server);
        }
        self.servers.get(name).cloned().flatten()
    }

    pub fn spotify(&mut self) -> Option<Arc<Spotify>> {
        if !self.spotify_looked && self.use_secrets {
            self.spotify_looked = true;
            self.spotify = Spotify::stored(&self.settings.spotify_client_id).map(Arc::new);
        }
        self.spotify.clone()
    }

    /// Uses a server without keeping its password; for a script or a test.
    pub fn use_server(&mut self, name: &str, server: Server) {
        self.settings.servers.push(ServerAccount {
            name: name.to_owned(),
            url: server.url.clone(),
            user: server.user.clone(),
        });
        self.servers.insert(name.to_owned(), Some(server));
    }

    /// The service songs without a file play from: the one chosen, while its account is there;
    /// with none chosen, the only personal server. Others are used only when chosen.
    pub fn active(&self) -> Option<Service> {
        let known = |name: &str| self.settings.servers.iter().any(|s| s.name == name);
        match Service::from_key(&self.settings.active_service) {
            Some(Service::Server(name)) if !known(&name) => {}
            Some(Service::Spotify) if self.spotify_looked && self.spotify.is_none() => {}
            Some(s) => return Some(s),
            None => {}
        }
        match self.settings.servers.as_slice() {
            [only] => Some(Service::Server(only.name.clone())),
            _ => None,
        }
    }

    /// The services that can be chosen.
    pub fn choices(&mut self) -> Vec<Service> {
        let mut out: Vec<Service> = self.settings.servers.iter().map(|s| Service::Server(s.name.clone())).collect();
        if self.spotify().is_some() {
            out.push(Service::Spotify);
        }
        out.extend(SITES.into_iter().map(Service::Open));
        out
    }

    /// Songs without a file here, how many of them the service in use has, and how many it was
    /// asked for in vain.
    pub fn coverage(&self) -> (usize, usize, usize) {
        let key = self.active().map(|s| s.key()).unwrap_or_default();
        let (mut all, mut there, mut not) = (0, 0, 0);
        for t in self.lib.iter().flat_map(Library::tracks).filter(|t| t.presence.needs_service()) {
            all += 1;
            match t.links.get(&key) {
                Some(l) if l.id.is_empty() => not += 1,
                Some(_) => there += 1,
                None => {}
            }
        }
        (all, there, not)
    }

    fn account(&mut self, service: &Service) -> Option<Account> {
        match service {
            Service::Server(name) => self.server(name).map(Account::Server),
            Service::Spotify => self.spotify().map(Account::Spotify),
            Service::Open(_) => None,
        }
    }

    /// Covers being looked up on the web: albums waiting, found and not found.
    pub fn cover_progress(&self) -> Option<crate::art::WebProgress> {
        self.art.web_progress()
    }

    /// Files searched, of how many, by the search of the library under way.
    pub fn find_progress(&self) -> Option<(usize, usize)> {
        self.find.as_ref().map(|p| (p.read.load(Ordering::Relaxed), self.find_total))
    }

    /// Asks a service for a song in the background.
    fn search(&mut self, id: &str, service: &Service) {
        let key = service.key();
        if self.searching.contains(&(id.to_owned(), key.clone())) {
            return;
        }
        let Some(want) = self.lib.as_ref().and_then(|l| l.track(id)).map(|t| t.info.clone()) else { return };
        let Some(account) = self.account(service) else {
            let detail = service.name();
            self.found(id, &key, Err(format!("{detail}: not signed in")));
            return;
        };
        let (tx, song, service) = (self.tx.clone(), id.to_owned(), key.clone());
        let started = crate::spawn("find", move || {
            let result = account.find(&want).map_err(text);
            tx.send(Event::Found { id: song, service, result }).ok();
        });
        match started {
            Ok(()) => {
                self.searching.insert((id.to_owned(), key));
            }
            Err(e) => self.found(id, &key, Err(e)),
        }
    }

    /// Takes in what a service answered, and starts the song if it was waited for.
    fn found(&mut self, id: &str, service: &str, result: Result<Option<Entry>, String>) {
        self.searching.remove(&(id.to_owned(), service.to_owned()));
        let wanted = self.waiting.take_if(|w| w.0 == id && w.1 == service);
        let failed = match result {
            Ok(entry) => {
                let there = entry.is_some();
                if let Some(lib) = &mut self.lib {
                    let link = match entry {
                        Some(e) => link_to(service, &e),
                        None => Link { at: now_ms(), ..Link::default() },
                    };
                    let old = lib.track(id).and_then(|t| t.links.get(service)).cloned();
                    // A match the person made while the service was asked stays.
                    if !old.is_some_and(|l| l.chosen) {
                        // The song may have left the library meanwhile.
                        lib.set_link(id, service, &link).ok();
                    }
                    if let Some(t) = lib.track(id) {
                        self.art.forget(&format!("album:{}", t.album_key()));
                        self.art.forget(&format!("track:{id}"));
                    }
                }
                if there { None } else { Some("the service in use does not have it".to_owned()) }
            }
            Err(e) => Some(e),
        };
        if let Some((_, _, auto)) = wanted {
            match failed {
                None => self.begin(auto),
                Some(why) => self.unplayable(&why, auto),
            }
        }
    }

    fn find_all(&mut self) -> Result<Value, String> {
        if self.find.is_some() {
            return Err("the library is already being searched for".to_owned());
        }
        let service = self.active().ok_or("no streaming service is chosen")?;
        let account =
            self.account(&service).ok_or("this service opens songs in its own app, so there is nothing to look for")?;
        let key = service.key();
        let lib = self.lib.as_ref().ok_or("no library is open")?;
        let songs: Vec<(String, Info)> = lib
            .tracks()
            .filter(|t| t.presence.needs_service() && fresh_link(t, &key).is_none())
            .map(|t| (t.id.clone(), t.info.clone()))
            .collect();
        let n = songs.len();
        if n == 0 {
            return Ok(json!({ "songs": 0 }));
        }
        let progress = Arc::new(Progress::default());
        let (tx, p) = (self.tx.clone(), progress.clone());
        crate::spawn("find-all", move || {
            let mut stopped = None;
            for (id, want) in songs {
                if p.stop.load(Ordering::Relaxed) {
                    break;
                }
                match account.find(&want) {
                    Ok(entry) => {
                        tx.send(Event::Found { id, service: key.clone(), result: Ok(entry) }).ok();
                    }
                    Err(e) => {
                        stopped = Some(e.to_string());
                        break;
                    }
                }
                p.read.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(SEARCH_PACE);
            }
            tx.send(Event::FoundAll(stopped)).ok();
        })?;
        self.find = Some(progress);
        self.find_total = n;
        Ok(json!({ "songs": n }))
    }

    /// Puts songs of services in the library. Other items are left as they are. Gives back the
    /// items, with library songs in place of services' ones, and how many songs are new.
    fn keep(&mut self, items: Vec<Item>) -> Result<(Vec<Item>, usize), String> {
        if items.iter().any(|i| i.source == Source::File) {
            return Err("a file outside the library cannot be kept: add it to the library first".to_owned());
        }
        let mut songs = Vec::new();
        for i in &items {
            if let (Some(key), Some(m)) = (i.source.key(), &i.meta) {
                let info = Info {
                    title: m.title.clone(),
                    artist: m.artist.clone(),
                    album: m.album.clone(),
                    duration_ms: m.duration_ms,
                    isrc: m.isrc.clone(),
                    year: m.year,
                    track: m.track,
                    ..Info::default()
                };
                let e = Entry { id: i.id.clone(), art: m.art.clone(), ..Entry::default() };
                let link = link_to(&key, &e);
                songs.push((info, Some((key, link))));
            }
        }
        if songs.is_empty() {
            return Ok((items, 0));
        }
        let (ids, added) = self.lib_mut()?.add_songs(songs);
        let mut ids = ids.into_iter();
        let kept = items
            .into_iter()
            .map(|i| {
                let kept = i.source.key().is_some() && i.meta.is_some();
                if kept { ids.next().map_or(i, |id| Item::local(&id)) } else { i }
            })
            .collect();
        Ok((kept, added))
    }

    pub fn soloist_runs(&self) -> bool {
        self.soloist.is_some()
    }

    /// The name this computer has on Spotify while Soloist runs.
    pub fn soloist_name() -> String {
        format!("MusicCraft ({})", device_name())
    }

    /// A list from a service.
    pub fn page(&mut self, page: &Page) -> PageState {
        let via = match page {
            Page::ServerAlbums(a, _)
            | Page::ServerAlbum(a, _)
            | Page::ServerPlaylists(a)
            | Page::ServerPlaylist(a, _)
            | Page::ServerSearch(a, _) => self.server(a).map(Via::Server),
            Page::Radio(_) => Some(Via::Nothing),
            _ => self.spotify().map(Via::Spotify),
        };
        self.pages.get(page, || via)
    }

    /// The name under which a picture is kept, for an item.
    pub fn art_key(&self, item: &Item, meta: &Meta) -> String {
        match &item.source {
            Source::Local => match self.lib.as_ref().and_then(|l| l.track(&item.id)) {
                Some(t) if !t.info.album.is_empty() => format!("album:{}", t.album_key()),
                _ => format!("track:{}", item.id),
            },
            Source::Server { account } => format!("server:{account}:{}", meta.art),
            Source::Spotify => meta.art.clone(),
            Source::Radio => String::new(),
            Source::File => format!("file:{}", item.id),
        }
    }

    /// The picture of an item, when it is there.
    pub fn picture(&mut self, item: &Item, meta: &Meta) -> Option<Arc<crate::art::Picture>> {
        let key = self.art_key(item, meta);
        if key.is_empty() {
            return None;
        }
        let mut from_service = None;
        let server = match &item.source {
            Source::Server { account } if !meta.art.is_empty() => self.server(account),
            Source::Local => {
                // A song without a file takes its picture from a personal server that has it.
                let links = self.lib.as_ref().and_then(|l| l.track(&item.id)).map(|t| t.links.clone());
                let names: Vec<(String, String)> = links
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|(_, l)| !l.art.is_empty())
                    .filter_map(|(k, l)| Some((k.strip_prefix("server:")?.to_owned(), l.art)))
                    .collect();
                from_service = names.into_iter().find_map(|(n, art)| Some((self.server(&n)?, art)));
                None
            }
            _ => None,
        };
        // While a song plays on Spotify, its picture is shown as the service gives it.
        if let Some(p) = &self.playing
            && p.remote
            && p.item == *item
            && p.item.source == Source::Local
            && let Some(art) = self.remote.as_ref().map(|r| r.state().art).filter(|a| !a.is_empty())
            && let Some(picture) = self.art.get(&art, || Some(ArtFrom::Web(art.clone())))
        {
            return Some(picture);
        }
        let lib = self.lib.as_ref();
        let web = self.settings.web_covers.then(|| self.dir.clone());
        self.art.get(&key, || match &item.source {
            Source::Local => {
                let lib = lib?;
                let t = lib.track(&item.id)?;
                // Any song of the album that is here will do.
                let here = |t: &Track| t.presence == Presence::Here;
                let from = if here(t) {
                    Some(t)
                } else {
                    let album = t.album_key();
                    lib.tracks().find(|o| here(o) && o.album_key() == album)
                };
                let served = from_service.is_some();
                match (from, from_service) {
                    (Some(t), _) => {
                        let file = lib.file(&t.id)?;
                        Some(match web {
                            // Not when a personal server has the album's picture.
                            Some(dir) if !t.info.album.is_empty() && !served => {
                                ArtFrom::Album(Some(file), lookup(t, dir))
                            }
                            _ => ArtFrom::File(file),
                        })
                    }
                    (None, Some((s, art))) => Some(ArtFrom::Server(s, art)),
                    // No file of the album here and no server with its picture: its names are
                    // enough to look it up.
                    (None, None) => match web {
                        Some(dir) if !t.info.album.is_empty() => Some(ArtFrom::Album(None, lookup(t, dir))),
                        _ => None,
                    },
                }
            }
            Source::Server { .. } => Some(ArtFrom::Server(server?, meta.art.clone())),
            Source::Spotify if !meta.art.is_empty() => Some(ArtFrom::Web(meta.art.clone())),
            Source::File => Some(ArtFrom::File(PathBuf::from(&item.id))),
            _ => None,
        })
    }

    /// The pictures of a song's album that are on this computer, to look at large: the one
    /// inside its files, then the image files beside them, front first. Reads folders: the
    /// window calls [`musiccraft_library::gallery::list`] on [`Engine::album_files`] off its
    /// thread.
    pub fn album_pictures(&self, id: &str) -> musiccraft_library::gallery::Listing {
        musiccraft_library::gallery::list(&self.album_files(id))
    }

    /// The files on this computer of a song's album, in the album's order; only the song's own
    /// file when it has no album.
    pub fn album_files(&self, id: &str) -> Vec<PathBuf> {
        let Some(lib) = self.lib.as_ref() else { return Vec::new() };
        let Some(track) = lib.track(id) else { return Vec::new() };
        let here = |t: &Track| t.presence == Presence::Here;
        let mut songs: Vec<&Track> = if track.info.album.is_empty() {
            vec![track]
        } else {
            let album = track.album_key();
            lib.tracks().filter(|t| here(t) && t.album_key() == album).collect()
        };
        songs.sort_by_key(|t| (t.info.disc, t.info.track));
        songs.into_iter().filter(|t| here(t)).filter_map(|t| lib.file(&t.id)).collect()
    }

    /// One of an album's pictures, large: read, being read in the background, or unreadable.
    pub fn large_picture(&self, picture: &musiccraft_library::gallery::Picture) -> Large {
        // Debug keeps the path whole: two names that show alike are two pictures.
        let key = self.art.large_key(&format!("{:?}:{:?}", picture.kind(), picture.path()));
        match self.art.get(&key, || Some(ArtFrom::Large(picture.clone()))) {
            Some(p) => Large::Ready(p),
            None if self.art.unreadable(&key) => Large::Unreadable,
            None => Large::Reading,
        }
    }

    /// Lets go of the large pictures, when the viewer closes.
    pub fn forget_large_pictures(&self) {
        self.art.forget_large();
    }

    /// What to show for an item.
    pub fn meta(&self, item: &Item) -> Meta {
        match (&item.source, &self.lib) {
            (Source::Local, Some(lib)) => lib.track(&item.id).map(Track::meta).unwrap_or_default(),
            _ => item.meta.clone().unwrap_or_default(),
        }
    }

    // ---- playing ----

    fn input(&mut self, item: &Item) -> Result<Input, String> {
        match &item.source {
            Source::Local => {
                let lib = self.lib.as_ref().ok_or("no library is open")?;
                let t = lib.track(&item.id).ok_or("the song is no longer in the library")?;
                if t.presence.needs_service() {
                    return Err("the file has not arrived on this computer".to_owned());
                }
                Ok(Input::File(lib.file(&item.id).ok_or("the song has no file")?))
            }
            Source::Server { account } => {
                let s = self.server(account).ok_or_else(|| format!("{account}: not signed in"))?;
                Ok(Input::Url { url: s.stream_url(&item.id), live: false })
            }
            Source::Radio => Ok(Input::Url { url: item.id.clone(), live: true }),
            Source::Spotify => Err("plays on a Spotify device".to_owned()),
            Source::File => {
                let path = PathBuf::from(&item.id);
                if !path.is_file() {
                    return Err("the file is no longer there".to_owned());
                }
                Ok(Input::File(path))
            }
        }
    }

    /// How an item is played now: a song's file when it is here, else the service in use.
    fn way(&self, item: &Item) -> Result<Way, String> {
        if item.source != Source::Local {
            return Ok(Way::Play(item.clone()));
        }
        let lib = self.lib.as_ref().ok_or("no library is open")?;
        let t = lib.track(&item.id).ok_or("the song is no longer in the library")?;
        if !t.presence.needs_service() {
            return Ok(Way::Play(item.clone()));
        }
        let service = self.active().ok_or("it has no file here and no streaming service is chosen, under Streaming")?;
        let key = service.key();
        if let Service::Open(site) = service {
            return Ok(Way::Open(site.page(&t.info, t.links.get(&key)), site.name()));
        }
        match (fresh_link(t, &key), Source::from_key(&key)) {
            (Some(l), _) if l.id.is_empty() => Err("the service in use does not have it".to_owned()),
            (Some(l), Some(source)) => Ok(Way::Play(Item { source, id: l.id.clone(), meta: Some(t.meta()) })),
            _ => Ok(Way::Search(service)),
        }
    }

    /// The current item cannot be played. The queue goes on when it came to it by itself.
    fn unplayable(&mut self, why: &str, auto: bool) {
        self.player.stop();
        self.playing = None;
        self.waiting = None;
        let subject = self.queue.current().map(|i| self.meta(i).title).unwrap_or_default();
        let text = "The song cannot be played: {}".to_owned();
        self.say(Notice { text, detail: why.to_owned(), error: true, subject });
        if auto && self.passed < MAX_PASSED {
            self.passed += 1;
            self.advance(false);
        }
    }

    /// Plays the queue's current item, which the person chose.
    fn start(&mut self) {
        self.passed = 0;
        self.begin(false);
    }

    /// Plays the queue's current item; `auto` when the queue came to it by itself.
    fn begin(&mut self, auto: bool) {
        self.preloaded = None;
        self.waiting = None;
        self.resolving = 0;
        let Some(item) = self.queue.current().cloned() else {
            self.stop();
            return;
        };
        // Also a song that turns out not to play: the mix must not offer it again at once.
        self.started(&item);
        let meta = self.meta(&item);
        let way = match self.way(&item) {
            Ok(w) => w,
            Err(why) => return self.unplayable(&why, auto),
        };
        let play = match &way {
            Way::Play(p) => p.clone(),
            Way::Search(_) | Way::Open(..) => item.clone(),
        };
        let remote = play.source == Source::Spotify;
        self.playing = Some(Playing {
            item: item.clone(),
            play: play.clone(),
            elsewhere: None,
            meta: meta.clone(),
            remote,
            number: 0,
            counted: false,
            held: false,
            auto,
        });
        if !remote && let Some(r) = &self.remote {
            r.stop();
        }
        match way {
            Way::Play(_) => {}
            Way::Search(service) => {
                self.player.stop();
                self.waiting = Some((item.id.clone(), service.key(), auto));
                return self.search(&item.id, &service);
            }
            Way::Open(page, name) => {
                self.player.stop();
                self.to_open.push(page);
                if let Some(p) = &mut self.playing {
                    p.elsewhere = Some(name);
                }
                return;
            }
        }
        self.look_ahead();
        let item = play;
        if remote {
            self.passed = 0;
            self.player.stop();
            match self.spotify() {
                Some(account) => {
                    let r = self.remote.get_or_insert_with(|| Remote::new(account));
                    r.play(&item.id, meta.duration_ms, &self.settings.spotify_device);
                }
                None => {
                    self.playing = None;
                    self.error("Sign in to Spotify first, under Streaming.", "");
                }
            }
            return;
        }
        if item.source == Source::Radio && radio::is_playlist(&item.id) {
            self.player.stop();
            self.resolve(item.id, false);
            return;
        }
        match self.input(&item) {
            Ok(input) => {
                let n = self.player.load(input, Some(tags::leveling), Duration::ZERO, false);
                if let Some(p) = &mut self.playing {
                    p.number = n;
                }
            }
            Err(e) => self.unplayable(&e, auto),
        }
    }

    /// Looks for the next song on the service in use, so that it is ready when its turn comes.
    fn look_ahead(&mut self) {
        let Some(next) = self.queue.next_position(true) else { return };
        let Some(item) = self.queue.items().get(next).cloned() else { return };
        if let Ok(Way::Search(service)) = self.way(&item) {
            self.search(&item.id, &service);
        }
    }

    /// Where each item belongs, for shuffling by albums.
    fn places(&self, items: &[Item]) -> Vec<Place> {
        items.iter().map(|item| self.place(item)).collect()
    }

    fn place(&self, item: &Item) -> Place {
        if let (Source::Local, Some(lib)) = (&item.source, &self.lib) {
            return match lib.track(&item.id) {
                Some(t) if !t.info.album.trim().is_empty() => {
                    Place { album: t.album_key(), disc: t.info.disc, track: t.info.track }
                }
                _ => Place::default(),
            };
        }
        match &item.meta {
            Some(m) if !m.album.trim().is_empty() => Place {
                album: format!(
                    "{}\u{1f}{}\u{1f}{}",
                    item.source.key().unwrap_or_default(),
                    m.artist.to_lowercase(),
                    m.album.to_lowercase()
                ),
                disc: 0,
                track: m.track,
            },
            _ => Place::default(),
        }
    }

    /// Fills the queue and shows its current song, paused, without opening it.
    pub fn hold(&mut self, items: Vec<Item>, start: usize) {
        let places = self.places(&items);
        self.queue.set(items, places, start);
        if let Some(item) = self.queue.current().cloned() {
            let meta = self.meta(&item);
            let play = item.clone();
            self.playing = Some(Playing {
                item,
                play,
                elsewhere: None,
                meta,
                remote: false,
                number: 0,
                counted: false,
                held: true,
                auto: false,
            });
        }
    }

    /// Reads a station's playlist file to find its stream.
    fn resolve(&mut self, url: String, paused: bool) {
        let token = now_ms().max(1);
        self.resolving = token;
        self.resolving_paused = paused;
        let tx = self.tx.clone();
        let started = crate::spawn("station", move || {
            let found = radio::fetch(&url).map_err(text).and_then(|bytes| {
                let first = m3u::read(&bytes).into_iter().find(|e| radio::is_web(&e.location));
                first.map(|e| e.location).ok_or_else(|| "its playlist names no stream".to_owned())
            });
            tx.send(Event::Resolved(token, found)).ok();
        });
        if let Err(e) = started {
            self.resolving = 0;
            self.error("The station cannot be played: {}", &e);
        }
    }

    fn stop(&mut self) {
        self.player.stop();
        if let Some(r) = &self.remote {
            r.stop();
        }
        self.playing = None;
        self.preloaded = None;
        self.waiting = None;
        self.resolving = 0;
    }

    /// A song played to its end: counts it, here and on its server.
    fn count_play(&mut self) {
        let Some(p) = &mut self.playing else { return };
        if std::mem::replace(&mut p.counted, true) {
            return;
        }
        let (item, play) = (p.item.clone(), p.play.clone());
        if item.source == Source::Local
            && let Some(lib) = &mut self.lib
        {
            // The song may have left the library while it played.
            lib.record_play(&item.id).ok();
        }
        if let Source::Server { account } = &play.source
            && let Some(s) = self.server(account)
        {
            let id = play.id.clone();
            // The count on the server is a courtesy; playing goes on without it.
            crate::spawn("scrobble", move || {
                s.scrobble(&id).ok();
            })
            .ok();
        }
    }

    /// Goes to the next item; `ended` when the song ended by itself.
    fn advance(&mut self, ended: bool) {
        // About to run out: look again, whatever was found earlier in this minute.
        if self.queue.upcoming() == 0 {
            self.mix_tried = None;
        }
        self.top_up();
        match self.queue.next_position(ended) {
            Some(n) => {
                self.queue.go(n);
                self.begin(true);
            }
            None => self.stop(),
        }
    }

    fn follow_playback(&mut self) {
        let Some(p) = &self.playing else { return };
        if p.held || p.elsewhere.is_some() {
            return;
        }
        if p.remote {
            let Some(r) = &self.remote else { return };
            let s = r.state();
            match s.status {
                remote::Status::Ended => {
                    self.count_play();
                    self.advance(true);
                }
                // Someone took the device over.
                remote::Status::Idle if s.uri == p.play.id => {
                    self.playing = None;
                    self.notice("Something else is playing on the Spotify device.", "", false);
                }
                remote::Status::Failed => {
                    self.playing = None;
                    self.error("Spotify: {}", &s.error);
                }
                _ => {}
            }
            return;
        }
        let s = self.player.state();
        if let Some((number, item, play)) = &self.preloaded
            && s.current == *number
        {
            let (number, item, play) = (*number, item.clone(), play.clone());
            self.preloaded = None;
            self.count_play();
            self.passed = 0;
            let next = self.queue.next_position(true);
            if let Some(n) = next {
                self.queue.go(n);
            }
            if self.queue.current() == Some(&item) {
                self.started(&item);
                let meta = self.meta(&item);
                self.playing = Some(Playing {
                    item,
                    play,
                    elsewhere: None,
                    meta,
                    remote: false,
                    number,
                    counted: false,
                    held: false,
                    auto: true,
                });
                self.look_ahead();
            } else {
                // The queue changed after the next song was made ready.
                self.begin(true);
            }
            return;
        }
        if s.current != p.number {
            return;
        }
        match s.status {
            Status::Ended => {
                // A file cut short plays what it holds and stops long before its end: say why.
                let damaged = self.lib.as_ref().and_then(|l| l.track(&p.play.id)).is_some_and(|t| t.info.cut_short());
                if p.play.source == Source::Local && damaged {
                    let subject = p.meta.title.clone();
                    let text = "The song ended early: {}".to_owned();
                    self.say(Notice { text, detail: DAMAGED.to_owned(), error: true, subject });
                }
                self.count_play();
                self.passed = 0;
                self.advance(true);
            }
            Status::Failed => {
                let damaged = self.lib.as_ref().and_then(|l| l.track(&p.play.id)).is_some_and(|t| t.info.cut_short());
                let why = if p.play.source == Source::Local && damaged { DAMAGED } else { &s.error };
                let auto = p.auto;
                self.unplayable(why, auto);
            }
            Status::Playing if s.fallback != self.fallback_said => {
                self.fallback_said = s.fallback;
                if let Some(name) = self.settings.output.clone().filter(|_| s.fallback) {
                    self.notice(STANDING_IN, &name, false);
                }
            }
            Status::Playing => {
                // A song that gives sound ends a run of songs passed over.
                if !s.position.is_zero() {
                    self.passed = 0;
                }
                let left = p.meta.duration_ms.saturating_sub(millis(s.position));
                if self.preloaded.is_none() && p.meta.duration_ms > 0 && left < PRELOAD_MS {
                    self.preload();
                }
            }
            _ => {}
        }
    }

    fn preload(&mut self) {
        let Some(next) = self.queue.next_position(true) else { return };
        // A new round of a shuffled queue gets a new order when it begins.
        if next == 0 && self.queue.shuffle() {
            return;
        }
        let Some(item) = self.queue.items().get(next).cloned() else { return };
        let Ok(Way::Play(play)) = self.way(&item) else { return };
        if !matches!(play.source, Source::Local | Source::Server { .. }) {
            return;
        }
        if let Ok(input) = self.input(&play) {
            let n = self.player.preload(input, Some(tags::leveling));
            self.preloaded = Some((n, item, play));
        }
    }

    /// The smart playlist an endless mix is adding songs from, if one is.
    pub fn mix(&self) -> Option<&str> {
        self.mix.as_deref()
    }

    /// Adds songs of the endless mix when few are left. A mix whose playlist is gone, or is no
    /// longer smart, ends, and says so.
    fn top_up(&mut self) {
        let Some(id) = self.mix.clone() else { return };
        // Checked first, so that a playlist deleted or made plain ends the mix at once.
        let Some((rules, revision)) =
            self.lib.as_ref().and_then(|l| Some((l.playlist(&id)?.smart.clone()?, l.revision())))
        else {
            self.mix = None;
            self.notice("The endless mix ended: its playlist is gone.", "", false);
            return;
        };
        if self.queue.upcoming() >= MIX_LOW {
            return;
        }
        // Nothing to add last time, and neither the library nor the queue has changed since, in
        // the same minute: not worth going through the library again at every frame.
        let state = (revision, self.queue.items().len(), self.queue.position(), now_ms() / 60_000);
        if self.mix_tried == Some(state) {
            return;
        }
        let pool = self.mix_pool(&rules);
        let mut more = self.queue.mix_more(&pool, MIX_MORE, &self.played);
        // The rules match only the song playing: it comes again after itself.
        if more.is_empty() && self.queue.upcoming() == 0 {
            more = self.queue.current().filter(|c| pool.contains(c)).cloned().into_iter().collect();
        }
        if more.is_empty() {
            self.mix_tried = Some(state);
            return;
        }
        self.mix_tried = None;
        let places = self.places(&more);
        self.queue.append(more, places);
    }

    /// Every song that matches the rules: the playlist's limit is for the playlist, not the mix.
    fn mix_pool(&self, rules: &Rules) -> Vec<Item> {
        let Some(lib) = self.lib.as_ref() else { return Vec::new() };
        let all = Rules { limit: 0, ..rules.clone() };
        all.select(lib.tracks(), now_ms()).iter().map(|t| Item::local(&t.id)).collect()
    }

    /// Remembers a song that started, for the endless mix.
    fn started(&mut self, item: &Item) {
        self.played.retain(|i| i != item);
        self.played.push(item.clone());
        if self.played.len() > MIX_RECENT {
            self.played.remove(0);
        }
    }

    pub fn now(&self) -> Now {
        let Some(p) = &self.playing else { return Now::default() };
        let mut now = Now {
            item: Some(p.item.clone()),
            meta: p.meta.clone(),
            duration_ms: p.meta.duration_ms,
            live: p.item.source == Source::Radio,
            status: NowStatus::Loading,
            via: match (p.elsewhere, &p.play.source) {
                (Some(name), _) => name.to_owned(),
                (_, Source::Server { account }) => account.clone(),
                (_, Source::Spotify) => "Spotify".to_owned(),
                _ => String::new(),
            },
            ..Now::default()
        };
        if p.elsewhere.is_some() {
            now.status = NowStatus::Elsewhere;
        } else if p.held {
            now.status = NowStatus::Paused;
        } else if p.remote {
            let Some(r) = &self.remote else { return now };
            let s = r.state();
            now.position_ms = s.position_ms();
            now.status = match s.status {
                remote::Status::Idle | remote::Status::Ended => NowStatus::Stopped,
                remote::Status::Loading => NowStatus::Loading,
                remote::Status::Playing => NowStatus::Playing,
                remote::Status::Paused => NowStatus::Paused,
                remote::Status::Failed => NowStatus::Failed,
            };
        } else if p.number > 0 {
            let s = self.player.state();
            if s.current == p.number {
                now.position_ms = millis(s.position);
                now.stream_title = s.stream_title;
                now.opens_paused = s.status == Status::Loading && s.opens_paused;
                now.status = match s.status {
                    Status::Stopped | Status::Ended => NowStatus::Stopped,
                    Status::Loading => NowStatus::Loading,
                    Status::Playing => NowStatus::Playing,
                    Status::Paused => NowStatus::Paused,
                    Status::Failed => NowStatus::Failed,
                };
            }
        }
        now
    }

    fn seek(&mut self, ms: u64) {
        match &self.playing {
            Some(p) if p.elsewhere.is_some() => {}
            Some(p) if p.remote => {
                if let Some(r) = &self.remote {
                    r.seek(ms);
                }
            }
            Some(p) if p.item.source != Source::Radio => self.player.seek(Duration::from_millis(ms)),
            _ => {}
        }
    }

    fn play_pause(&mut self) {
        let now = self.now();
        let Some(p) = &self.playing else {
            if self.queue.current().is_some() {
                self.start();
            }
            return;
        };
        // Opened elsewhere: opens it again.
        if p.held || p.elsewhere.is_some() {
            self.start();
            return;
        }
        if p.number == 0 && !p.remote {
            // Still being looked for.
            self.stop();
            return;
        }
        let pause = now.running();
        match (&self.remote, p.remote) {
            (Some(r), true) if pause => r.pause(),
            (Some(r), true) => r.resume(),
            // A live stream goes on from now, not from where it was left.
            _ if pause && now.live => self.stop(),
            _ if pause => self.player.pause(),
            _ => self.player.play(),
        }
    }

    // ---- commands ----

    /// Carries out a command. The answer is data, so scripts can use it.
    pub fn run(&mut self, command: Command) -> Result<Value, String> {
        let done = Ok(Value::Null);
        match command {
            Command::Play { items, start } => {
                self.mix = None;
                let places = self.places(&items);
                self.queue.set(items, places, start);
                self.start();
            }
            Command::PlayFiles { paths } => {
                return self.play_files(paths);
            }
            Command::PlaySmart { id, endless } => {
                let lib = self.lib.as_ref().ok_or("no library is open")?;
                if lib.playlist(&id).is_none_or(|p| p.smart.is_none()) {
                    return Err("there is no such smart playlist in the library".to_owned());
                }
                let items = match lib.playlist(&id).and_then(|p| p.smart.clone()) {
                    Some(rules) if endless => self.mix_pool(&rules),
                    _ => self.playlist_items(&id).unwrap_or_default(),
                };
                if items.is_empty() {
                    return Err("no song matches the playlist's rules".to_owned());
                }
                if endless {
                    self.queue.set(Vec::new(), Vec::new(), 0);
                    self.mix = Some(id);
                    self.mix_tried = None;
                    self.top_up();
                    self.start();
                } else {
                    self.mix = None;
                    let places = self.places(&items);
                    self.queue.set(items, places, 0);
                    self.start();
                }
            }
            Command::MixStop => self.mix = None,
            Command::PlayPause => self.play_pause(),
            Command::Stop => self.stop(),
            Command::Next => {
                let now = self.now();
                if let Some(Item { source: Source::Local, id, .. }) = &now.item {
                    if now.duration_ms > 0 && now.position_ms * 10 >= now.duration_ms * 9 {
                        self.count_play();
                    } else if (2_000..20_000).contains(&now.position_ms)
                        && let Some(lib) = &mut self.lib
                    {
                        // The song may have left the library while it played.
                        lib.record_skip(id).ok();
                    }
                }
                self.advance(false);
            }
            Command::Previous => {
                let now = self.now();
                match self.queue.previous_position() {
                    Some(n) if now.position_ms < 3_000 || now.live => {
                        self.queue.go(n);
                        self.start();
                    }
                    _ => self.seek(0),
                }
            }
            Command::Seek { ms } => self.seek(ms),
            Command::Volume { percent } => {
                let percent = percent.min(100);
                self.player.set_volume(f32::from(percent) / 100.0);
                if let (Some(r), Some(Playing { remote: true, .. })) = (&self.remote, &self.playing) {
                    r.volume(u32::from(percent));
                }
                self.change_settings(|s| s.volume = percent);
            }
            Command::Shuffle { on } => {
                let mode = match (on, self.queue.mode()) {
                    (false, _) => ShuffleMode::Off,
                    (true, ShuffleMode::Off) if self.settings.shuffle_albums => ShuffleMode::Albums,
                    (true, ShuffleMode::Off) => ShuffleMode::Songs,
                    (true, chosen) => chosen,
                };
                self.queue.set_mode(mode);
                self.change_settings(|s| s.set_shuffle_mode(mode));
            }
            Command::ShuffleBy { mode } => {
                self.queue.set_mode(mode);
                self.change_settings(|s| s.set_shuffle_mode(mode));
            }
            Command::WebCovers { on } => {
                // Stopped first, so that nothing more goes out while the setting is written.
                self.settings.web_covers = on;
                self.art.forget_all();
                // A choice that is not kept would come back at the next start: say so.
                if self.use_secrets {
                    self.settings.save(&self.dir).map_err(|e| format!("The settings could not be saved: {e}"))?;
                }
            }
            Command::SaveCover { id } => {
                let dir = self.dir.clone();
                let lib = self.lib_mut()?;
                let t = lib.track(&id).ok_or("There is no such song")?;
                let here = matches!(t.presence, Presence::Here | Presence::Cloud);
                let file = lib.file(&id).filter(|_| here).ok_or("The song has no file on this computer")?;
                let folder = file.parent().ok_or("The song has no file on this computer")?;
                let path = crate::covers::save_beside(&lookup(t, dir), folder)?;
                // The folder's picture is read from now on.
                let key = format!("album:{}", t.album_key());
                self.art.forget(&key);
                self.notice("Cover saved: {}", &path.display().to_string(), false);
                return Ok(json!({ "path": path }));
            }
            Command::EvenVolume { on } => {
                self.player.set_even(on);
                self.change_settings(|s| s.even_volume = on);
            }
            Command::Outputs => {
                let chosen = self.settings.output.clone();
                let list: Vec<Value> = self
                    .outputs()
                    .iter()
                    .map(|o| json!({ "name": o.name, "default": o.default, "chosen": chosen.as_deref() == Some(o.name.as_str()) }))
                    .collect();
                return Ok(json!({ "outputs": list, "chosen": chosen }));
            }
            Command::Output { name } => self.set_output(name)?,
            Command::Repeat { mode } => {
                self.queue.repeat = mode;
                self.change_settings(|s| s.repeat = mode);
            }
            Command::QueueNext { items } => {
                let places = self.places(&items);
                self.queue.insert_next(items, places);
            }
            Command::QueueAdd { items } => {
                let places = self.places(&items);
                self.queue.append(items, places);
            }
            Command::QueueRemove { index } => self.queue.remove(index),
            Command::QueueShift { index, later } => self.queue.shift(index, later),
            Command::QueueGo { index } => {
                if !self.queue.go(index) {
                    return Err("there is no such place in the queue".to_owned());
                }
                self.start();
            }
            Command::QueueClear => {
                // Emptied by the person: an endless mix would fill it again at once.
                self.mix = None;
                self.queue.clear_upcoming();
            }
            Command::Love { ids, on } => {
                let lib = self.lib_mut()?;
                for id in &ids {
                    lib.set_loved(id, on).map_err(text)?;
                }
            }
            Command::Rate { ids, stars } => {
                let lib = self.lib_mut()?;
                for id in &ids {
                    lib.set_rating(id, stars).map_err(text)?;
                }
            }
            Command::Edit { ids, tags } => return self.edit(&ids, &tags),
            Command::LyricsSet { id, text: words } => self.lib_mut()?.set_lyrics(&id, &words).map_err(text)?,
            Command::Remove { ids } => {
                let lib = self.lib_mut()?;
                for id in &ids {
                    lib.remove_track(id).map_err(text)?;
                }
            }
            Command::RestoreRemoved => return Ok(json!({ "restored": self.lib_mut()?.restore_removed() })),
            Command::Import { paths } => return self.import(&paths),
            Command::Scan => {
                self.lib_mut()?;
                self.start_scan();
            }
            Command::FolderAdd { path } => return self.add_folder(path),
            Command::FolderRemove { path } => {
                let before = self.settings.folders.len();
                self.change_settings(|s| s.folders.retain(|f| *f != path));
                if self.settings.folders.len() == before {
                    return Err("that folder was not added".to_owned());
                }
                if self.lib.is_some() {
                    self.start_scan();
                }
            }
            Command::LibraryAdd { items } => {
                // Files opened from the system are added as any other file is.
                let (files, items): (Vec<Item>, Vec<Item>) = items.into_iter().partition(|i| i.source == Source::File);
                if !files.is_empty() {
                    if !items.is_empty() {
                        return Err("add files and songs of a service separately".to_owned());
                    }
                    return self.import(&files.into_iter().map(|i| PathBuf::from(i.id)).collect::<Vec<_>>());
                }
                let (kept, added) = self.keep(items)?;
                let ids: Vec<&String> = kept.iter().filter(|i| i.source == Source::Local).map(|i| &i.id).collect();
                let answer = json!({ "ids": ids, "added": added });
                self.notice("Songs added to the library: {}", &added.to_string(), false);
                return Ok(answer);
            }
            Command::SongAdd { title, artist, album } => {
                let clean = |s: String| s.trim().to_owned();
                let info = Info { title: clean(title), artist: clean(artist), album: clean(album), ..Info::default() };
                if info.title.is_empty() || info.artist.is_empty() {
                    return Err("a song needs a title and an artist".to_owned());
                }
                let (ids, added) = self.lib_mut()?.add_songs(vec![(info, None)]);
                return Ok(json!({ "ids": ids, "added": added }));
            }
            Command::SongsImport { path } => return self.import_list(&path),
            Command::ExportedRead { path } => {
                if self.reading {
                    return Err("a library file is already being read".to_owned());
                }
                let tx = self.tx.clone();
                crate::spawn("exported", move || {
                    let result = exported::read(&path);
                    tx.send(Event::ExportedRead(path, result)).ok();
                })?;
                self.reading = true;
            }
            Command::ExportedImport { path, copy } => return self.import_exported(path, copy),
            Command::ImportStop => {
                if let Some(p) = &self.import {
                    p.stop.store(true, Ordering::Relaxed);
                }
            }
            Command::ActiveService { service } => {
                if !service.is_empty() {
                    let s = Service::from_key(&service).ok_or("there is no such service")?;
                    if !self.choices().contains(&s) {
                        return Err("there is no account for this service".to_owned());
                    }
                }
                if let Some(p) = &self.find {
                    p.stop.store(true, Ordering::Relaxed);
                }
                self.change_settings(|s| s.active_service = service);
            }
            Command::LinkSet { id, service, to, art } => {
                let s = Service::from_key(&service).ok_or("there is no such service")?;
                let to = to.trim().to_owned();
                if to.is_empty() || matches!(&s, Service::Open(site) if !site.accepts(&to)) {
                    return Err("this is not an address of a song on the service".to_owned());
                }
                let art = if matches!(s, Service::Server(_)) { art } else { String::new() };
                let link = Link { id: to, art, chosen: true, at: now_ms() };
                self.lib_mut()?.set_link(&id, &service, &link).map_err(text)?;
            }
            Command::LinkClear { ids, service } => {
                let lib = self.lib_mut()?;
                for id in &ids {
                    lib.clear_link(id, &service).map_err(text)?;
                }
            }
            Command::FindAll => return self.find_all(),
            Command::FindStop => {
                if let Some(p) = &self.find {
                    p.stop.store(true, Ordering::Relaxed);
                }
            }
            Command::PlaylistNew { name, items } => {
                let (items, _) = self.keep(items)?;
                return Ok(json!({ "id": self.lib_mut()?.create_playlist(&name, items, None) }));
            }
            Command::SmartNew { name, rules } => {
                return Ok(json!({ "id": self.lib_mut()?.create_playlist(&name, Vec::new(), Some(rules)) }));
            }
            Command::SmartSet { id, rules } => self.lib_mut()?.set_rules(&id, &rules).map_err(text)?,
            Command::PlaylistRename { id, name } => self.lib_mut()?.rename_playlist(&id, &name).map_err(text)?,
            Command::PlaylistDelete { id } => self.lib_mut()?.delete_playlist(&id).map_err(text)?,
            Command::PlaylistAdd { id, items } => {
                let (items, _) = self.keep(items)?;
                self.lib_mut()?.add_to_playlist(&id, items).map_err(text)?;
            }
            Command::PlaylistSet { id, items } => {
                if items.iter().any(|i| i.source == Source::File) {
                    return Err("a file outside the library cannot go in a playlist".to_owned());
                }
                self.lib_mut()?.set_items(&id, items).map_err(text)?;
            }
            Command::PlaylistImport { path } => return self.import_playlist(&path),
            Command::PlaylistExport { id, path } => return self.export_playlist(&id, &path),
            Command::StationAdd { name, url, detail } => {
                if !radio::is_web(&url) {
                    return Err("a station's address starts with https:// or http://".to_owned());
                }
                return Ok(json!({ "id": self.lib_mut()?.add_station(&name, &url, &detail) }));
            }
            Command::StationRemove { id } => self.lib_mut()?.remove_station(&id),
            Command::ServerAdd { name, url, user, password } => {
                let server = Server::new(&url, &user, &password).map_err(text)?;
                let name = if name.trim().is_empty() { server.url.clone() } else { name.trim().to_owned() };
                let account = ServerAccount { name, url: server.url.clone(), user: server.user.clone() };
                let tx = self.tx.clone();
                crate::spawn("server", move || {
                    let result = server.ping().map_err(text);
                    tx.send(Event::ServerChecked(account, password, result)).ok();
                })?;
                self.checking += 1;
            }
            Command::ServerRemove { name } => {
                if let Some(a) = self.settings.servers.iter().find(|s| s.name == name) {
                    secrets::remove(&a.secret());
                }
                self.servers.clear();
                self.pages.clear();
                let key = Service::Server(name.clone()).key();
                self.change_settings(|s| {
                    s.servers.retain(|a| a.name != name);
                    if s.active_service == key {
                        s.active_service.clear();
                    }
                });
            }
            Command::SpotifySignIn { client_id } => return self.sign_in(&client_id),
            Command::SpotifySignOut => {
                Spotify::sign_out();
                if self.playing.as_ref().is_some_and(|p| p.remote) {
                    self.stop();
                }
                self.spotify = None;
                self.remote = None;
                // What came from the account goes with it; the songs stay.
                if let Some(lib) = &mut self.lib {
                    lib.clear_service("spotify");
                }
                if self.settings.active_service == "spotify" {
                    self.change_settings(|s| s.active_service.clear());
                }
                self.spotify_name.clear();
                self.pages.clear();
            }
            Command::SpotifyDevice { id } => self.change_settings(|s| s.spotify_device = id),
            Command::SoloistStart { path, key } => self.start_soloist(&path, &key)?,
            Command::SoloistStop => self.soloist = None,
            Command::Refresh => self.pages.clear(),
            Command::LibraryOpen { path } => self.open_library(&path)?,
            Command::Songs { search, sort, descending, limit } => {
                let lib = self.lib_mut()?;
                let s = Search::new(&search);
                let mut list: Vec<&Track> = lib.tracks().filter(|t| s.matches(t)).collect();
                query::sort(&mut list, sort, descending);
                if limit > 0 {
                    list.truncate(limit);
                }
                return Ok(data(list));
            }
            Command::Albums => {
                let albums = query::albums(self.lib_mut()?.tracks());
                let rows: Vec<Value> = albums
                    .iter()
                    .map(|a| json!({ "title": a.title, "artist": a.artist, "year": a.year, "songs": a.tracks }))
                    .collect();
                return Ok(Value::Array(rows));
            }
            Command::Playlists => return Ok(data(self.lib_mut()?.playlists())),
            Command::PlaylistSongs { id } => {
                let items = self.playlist_items(&id).ok_or("there is no such playlist in the library")?;
                let rows: Vec<Value> = items.iter().map(|i| json!({ "item": i, "meta": self.meta(i) })).collect();
                return Ok(Value::Array(rows));
            }
            Command::Lyrics { id } => {
                let lib = self.lib_mut()?;
                let timed = lib.timed_lyrics(&id).map_err(text)?;
                // Timed lyrics beside a file come even when its tags cannot be read.
                let lyrics = match lib.lyrics(&id) {
                    Ok(lyrics) => lyrics,
                    Err(_) if !timed.is_empty() => String::new(),
                    Err(e) => return Err(text(e)),
                };
                return Ok(json!({ "lyrics": lyrics, "timed": timed }));
            }
            Command::AlbumPictures { id } => {
                if self.lib_mut()?.track(&id).is_none() {
                    return Err("there is no song with that id".to_owned());
                }
                let listing = self.album_pictures(&id);
                let rows: Vec<Value> =
                    listing.pictures.iter().map(|p| json!({ "kind": p.kind(), "name": p.name() })).collect();
                // Not whole: a folder of the album could not be read, and pictures may be missing.
                return Ok(json!({ "pictures": rows, "complete": listing.whole }));
            }
            Command::Stations => return Ok(data(self.lib_mut()?.stations())),
            Command::Services => {
                let active = self.active();
                let (songs, found, not_found) = self.coverage();
                let list: Vec<Value> = self
                    .choices()
                    .iter()
                    .map(|s| json!({ "service": s.key(), "name": s.name(), "active": active.as_ref() == Some(s) }))
                    .collect();
                return Ok(json!({
                    "services": list, "without_file": songs, "found": found, "not_found": not_found,
                }));
            }
            Command::Now => {
                let n = self.now();
                return Ok(json!({
                    "item": n.item, "meta": n.meta, "status": format!("{:?}", n.status).to_lowercase(),
                    "position_ms": n.position_ms, "via": n.via, "stream_title": n.stream_title,
                    "mix": self.mix,
                }));
            }
            Command::Info => {
                let unreadable = self.unreadable.clone();
                let not_added: Vec<Value> = self
                    .not_added
                    .iter()
                    .map(|(path, why)| json!({ "path": path.to_string_lossy(), "why": why }))
                    .collect();
                let lib = self.lib_mut()?;
                return Ok(json!({
                    "folder": lib.root().to_string_lossy(), "songs": lib.len(), "playlists": lib.playlists().len(),
                    "computers": lib.devices(), "warnings": lib.warnings(), "unreadable": unreadable,
                    "not_added": not_added, "output": self.settings.output,
                    "output_standing_in": self.settings.output.is_some() && self.player.state().fallback,
                }));
            }
        }
        done
    }

    /// The songs of a playlist, smart ones included, in order.
    pub fn playlist_items(&self, id: &str) -> Option<Vec<Item>> {
        let lib = self.lib.as_ref()?;
        let p = lib.playlist(id)?;
        Some(match &p.smart {
            Some(rules) => rules.select(lib.tracks(), now_ms()).iter().map(|t| Item::local(&t.id)).collect(),
            None => p.items.clone(),
        })
    }

    fn edit(&mut self, ids: &[String], tags: &TagEdit) -> Result<Value, String> {
        let mut failed = Vec::new();
        let mut keys = Vec::new();
        let lib = self.lib_mut()?;
        for id in ids {
            if let Some(t) = lib.track(id) {
                keys.push(format!("album:{}", t.album_key()));
            }
            let result = lib.edit(id, |i| {
                let set = |slot: &mut String, v: &Option<String>| {
                    if let Some(v) = v {
                        v.trim().clone_into(slot);
                    }
                };
                set(&mut i.title, &tags.title);
                set(&mut i.artist, &tags.artist);
                set(&mut i.album_artist, &tags.album_artist);
                set(&mut i.album, &tags.album);
                set(&mut i.genre, &tags.genre);
                set(&mut i.composer, &tags.composer);
                i.year = tags.year.unwrap_or(i.year);
                i.track = tags.track.unwrap_or(i.track);
                i.disc = tags.disc.unwrap_or(i.disc);
            });
            if let Err(e) = result {
                let title = lib.track(id).map(|t| t.info.title.clone()).unwrap_or_default();
                failed.push(format!("{title}: {e}"));
            }
            if let Some(t) = lib.track(id) {
                keys.push(format!("album:{}", t.album_key()));
            }
        }
        for k in keys {
            self.art.forget(&k);
        }
        match failed.first() {
            None => Ok(Value::Null),
            Some(first) => Err(format!("{} / {}: {first}", failed.len(), ids.len())),
        }
    }

    /// Plays files from the system, in their order, as `Command::PlayFiles` says.
    fn play_files(&mut self, paths: Vec<PathBuf>) -> Result<Value, String> {
        let mut items = Vec::new();
        let mut left_out = Vec::new();
        // Library songs by file name, so that only the few with the same name are looked at on
        // disk, not the whole library.
        let mut in_library: HashMap<std::ffi::OsString, Vec<(PathBuf, String)>> = HashMap::new();
        if let Some(lib) = self.lib.as_ref().filter(|_| !paths.is_empty()) {
            // A song this computer has no file of (missing until the next scan) plays from the
            // file opened, not from a service.
            for t in lib.tracks().filter(|t| !t.presence.needs_service()) {
                if let Some(file) = lib.file(&t.id)
                    && let Some(name) = file.file_name()
                {
                    in_library.entry(name.to_owned()).or_default().push((file.clone(), t.id.clone()));
                }
            }
        }
        for (n, path) in paths.into_iter().enumerate() {
            if n >= crate::handoff::MAX_FILES {
                left_out.push(
                    json!({ "path": path.to_string_lossy(), "why": "more than 10000 files were opened at once" }),
                );
                continue;
            }
            if let Err(why) = playable(&path) {
                left_out.push(json!({ "path": path.to_string_lossy(), "why": why }));
                continue;
            }
            let real = path.canonicalize().unwrap_or_else(|_| path.clone());
            // A song's id is text: a file whose name is not would be played from another path.
            let Some(id) = real.to_str().map(str::to_owned) else {
                left_out.push(json!({ "path": path.to_string_lossy(), "why": "the name of the file cannot be read" }));
                continue;
            };
            let same = real.file_name().and_then(|n| in_library.get(n)).into_iter().flatten();
            let found = same
                .clone()
                .find(|(f, _)| *f == path || *f == real)
                .or_else(|| same.clone().find(|(f, _)| f.canonicalize().is_ok_and(|c| c == real)));
            if let Some((_, track)) = found {
                items.push(Item::local(track));
                continue;
            }
            let name = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let info = tags::read(&real, &name).unwrap_or_else(|_| tags::from_path(&name));
            let meta = Meta {
                title: info.title,
                artist: info.artist,
                album: info.album,
                duration_ms: info.duration_ms,
                year: info.year,
                track: info.track,
                ..Meta::default()
            };
            items.push(Item { source: Source::File, id, meta: Some(meta) });
        }
        let playing = items.len();
        if !left_out.is_empty() {
            let mut names: Vec<String> = left_out
                .iter()
                .take(20)
                .filter_map(|l| l["path"].as_str())
                .map(|p| Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
                .collect();
            if left_out.len() > names.len() {
                names.push("…".to_owned());
            }
            self.error("These files cannot be played: {}", &names.join(", "));
        }
        if items.is_empty() {
            let why: Vec<String> = left_out
                .iter()
                .map(|l| {
                    format!("{} ({})", l["path"].as_str().unwrap_or_default(), l["why"].as_str().unwrap_or_default())
                })
                .collect();
            return Err(format!("none of the files can be played: {}", why.join("; ")));
        }
        self.mix = None;
        let places = self.places(&items);
        self.queue.set_in_order(items, places);
        self.start();
        Ok(json!({ "playing": playing, "left_out": left_out }))
    }

    fn import(&mut self, paths: &[PathBuf]) -> Result<Value, String> {
        if self.import.is_some() {
            return Err("files are already being added".to_owned());
        }
        let music = self.lib_mut()?.music_dir();
        let progress = Arc::new(Progress::default());
        let (tx, p, paths) = (self.tx.clone(), progress.clone(), paths.to_vec());
        // Listing a synced or network folder can take long: it is done here, not in the window.
        crate::spawn("import", move || {
            use musiccraft_library::import;
            let files = import::collect_counting(&paths, &p.found, &p.stop);
            let mut r = import::copy_in(&music, &files, &p.stop, |done| p.read.store(done, Ordering::Relaxed));
            // Stop may have ended the listing before any file was found.
            r.stopped |= p.stop.load(Ordering::Relaxed);
            tx.send(Event::Import(r)).ok();
        })?;
        self.import = Some(progress);
        // The total is what the listing has found so far.
        self.import_total = 0;
        Ok(json!({ "started": true }))
    }

    /// Keeps a folder's songs in the library where they are, on this computer.
    fn add_folder(&mut self, path: PathBuf) -> Result<Value, String> {
        let root = self.lib_mut()?.root().to_owned();
        let real = std::fs::canonicalize(&path).map_err(|_| "the folder cannot be read".to_owned())?;
        if !real.is_dir() {
            return Err("it is not a folder".to_owned());
        }
        // Kept as the person gave it, which reads better than the system's own form on Windows.
        let path = if path.is_absolute() { path } else { real.clone() };
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        if real.starts_with(&root) {
            return Err("it is inside the library folder, whose songs are there already".to_owned());
        }
        if self.settings.folders.contains(&path) {
            return Err("that folder was added already".to_owned());
        }
        if self.settings.folders.len() >= MOST_FOLDERS {
            return Err(format!("at most {MOST_FOLDERS} folders can be added without copying"));
        }
        self.change_settings(|s| s.folders.push(path));
        self.announce = true;
        self.start_scan();
        Ok(json!({ "folders": self.settings.folders.len() }))
    }

    /// Reads a playlist file; its entries are matched with the library by path, then by title.
    fn import_playlist(&mut self, path: &Path) -> Result<Value, String> {
        let bytes = std::fs::read(path).map_err(text)?;
        let entries = m3u::read(&bytes);
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("Playlist").to_owned();
        let lib = self.lib_mut()?;
        let by_path: HashMap<String, String> = lib
            .tracks()
            .filter(|t| !t.info.path.is_empty())
            .map(|t| (t.info.path.to_lowercase(), t.id.clone()))
            .collect();
        // Songs in folders kept in place are named by their whole path, as an export writes them.
        let whole = |p: &Path| p.to_string_lossy().replace('\\', "/").to_lowercase();
        let outside: HashMap<String, String> =
            lib.outside_files().map(|(id, p)| (whole(&lexical(p)), id.to_owned())).collect();
        let dir = path.parent().map(Path::to_owned).unwrap_or_default();
        let mut missing = 0usize;
        let mut items = Vec::new();
        for e in &entries {
            if radio::is_web(&e.location) {
                let meta = Meta { title: e.title.clone(), ..Meta::default() };
                items.push(Item { source: Source::Radio, id: e.location.clone(), meta: Some(meta) });
                continue;
            }
            let wanted = e.location.replace('\\', "/").to_lowercase();
            let at = whole(&lexical(&dir.join(&e.location)));
            // The longest tail of the path that is a path in the library.
            let parts: Vec<&str> = wanted.split('/').collect();
            let found =
                outside.get(&at).or_else(|| (0..parts.len()).find_map(|i| by_path.get(&parts.get(i..)?.join("/"))));
            match found {
                Some(id) => items.push(Item::local(id)),
                None => missing += 1,
            }
        }
        if items.is_empty() {
            return Err("none of its songs are in the library".to_owned());
        }
        let found = items.len();
        let id = lib.create_playlist(&name, items, None);
        Ok(json!({ "id": id, "songs": found, "missing": missing }))
    }

    /// Puts the songs of a list in the library. Its playlists are made anew.
    fn import_list(&mut self, path: &Path) -> Result<Value, String> {
        let size = std::fs::metadata(path).map_err(text)?.len();
        if size > MAX_LIST {
            return Err("the list is too large".to_owned());
        }
        let lines = crate::list::read(&std::fs::read(path).map_err(text)?)?;
        let lib = self.lib_mut()?;
        let (ids, added) = lib.add_songs(lines.iter().map(|l| (l.song.clone(), None)).collect());
        let mut playlists: std::collections::BTreeMap<&str, Vec<Item>> = std::collections::BTreeMap::new();
        for (l, id) in lines.iter().zip(&ids).filter(|(l, _)| !l.playlist.is_empty()) {
            playlists.entry(&l.playlist).or_default().push(Item::local(id));
        }
        let n = playlists.len();
        for (name, items) in playlists {
            lib.create_playlist(name, items, None);
        }
        self.notice("Songs added to the library: {}", &added.to_string(), false);
        Ok(json!({ "songs": ids.len(), "added": added, "playlists": n }))
    }

    /// Takes in an exported library: copies the files, then scans them, then adds what is known of
    /// them. Stopping the copy adds nothing to the catalogue; what was copied is there as files.
    fn import_exported(&mut self, path: PathBuf, copy: bool) -> Result<Value, String> {
        if self.import.is_some() || self.taken.is_some() {
            return Err("files are already being added".to_owned());
        }
        let music = self.lib_mut()?.music_dir();
        let progress = Arc::new(Progress::default());
        let (tx, p) = (self.tx.clone(), progress.clone());
        crate::spawn("import", move || {
            let exported = match exported::read(&path) {
                Ok(e) => e,
                Err(e) => {
                    let failed = vec![(path, e)];
                    tx.send(Event::Import(Report { failed, ..Report::default() })).ok();
                    return;
                }
            };
            p.found.store(exported.songs.iter().filter(|s| s.file.is_some()).count(), Ordering::Relaxed);
            let mut t = Taken { exported, places: HashMap::new(), copied: 0, failed: Vec::new() };
            // Copies that failed, to be tried once more at the end: a file only in the cloud may
            // have arrived by then.
            let mut again = Vec::new();
            for s in t.exported.songs.iter().filter(|_| copy) {
                let Some(file) = &s.file else { continue };
                if p.stop.load(Ordering::Relaxed) {
                    let report = Report { copied: t.copied, stopped: true, ..Report::default() };
                    tx.send(Event::Import(report)).ok();
                    return;
                }
                let playable = file.file_name().and_then(|n| n.to_str()).is_some_and(musiccraft_library::is_audio);
                // Looked at again, since it was found some time ago.
                let tried = exported::is_local_file(file) && playable;
                let placed = if !exported::is_local_file(file) {
                    Err("the file is not on this computer".to_owned())
                } else if playable {
                    musiccraft_library::import::place(&music, file)
                } else {
                    Err("this kind of file cannot be played".to_owned())
                };
                match placed {
                    Ok(placed) => took(&mut t.copied, &mut t.places, &music, s.number, placed),
                    Err(e) if tried => again.push((s.number, file.clone(), e)),
                    Err(e) => t.failed.push((file.clone(), e)),
                }
                p.read.fetch_add(1, Ordering::Relaxed);
            }
            for (number, file, _) in again {
                // Stopped: nothing of the exported library is taken in, as when stopped before.
                if p.stop.load(Ordering::Relaxed) {
                    let report = Report { copied: t.copied, stopped: true, ..Report::default() };
                    tx.send(Event::Import(report)).ok();
                    return;
                }
                match musiccraft_library::import::place(&music, &file) {
                    Ok(placed) => took(&mut t.copied, &mut t.places, &music, number, placed),
                    Err(e) => t.failed.push((file, e)),
                }
            }
            tx.send(Event::Exported(Box::new(t))).ok();
        })?;
        self.import = Some(progress);
        self.import_total = 0;
        Ok(json!({ "started": true }))
    }

    /// Puts an exported library in the catalogue, once its files were scanned.
    fn catalogue(&mut self, t: Taken) {
        let Some(lib) = &mut self.lib else { return };
        let by_path = lib.paths();
        let mut ids: HashMap<u64, String> = HashMap::new();
        let mut rest = Vec::new();
        for s in &t.exported.songs {
            match t.places.get(&s.number).and_then(|p| by_path.get(p)) {
                Some(id) => {
                    ids.insert(s.number, id.clone());
                }
                None => rest.push(s),
            }
        }
        let (added, _) = lib.add_songs(rest.iter().map(|s| (s.info.clone(), None)).collect());
        ids.extend(rest.iter().zip(added).map(|(s, id)| (s.number, id)));
        // Two entries of one song: their plays add up.
        let mut history: HashMap<&String, musiccraft_library::History> = HashMap::new();
        for s in &t.exported.songs {
            let Some(id) = ids.get(&s.number) else { continue };
            let h = &s.history;
            let all = history.entry(id).or_default();
            all.added = match (all.added, h.added) {
                (0, d) | (d, 0) => d,
                (a, b) => a.min(b),
            };
            all.rating = all.rating.max(h.rating);
            all.loved |= h.loved;
            all.plays = all.plays.saturating_add(h.plays);
            all.skips = all.skips.saturating_add(h.skips);
            all.last_played = all.last_played.max(h.last_played);
        }
        let history: Vec<_> = history.into_iter().map(|(id, h)| (id.clone(), h)).collect();
        lib.add_history(&history);
        let lists = t.exported.lists.iter().map(|l| {
            let items = l.songs.iter().filter_map(|n| ids.get(n)).map(|id| Item::local(id)).collect();
            (l.origin.clone(), l.name.clone(), items)
        });
        let made = lib.add_playlists(lists.collect());
        let songs = history.len();
        let detail = format!("{songs} / {} / {made}", t.copied);
        self.notice("Library imported. Songs / files copied / playlists: {}", &detail, false);
        self.set_not_added(t.failed);
        if !self.not_added.is_empty() {
            self.error(NOT_COPIED, &self.not_added.len().to_string());
        }
    }

    fn export_playlist(&mut self, id: &str, path: &Path) -> Result<Value, String> {
        let items = self.playlist_items(id).ok_or("there is no such playlist in the library")?;
        let lib = self.lib.as_ref().ok_or("no library is open")?;
        let mut rows = Vec::new();
        let mut left_out = 0usize;
        for i in &items {
            let meta = self.meta(i);
            let location = match i.source {
                Source::Local => lib.file(&i.id).map(|p| p.to_string_lossy().into_owned()),
                Source::Radio => Some(i.id.clone()),
                // A service's song has no address another program could play.
                _ => None,
            };
            match location {
                Some(l) => {
                    let title =
                        if meta.artist.is_empty() { meta.title } else { format!("{} - {}", meta.artist, meta.title) };
                    rows.push((meta.duration_ms / 1000, title, l));
                }
                None => left_out += 1,
            }
        }
        let body = m3u::write(rows.iter().map(|(s, t, l)| (*s, t.as_str(), l.as_str())));
        craft_atomic::atomic_write(path, body.as_bytes()).map_err(text)?;
        Ok(json!({ "songs": rows.len(), "left_out": left_out }))
    }

    fn sign_in(&mut self, client_id: &str) -> Result<Value, String> {
        if self.sign_in_page.is_some() {
            return Ok(json!({ "page": self.sign_in_page }));
        }
        let s = spotify::sign_in(client_id, Hosts::default()).map_err(text)?;
        let page = s.page.clone();
        let (tx, id, store) = (self.tx.clone(), client_id.trim().to_owned(), self.use_secrets);
        crate::spawn("sign-in", move || {
            let result = s.finish(SIGN_IN_WAIT, store).map_err(text).and_then(|a| {
                let name = a.me().map_err(text)?;
                Ok((Arc::new(a), name))
            });
            tx.send(Event::SignedIn(id, result)).ok();
        })?;
        self.sign_in_page = Some(page.clone());
        Ok(json!({ "page": page }))
    }

    fn start_soloist(&mut self, path: &str, key: &str) -> Result<(), String> {
        let program = soloist::find(path).ok_or("Spotify Soloist was not found there")?;
        let key = if key.trim().is_empty() {
            secrets::get(SOLOIST_KEY).ok_or("Spotify Soloist needs your own key")?
        } else {
            secrets::set(SOLOIST_KEY, key.trim()).map_err(text)?;
            key.trim().to_owned()
        };
        self.soloist = Some(Soloist::start(&program, &Self::soloist_name(), &key).map_err(text)?);
        self.change_settings(|s| path.trim().clone_into(&mut s.soloist_path));
        self.pages.clear();
        Ok(())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.save_now();
    }
}

/// A service's song as an item.
pub fn entry_item(source: Source, e: &Entry) -> Item {
    Item {
        source,
        id: e.id.clone(),
        meta: Some(Meta {
            title: e.title.clone(),
            artist: e.artist.clone(),
            album: e.album.clone(),
            duration_ms: e.duration_ms,
            isrc: e.isrc.clone(),
            year: e.year,
            track: e.track,
            art: e.art.clone(),
        }),
    }
}

/// What a service's song is kept as. Only a personal server's artwork id is kept with it.
fn link_to(service: &str, e: &Entry) -> Link {
    let art = if service.starts_with("server:") { e.art.clone() } else { String::new() };
    Link { id: e.id.clone(), art, chosen: false, at: now_ms() }
}

/// What a song is on a service, unless it was looked for in vain long ago.
fn fresh_link<'a>(t: &'a Track, service: &str) -> Option<&'a Link> {
    t.links.get(service).filter(|l| l.chosen || !l.id.is_empty() || now_ms().saturating_sub(l.at) < FORGET_MS)
}

/// A path with its `.` and `..` parts worked out by name, without asking the disk.
/// What to look up on the web for a song's album.
fn lookup(t: &Track, dir: PathBuf) -> crate::covers::Lookup {
    crate::covers::Lookup { artist: t.album_artist().to_owned(), album: t.info.album.clone(), dir }
}

fn lexical(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Whether a file given by the system is one that can play: it is there, it has the name of an
/// audio file and its first bytes are those of one.
fn playable(path: &Path) -> Result<(), &'static str> {
    use std::io::Read;
    if !path.is_file() {
        return Err("not found");
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !musiccraft_library::is_audio(&name) {
        return Err("not an audio file");
    }
    let mut head = [0u8; 12];
    let n = std::fs::File::open(path).and_then(|mut f| f.read(&mut head)).map_err(|_| "cannot be read")?;
    if sounds_like_audio(head.get(..n).unwrap_or_default()) { Ok(()) } else { Err("not an audio file") }
}

/// The first bytes of the audio formats the player reads.
fn sounds_like_audio(head: &[u8]) -> bool {
    let at = |i: usize, tag: &[u8]| head.get(i..i + tag.len()) == Some(tag);
    let mpeg_frame = matches!(head, [0xFF, b, ..] if b & 0xE0 == 0xE0);
    at(0, b"ID3")
        || mpeg_frame
        || at(0, b"fLaC")
        || at(0, b"OggS")
        || (at(0, b"RIFF") && at(8, b"WAVE"))
        || (at(0, b"FORM") && (at(8, b"AIFF") || at(8, b"AIFC")))
        || at(0, b"caff")
        || at(4, b"ftyp")
}

/// The next way of shuffling, for a button that goes through them.
pub fn next_shuffle(m: ShuffleMode) -> ShuffleMode {
    match m {
        ShuffleMode::Off => ShuffleMode::Songs,
        ShuffleMode::Songs => ShuffleMode::Albums,
        ShuffleMode::Albums => ShuffleMode::Off,
    }
}

/// The next way of repeating.
pub fn next_repeat(r: Repeat) -> Repeat {
    match r {
        Repeat::Off => Repeat::All,
        Repeat::All => Repeat::One,
        Repeat::One => Repeat::Off,
    }
}

#[cfg(test)]
mod tests {
    use super::{Engine, NowStatus, Rules};
    use crate::command::{Command, TagEdit};
    use musiccraft_library::query::Sort;
    use musiccraft_library::smart::{Field, Op, Rule};
    use musiccraft_library::{Item, Meta, Source};
    use musiccraft_services::subsonic::Server;
    use std::path::PathBuf;
    use std::time::Duration;

    fn songs(e: &mut Engine, search: &str) -> Vec<serde_json::Value> {
        let c = Command::Songs { search: search.into(), sort: Sort::Title, descending: false, limit: 0 };
        e.run(c).unwrap().as_array().unwrap().clone()
    }

    /// Files from the system play in their order without joining the library; a song of the
    /// library plays as that song; missing, foreign and false audio files are left out and named;
    /// a file joins a playlist only once it is in the library.
    #[test]
    fn files_from_the_system_play_without_joining_the_library() {
        let (outside, root, dir) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let inside = outside.path().join("inside");
        crate::demo::write_album(&inside, 0, 1, 1).unwrap();
        let loose = outside.path().join("loose");
        crate::demo::write_album(&loose, 1, 2, 1).unwrap();
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.run(Command::Import { paths: vec![inside.clone()] }).unwrap();
        e.settle(Duration::from_secs(30));
        let library = e.library().unwrap();
        let song = library.tracks().next().unwrap().id.clone();
        let in_library = library.file(&song).unwrap();
        let before = library.tracks().count();
        let mut wavs: Vec<PathBuf> = std::fs::read_dir(&loose)
            .unwrap()
            .map(|f| f.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "wav"))
            .collect();
        wavs.sort();
        let fake = outside.path().join("fake.mp3");
        std::fs::write(&fake, b"<html>not music</html>").unwrap();
        let text = outside.path().join("notes.txt");
        std::fs::write(&text, b"hello").unwrap();
        let paths =
            vec![wavs[1].clone(), fake.clone(), in_library, outside.path().join("gone.flac"), text, wavs[0].clone()];
        // Shuffle on does not change the order the files were given in, nor is it turned off.
        e.run(Command::ShuffleBy { mode: crate::queue::ShuffleMode::Songs }).unwrap();
        let answer = e.run(Command::PlayFiles { paths }).unwrap();
        assert_eq!(e.queue.mode(), crate::queue::ShuffleMode::Songs);
        assert_eq!(answer["playing"], 3);
        assert_eq!(answer["left_out"].as_array().unwrap().len(), 3);
        let queue = e.queue.items().to_vec();
        assert_eq!(queue[1], Item::local(&song));
        let files: Vec<PathBuf> = [&queue[0], &queue[2]].iter().map(|i| PathBuf::from(&i.id)).collect();
        assert!(queue[0].source == Source::File && queue[2].source == Source::File);
        assert_eq!(files, [wavs[1].canonicalize().unwrap(), wavs[0].canonicalize().unwrap()]);
        assert!(!queue[0].meta.as_ref().unwrap().title.is_empty());
        assert_eq!(e.library().unwrap().tracks().count(), before);
        assert!(e.run(Command::PlaylistNew { name: "No".into(), items: vec![queue[0].clone()] }).is_err());
        let refused = e.run(Command::PlayFiles { paths: vec![fake] }).unwrap_err();
        assert!(refused.contains("fake.mp3"), "the reason names the file: {refused}");
        e.run(Command::LibraryAdd { items: vec![queue[0].clone()] }).unwrap();
        e.settle(Duration::from_secs(30));
        assert_eq!(e.library().unwrap().tracks().count(), before + 1);
    }

    /// Shuffling by albums groups real songs by their tags, each album in its track order; turning
    /// shuffle off and on again brings albums back, and settings of older versions shuffle by songs.
    #[test]
    fn shuffle_by_albums_follows_the_tags() {
        use crate::queue::ShuffleMode;
        let (outside, root, dir) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for album in 0..3 {
            crate::demo::write_album(&outside.path().join(album.to_string()), album, 3, 1).unwrap();
        }
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.run(Command::Import { paths: vec![outside.path().to_owned()] }).unwrap();
        e.settle(Duration::from_secs(30));
        let items: Vec<Item> = songs(&mut e, "").iter().map(|s| Item::local(s["id"].as_str().unwrap())).collect();
        assert_eq!(items.len(), 9);
        e.run(Command::ShuffleBy { mode: ShuffleMode::Albums }).unwrap();
        e.hold(items, 4);
        let lib = e.library().unwrap();
        let order: Vec<(String, u32)> = e
            .queue
            .items()
            .iter()
            .map(|i| lib.track(&i.id).map(|t| (t.info.album.clone(), t.info.track)).unwrap())
            .collect();
        // The chosen song first, then the rest of its album, then whole albums, then the songs of
        // its album that came before it.
        let (first, rest) = order.split_at(1);
        let after = rest.iter().take_while(|(a, _)| *a == first[0].0).count();
        let before = rest.iter().rev().take_while(|(a, _)| *a == first[0].0).count();
        assert_eq!((after, before), (3 - first[0].1 as usize, first[0].1 as usize - 1));
        let runs: Vec<&[(String, u32)]> = rest[after..rest.len() - before].chunk_by(|a, b| a.0 == b.0).collect();
        let mut albums: Vec<&String> = runs.iter().map(|r| &r[0].0).collect();
        albums.sort();
        albums.dedup();
        assert_eq!(albums.len(), runs.len());
        assert!(runs.iter().all(|r| r.windows(2).all(|w| w[0].1 < w[1].1)));
        e.run(Command::Shuffle { on: false }).unwrap();
        assert_eq!(e.queue.mode(), ShuffleMode::Off);
        e.run(Command::Shuffle { on: true }).unwrap();
        assert_eq!(e.queue.mode(), ShuffleMode::Albums);
        assert_eq!(e.settings.shuffle_mode(), ShuffleMode::Albums);
        let old: crate::settings::Settings = serde_json::from_str(r#"{"shuffle": true}"#).unwrap();
        assert_eq!(old.shuffle_mode(), ShuffleMode::Songs);
    }

    /// An album's scans beside its files are listed after its own picture, front before back
    /// before the pages, and read larger than the small pictures; a song without files has none.
    #[test]
    fn album_pictures_are_listed_and_read_large() {
        let (outside, root, dir) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        crate::demo::write_album(outside.path(), 0, 1, 2).unwrap();
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.run(Command::Import { paths: vec![outside.path().to_owned()] }).unwrap();
        e.settle(Duration::from_secs(30));
        let id = songs(&mut e, "")[0]["id"].as_str().unwrap().to_owned();
        let folder = e.library().unwrap().file(&id).unwrap().parent().unwrap().to_owned();
        let big = image::RgbImage::from_pixel(crate::art::LARGE + 400, 900, image::Rgb([200, 30, 30]));
        big.save(folder.join("Booklet 1.png")).unwrap();
        image::RgbImage::from_pixel(10, 10, image::Rgb([0, 0, 0])).save(folder.join("back.png")).unwrap();
        let answer = e.run(Command::AlbumPictures { id: id.clone() }).unwrap();
        let listed: Vec<(String, String)> = answer["pictures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["kind"].as_str().unwrap().to_owned(), p["name"].as_str().unwrap().to_owned()))
            .collect();
        let at = |name: &str| listed.iter().position(|(_, n)| n == name).unwrap();
        assert!(at("back.png") < at("Booklet 1.png"), "{listed:?}");
        assert_eq!(listed[at("back.png")].0, "back");
        let pictures = e.album_pictures(&id).pictures;
        let page = pictures.iter().find(|p| p.name() == "Booklet 1.png").unwrap();
        assert!(matches!(e.large_picture(page), super::Large::Reading));
        e.settle(Duration::from_secs(30));
        let super::Large::Ready(shown) = e.large_picture(page) else { panic!("not read") };
        assert!(shown.width > crate::art::SIDE && shown.width <= crate::art::LARGE);
        e.forget_large_pictures();
        assert!(matches!(e.large_picture(page), super::Large::Reading));
        // A picture that cannot be read says so, instead of being waited for.
        let back = pictures.iter().find(|p| p.name() == "back.png").unwrap();
        std::fs::write(back.path(), b"not a picture").unwrap();
        e.large_picture(back);
        e.settle(Duration::from_secs(30));
        assert!(matches!(e.large_picture(back), super::Large::Unreadable));
        e.run(Command::SongAdd { title: "Senza file".into(), artist: "Nessuno".into(), album: String::new() }).unwrap();
        let without = songs(&mut e, "senza file")[0]["id"].as_str().unwrap().to_owned();
        assert!(e.album_pictures(&without).pictures.is_empty());
        assert!(e.run(Command::AlbumPictures { id: "nessuno".into() }).is_err());
    }

    /// Lyrics go into the file, another computer reads them from there, and a song without a file
    /// says why it has none.
    #[test]
    fn lyrics_are_written_into_the_file() {
        let (outside, root, dir) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        crate::demo::write_album(outside.path(), 0, 1, 1).unwrap();
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.run(Command::Import { paths: vec![outside.path().to_owned()] }).unwrap();
        e.settle(Duration::from_secs(30));
        let id = songs(&mut e, "")[0]["id"].as_str().unwrap().to_owned();
        let lyrics = |e: &mut Engine, id: &str| e.run(Command::Lyrics { id: id.to_owned() });
        // The demonstration's first song carries lyrics of its own.
        assert!(lyrics(&mut e, &id).unwrap()["lyrics"].as_str().unwrap().starts_with("Al molo nove"));
        let words = "Prima riga\r\nseconda riga, è così";
        e.run(Command::LyricsSet { id: id.clone(), text: words.into() }).unwrap();
        e.settle(Duration::from_secs(30));
        let other = tempfile::tempdir().unwrap();
        let mut b = Engine::isolated(other.path(), Some(root.path().to_owned()));
        b.settle(Duration::from_secs(30));
        assert_eq!(lyrics(&mut b, &id).unwrap()["lyrics"], "Prima riga\nseconda riga, è così");
        assert!(e.run(Command::LyricsSet { id: id.clone(), text: "x".repeat(100_000) }).is_err());
        // Lyrics with times in them are timed lyrics too.
        e.run(Command::LyricsSet { id: id.clone(), text: "[00:03.00]Due\n[00:01.00]Uno".into() }).unwrap();
        let timed = &lyrics(&mut e, &id).unwrap()["timed"];
        assert_eq!((timed[0]["ms"].as_u64(), timed[0]["text"].as_str()), (Some(1000), Some("Uno")));
        e.run(Command::LyricsSet { id: id.clone(), text: String::new() }).unwrap();
        assert_eq!(lyrics(&mut e, &id).unwrap()["lyrics"], "");
        assert_eq!(lyrics(&mut e, &id).unwrap()["timed"].as_array().map(Vec::len), Some(0));
        e.run(Command::SongAdd { title: "Senza file".into(), artist: "Nessuno".into(), album: String::new() }).unwrap();
        let without = songs(&mut e, "senza file")[0]["id"].as_str().unwrap().to_owned();
        assert!(lyrics(&mut e, &without).is_err());
        assert!(e.run(Command::LyricsSet { id: without, text: "x".into() }).is_err());
    }

    /// From files elsewhere on disk to songs in the shared folder, edited, put in a playlist,
    /// exported and read back; adding the same files again adds nothing.
    #[test]
    fn import_edit_and_playlists_end_to_end() {
        let (outside, root, dir) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        crate::demo::write_album(outside.path(), 0, 3, 1).unwrap();
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        for _ in 0..2 {
            e.run(Command::Import { paths: vec![outside.path().to_owned()] }).unwrap();
            e.settle(Duration::from_secs(30));
        }
        let all = songs(&mut e, "");
        assert_eq!(all.len(), 3);
        let id = all[0]["id"].as_str().unwrap().to_owned();
        assert!(all[0]["duration_ms"].as_u64().unwrap() > 500);
        let tags = TagEdit { title: Some("Titolo nuovo".into()), year: Some(1999), ..TagEdit::default() };
        e.run(Command::Edit { ids: vec![id.clone()], tags }).unwrap();
        let list = e.run(Command::PlaylistNew { name: "Mia".into(), items: vec![Item::local(&id)] }).unwrap();
        let file = outside.path().join("Mia.m3u8");
        let list = list["id"].as_str().unwrap().to_owned();
        e.run(Command::PlaylistExport { id: list, path: file.clone() }).unwrap();
        assert_eq!(e.run(Command::PlaylistImport { path: file }).unwrap()["songs"], 1);
        e.settle(Duration::from_secs(30));
        // Another computer reads the edit from the file itself.
        let other = tempfile::tempdir().unwrap();
        let mut b = Engine::isolated(other.path(), Some(root.path().to_owned()));
        b.settle(Duration::from_secs(30));
        assert_eq!(songs(&mut b, "titolo nuovo")[0]["year"], 1999);
        assert_eq!(b.library().unwrap().playlists().len(), 2);
        let item = Item::local(&id);
        let meta = b.meta(&item);
        for _ in 0..500 {
            if b.picture(&item, &meta).is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(b.picture(&item, &meta).is_some(), "the picture inside the file is shown");
    }

    /// The last word of an addition says how many files it left out, all of them are listed with
    /// the reason, and a file cut short says so when it is played.
    #[test]
    fn files_that_cannot_be_read_are_reported() {
        let (outside, root, dir) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        crate::demo::write_album(outside.path(), 0, 1, 1).unwrap();
        std::fs::write(outside.path().join("rotto.mp3"), b"not music").unwrap();
        // One second of sound whose header says four minutes, in a form no decoder takes.
        let mut bytes = crate::demo::wav(1, 1);
        bytes[20..22].copy_from_slice(&3u16.to_le_bytes());
        bytes[24..32].copy_from_slice(&[33, 0, 0, 0, 33, 0, 0, 0]);
        std::fs::write(outside.path().join("Corto.wav"), &bytes).unwrap();
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.run(Command::Import { paths: vec![outside.path().to_owned()] }).unwrap();
        e.settle(Duration::from_secs(30));
        let last = e.notices.last().unwrap();
        assert!(last.error && last.text == super::NOT_ADDED, "the left-out files are the word in view");
        assert_eq!(e.not_added.len(), 1);
        assert!(e.not_added[0].0.ends_with("rotto.mp3"));
        assert_eq!(e.run(Command::Info).unwrap()["not_added"].as_array().unwrap().len(), 1);
        assert!(e.failure().unwrap().contains("rotto.mp3"), "the command line is given every file");
        // An earlier error does not hide them.
        e.error("Spotify: {}", "earlier");
        e.notices.rotate_right(1);
        let all = e.failure().unwrap();
        assert!(all.contains("earlier") && all.contains("rotto.mp3"), "{all}");
        let cut = songs(&mut e, "corto");
        let id = cut[0]["id"].as_str().unwrap().to_owned();
        assert!(e.library().unwrap().track(&id).unwrap().info.cut_short());
        e.run(Command::Play { items: vec![Item::local(&id)], start: 0 }).unwrap();
        let said = |e: &Engine| e.notices.iter().any(|n| n.error && n.subject == "Corto" && n.detail == super::DAMAGED);
        for _ in 0..500 {
            e.tick();
            if said(&e) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(said(&e), "{:?}", e.notices);
        // A later addition with nothing to add lets the earlier list and its notice go.
        let empty = tempfile::tempdir().unwrap();
        e.run(Command::Import { paths: vec![empty.path().to_owned()] }).unwrap();
        e.settle(Duration::from_secs(30));
        assert!(e.not_added.is_empty());
        assert!(!e.notices.iter().any(|n| n.text == super::NOT_ADDED));
    }

    /// A file left out from a folder whose name is not valid text is still listed, not a panic.
    /// Only Linux lets such a folder be made; macOS refuses the name.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_path_that_is_not_text_is_listed() {
        use std::os::unix::ffi::OsStrExt;
        let (outside, root, dir) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let odd = outside.path().join(std::ffi::OsStr::from_bytes(b"cartella \xff"));
        std::fs::create_dir(&odd).unwrap();
        std::fs::write(odd.join("rotto.mp3"), b"not music").unwrap();
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.run(Command::Import { paths: vec![outside.path().to_owned()] }).unwrap();
        e.settle(Duration::from_secs(30));
        let info = e.run(Command::Info).unwrap();
        assert!(info["not_added"][0]["path"].as_str().unwrap().ends_with("rotto.mp3"));
    }

    /// A folder added without copying: its songs are in the library and play from where they are,
    /// nothing is copied, an edit goes into the file there, and once the folder is taken away they
    /// stay as songs without a file.
    #[test]
    fn a_folder_is_added_without_copying() {
        let (outside, root, dir) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        crate::demo::write_album(outside.path(), 0, 3, 1).unwrap();
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.settle(Duration::from_secs(30));
        let inside = root.path().join("Music");
        assert!(e.run(Command::FolderAdd { path: inside }).is_err(), "the library's own folder is refused");
        let path = outside.path().to_owned();
        e.run(Command::FolderAdd { path: path.clone() }).unwrap();
        assert!(e.run(Command::FolderAdd { path: path.clone() }).is_err(), "a folder is added once");
        e.settle(Duration::from_secs(30));
        assert!(e.notices.iter().any(|n| n.text == "Songs added from the folder: {}" && n.detail == "3"));
        let all = songs(&mut e, "");
        assert_eq!(all.len(), 3);
        let id = all[0]["id"].as_str().unwrap().to_owned();
        let file = e.library().unwrap().file(&id).unwrap();
        assert!(file.starts_with(outside.path()), "{file:?}");
        let copied = walkdir(&root.path().join("Music"));
        assert_eq!(copied, 0, "nothing is copied into the library");
        let tags = TagEdit { title: Some("Titolo nuovo".into()), ..TagEdit::default() };
        e.run(Command::Edit { ids: vec![id.clone()], tags }).unwrap();
        assert_eq!(musiccraft_library::tags::read(&file, "x.mp3").unwrap().title, "Titolo nuovo");
        // A playlist exported with these songs is read back to the same songs.
        let list = e.run(Command::PlaylistNew { name: "Fuori".into(), items: vec![Item::local(&id)] }).unwrap();
        let m3u = dir.path().join("Fuori.m3u8");
        e.run(Command::PlaylistExport { id: list["id"].as_str().unwrap().to_owned(), path: m3u.clone() }).unwrap();
        assert_eq!(e.run(Command::PlaylistImport { path: m3u }).unwrap()["songs"], 1);
        e.run(Command::FolderRemove { path }).unwrap();
        e.settle(Duration::from_secs(30));
        assert_eq!(songs(&mut e, "").len(), 3, "the songs stay");
        assert!(e.library().unwrap().file(&id).is_none());
        assert!(e.library().unwrap().track(&id).unwrap().presence.needs_service());
    }

    /// An endless mix keeps the queue going from a smart playlist's rules, never brings back a
    /// song within the recent window while others are left, stops adding on request, and ends,
    /// saying so, when its playlist is deleted.
    #[test]
    fn an_endless_mix_keeps_the_queue_going() {
        let (root, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.settle(Duration::from_secs(30));
        let n = super::MIX_RECENT + 20;
        for i in 0..n {
            let (title, artist) = (format!("Brano {i}"), "Ada Verdi".to_owned());
            e.run(Command::SongAdd { title, artist, album: String::new() }).unwrap();
        }
        let list = e.run(Command::SmartNew { name: "Tutto".into(), rules: Rules::default() }).unwrap();
        let id = list["id"].as_str().unwrap().to_owned();
        let plain = e.run(Command::PlaylistNew { name: "Mia".into(), items: Vec::new() }).unwrap();
        let plain = plain["id"].as_str().unwrap().to_owned();
        assert!(e.run(Command::PlaySmart { id: plain, endless: true }).is_err(), "only a smart playlist");
        e.run(Command::PlaySmart { id: id.clone(), endless: true }).unwrap();
        assert_eq!(e.mix(), Some(id.as_str()));
        for _ in 0..(3 * n) {
            e.run(Command::Next).unwrap();
            e.tick();
            assert!(e.queue.upcoming() > 0, "the queue never runs out");
        }
        let played: Vec<&Item> = e.queue.items().iter().take(e.queue.position() + 1).collect();
        assert!(played.len() > 2 * n);
        for w in played.windows(super::MIX_RECENT + 1) {
            let last = w.last().unwrap();
            assert!(!w[..w.len() - 1].contains(last), "no song comes back within the recent window");
        }
        e.run(Command::MixStop).unwrap();
        let length = e.queue.items().len();
        e.run(Command::QueueGo { index: length - 1 }).unwrap();
        e.tick();
        assert_eq!(e.queue.items().len(), length, "stopped: nothing more is added, the queue stays");
        e.run(Command::PlaySmart { id: id.clone(), endless: true }).unwrap();
        e.run(Command::PlaylistDelete { id }).unwrap();
        e.notices.clear();
        e.tick();
        assert!(e.mix().is_none(), "ended at once, even with songs still waiting");
        assert!(e.notices.iter().any(|n| n.text.contains("endless mix ended")));
        // A playlist's limit is for the playlist: the mix draws on every song that matches.
        let rules = Rules { limit: 3, ..Rules::default() };
        let small = e.run(Command::SmartNew { name: "Tre".into(), rules }).unwrap();
        let small = small["id"].as_str().unwrap().to_owned();
        e.run(Command::PlaySmart { id: small, endless: true }).unwrap();
        for _ in 0..20 {
            e.run(Command::Next).unwrap();
            e.tick();
        }
        let from = e.queue.items().len() - 20;
        let mut ids: Vec<&str> = e.queue.items()[from..].iter().map(|i| i.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert!(ids.len() > 3, "more songs than the playlist's limit");

        // Rules that match one song only: it comes again after itself, and the queue goes on.
        let rule = Rule { field: Field::Artist, op: Op::Is, value: "Bruno Neri".into() };
        let one = Rules { rules: vec![rule], ..Rules::default() };
        let song = e.run(Command::SongAdd { title: "Unico".into(), artist: "Bruno Neri".into(), album: String::new() });
        let song = song.unwrap()["ids"][0].as_str().unwrap().to_owned();
        let only = e.run(Command::SmartNew { name: "Uno".into(), rules: one }).unwrap();
        let only = only["id"].as_str().unwrap().to_owned();
        e.run(Command::PlaySmart { id: only, endless: true }).unwrap();
        for _ in 0..3 {
            let before = e.queue.position();
            e.run(Command::Next).unwrap();
            e.tick();
            assert!(e.queue.position() > before, "the queue goes on");
            assert_eq!(e.queue.current().map(|i| i.id.as_str()), Some(song.as_str()));
        }
        assert!(e.mix().is_some());
    }

    /// Timed lyrics kept beside a song come into the library with it.
    #[test]
    fn timed_lyrics_beside_a_song_come_with_it() {
        let (outside, root, dir) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        crate::demo::write_album(outside.path(), 1, 1, 30).unwrap();
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.run(Command::Import { paths: vec![outside.path().to_owned()] }).unwrap();
        e.settle(Duration::from_secs(30));
        let id = e.library().unwrap().tracks().next().unwrap().id.clone();
        let file = e.library().unwrap().file(&id).unwrap();
        assert!(!file.starts_with(outside.path()), "copied into the library");
        let timed = e.run(Command::Lyrics { id }).unwrap()["timed"].as_array().unwrap().len();
        assert!(timed > 3, "the .lrc file came along");
    }

    /// Files below a folder.
    fn walkdir(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| if e.path().is_dir() { walkdir(&e.path()) } else { 1 })
            .sum()
    }

    /// A stand-in for a personal server that has one song, whatever is asked.
    fn server(id: &'static str, title: &'static str) -> Server {
        use std::io::{BufRead, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                let mut line = String::new();
                let mut r = std::io::BufReader::new(s.try_clone().unwrap());
                r.read_line(&mut line).unwrap();
                while r.read_line(&mut String::new()).unwrap() > 2 {}
                let song = format!(r#"{{"id":"{id}","title":"{title}","artist":"Ada Verdi","duration":200}}"#);
                let songs = if line.contains("search3") { song } else { String::new() };
                let body = format!(r#"{{"subsonic-response":{{"status":"ok","searchResult3":{{"song":[{songs}]}}}}}}"#);
                write!(s, "HTTP/1.1 200 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).ok();
            }
        });
        Server::new(&url, "me", "secret").unwrap()
    }

    fn song(title: &str) -> Item {
        let meta = Meta { title: title.into(), artist: "Ada Verdi".into(), duration_ms: 200_000, ..Meta::default() };
        Item { source: Source::Server { account: "one".into() }, id: "a1".into(), meta: Some(meta) }
    }

    /// A song kept from one service stays in its playlist when the service changes, and is played
    /// from the new one, where it is found by itself; a song the new one lacks is said to be missing,
    /// and nothing else is played for it.
    #[test]
    fn songs_outlive_the_service_they_came_from() {
        let (root, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.settle(Duration::from_secs(30));
        e.use_server("one", server("a1", "Alba"));
        e.use_server("two", server("b7", "Alba"));
        let list =
            e.run(Command::PlaylistNew { name: "Mia".into(), items: vec![song("Alba"), song("Notte")] }).unwrap();
        let items = e.playlist_items(list["id"].as_str().unwrap()).unwrap();
        assert!(items.iter().all(|i| i.source == Source::Local));
        e.run(Command::ServerRemove { name: "one".into() }).unwrap();
        e.use_server("two", server("b7", "Alba"));
        e.run(Command::ActiveService { service: "server:two".into() }).unwrap();
        e.run(Command::FindAll).unwrap();
        e.settle(Duration::from_secs(30));
        assert_eq!(e.coverage(), (2, 1, 1));
        assert_eq!(e.library().unwrap().track(&items[0].id).unwrap().links["server:two"].id, "b7");
        e.run(Command::Play { items: items.clone(), start: 1 }).unwrap();
        assert!(e.now().item.is_none());
        assert!(e.notices.iter().any(|n| n.error && n.subject == "Notte"));
    }

    /// With a service that plays only in its own app, the song's page is opened and the queue waits
    /// there instead of running through every page.
    #[test]
    fn a_song_is_opened_in_the_services_own_app() {
        let (root, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.settle(Duration::from_secs(30));
        e.run(Command::LibraryAdd { items: vec![song("Alba"), song("Notte")] }).unwrap();
        let ids: Vec<String> = e.library().unwrap().tracks().map(|t| t.id.clone()).collect();
        e.run(Command::ActiveService { service: "open:tidal".into() }).unwrap();
        let link = |to: &str| Command::LinkSet {
            id: ids[0].clone(),
            service: "open:tidal".into(),
            to: to.into(),
            art: String::new(),
        };
        assert!(e.run(link("https://example.org/track/1")).is_err());
        e.run(link("https://tidal.com/track/1")).unwrap();
        let items = ids.iter().map(|i| Item::local(i)).collect();
        e.run(Command::Play { items, start: 0 }).unwrap();
        for _ in 0..5 {
            e.tick();
        }
        assert_eq!((e.now().status, e.to_open.len()), (NowStatus::Elsewhere, 1));
        e.run(Command::Next).unwrap();
        assert_eq!(e.to_open[0], "https://tidal.com/track/1");
        assert!(e.to_open[1].contains("search") && e.to_open[1].contains("Ada%20Verdi"));
    }

    /// A library exported by another program becomes songs with their files, history and playlists;
    /// importing it again changes nothing, and what the person did since is kept.
    #[test]
    fn an_exported_library_is_taken_in_once() {
        let (outside, root, dir) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        crate::demo::write_album(&outside.path().join("Media"), 0, 2, 1).unwrap();
        let mut files: Vec<_> =
            std::fs::read_dir(outside.path().join("Media")).unwrap().map(|f| f.unwrap().path()).collect();
        files.sort();
        let song = |n: usize, name: &str, location: &str| {
            format!(
                "<key>{n}</key><dict><key>Track ID</key><integer>{n}</integer><key>Name</key><string>{name}</string>\
                 <key>Artist</key><string>Ada</string><key>Play Count</key><integer>7</integer>\
                 <key>Rating</key><integer>60</integer><key>Location</key><string>{location}</string></dict>"
            )
        };
        let name = |i: usize| files[i].file_name().unwrap().to_str().unwrap().replace(' ', "%20");
        let xml = format!(
            "<plist><dict><key>Music Folder</key><string>file://localhost/Q:/Media/</string><key>Tracks</key><dict>{}{}{}</dict>\
             <key>Playlists</key><array><dict><key>Name</key><string>Mia</string><key>Playlist Persistent ID</key>\
             <string>P</string><key>Playlist Items</key><array><dict><key>Track ID</key><integer>3</integer></dict>\
             <dict><key>Track ID</key><integer>1</integer></dict></array></dict></array></dict></plist>",
            song(1, "Uno", &format!("file://localhost/Q:/Media/{}", name(0))),
            song(2, "Due", &format!("file://localhost/Q:/Media/{}", name(1))),
            song(3, "Solo in streaming", "file://localhost/Q:/Media/manca.mp3"),
        );
        let path = outside.path().join("Library.xml");
        std::fs::write(&path, xml).unwrap();
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.settle(Duration::from_secs(30));
        e.run(Command::ExportedRead { path: path.clone() }).unwrap();
        e.settle(Duration::from_secs(30));
        let seen = e.incoming.take().unwrap();
        assert_eq!((seen.songs, seen.files, seen.playlists), (3, 2, 1));
        for round in 0..2 {
            e.run(Command::ExportedImport { path: path.clone(), copy: true }).unwrap();
            e.settle(Duration::from_secs(30));
            let lib = e.library().unwrap();
            assert_eq!((lib.len(), lib.playlists().len()), (3, 1), "{:?}", e.notices);
            assert!(lib.tracks().all(|t| t.plays == 7));
            let first = lib.playlists()[0].items[1].id.clone();
            assert_eq!(lib.track(&first).unwrap().rating, if round == 0 { 3 } else { 5 });
            assert!(lib.file(&first).unwrap().starts_with(root.path()));
            assert!(lib.file(&lib.playlists()[0].items[0].id).is_none());
            e.run(Command::Rate { ids: vec![first], stars: 5 }).unwrap();
        }
        assert!(files.iter().all(|f| f.exists()), "the original files stay");
    }

    /// The output chosen is a setting of this computer, kept whether or not it is connected and
    /// never written to the shared folder; none follows the system's default.
    #[test]
    fn an_output_is_chosen_for_this_computer() {
        let (root, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut e = Engine::isolated(dir.path(), Some(root.path().to_owned()));
        e.settle(Duration::from_secs(30));
        e.run(Command::Output { name: Some("  Casse USB  ".into()) }).unwrap();
        assert_eq!(e.run(Command::Outputs).unwrap()["chosen"], "Casse USB");
        assert!(e.run(Command::Output { name: Some("x".repeat(600)) }).is_err());
        e.save_now();
        assert_eq!(e.settings.output.as_deref(), Some("Casse USB"));
        for f in root.path().join("Library").read_dir().unwrap() {
            let text = std::fs::read_to_string(f.unwrap().path()).unwrap_or_default();
            assert!(!text.contains("Casse USB"), "another computer has other outputs");
        }
        e.run(Command::Output { name: Some(String::new()) }).unwrap();
        assert!(e.settings.output.is_none(), "an empty name follows the default");
    }

    /// Commands survive the trip through JSON that the command line takes them on.
    #[test]
    fn commands_are_data() {
        let text = r#"{"cmd":"play","items":[{"source":"local","id":"x"},{"source":"server","account":"casa","id":"9"}],"start":1}"#;
        let c: Command = serde_json::from_str(text).unwrap();
        assert!(matches!(&c, Command::Play { items, start: 1 } if items.len() == 2));
    }
}
