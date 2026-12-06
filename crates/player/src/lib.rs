//! Audio playback: files and network streams, on a thread of its own.
//!
//! The sound device is opened at the first play, and a computer without one gets an error
//! message, never a crash. The next song can be handed over early ([`Player::preload`]), so
//! songs follow each other without a gap.
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

mod health;
mod heard;
mod level;
pub mod stream;

pub use level::Reader;
use rodio::decoder::DecoderBuilder;
use rodio::source::Source;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// The error of a file that opened but gave no sound at all.
pub const NO_SOUND: &str = "no sound could be read from the file";

/// The error of a file whose decoder gave up on it.
pub const CANNOT_DECODE: &str = "the file cannot be decoded";

/// What to play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    File(PathBuf),
    /// An address; `live` for an endless stream such as a radio station.
    Url {
        url: String,
        live: bool,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Stopped,
    /// Opening a file or filling a stream's buffer.
    Loading,
    Playing,
    Paused,
    /// The song ended and nothing was preloaded.
    Ended,
    Failed,
}

/// What the player is doing now.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub status: Status,
    /// The number given by the `load` or `preload` call of the current song.
    pub current: u64,
    pub position: Duration,
    pub error: String,
    /// The song a radio station says it is playing.
    pub stream_title: String,
    /// The output chosen is not there, so the song plays on the system's default one.
    pub fallback: bool,
    /// While loading: whether the song waits, paused, once it is open.
    pub opens_paused: bool,
}

/// A sound output of this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// The name the system gives it, which is also how it is chosen.
    pub name: String,
    /// The system's default output.
    pub default: bool,
}

/// The outputs songs can play on, each name once, in the system's order.
pub fn outputs() -> Vec<Output> {
    use rodio::DeviceTrait;
    use rodio::cpal::traits::HostTrait;
    let host = rodio::cpal::default_host();
    let default = host.default_output_device().and_then(|d| d.description().ok()).map(|d| d.name().to_owned());
    let mut out: Vec<Output> = Vec::new();
    for d in host.output_devices().into_iter().flatten() {
        let Ok(desc) = d.description() else { continue };
        if desc.driver() == Some("null") || out.iter().any(|o| o.name == desc.name()) {
            continue;
        }
        out.push(Output { name: desc.name().to_owned(), default: default.as_deref() == Some(desc.name()) });
        // A system cannot have more outputs than anyone could choose from.
        if out.len() >= 64 {
            break;
        }
    }
    out
}

enum Cmd {
    Load {
        input: Input,
        level: Option<Reader>,
        number: u64,
        start: Duration,
        paused: bool,
    },
    Preload {
        input: Input,
        level: Option<Reader>,
        number: u64,
    },
    Opened {
        number: u64,
        cancel: stream::Cancel,
        result: Result<Opened, String>,
    },
    /// `during`: the song that was opening when the press was made, whose choice the state
    /// already holds.
    Play {
        during: Option<u64>,
    },
    Pause {
        during: Option<u64>,
    },
    Seek(Duration),
    Volume(f32),
    Stop,
    Output(Option<String>),
}

/// A handle to the playback thread.
pub struct Player {
    tx: Sender<Cmd>,
    state: Arc<Mutex<State>>,
    number: u64,
    /// Even volume, shared with every song opened.
    even: Arc<AtomicBool>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}

impl Player {
    pub fn new() -> Player {
        let (tx, rx) = channel();
        let state = Arc::new(Mutex::new(State::default()));
        let even = Arc::new(AtomicBool::new(false));
        let (thread_state, own, thread_even) = (state.clone(), tx.clone(), even.clone());
        let spawned = std::thread::Builder::new()
            .name("audio".to_owned())
            .spawn(move || Thread::new(thread_state, own, thread_even).run(&rx));
        if let Err(e) = spawned {
            let mut s = lock(&state);
            s.status = Status::Failed;
            s.error = e.to_string();
        }
        Player { tx, state, number: 0, even }
    }

    fn send(&self, cmd: Cmd) {
        // The thread ends only with the program.
        self.tx.send(cmd).ok();
    }

