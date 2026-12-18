use super::*;

impl App {
    // -------------------------------------------------------------------- playback

    /// (Re)start whatever `queue` currently points at. `None` stops the audio.
    pub(crate) fn start_current<F: FnOnce(&mut App) -> Option<usize>>(&mut self, pick: F) {
        self.start_current_with(pick, false);
    }

    /// Same, but `paused` loads the track *without* starting audio - the flag
    /// travels inside the play command, so no sound leaks before the first
    /// resume (restoring a paused session used to blip the track opening).
    pub(crate) fn start_current_with<F: FnOnce(&mut App) -> Option<usize>>(
        &mut self,
        pick: F,
        paused: bool,
    ) {
        let idx = match pick(self) {
            Some(i) => i,
            None => {
                self.audio.stop();
                return;
            }
        };
        let (path, entry) = match self.playlist.tracks.get(idx) {
            Some(t) => (t.path.clone(), t.entry.clone()),
            None => {
                self.audio.stop();
                return;
            }
        };
        // A stream's path is a URL: there is no file that could be gone,
        // and the worker is the one that connects when it loads the track.
        if !self.playlist.tracks[idx].is_stream() && !path.is_file() {
            self.error = Some(format!("file is gone: {}", path.display()));
            self.audio.stop();
            return;
        }
        // Playlists saved before the size field existed learn it here, in
        // memory only: nothing about the playlist content changed.
        if entry.is_none() && self.playlist.tracks[idx].file_size.is_none() {
            if let Ok(m) = std::fs::metadata(&path) {
                self.playlist.tracks[idx].file_size = Some(m.len());
            }
        }
        // Sample rate has no on-disk shortcut: it is a symphonia probe. Done
        // once per track, at the moment playback opens the file anyway.
        if self.playlist.tracks[idx].sample_rate.is_none() {
            if let Some(info) = scanner::probe_track(&self.playlist.tracks[idx]) {
                scanner::apply_probe_info(&mut self.playlist.tracks[idx], &info);
            }
        }
        self.audio.set_playing_index(idx);
        // Cover art is cheap to grab (bounded scan) and only refreshed per
        // track change, so do it inline rather than on a worker.
        self.cover = crate::cover::extract(&path, entry.as_deref());
        self.cover_bg = None;
        // play() resets the simulated clock, so the duration has to be set after.
        // A cue-sheet pseudo-track owns a slice of the image: starting there
        // and stopping at the sheet's end, not at the image's end.
        let track = self.playlist.tracks[idx].track_ref();
        if paused {
            self.audio.play_paused(track);
        } else {
            self.audio.play(track);
        }
        self.audio.set_sim_duration(self.duration_of(idx));
        self.sync_selection_to_now_playing();
    }

    /// Snapshot of everything needed to resume this playback later.
    pub fn session(&self) -> Session {
        // A live station's position is only how long it had been playing:
        // saving it would have the next launch try - and fail - to resume
        // the stream to that point.
        let live = self.current_track().is_some_and(|t| t.is_stream());
        Session {
            playlist: if self.playlist.is_empty() {
                None
            } else {
                Some(self.active.clone())
            },
            track_index: self.current_index(),
            position_ms: if live {
                0
            } else {
                self.audio.position().as_millis() as u64
            },
            was_playing: self.audio.playing_index().is_some() && !self.audio.is_paused(),
            volume: self.volume,
            muted: self.muted_from.is_some(),
            shuffle: self.queue.shuffle_enabled(),
            shuffle_seed: self.queue.seed(),
            repeat: self.repeat,
            cols: self.cols,
            group_by: self.group_by,
        }
    }

