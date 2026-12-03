//! The play queue.

use musiccraft_library::Item;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

/// How the queue is shuffled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShuffleMode {
    /// In the order given.
    #[default]
    Off,
    /// Songs in a random order.
    Songs,
    /// Albums in a random order, the songs of each in their order.
    Albums,
}

/// Where a song belongs, for shuffling by albums. An empty album is a group of its own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Place {
    /// The album and its artist, in a form that compares equal for the same album.
    pub album: String,
    pub disc: u32,
    pub track: u32,
}

impl Place {
    fn order(&self) -> (u32, u32) {
        (self.disc, self.track)
    }
}

/// Songs in the order they play. `pos` is the current one.
///
/// Every shuffled order holds each song once, so a round plays everything before anything plays
/// again; a new round gets a new order that does not start with the song, or the album, that
/// ended the last one.
#[derive(Debug, Clone, Default)]
pub struct Queue {
    items: Vec<Item>,
    /// Where each of `items` belongs.
    places: Vec<Place>,
    /// The order before shuffling, and where each belongs.
    base: Vec<Item>,
    base_places: Vec<Place>,
    pos: usize,
    mode: ShuffleMode,
    pub repeat: Repeat,
    seed: u64,
}

/// `places` as long as `items`: missing ones are groups of their own.
fn fit(mut places: Vec<Place>, n: usize) -> Vec<Place> {
    places.resize(n, Place::default());
    places
}

