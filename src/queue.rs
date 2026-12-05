use std::collections::BTreeSet;

use crate::playlist::RepeatMode;

/// Outcome of an automatic advance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The playlist index to play next (also available from [`Queue::current`]).
    Track(usize),
    /// The list is over (repeat off): stop here.
    End,
}

/// Tiny xorshift RNG: no extra dependency, and reproducible in tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Rng {
    state: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    pub fn next_below(&mut self, bound: usize) -> usize {
        if bound <= 1 {
            return 0;
        }
        (self.next_u64() % bound as u64) as usize
    }

    pub fn shuffle<T>(&mut self, slice: &mut [T]) {
        let mut i = slice.len();
        while i > 1 {
            i -= 1;
            let j = self.next_below(i + 1);
            slice.swap(i, j);
        }
    }
}

/// The *play order*, held as indices into a `Playlist`.
///
/// Keeping this separate from the playlist means the user can add/remove/reorder
/// tracks while a song is playing without corrupting playback, and that
/// shuffling never rewrites the saved order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Queue {
    order: Vec<usize>,
    cursor: usize,
    len: usize,
    shuffle: bool,
    seed: u64,
    generation: u64,
    /// Tracks already heard in this shuffle pass. `#[serde(default)]` keeps
    /// playlists written by older builds loadable.
    played: BTreeSet<usize>,
}

impl Default for Queue {
    fn default() -> Self {
        Self::new(0, false, 0x1234_5678)
    }
}

impl Queue {
    pub fn new(len: usize, shuffle: bool, seed: u64) -> Self {
        let mut q = Self {
            order: Vec::new(),
            cursor: 0,
            len: 0,
            shuffle,
            seed,
            generation: 0,
            played: BTreeSet::new(),
        };
        q.set_len(len);
        q
    }

    /// Rebuild the play order for a playlist of `len` tracks.
    pub fn set_len(&mut self, len: usize) {
        self.len = len;
        self.cursor = 0;
        self.rebuild();
    }

    pub fn rebuild(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.order = (0..self.len).collect();
        self.played.clear();
        if self.shuffle {
            let mut rng = Self::rng_for(self.seed, self.generation);
            rng.shuffle(&mut self.order);
        }
        self.cursor = self.cursor.min(self.len.saturating_sub(1));
    }