    /// Pick up a saved session: reopen the playlist, put the queue back on the
    /// same track and position, and restore the mixer and play modes. Anything
    /// that no longer exists (deleted playlist, removed track) degrades
    /// gracefully - at worst the app simply starts empty.
    ///
    /// `force_paused` is `--start-paused`: the track loads without opening a
    /// sound window, even when the session was playing when it was saved.
    pub fn restore_session(&mut self, s: &Session, force_paused: bool) {
        // Column and grouping choices apply whether or not a playlist comes
        // back with the session.
        self.cols = s.cols;
        self.group_by = s.group_by;
        self.rebuild_view();
        let Some(name) = s.playlist.clone() else {
            return;
        };
        if !self.store.exists(&name) {
            return;
        }
        // Mixer and modes first: open_playlist() below must not clobber them.
        self.set_volume(s.volume);
        if s.muted && self.muted_from.is_none() {
            self.toggle_mute();
        }
        self.set_repeat(s.repeat);
        // Same seed, same shuffle order as the last run.
        self.queue.reseed(s.shuffle_seed);
        self.set_shuffle(s.shuffle);

        self.open_playlist(&name);
        let idx = match s.track_index {
            Some(i) if i < self.playlist.len() => Some(i),
            _ => None,
        };
        if let Some(i) = idx {
            if self.queue.jump_to(i).is_some() {
                // A session that was paused - or a --start-paused launch -
                // loads paused: the paused flag is part of the play command,
                // so the sink never opens a sound window before the user
                // presses play.
                let paused = force_paused || !s.was_playing;
                self.start_current_with(|app| app.queue.current(), paused);
                // An older session may still carry a position for a station:
                // a live stream has nothing to resume to, and seeking one
                // would only draw a failure on startup.
                let live = self
                    .queue
                    .current()
                    .and_then(|i| self.playlist.tracks.get(i))
                    .is_some_and(|t| t.is_stream());
                if s.position_ms > 0 && !live {
                    self.audio.seek(Duration::from_millis(s.position_ms));
                }
                if paused {
                    self.status = format!("Resumed {name} - space to play");
                } else {
                    self.status = format!("Resumed {name}");
                }
                return;
            }
        }
        self.status = format!("Resumed {name} (previous track is gone)");
    }

    /// User pressed "next": always advances, wrapping at the end.
    pub fn next_track(&mut self) {
        if self.playlist.is_empty() {
            return;
        }
        self.queue.advance_manual();
        self.start_current(|app| app.queue.current());
    }

    /// User pressed "previous": restart the current track if it has been
    /// playing for a while, otherwise go to the previous one.
    pub fn previous_track(&mut self) {
        if self.playlist.is_empty() {
            return;
        }
        if self.audio.playing_index().is_some() && self.audio.position().as_millis() as u64 > 3_000
        {
            self.audio.seek(Duration::ZERO);
            self.status = "Restarted track".into();
            return;
        }
        self.queue.retreat_manual();
        if self.audio.playing_index().is_some() {
            self.start_current(|app| app.queue.current());
        } else {
            // Nothing playing: just move the highlight so the user can hit play.
            self.sync_selection_to_now_playing();
            self.status = "Previous track (press Enter to play)".into();
        }
    }

    /// Queue-only variant of `on_track_finished`, so tests can exercise the
    /// advance rules without touching the audio thread.
    pub fn advance_for_test(&mut self) -> Step {
        if self.repeat == RepeatMode::One {
            // "One" means replay the same track, which the advance rules skip.
            return Step::Track(self.queue.current().unwrap_or(usize::MAX));
        }
        self.queue.advance(self.repeat)
    }

    pub fn simulated_transport(&self) -> bool {
        self.audio.simulated
    }

    /// React to a track that ended by itself (worker event).
    pub fn on_track_finished(&mut self) {
        if self.playlist.is_empty() {
            self.audio.stop();
            return;
        }
        if self.repeat == RepeatMode::One {
            // For a station this reconnects, which is what repeat-one means
            // for a stream that is supposed to be infinite.
            self.start_current(|app| app.queue.current());
            return;
        }
        // A live stream that reaches its end has dropped, not finished:
        // silently skipping to the next track would treat a fixed radio
        // commitment as disposable. Say so, and let the user reconnect.
        if let Some(name) = self
            .queue
            .current()
            .and_then(|i| self.playlist.tracks.get(i))
            .filter(|t| t.is_stream())
            .map(|t| t.display_title())
        {
            self.audio.stop();
            self.status = format!("{name} stopped sending audio - press play to reconnect");
            return;
        }
        match self.queue.advance(self.repeat) {
            Step::Track(_) => {
                self.start_current(|app| app.queue.current());
            }
            Step::End => {
                self.audio.stop();
                self.status = "End of playlist".into();
            }
        }
    }

    /// True when a track is loaded; records the error otherwise.
    pub(crate) fn playing_or_error(&mut self) -> bool {
        if self.audio.playing_index().is_none() {
            self.error = Some("nothing is playing".into());
            false
        } else {
            true
        }
    }