impl Queue {
    pub fn new(mode: ShuffleMode, repeat: Repeat) -> Queue {
        // Any odd number does; the id is different at each start.
        let seed = uuid::Uuid::new_v4().as_u64_pair().0 | 1;
        Queue { mode, repeat, seed, ..Queue::default() }
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn current(&self) -> Option<&Item> {
        self.items.get(self.pos)
    }

    /// Whether the queue is shuffled in any way.
    pub fn shuffle(&self) -> bool {
        self.mode != ShuffleMode::Off
    }

    pub fn mode(&self) -> ShuffleMode {
        self.mode
    }

    /// A random number below `n` (xorshift64).
    fn below(&mut self, n: usize) -> usize {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        usize::try_from(self.seed % (n.max(1) as u64)).unwrap_or(0)
    }

    fn swap(&mut self, i: usize, j: usize) {
        if i < self.items.len() && j < self.items.len() {
            self.items.swap(i, j);
            self.places.swap(i, j);
        }
    }

    /// Puts everything from `from` on in a new order. `lead`: the song just before `from`, whose
    /// album goes on first when shuffling by albums. `last`: what ended the previous round, which
    /// does not come first again when anything else can.
    fn arrange(&mut self, from: usize, lead: Option<Place>, last: Option<(Item, Place)>) {
        let from = from.min(self.items.len());
        match self.mode {
            ShuffleMode::Off => {}
            ShuffleMode::Songs => {
                for i in (from + 1..self.items.len()).rev() {
                    let j = from + self.below(i + 1 - from);
                    self.swap(i, j);
                }
                let rest = self.items.len() - from;
                if rest > 1 && last.is_some_and(|(item, _)| self.items.get(from) == Some(&item)) {
                    let j = from + 1 + self.below(rest - 1);
                    self.swap(from, j);
                }
            }
            ShuffleMode::Albums => self.arrange_albums(from, lead, last),
        }
    }

    fn arrange_albums(&mut self, from: usize, lead: Option<Place>, last: Option<(Item, Place)>) {
        let items = self.items.split_off(from);
        let places = self.places.split_off(from);
        let mut entries: Vec<(usize, Item, Place)> =
            items.into_iter().zip(places).enumerate().map(|(i, (item, place))| (i, item, place)).collect();
        let by_order = |a: &(usize, Item, Place), b: &(usize, Item, Place)| (a.2.order(), a.0).cmp(&(b.2.order(), b.0));
        // The rest of the album being played comes first, in its order (songs whose place is not
        // known go with it); its songs before the one playing come last.
        let (mut head, mut tail) = (Vec::new(), Vec::new());
        if let Some(lead) = lead.filter(|l| !l.album.is_empty()) {
            let (same, others): (Vec<_>, Vec<_>) = entries.into_iter().partition(|e| e.2.album == lead.album);
            (tail, head) = same.into_iter().partition(|e| e.2.order() < lead.order());
            head.sort_by(by_order);
            tail.sort_by(by_order);
            entries = others;
        }
        let mut groups: Vec<Vec<(usize, Item, Place)>> = Vec::new();
        for e in entries {
            let found = if e.2.album.is_empty() {
                None
            } else {
                groups.iter_mut().find(|g| g.first().is_some_and(|f| f.2.album == e.2.album))
            };
            match found {
                Some(g) => g.push(e),
                None => groups.push(vec![e]),
            }
        }
        for i in (1..groups.len()).rev() {
            let j = self.below(i + 1);
            groups.swap(i, j);
        }
        let repeats = |g: &Vec<(usize, Item, Place)>| {
            // A named album by its name; a song without one by itself.
            last.as_ref().is_some_and(|(item, place)| {
                g.first().is_some_and(|f| if place.album.is_empty() { f.1 == *item } else { f.2.album == place.album })
            })
        };
        if head.is_empty() && groups.len() > 1 && groups.first().is_some_and(repeats) {
            let j = 1 + self.below(groups.len() - 1);
            groups.swap(0, j);
        }
        for g in &mut groups {
            g.sort_by(by_order);
        }
        for (_, item, place) in head.into_iter().chain(groups.into_iter().flatten()).chain(tail) {
            self.items.push(item);
            self.places.push(place);
        }
    }

    /// Replaces the queue and goes to `start`. `places` says where each song belongs.
    pub fn set(&mut self, items: Vec<Item>, places: Vec<Place>, start: usize) {
        let places = fit(places, items.len());
        self.base.clone_from(&items);
        self.base_places.clone_from(&places);
        self.items = items;
        self.places = places;
        self.pos = start.min(self.items.len().saturating_sub(1));
        if self.shuffle() && !self.items.is_empty() {
            self.swap(0, self.pos);
            self.pos = 0;
            let lead = self.places.first().cloned();
            self.arrange(1, lead, None);
        }
    }

    /// Like `set` from the first item, but keeps the order given whatever the way of shuffling,
    /// which stays as it was.
    pub fn set_in_order(&mut self, items: Vec<Item>, places: Vec<Place>) {
        let places = fit(places, items.len());
        self.base.clone_from(&items);
        self.base_places.clone_from(&places);
        self.items = items;
        self.places = places;
        self.pos = 0;
    }

    pub fn set_mode(&mut self, mode: ShuffleMode) {
        if mode == self.mode {
            return;
        }
        self.mode = mode;
        if mode == ShuffleMode::Off {
            let current = self.current().cloned();
            self.items.clone_from(&self.base);
            self.places.clone_from(&self.base_places);
            self.pos = current.and_then(|c| self.items.iter().position(|i| *i == c)).unwrap_or(0);
        } else {
            let lead = self.places.get(self.pos).cloned();
            self.arrange(self.pos + 1, lead, None);
        }
    }

    /// The position that follows the current one, if any. `ended`: the song played to its end.
    pub fn next_position(&self, ended: bool) -> Option<usize> {
        if self.items.is_empty() {
            None
        } else if ended && self.repeat == Repeat::One {
            Some(self.pos)
        } else if self.pos + 1 < self.items.len() {
            Some(self.pos + 1)
        } else if self.repeat == Repeat::All {
            Some(0)
        } else {
            None
        }
    }

    pub fn go(&mut self, pos: usize) -> bool {
        if pos >= self.items.len() {
            return false;
        }
        // A new round of a shuffled queue gets a new order.
        if pos == 0 && self.pos + 1 == self.items.len() && self.items.len() > 1 && self.shuffle() {
            let last = self.items.get(self.pos).cloned().zip(self.places.get(self.pos).cloned());
            self.arrange(0, None, last);
        }
        self.pos = pos;
        true
    }

    pub fn previous_position(&self) -> Option<usize> {
        self.pos.checked_sub(1)
    }

    /// Plays `more` right after the current song.
    pub fn insert_next(&mut self, more: Vec<Item>, places: Vec<Place>) {
        let places = fit(places, more.len());
        let at = if self.items.is_empty() { 0 } else { self.pos + 1 };
        self.base.extend(more.iter().cloned());
        self.base_places.extend(places.iter().cloned());
        self.items.splice(at..at, more);
        self.places.splice(at..at, places);
    }

    pub fn append(&mut self, more: Vec<Item>, places: Vec<Place>) {
        let places = fit(places, more.len());
        self.base.extend(more.iter().cloned());
        self.base_places.extend(places.iter().cloned());
        self.items.extend(more);
        self.places.extend(places);
    }

    /// Takes out an item that is not the current one.
    pub fn remove(&mut self, at: usize) {
        if at >= self.items.len() || at == self.pos {
            return;
        }
        let item = self.items.remove(at);
        if at < self.places.len() {
            self.places.remove(at);
        }
        if at < self.pos {
            self.pos -= 1;
        }
        if let Some(i) = self.base.iter().position(|b| *b == item) {
            self.base.remove(i);
            if i < self.base_places.len() {
                self.base_places.remove(i);
            }
        }
    }

    /// Moves an upcoming item one place earlier or later.
    pub fn shift(&mut self, at: usize, later: bool) {
        let to = if later { at + 1 } else { at.saturating_sub(1) };
        if at > self.pos && to > self.pos && to < self.items.len() && at < self.items.len() {
            self.swap(at, to);
        }
    }

    /// How many songs are waiting after the current one.
    pub fn upcoming(&self) -> usize {
        self.items.len().saturating_sub(self.pos + 1)
    }

    /// Up to `count` songs of `pool`, in a random order, to keep an endless mix going: none that
    /// is already waiting or playing, and none of the last `recent` played while others are left.
    pub fn mix_more(&mut self, pool: &[Item], count: usize, recent: usize) -> Vec<Item> {
        // Both are short: a few songs waiting, at most `recent` heard.
        let waiting: Vec<&Item> = self.items.iter().skip(self.pos).collect();
        let heard: Vec<&Item> = self.items.iter().take(self.pos).rev().take(recent).collect();
        let fresh: Vec<Item> = pool.iter().filter(|i| !waiting.contains(i)).cloned().collect();
        let (mut chosen, older): (Vec<Item>, Vec<Item>) = fresh.into_iter().partition(|i| !heard.contains(&i));
        // A result smaller than the window: what was heard longest ago comes back first.
        let mut older = older;
        older.sort_by_cached_key(|i| self.items.iter().take(self.pos).rposition(|x| x == i).unwrap_or(0));
        for i in (1..chosen.len()).rev() {
            let j = self.below(i + 1);
            chosen.swap(i, j);
        }
        chosen.extend(older);
        chosen.truncate(count);
        chosen
    }

    /// Takes out everything after the current song.
    pub fn clear_upcoming(&mut self) {
        self.items.truncate(self.pos + 1);
        self.places.truncate(self.pos + 1);
        self.base.clone_from(&self.items);
        self.base_places.clone_from(&self.places);
    }
}

#[cfg(test)]
mod tests {
    use super::{Place, Queue, Repeat, ShuffleMode};
    use musiccraft_library::Item;