    /// Plays `input` from `start`, instead of what is playing. Returns the song's number.
    ///
    /// `level` reads a file's factor for even volume, on the thread that opens it.
    pub fn load(&mut self, input: Input, level: Option<Reader>, start: Duration, paused: bool) -> u64 {
        self.number += 1;
        let number = self.number;
        {
            let mut s = lock(&self.state);
            *s = State {
                status: Status::Loading,
                current: number,
                position: start,
                opens_paused: paused,
                ..State::default()
            };
        }
        self.send(Cmd::Load { input, level, number, start, paused });
        number
    }

    /// Gets the next song ready, to follow the current one without a gap.
    pub fn preload(&mut self, input: Input, level: Option<Reader>) -> u64 {
        self.number += 1;
        self.send(Cmd::Preload { input, level, number: self.number });
        self.number
    }

    pub fn play(&self) {
        let during = self.mark_opening(false);
        self.send(Cmd::Play { during });
    }

    pub fn pause(&self) {
        let during = self.mark_opening(true);
        self.send(Cmd::Pause { during });
    }

    /// While a song is opening, the state shows a pause or a play at once, before the audio thread
    /// takes the command, so that a second Play/Pause right after reads it. Returns the song
    /// opening, if any: the song takes the choice from the state when it is installed, so its
    /// command has nothing left to do once it is.
    fn mark_opening(&self, paused: bool) -> Option<u64> {
        let mut s = lock(&self.state);
        (s.status == Status::Loading).then(|| {
            s.opens_paused = paused;
            s.current
        })
    }

    pub fn seek(&self, to: Duration) {
        self.send(Cmd::Seek(to));
    }

    /// Turns even volume on or off, at once for the song playing and the one prepared to follow.
    pub fn set_even(&self, on: bool) {
        self.even.store(on, Ordering::Relaxed);
    }

    /// 0 to 1.
    pub fn set_volume(&self, volume: f32) {
        self.send(Cmd::Volume(volume.clamp(0.0, 1.0)));
    }

    pub fn stop(&self) {
        self.send(Cmd::Stop);
    }

    /// Plays on the output of that name from the next song on; `None` follows the system's
    /// default. An output that is not there gives way to the default, and is tried again at each
    /// song until it is back.
    pub fn set_output(&self, name: Option<String>) {
        self.send(Cmd::Output(name));
    }

    pub fn state(&self) -> State {
        lock(&self.state).clone()
    }
}

type Boxed = Box<dyn Source + Send>;

struct Opened {
    source: Boxed,
    title: Arc<Mutex<String>>,
    /// Set at the song's first sample.
    heard: Arc<AtomicBool>,
}

impl Opened {
    /// A file, made louder or softer by its tags while even volume is on; a stream as it comes.
    fn leveled(self, input: &Input, level: Option<Reader>, even: Arc<AtomicBool>) -> Opened {
        let gain = match (input, level) {
            (Input::File(path), Some(read)) => read(path).unwrap_or(1.0),
            _ => return self,
        };
        Opened { source: Box::new(level::Leveled::new(self.source, gain, even)), ..self }
    }
}

/// A song being opened on a thread of its own, because a slow station can take long to answer.
struct Opening {
    number: u64,
    cancel: stream::Cancel,
    start: Duration,
    paused: bool,
    /// It follows the current song instead of replacing it.
    next: bool,
}

/// The song prepared to follow the current one.
struct Next {
    number: u64,
    title: Arc<Mutex<String>>,
    cancel: stream::Cancel,
    heard: Arc<AtomicBool>,
}

struct Thread {
    state: Arc<Mutex<State>>,
    tx: Sender<Cmd>,
    opening: Option<Opening>,
    device: Option<rodio::stream::MixerDeviceSink>,
    /// The errors of the device's stream, while it is open.
    health: health::Health,
    player: Option<rodio::Player>,
    volume: f32,
    current: u64,
    next: Option<Next>,
    title: Arc<Mutex<String>>,
    /// Whether the current song gave any sound.
    heard: Arc<AtomicBool>,
    cancel: stream::Cancel,
    even: Arc<AtomicBool>,
    /// The output chosen; `None` for the system's default.
    output: Option<String>,
    /// The open device is the default one, standing in for the output chosen.
    standing_in: bool,
    /// The song that, when it was installed, took the choice pressed while it was opening.
    took_choice: Option<u64>,
}