    pub fn seek_by(&mut self, delta_secs: i64) {
        if !self.playing_or_error() {
            return;
        }
        let cur = self.audio.position().as_secs_f64();
        let target = (cur + delta_secs as f64).max(0.0);
        let target = match self.current_duration() {
            Some(d) => target.min(d.as_secs_f64()),
            None => target,
        };
        self.seek_to(Duration::from_secs_f64(target));
    }

    /// The one place a seek happens: move the sink, tell the user, and bump
    /// the counter MPRIS watchers turn into a `Seeked` signal.
    pub(crate) fn seek_to(&mut self, t: Duration) {
        // A live stream has no position to seek to: say so rather than
        // pretend the gesture landed somewhere.
        if self.current_track().is_some_and(|t| t.is_stream()) {
            self.status = "Live radio cannot be seeked".into();
            return;
        }
        self.audio.seek(t);
        self.mpris_seeks += 1;
        self.status = format!("Seek {}", fmt_time(t));
    }

    /// Commands arriving from the desktop over MPRIS.
    pub fn on_mpris(&mut self, r: crate::mpris::Remote) {
        use crate::mpris::Remote;
        match r {
            Remote::Play => {
                if self.audio.is_paused() {
                    self.resume();
                } else if self.audio.playing_index().is_none() {
                    self.play_selected();
                }
            }
            Remote::Pause => self.pause(),
            Remote::PlayPause => self.toggle_play(),
            Remote::Stop => self.stop(),
            Remote::Next => self.next_track(),
            Remote::Prev => self.previous_track(),
            Remote::Seek(us) => self.seek_by(us.div_euclid(1_000_000)),
            Remote::SetPosition(us) => {
                if self.playing_or_error() && us >= 0 {
                    self.seek_to(Duration::from_micros(us as u64));
                }
            }
            Remote::Volume(v) => self.set_volume(v as f32),
            Remote::Quit => self.request_quit(),
        }
    }

    /// The snapshot MPRIS publishes: everything a desktop is allowed to know.
    pub fn mpris_status(&self) -> crate::mpris::Status {
        let (title, artist, album, path, length_us, id) = match self.current_track() {
            Some(t) => (
                t.display_title(),
                t.artist.clone().unwrap_or_default(),
                t.album.clone().unwrap_or_default(),
                t.path.clone(),
                t.duration_ms.unwrap_or(0) * 1000,
                crate::mpris::track_id(&t.track_ref()),
            ),
            None => Default::default(),
        };
        crate::mpris::Status {
            has_track: self.audio.playing_index().is_some() || self.audio.is_paused(),
            paused: self.audio.is_paused(),
            title,
            artist,
            album,
            path,
            id,
            length_us,
            pos_us: self.audio.position().as_micros() as u64,
            volume: self.volume as f64,
            can_next: self.playlist.tracks.len() > 1,
            can_prev: self.playlist.tracks.len() > 1,
            loop_status: match self.repeat {
                RepeatMode::Off => "None".into(),
                RepeatMode::One => "Track".into(),
                RepeatMode::All => "Playlist".into(),
            },
            shuffle: self.queue.shuffle_enabled(),
            seeks: self.mpris_seeks,
        }
    }

    pub fn seek_to_fraction(&mut self, frac: f64) {
        if self.audio.playing_index().is_none() {
            return;
        }
        match self.current_duration() {
            Some(d) => {
                let t = (d.as_secs_f64() * frac.clamp(0.0, 1.0)) as u64;
                self.seek_to(Duration::from_secs(t));
            }
            None => {
                self.error = Some("duration unknown for this track".into());
            }
        }
    }

    pub fn jump_to_seconds(&mut self, secs: u64) {
        if !self.playing_or_error() {
            return;
        }
        let target = match self.current_duration() {
            Some(d) => secs.min(d.as_secs()),
            None => secs,
        };
        self.seek_to(Duration::from_secs(target));
    }