    fn rng_for(seed: u64, salt: u64) -> Rng {
        Rng::new(seed ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    pub fn set_shuffle(&mut self, shuffle: bool) {
        if shuffle == self.shuffle {
            return;
        }
        self.shuffle = shuffle;
        // Re-order, but move the *currently playing* track to the front of the
        // cursor position so the audio does not jump underneath the listener.
        self.rebuild_keeping_current();
    }

    /// Rebuild the play order while keeping the track under the cursor the
    /// current one: the identity of what is playing lives only implicitly in
    /// `order[cursor]`, so any rebuild that forgets this swaps tracks
    /// underneath the listener.
    fn rebuild_keeping_current(&mut self) {
        let current = self.current();
        let old_cursor = self.cursor;
        self.rebuild();
        if let Some(cur) = current {
            match self.order.iter().position(|&i| i == cur) {
                Some(pos) => {
                    let hold = old_cursor.min(self.order.len().saturating_sub(1));
                    self.order.swap(hold, pos);
                    self.cursor = hold;
                }
                None => self.cursor = old_cursor.min(self.order.len().saturating_sub(1)),
            }
        }
    }

    pub fn shuffle_enabled(&self) -> bool {
        self.shuffle
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    pub fn reseed(&mut self, seed: u64) {
        self.seed = seed;
        // A plain rebuild would reinterpret the cursor against the fresh
        // order and swap what is playing underneath the listener; keep the
        // track under the cursor instead.
        self.rebuild_keeping_current();
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Playlist index of the track that should play now.
    pub fn current(&self) -> Option<usize> {
        self.order.get(self.cursor).copied()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// Remember that the track under the cursor has been heard, so a shuffled
    /// pass does not repeat it before every track has played.
    fn mark_played(&mut self) {
        if let Some(i) = self.current() {
            self.played.insert(i);
        }
    }

    pub fn played_count(&self) -> usize {
        self.played.len()
    }

    /// Move to the next track for *automatic* advance (a track just finished).
    /// With `RepeatMode::Off` the end of a full shuffle pass (or the end of the
    /// list) means stop.
    pub fn advance(&mut self, repeat: RepeatMode) -> Step {
        self.step_next(repeat, false)
    }

    /// Move to the next track because the user asked for it: always moves, and
    /// starts a new pass when the current one is exhausted.
    pub fn advance_manual(&mut self) -> Option<usize> {
        match self.step_next(RepeatMode::All, true) {
            Step::Track(_) => self.current(),
            Step::End => self.current(),
        }
    }

    /// Shared "go forward" logic.
    ///
    /// In shuffle mode the walk skips tracks already heard in this pass, so a
    /// list is never repeated until every track has played. Positions before the
    /// cursor are still reachable, which matters when the user jumps into the
    /// middle of a shuffled list.
    fn step_next(&mut self, repeat: RepeatMode, manual: bool) -> Step {
        if self.order.is_empty() {
            return Step::End;
        }
        let cur = self.current();

        if self.shuffle {
            // 1. an unplayed track after the cursor
            if let Some(pos) =
                (self.cursor + 1..self.order.len()).find(|&p| !self.played.contains(&self.order[p]))
            {
                self.cursor = pos;
                self.mark_played();
                return Step::Track(self.order[pos]);
            }
            // 2. an unplayed track earlier in this pass
            if let Some(pos) = (0..=self.cursor.min(self.order.len() - 1))
                .find(|&p| !self.played.contains(&self.order[p]))
            {
                self.cursor = pos;
                self.mark_played();
                return Step::Track(self.order[pos]);
            }
            // 3. the pass is complete
            if repeat == RepeatMode::Off && !manual {
                return Step::End;
            }
            return self.start_new_pass(cur);
        }

        // Sequential order.
        if self.cursor + 1 < self.order.len() {
            self.cursor += 1;
            self.mark_played();
            return Step::Track(self.order[self.cursor]);
        }
        if repeat == RepeatMode::Off && !manual {
            return Step::End;
        }
        self.cursor = 0;
        self.mark_played();
        Step::Track(self.order[0])
    }

    /// Begin a new shuffle pass, avoiding an immediate repeat of the track that
    /// just ended.
    fn start_new_pass(&mut self, last: Option<usize>) -> Step {
        if self.order.is_empty() {
            return Step::End;
        }
        if self.shuffle {
            self.generation = self.generation.wrapping_add(1);
            let mut rng = Self::rng_for(self.seed, self.generation);
            rng.shuffle(&mut self.order);
            self.played.clear();
            if self.order.len() > 1 && Some(self.order[0]) == last {
                self.order.swap(0, 1);
            }
        }
        self.cursor = 0;
        self.mark_played();
        Step::Track(self.order[0])
    }

    pub fn retreat_manual(&mut self) -> Option<usize> {
        if self.order.is_empty() {
            return None;
        }
        self.cursor = if self.cursor == 0 {
            self.order.len() - 1
        } else {
            self.cursor - 1
        };
        self.mark_played();
        self.current()
    }

    pub fn retreat(&mut self) -> Option<usize> {
        if self.order.is_empty() {
            return None;
        }
        self.cursor = self.cursor.saturating_sub(1);
        self.current()
    }

    /// Jump to a playlist index (the user selected a track).
    pub fn jump_to(&mut self, track_index: usize) -> Option<usize> {
        if track_index >= self.len {
            return None;
        }
        match self.order.iter().position(|&i| i == track_index) {
            Some(pos) => self.cursor = pos,
            None => {
                self.order.push(track_index);
                self.cursor = self.order.len() - 1;
            }
        }
        self.mark_played();
        Some(track_index)
    }

    pub fn at_end(&self) -> bool {
        !self.order.is_empty() && self.cursor + 1 >= self.order.len()
    }

    /// Reflect a removal from the playlist.
    pub fn note_removed(&mut self, removed: usize) {
        if removed >= self.len {
            return;
        }
        let playing = self.current();
        self.order.retain(|&i| i != removed);
        for i in self.order.iter_mut() {
            if *i > removed {
                *i -= 1;
            }
        }
        self.len = self.len.saturating_sub(1);
        if self.order.is_empty() {
            self.cursor = 0;
            return;
        }
        self.played.remove(&removed);
        let renumbered: BTreeSet<usize> = self
            .played
            .iter()
            .map(|&i| if i > removed { i - 1 } else { i })
            .collect();
        self.played = renumbered;
        match playing.and_then(|p| self.order.iter().position(|&i| i == p)) {
            Some(pos) => self.cursor = pos,
            None => self.cursor = self.cursor.min(self.order.len() - 1),
        }
    }

    /// Reflect an addition to the playlist.
    pub fn note_added(&mut self) {
        let new_index = self.len;
        self.len += 1;
        if self.shuffle {
            let mut rng = Self::rng_for(self.seed, (new_index as u64) + 1);
            let pos = rng.next_below(self.len);
            self.order.insert(pos, new_index);
            if pos <= self.cursor {
                self.cursor += 1;
            }
        } else {
            self.order.push(new_index);
        }
    }

    /// Reflect a reorder inside the playlist.
    pub fn note_swapped(&mut self, a: usize, b: usize) {
        for slot in self.order.iter_mut() {
            if *slot == a {
                *slot = b;
            } else if *slot == b {
                *slot = a;
            }
        }
    }

    pub fn note_cleared(&mut self) {
        self.len = 0;
        self.order.clear();
        self.cursor = 0;
        self.played.clear();
    }

    /// Upcoming playlist indices after the cursor (for an "up next" view).
    pub fn upcoming(&self, limit: usize) -> Vec<usize> {
        self.order
            .iter()
            .skip(self.cursor + 1)
            .copied()
            .take(limit)
            .collect()
    }

    /// The full order, for debugging/tests.
    pub fn order(&self) -> &[usize] {
        &self.order
    }
}