impl Thread {
    fn new(state: Arc<Mutex<State>>, tx: Sender<Cmd>, even: Arc<AtomicBool>) -> Thread {
        Thread {
            even,
            state,
            tx,
            opening: None,
            device: None,
            health: health::Health::default(),
            player: None,
            volume: 1.0,
            current: 0,
            next: None,
            title: Arc::default(),
            heard: Arc::new(AtomicBool::new(true)),
            cancel: stream::Cancel::default(),
            output: None,
            standing_in: false,
            took_choice: None,
        }
    }

    fn run(mut self, rx: &Receiver<Cmd>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(60)) {
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.watch();
        }
        self.cancel.cancel();
    }

    fn fail(&mut self, number: u64, error: String) {
        let mut s = lock(&self.state);
        if s.current == number {
            s.status = Status::Failed;
            s.error = error;
        }
    }

    fn set_status(&self, status: Status) {
        lock(&self.state).status = status;
    }

    fn drop_player(&mut self) {
        self.cancel.cancel();
        if let Some(o) = self.opening.take() {
            o.cancel.cancel();
        }
        if let Some(n) = self.next.take() {
            n.cancel.cancel();
        }
        if let Some(p) = self.player.take() {
            p.stop();
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Load { input, level, number, start, paused } => {
                self.drop_player();
                // The output chosen may be back.
                if self.standing_in {
                    self.device = None;
                }
                self.current = number;
                self.begin(
                    input,
                    level,
                    Opening { number, cancel: stream::Cancel::default(), start, paused, next: false },
                );
            }
            // While another output stands in, the next song waits for its own load, which looks
            // for the output chosen again.
            Cmd::Preload { .. } if self.standing_in => {}
            Cmd::Preload { input, level, number } => {
                let idle = self.player.as_ref().is_none_or(rodio::Player::empty);
                if self.next.is_none() && self.opening.is_none() && !idle {
                    let cancel = stream::Cancel::default();
                    self.begin(
                        input,
                        level,
                        Opening { number, cancel, start: Duration::ZERO, paused: false, next: true },
                    );
                }
            }
            Cmd::Opened { number, cancel, result } => {
                let Some(o) = self.opening.take_if(|o| o.number == number) else {
                    cancel.cancel();
                    return;
                };
                match result {
                    Ok(opened) if o.next => {
                        if let Some(p) = &self.player {
                            p.append(opened.source);
                            self.next = Some(Next { number, title: opened.title, cancel, heard: opened.heard });
                        }
                    }
                    Ok(opened) => {
                        if let Err(e) = self.play(opened, cancel, &o) {
                            self.fail(number, e);
                        }
                    }
                    // A next song that cannot be opened is reported when its turn comes.
                    Err(_) if o.next => {}
                    Err(e) => self.fail(number, e),
                }
            }
            // A press made while this song was opening was taken when it was installed; a later
            // press may have come since, so the older command must not undo it.
            Cmd::Play { during } | Cmd::Pause { during } if self.taken(during) => {}
            Cmd::Play { .. } => {
                if let Some(p) = &self.player {
                    p.play();
                    self.set_status(Status::Playing);
                } else {
                    self.open_paused(false);
                }
            }
            Cmd::Pause { .. } => {
                if let Some(p) = &self.player {
                    p.pause();
                    self.set_status(Status::Paused);
                } else {
                    self.open_paused(true);
                }
            }
            Cmd::Seek(to) => {
                if let Some(p) = &self.player
                    && p.try_seek(to).is_ok()
                {
                    lock(&self.state).position = to;
                }
            }
            Cmd::Volume(v) => {
                self.volume = v;
                if let Some(p) = &self.player {
                    // Loudness is heard on a curve: half way along the slider sounds half as loud.
                    p.set_volume(v * v);
                }
            }
            Cmd::Output(name) => {
                if name != self.output {
                    self.output = name;
                    // Opened again at the next song; what plays now stops, and the engine starts
                    // it again where it was.
                    self.drop_player();
                    self.device = None;
                    self.health = health::Health::default();
                }
            }
            Cmd::Stop => {
                self.drop_player();
                let mut s = lock(&self.state);
                *s = State { current: s.current, ..State::default() };
            }
        }
    }

    /// Whether a press made while song `during` was opening was already taken by that song, now
    /// installed. When the song was installed without reading the choice (a stop came between),
    /// the command still counts.
    fn taken(&self, during: Option<u64>) -> bool {
        during.is_some_and(|n| self.player.is_some() && self.current == n && self.took_choice == Some(n))
    }

    /// While a song is being opened: whether it waits, paused, once it is open. A pause or a play
    /// asked for meanwhile is kept for it instead of being lost. `Player::pause` and `Player::play`
    /// write the newest choice into the state before their command is queued, so the state wins
    /// over a command that is older than it.
    fn open_paused(&mut self, paused: bool) {
        if let Some(o) = self.opening.as_mut().filter(|o| !o.next) {
            let s = lock(&self.state);
            o.paused = if s.current == o.number && s.status == Status::Loading { s.opens_paused } else { paused };
        }
    }

    /// Opens a song on another thread, which answers with `Opened`.
    fn begin(&mut self, input: Input, level: Option<Reader>, o: Opening) {
        let (tx, cancel, number, even) = (self.tx.clone(), o.cancel.clone(), o.number, self.even.clone());
        self.opening = Some(o);
        let spawned = std::thread::Builder::new().name("open".to_owned()).spawn(move || {
            let result = open_safely(&input, &cancel).map(|o| o.leveled(&input, level, even));
            // The audio thread ends only with the program.
            tx.send(Cmd::Opened { number, cancel, result }).ok();
        });
        if let Err(e) = spawned {
            self.opening = None;
            self.fail(number, e.to_string());
        }
    }

    fn play(&mut self, opened: Opened, cancel: stream::Cancel, o: &Opening) -> Result<(), String> {
        let (start, paused) = (o.start, o.paused);
        if self.device.is_none() {
            let (mut device, health, standing_in) = open_device(self.output.as_deref())?;
            device.log_on_drop(false);
            self.device = Some(device);
            self.health = health;
            self.standing_in = standing_in;
        }
        lock(&self.state).fallback = self.standing_in;
        let Some(device) = &self.device else { return Err("no sound device".to_owned()) };
        let player = rodio::Player::connect_new(device.mixer());
        player.pause();
        player.set_volume(self.volume * self.volume);
        player.append(opened.source);
        // A song started part way through may have nothing left to give.
        self.heard = if start.is_zero() { opened.heard } else { Arc::new(AtomicBool::new(true)) };
        if !start.is_zero() {
            player.play();
            // A stream that cannot seek starts from its beginning.
            player.try_seek(start).ok();
        }
        {
            // The newest choice made while it was opening, read and published under one lock so
            // that a press meanwhile is not lost.
            let mut s = lock(&self.state);
            let took = s.current == o.number && s.status == Status::Loading;
            self.took_choice = took.then_some(o.number);
            let paused = if took { s.opens_paused } else { paused };
            if paused {
                player.pause();
            } else {
                player.play();
            }
            s.status = if paused { Status::Paused } else { Status::Playing };
        }
        self.title = opened.title;
        self.cancel = cancel;
        self.player = Some(player);
        Ok(())
    }

    fn watch(&mut self) {
        if self.device.is_some() && self.health.broken() {
            self.lose_device();
        }
        let Some(p) = &self.player else { return };
        if let Some(n) = self.next.take() {
            if p.len() <= 1 {
                self.current = n.number;
                self.title = n.title;
                self.cancel = n.cancel;
                self.heard = n.heard;
                let mut s = lock(&self.state);
                s.current = n.number;
                s.stream_title.clear();
            } else {
                self.next = Some(n);
            }
        }
        let mut s = lock(&self.state);
        if s.current != self.current {
            return;
        }
        s.position = p.get_pos();
        let title = lock(&self.title);
        if *title != s.stream_title {
            s.stream_title.clone_from(&title);
        }
        if p.empty() && s.status == Status::Playing {
            if self.heard.load(Ordering::Relaxed) {
                s.status = Status::Ended;
            } else {
                s.status = Status::Failed;
                NO_SOUND.clone_into(&mut s.error);
            }
        }
    }
}