    fn items(n: usize) -> Vec<Item> {
        (0..n).map(|i| Item::local(&i.to_string())).collect()
    }

    fn ids(q: &Queue) -> Vec<String> {
        q.items().iter().map(|i| i.id.clone()).collect()
    }

    /// The songs added to an endless mix are never ones already waiting; those heard recently
    /// come only when nothing else is left, the longest ago first.
    #[test]
    fn a_mix_adds_what_is_not_waiting_nor_just_heard() {
        let mut q = Queue::new(ShuffleMode::Off, Repeat::Off);
        let pool = items(6);
        q.set(pool[..4].to_vec(), Vec::new(), 0);
        q.go(2);
        // Waiting: 2 and 3; heard: 0 and 1, 0 longest ago.
        let more: Vec<String> = q.mix_more(&pool, 10, 50).iter().map(|i| i.id.clone()).collect();
        assert_eq!(more.len(), 4);
        assert!(!more.contains(&"2".to_owned()) && !more.contains(&"3".to_owned()));
        assert_eq!(more[2..], ["0".to_owned(), "1".to_owned()]);
        assert!(q.mix_more(&pool[2..4], 10, 50).is_empty(), "everything is waiting already");
    }

    /// Shuffling keeps the current song playing and every song once; turning it off brings the
    /// original order back around the current song.
    #[test]
    fn shuffle_keeps_the_current_song_and_loses_none() {
        let mut q = Queue::new(ShuffleMode::Off, Repeat::Off);
        q.set(items(50), vec![], 7);
        q.set_mode(ShuffleMode::Songs);
        assert_eq!(q.current().unwrap().id, "7");
        let mut sorted = ids(&q);
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 50);
        assert_ne!(ids(&q), items(50).into_iter().map(|i| i.id).collect::<Vec<_>>());
        q.go(20);
        let now = q.current().unwrap().id.clone();
        q.set_mode(ShuffleMode::Off);
        assert_eq!(q.current().unwrap().id, now);
        assert_eq!(ids(&q)[..3], ["0", "1", "2"]);
    }