    pub fn current_duration(&self) -> Option<Duration> {
        self.current_index().and_then(|i| self.duration_of(i))
    }

    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        self.audio.set_volume(self.volume);
        if self.volume > 0.0 {
            self.muted_from = None;
        }
    }

    pub fn toggle_mute(&mut self) {
        if self.volume > 0.0 {
            self.muted_from = Some(self.volume);
            self.set_volume(0.0);
            self.status = "Muted".into();
        } else {
            let back = self.muted_from.take().unwrap_or(1.0);
            self.set_volume(back);
            self.status = format!("Unmuted ({:.0}%)", self.volume * 100.0);
        }
    }

    pub fn toggle_shuffle(&mut self) {
        let on = !self.queue.shuffle_enabled();
        if on {
            // A fresh permutation each time shuffle is switched on.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64 + d.as_secs() * 1000)
                .unwrap_or(0x5eed);
            self.queue.reseed(self.seed ^ now);
        }
        self.queue.set_shuffle(on);
        self.status = if on {
            "Shuffle on".into()
        } else {
            "Shuffle off".into()
        };
    }

    pub fn cycle_repeat(&mut self) {
        self.repeat = self.repeat.next();
        self.status = format!("Repeat: {}", self.repeat.label());
    }

    pub fn set_shuffle(&mut self, on: bool) {
        self.queue.set_shuffle(on);
    }

    pub fn set_repeat(&mut self, r: RepeatMode) {
        self.repeat = r;
    }

    // ------------------------------------------------------------- housekeeping

    /// Pull worker events (track finished / decode failed / seek failed) into
    /// state changes.
    pub fn tick(&mut self) {
        self.pump_probe();
        // Desktop commands first, then the snapshot out: one tick, one round.
        if let Some(r) = self.mpris.as_ref().and_then(|m| m.rx.try_recv().ok()) {
            self.on_mpris(r);
        }
        if let Some(m) = self.mpris.as_ref() {
            m.publish(&self.mpris_status());
        }
        let underruns = crate::audio::alsa_underruns();
        if underruns != self.alsa_underruns_seen {
            self.alsa_underruns_seen = underruns;
            if underruns > 0 {
                self.status = format!("alsa recovered {underruns} underrun(s), playback continues");
            }
        }
        if self.error != self.shown_error {
            self.shown_error = self.error.clone();
            self.error_at = std::time::Instant::now();
        }
        if self.error.is_some() && self.error_at.elapsed() > Duration::from_secs(8) {
            self.error = None;
        }
        for ev in self.audio.poll_events() {
            self.handle_audio_event(ev);
        }
        // A short marker, so the status never crowds out the key hints.
        if self.dirty {
            self.status = format!("{}  *unsaved", trim_status(&self.status));
        }
    }

    /// One worker event into state changes. Split out of `tick` so the
    /// paths can be exercised without a sound card.
    pub fn handle_audio_event(&mut self, ev: Event) {
        match ev {
            Event::Finished { path } => {
                let Some(cur) = self.current_index() else {
                    return;
                };
                match self.playlist.tracks.get(cur) {
                    Some(t) if t.path == path => self.on_track_finished(),
                    _ => {}
                }
            }
            Event::DecodeFailed { path } => {
                // The worker no longer touches the playing index; clear it
                // here, but only when the track that failed to decode is
                // still the one the queue points at.
                let is_current = self
                    .current_index()
                    .and_then(|i| self.playlist.tracks.get(i))
                    .is_some_and(|t| t.path == path);
                if is_current {
                    self.audio.clear_playing_index();
                }
                // A station that never connected is not "corrupt": say what
                // actually happened, under the name the playlist gave it.
                let (name, reason) = if crate::stream::is_stream(&path) {
                    let station = self
                        .playlist
                        .tracks
                        .iter()
                        .find(|t| t.path == path)
                        .map(|t| t.display_title())
                        .unwrap_or_else(|| path.to_string_lossy().to_string());
                    (station, String::from("station unreachable"))
                } else {
                    (
                        path.file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| path.display().to_string()),
                        String::from("unsupported or corrupt"),
                    )
                };
                self.error = Some(format!("cannot play {name} ({reason})"));
                self.status = "Stopped after a decode error".into();
            }
            Event::SeekFailed { path } => {
                // The position stays where it was; only the silence about a
                // seek that did not land is what this replaces.
                let is_current = self
                    .current_index()
                    .and_then(|i| self.playlist.tracks.get(i))
                    .is_some_and(|t| t.path == path);
                if is_current {
                    self.status = "Could not seek in this file".into();
                }
            }
        }
    }
}