impl Thread {
    /// Lets a broken device go, so that its stream stops and the next play opens it again.
    fn lose_device(&mut self) {
        // A song being opened to replace the current one carries on: it opens the device again
        // when it is ready. Only a preloaded next song goes with the old player.
        let replacing = self.opening.take_if(|o| !o.next);
        self.drop_player();
        self.opening = replacing;
        self.device = None;
        self.health = health::Health::default();
        if self.opening.is_some() {
            return;
        }
        let mut s = lock(&self.state);
        // A song asked for but not yet started is left to its own load.
        if s.current == self.current && matches!(s.status, Status::Playing | Status::Paused | Status::Loading) {
            s.status = Status::Failed;
            s.error = "the sound device stopped working; play the song again to retry".to_owned();
        }
    }
}

/// The output chosen by name, else the default output device, or else another one that works,
/// with our own error callback; and whether the output chosen was not there. Each try has a count
/// of its own, so that what a failed try reported is not held against the device that opens.
fn open_device(wanted: Option<&str>) -> Result<(rodio::stream::MixerDeviceSink, health::Health, bool), String> {
    use rodio::DeviceTrait;
    use rodio::cpal::traits::HostTrait;
    let attempt = |builder: rodio::stream::DeviceSinkBuilder| {
        let health = health::Health::default();
        builder.with_error_callback(health.callback()).open_sink_or_fallback().map(|sink| (sink, health))
    };
    let named = |name: &str| {
        let devices = rodio::cpal::default_host().output_devices().ok()?;
        let chosen = devices.into_iter().find(|d| d.description().is_ok_and(|desc| desc.name() == name))?;
        rodio::stream::DeviceSinkBuilder::from_device(chosen).and_then(attempt).ok()
    };
    let other = || {
        let first = rodio::stream::DeviceSinkBuilder::from_default_device().and_then(attempt);
        first.or_else(|original| {
            let devices = rodio::cpal::default_host().output_devices().map_err(|_| original.to_string())?;
            devices
                .filter(|d| d.description().is_ok_and(|desc| desc.driver().is_some_and(|driver| driver != "null")))
                .find_map(|d| rodio::stream::DeviceSinkBuilder::from_device(d).and_then(attempt).ok())
                .ok_or_else(|| original.to_string())
        })
    };
    let ((sink, health), standing_in) = choose(wanted, named, other)?;
    Ok((sink, health, standing_in))
}