    /// A started song is first when shuffle is already on.
    #[test]
    fn a_shuffled_queue_starts_with_the_chosen_song() {
        let mut q = Queue::new(ShuffleMode::Songs, Repeat::Off);
        q.set(items(30), vec![], 12);
        assert_eq!((q.position(), q.current().unwrap().id.as_str()), (0, "12"));
    }

    /// Repeating one song holds only when it ends by itself, not when the person skips it.
    #[test]
    fn repeat_decides_what_follows() {
        let mut q = Queue::new(ShuffleMode::Off, Repeat::One);
        q.set(items(2), vec![], 1);
        assert_eq!(q.next_position(true), Some(1));
        assert_eq!(q.next_position(false), None);
        q.repeat = Repeat::All;
        assert_eq!(q.next_position(true), Some(0));
        q.repeat = Repeat::Off;
        assert_eq!(q.next_position(true), None);
    }

    /// Editing the queue never changes which song is current.
    #[test]
    fn edits_keep_the_current_song() {
        let mut q = Queue::new(ShuffleMode::Off, Repeat::Off);
        q.set(items(4), vec![], 2);
        q.insert_next(vec![Item::local("new")], vec![]);
        q.remove(0);
        q.remove(q.position());
        q.shift(q.position() + 1, true);
        assert_eq!(q.current().unwrap().id, "2");
        assert_eq!(ids(&q), ["1", "2", "3", "new"]);
        q.shift(q.position() + 1, false);
        assert_eq!(q.current().unwrap().id, "2");
    }

    /// Song `i` of `n` albums of `per` songs each: album `i % n`, track `i / n + 1`, so that the
    /// given order mixes the albums.
    fn albums(n: usize, per: usize) -> (Vec<Item>, Vec<Place>) {
        (0..n * per)
            .map(|i| {
                let place = Place { album: format!("a{}", i % n), disc: 1, track: (i / n + 1) as u32 };
                (Item::local(&i.to_string()), place)
            })
            .unzip()
    }

    fn album_of(id: &str, n: usize) -> usize {
        id.parse::<usize>().unwrap() % n
    }

    /// Plays to the end of a round and into the next one, as songs that end by themselves do.
    fn play_round(q: &mut Queue) -> Vec<String> {
        let mut played = Vec::new();
        loop {
            played.push(q.current().unwrap().id.clone());
            match q.next_position(true) {
                Some(0) | None => break,
                Some(n) => assert!(q.go(n)),
            }
        }
        played
    }

    /// Every song plays once before any plays again, round after round, and a new round does not
    /// start with the song that ended the last one.
    #[test]
    fn every_song_plays_once_a_round() {
        for n in [2, 3, 17] {
            let mut q = Queue::new(ShuffleMode::Songs, Repeat::All);
            q.set(items(n), vec![], 0);
            for _ in 0..20 {
                let mut round = play_round(&mut q);
                let last = round.last().cloned();
                round.sort();
                round.dedup();
                assert_eq!(round.len(), n);
                assert!(q.go(0));
                assert_ne!(q.current().map(|i| i.id.clone()), last);
            }
        }
    }

    /// Shuffling by albums plays each album whole and in its order, every album once a round,
    /// and a new round does not start with the album that ended the last one.
    #[test]
    fn albums_play_whole_and_in_order() {
        let (list, places) = albums(5, 4);
        let mut q = Queue::new(ShuffleMode::Albums, Repeat::All);
        q.set(list, places, 0);
        for _ in 0..20 {
            let round = play_round(&mut q);
            assert_eq!(round.len(), 20);
            let mut seen = Vec::new();
            for song in round.chunks(4) {
                let album = album_of(&song[0], 5);
                assert!(song.iter().all(|s| album_of(s, 5) == album));
                let tracks: Vec<usize> = song.iter().map(|s| s.parse::<usize>().unwrap() / 5).collect();
                assert!(tracks.windows(2).all(|w| w[0] < w[1]));
                seen.push(album);
            }
            seen.sort();
            seen.dedup();
            assert_eq!(seen.len(), 5);
            let last = album_of(round.last().unwrap(), 5);
            assert!(q.go(0));
            assert_ne!(album_of(&q.current().unwrap().id, 5), last);
        }
    }

    /// Choosing albums while a song plays keeps it, plays the rest of its album next, and loses
    /// nothing; songs without an album stand alone.
    #[test]
    fn albums_start_with_the_rest_of_the_current_one() {
        let (mut list, mut places) = albums(3, 4);
        list.push(Item::local("loose"));
        places.push(Place::default());
        let mut q = Queue::new(ShuffleMode::Off, Repeat::Off);
        q.set(list, places, 4);
        q.set_mode(ShuffleMode::Albums);
        assert_eq!(q.current().unwrap().id, "4");
        let next: Vec<&str> = q.items()[q.position() + 1..][..2].iter().map(|i| i.id.as_str()).collect();
        assert_eq!(next, ["7", "10"]);
        let mut all = ids(&q);
        all.sort();
        all.dedup();
        assert_eq!(all.len(), 13);
        q.set_mode(ShuffleMode::Songs);
        assert_eq!(q.current().unwrap().id, "4");
        q.set_mode(ShuffleMode::Off);
        assert_eq!(q.current().unwrap().id, "4");
        assert_eq!(ids(&q)[..3], ["0", "1", "2"]);
    }

    /// Songs without track numbers stay with the album being played, and two songs without an
    /// album do not play one after the other across a new round.
    #[test]
    fn unknown_places_neither_split_an_album_nor_repeat() {
        let place = |album: &str| Place { album: album.into(), ..Place::default() };
        for _ in 0..50 {
            let mut q = Queue::new(ShuffleMode::Albums, Repeat::All);
            q.set(items(3), vec![place("a"), place("b"), place("a")], 0);
            assert_eq!(ids(&q), ["0", "2", "1"]);
            let mut q = Queue::new(ShuffleMode::Albums, Repeat::All);
            q.set(items(2), vec![], 0);
            for _ in 0..10 {
                let last = play_round(&mut q).last().cloned();
                assert!(q.go(0));
                assert_ne!(q.current().map(|i| i.id.clone()), last);
            }
        }
    }
}