/// Opens the output chosen when it can, else another (`other`), and says whether that one is
/// standing in for the output chosen.
fn choose<T>(
    wanted: Option<&str>,
    named: impl FnOnce(&str) -> Option<T>,
    other: impl FnOnce() -> Result<T, String>,
) -> Result<(T, bool), String> {
    if let Some(found) = wanted.and_then(named) {
        return Ok((found, false));
    }
    other().map(|t| (t, wanted.is_some()))
}

/// Opens a song, turning a decoder that panics on a strange file (one that says its sample rate
/// is 0, for instance) into an error, so that the song is reported instead of loading forever.
fn open_safely(input: &Input, cancel: &stream::Cancel) -> Result<Opened, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| open(input, cancel))).unwrap_or_else(|_| {
        cancel.cancel();
        Err(CANNOT_DECODE.to_owned())
    })
}

fn open(input: &Input, cancel: &stream::Cancel) -> Result<Opened, String> {
    match input {
        Input::File(path) => {
            let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
            let len = file.metadata().map_err(|e| e.to_string())?.len();
            let mut b = DecoderBuilder::new()
                .with_data(std::io::BufReader::with_capacity(128 * 1024, file))
                .with_byte_len(len)
                .with_seekable(true)
                .with_gapless(true);
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                b = b.with_hint(&ext.to_ascii_lowercase());
            }
            let source = b.build().map_err(|e| e.to_string())?;
            let heard = Arc::new(AtomicBool::new(false));
            Ok(Opened { source: Box::new(heard::Heard::new(source, heard.clone())), title: Arc::default(), heard })
        }
        Input::Url { url, live } => {
            let s = stream::open(url, *live, cancel)?;
            let mut b = DecoderBuilder::new().with_data(s.reader).with_seekable(!live).with_gapless(true);
            if let Some(len) = s.len.filter(|_| !live) {
                b = b.with_byte_len(len);
            }
            if !s.mime.is_empty() {
                b = b.with_mime_type(&s.mime);
            }
            let source = b.build().map_err(|e| {
                cancel.cancel();
                e.to_string()
            })?;
            s.started.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(Opened { source: Box::new(source), title: s.title, heard: Arc::new(AtomicBool::new(true)) })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CANNOT_DECODE, Cmd, Input, Opening, State, Status, Thread, choose, open_safely, stream};
    use std::sync::{Arc, Mutex, atomic::AtomicBool};
    use std::time::Duration;

    /// A pause asked for while a song is still opening is kept: the song waits, paused, once it is
    /// open, and the state says so at once. A play asked for after it takes the pause back.
    #[test]
    fn a_pause_while_opening_is_kept_for_the_song() {
        let state = Arc::new(Mutex::new(State { status: Status::Loading, current: 1, ..State::default() }));
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut t = Thread::new(state.clone(), tx, Arc::new(AtomicBool::new(false)));
        let opening =
            |next| Opening { number: 1, cancel: stream::Cancel::default(), start: Duration::ZERO, paused: false, next };
        // What `Player::pause` and `Player::play` write before they queue their command.
        let press = |paused: bool| state.lock().unwrap().opens_paused = paused;
        t.opening = Some(opening(false));
        press(true);
        t.handle(Cmd::Pause { during: Some(1) });
        assert!(t.opening.as_ref().is_some_and(|o| o.paused));
        press(false);
        t.handle(Cmd::Play { during: Some(1) });
        assert!(t.opening.as_ref().is_some_and(|o| !o.paused));
        // Three quick presses (pause, play, pause) handled after all three: the last one counts,
        // whatever order the older commands come in.
        press(true);
        press(false);
        press(true);
        for cmd in [Cmd::Pause { during: Some(1) }, Cmd::Play { during: Some(1) }, Cmd::Pause { during: Some(1) }] {
            t.handle(cmd);
            assert!(t.opening.as_ref().is_some_and(|o| o.paused));
        }
        assert!(state.lock().unwrap().opens_paused);
        // A song prepared to follow is not the one the pause is for.
        t.opening = Some(opening(true));
        t.handle(Cmd::Pause { during: Some(1) });
        assert!(t.opening.as_ref().is_some_and(|o| !o.paused));
    }

    /// A file whose header says its sample rate is 0 makes the decoder panic; it is an error
    /// instead.
    #[test]
    fn a_file_that_upsets_the_decoder_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zero.wav");
        let mut wav = Vec::new();
        for part in [&b"RIFF"[..], &1_036u32.to_le_bytes(), b"WAVEfmt ", &16u32.to_le_bytes()] {
            wav.extend_from_slice(part);
        }
        // PCM, one channel, rate 0, 0 bytes a second, 1 byte a frame, 8 bits.
        for v in [1u16, 1, 0, 0, 0, 0, 1, 8] {
            wav.extend_from_slice(&v.to_le_bytes());
        }
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&1_000u32.to_le_bytes());
        wav.extend(std::iter::repeat_n(128u8, 1_000));
        std::fs::write(&path, &wav).unwrap();
        let result = open_safely(&Input::File(path), &stream::Cancel::default());
        assert_eq!(result.err().as_deref(), Some(CANNOT_DECODE));
    }

    #[test]
    fn a_missing_output_is_stood_in_for() {
        let named = |name: &str| (name == "Desk speakers").then_some("Desk speakers");
        let other = || Ok("System default");
        assert_eq!(choose(Some("Headphones"), named, other), Ok(("System default", true)));
        assert_eq!(choose(Some("Desk speakers"), named, other), Ok(("Desk speakers", false)));
        assert_eq!(choose(None, named, other), Ok(("System default", false)));
        let none = || Err::<&str, _>("no output".to_owned());
        assert!(choose(Some("Headphones"), named, none).is_err());
    }
}
