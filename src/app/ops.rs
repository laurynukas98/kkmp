use super::*;

impl App {
    // ------------------------------------------------------------ playlist files

    pub fn refresh_playlists(&mut self) {
        match self.store.list() {
            Ok(names) => self.playlist_names = names,
            Err(e) => self.error = Some(e.to_string()),
        }
        let too_far = self
            .playlists_state
            .selected()
            .map(|i| i >= self.playlist_names.len());
        if too_far == Some(true) {
            self.playlists_state
                .select(Some(self.playlist_names.len().saturating_sub(1)));
        }
        if self.playlists_state.selected().is_none() && !self.playlist_names.is_empty() {
            self.playlists_state.select(Some(0));
        }
        self.playlist_meta = self
            .playlist_names
            .iter()
            .map(|n| match self.store.load(n) {
                Ok(pl) => (n.clone(), pl.len(), pl.total_duration()),
                Err(_) => (n.clone(), 0, Duration::ZERO),
            })
            .collect();
    }

    pub fn selected_playlist(&self) -> Option<&str> {
        self.playlists_state
            .selected()
            .and_then(|i| self.playlist_names.get(i))
            .map(|s| s.as_str())
    }

    /// Load a saved playlist into the working slot, replacing whatever the
    /// Tracks tab shows and stopping playback (`:open`, or opening from the
    /// Playlists tab while nothing is playing).
    pub fn open_playlist(&mut self, name: &str) {
        match self.store.load(name) {
            Ok(pl) => {
                let count = pl.len();
                // A metadata pass still running belongs to the previous list.
                self.cancel_probe();
                self.browse = None;
                self.playlist = pl;
                self.active = name.to_string();
                self.audio.stop();
                self.queue.set_len(count);
                self.track_state
                    .select(if count == 0 { None } else { Some(0) });
                self.now_state
                    .select(if count == 0 { None } else { Some(0) });
                self.track_offset = 0;
                self.playlist_offset = 0;
                self.now_offset = 0;
                self.dirty = false;
                self.rebuild_rows();
                self.status = format!("Loaded {name} ({count} tracks)");
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Open a playlist *without* touching what is playing: the Tracks tab
    /// shows it, and playing one of its tracks promotes it to the live
    /// context. Used when something is already playing.
    pub fn browse_playlist(&mut self, name: &str) {
        match self.store.load(name) {
            Ok(pl) => {
                if pl.is_empty() {
                    self.error = Some(format!("playlist {name} is empty"));
                    return;
                }
                // A metadata pass belongs to the list it was started for.
                self.cancel_probe();
                let count = pl.len();
                self.browse = Some(pl);
                self.rebuild_rows();
                self.track_state.select(Some(0));
                self.tab = Tab::Tracks;
                self.status = format!(
                    "Browsing {name} ({count} tracks) - Enter on a track to play it, Esc to go back"
                );
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Make the browsed playlist the live playback context. Row indices keep
    /// their meaning because the browsed list *is* the one being shown.
    pub(crate) fn adopt_browse(&mut self) {
        let Some(pl) = self.browse.take() else {
            return;
        };
        self.cancel_probe();
        self.audio.stop();
        self.active = pl.name.clone();
        self.playlist = pl;
        self.queue.set_len(self.playlist.len());
        self.rebuild_rows();
        self.status = format!("Playing from {}", self.active_display());
    }

    pub fn create_playlist(&mut self, name: &str) {
        let name = Store::sanitize(name);
        if name.is_empty() {
            self.error = Some("playlist name is empty".into());
            return;
        }
        if self.store.exists(&name) {
            self.error = Some(format!("{name} already exists"));
            return;
        }
        let pl = Playlist::new(&name);
        match self.store.save(&pl) {
            Ok(_) => {
                self.refresh_playlists();
                if let Some(i) = self.playlist_names.iter().position(|n| n == &name) {
                    self.playlists_state.select(Some(i));
                }
                self.open_playlist(&name);
                self.status = format!("Created {name}");
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Persist the working playlist, honouring `save --as NAME` and refusing to
    /// write two files with the same name. While browsing another playlist,
    /// this saves the browsed copy (under its own name, or `NAME`).
    /// Write the working playlist (or the browsed copy) back to disk right
    /// after an edit, so a playlist that exists as a file never drifts from
    /// what the player shows and never asks to be saved again. A playlist
    /// with no file yet (a fresh scan, not named with :save / --new) keeps
    /// the unsaved marker until the user gives it one.
    pub(crate) fn persist_current(&mut self) {
        if self.browsing() {
            if let Some(b) = self.browse.clone() {
                let name = b.name.clone();
                self.persist(&b, &name);
            }
        } else {
            let pl = self.playlist.clone();
            let name = self.active.clone();
            self.persist(&pl, &name);
        }
    }

    /// Persist whichever list an edit actually touched. `live` picks the live
    /// playback context, false picks the list on screen. Browsing and editing
    /// are independent: the Now Playing tab always shows the live playlist,
    /// so editing from there while a browsed copy is open has to save the
    /// live one - persisting "whatever is open" would drop the edit and
    /// rewrite an unrelated file.
    pub(crate) fn persist_edited(&mut self, live: bool) {
        if live {
            let pl = self.playlist.clone();
            let name = self.active.clone();
            self.persist(&pl, &name);
        } else {
            self.persist_current();
        }
    }

    fn persist(&mut self, pl: &Playlist, name: &str) {
        if name.is_empty() || !self.store.exists(name) {
            // Nothing on disk to update yet.
            self.dirty = true;
            return;
        }
        if let Err(e) = self.store.save(pl) {
            self.error = Some(e.to_string());
            return;
        }
        // Keep the Playlists tab's cached counts and durations in step with
        // the file we just wrote.
        self.refresh_meta(name, pl);
    }

    /// Update one playlist's cached (count, duration) in place, without
    /// re-reading every playlist from disk - edits can arrive key-repeat
    /// fast. A name that is not cached yet means the file is new to the
    /// store, so the whole list gets rebuilt.
    pub(crate) fn refresh_meta(&mut self, name: &str, pl: &Playlist) {
        match self.playlist_meta.iter_mut().find(|(n, _, _)| n == name) {
            Some(entry) => *entry = (name.to_string(), pl.len(), pl.total_duration()),
            None => self.refresh_playlists(),
        }
    }

    pub fn save_playlist(&mut self, as_name: Option<&str>) {
        if self.browse.is_some() {
            let mut pl = self.browse.clone().expect("checked above");
            match as_name {
                Some(n) => {
                    let n = Store::sanitize(n);
                    if n.is_empty() {
                        self.error = Some("playlist name is empty".into());
                        return;
                    }
                    pl.name = n;
                }
                None if pl.name.is_empty() => {
                    self.error = Some("using --as <name>".into());
                    return;
                }
                None => {}
            }
            match self.store.save(&pl) {
                Ok(path) => {
                    self.dirty = false;
                    self.refresh_playlists();
                    if let Some(i) = self.playlist_names.iter().position(|n| *n == pl.name) {
                        self.playlists_state.select(Some(i));
                    }
                    self.status = saved_status(pl.len(), &path);
                }
                Err(e) => self.error = Some(e.to_string()),
            }
            return;
        }
        let name = match as_name {
            Some(n) => {
                let n = Store::sanitize(n);
                if n.is_empty() {
                    self.error = Some("playlist name is empty".into());
                    return;
                }
                self.active = n.clone();
                n
            }
            None if self.active.is_empty() => {
                let n = Store::sanitize(&self.playlist.name);
                if n.is_empty() {
                    self.error.get_or_insert_with(|| "using --as <name>".into());
                }
                self.active = n.clone();
                n
            }
            None => self.active.clone(),
        };
        self.playlist.name = name.clone();
        match self.store.save(&self.playlist) {
            Ok(path) => {
                self.dirty = false;
                self.refresh_playlists();
                if let Some(i) = self.playlist_names.iter().position(|n| n == &name) {
                    self.playlists_state.select(Some(i));
                }
                self.status = saved_status(self.playlist.len(), &path);
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    pub fn delete_playlist(&mut self, name: &str) {
        match self.store.delete(name) {
            Ok(()) => {
                self.refresh_playlists();
                if self.browse.as_ref().is_some_and(|b| b.name == name) {
                    self.browse = None;
                    self.rebuild_rows();
                }
                if self.active == name {
                    self.active = String::new();
                    self.cancel_probe();
                    self.playlist = Playlist::default();
                    self.audio.stop();
                    self.queue.note_cleared();
                    self.rebuild_rows();
                }
                self.status = format!("Deleted playlist {name}");
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    pub fn rename_playlist(&mut self, new_name: &str) {
        if self.active.is_empty() {
            self.error = Some("no playlist selected to rename".into());
            return;
        }
        let old = self.active.clone();
        match self.store.rename(&old, new_name) {
            Ok(new) => {
                self.active = new.clone();
                self.playlist.name = new.clone();
                if let Some(b) = self.browse.as_mut() {
                    if b.name == old {
                        b.name = new.clone();
                    }
                }
                self.dirty = false;
                self.refresh_playlists();
                if let Some(i) = self.playlist_names.iter().position(|n| *n == new) {
                    self.playlists_state.select(Some(i));
                }
                self.status = format!("Renamed {old} -> {new}");
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    // -------------------------------------------------------------------- editing

    /// Add tracks from a folder (recursive, de-duplicated, optionally probed).
    pub fn add_folder(&mut self, path: &Path) {
        let path = scanner::normalize_path(&path.to_string_lossy());
        if !path.exists() {
            self.error = Some(format!("no such folder: {}", path.display()));
            return;
        }
        let tracks = scanner::scan_dir(&path, self.max_depth);
        self.adopt_folder(&path, tracks);
    }

    /// The folder walk on its own: pure filesystem work, so run_tui can move
    /// it to a thread and keep painting the loading screen while it runs.
    pub fn walk_folder(&self, path: &Path) -> (std::path::PathBuf, Vec<Track>) {
        let path = scanner::normalize_path(&path.to_string_lossy());
        let tracks = scanner::scan_dir(&path, self.max_depth);
        (path, tracks)
    }

    /// Everything `add_folder` does after the walk: naming, de-duplication,
    /// queue bookkeeping, persistence and the incremental metadata pass.
    /// The tail of a startup scan: adopt the scanned tracks and - for
    /// `--new` - put the playlist on disk right away, so a `q` exit can never
    /// lose the scan. Without `--new` the scan stays memory-only (`dirty`)
    /// and `q` refuses to throw it away.
    pub fn adopt_startup(&mut self, path: &Path, tracks: Vec<Track>, new_playlist: Option<&str>) {
        self.adopt_folder(path, tracks);
        if let Some(name) = new_playlist {
            self.save_playlist(Some(name));
        } else if self.active.is_empty() {
            self.error = Some("use --new <name> (or :save <name>) to keep this playlist".into());
        }
    }

    pub fn adopt_folder(&mut self, path: &Path, tracks: Vec<Track>) {
        if tracks.is_empty() {
            self.error = Some(format!("no audio files under {}", path.display()));
            return;
        }
        if !self.browsing() && self.active.is_empty() {
            let name = suggest_playlist_name(path);
            self.active = name.clone();
            self.playlist.name = name;
        }
        let added = self.visible_mut().add_all(tracks);
        if !self.browsing() {
            for _ in 0..added {
                self.queue.note_added();
            }
        }
        self.persist_current();
        self.rebuild_rows();
        if self.probe {
            // Kick off the metadata pass on its worker pool; the event loop
            // collects results a slice at a time and reports progress.
            self.start_probe_pass();
            self.status = format!(
                "Added {added} track(s) from {} ({} total) - reading durations and tags...",
                path.display(),
                self.visible().len()
            );
        } else {
            self.status = format!(
                "Added {added} track(s) from {} ({} total) - press :probe to read durations, :save to keep",
                path.display(),
                self.visible().len()
            );
        }
    }

    pub fn add_file(&mut self, path: &Path) {
        let path = scanner::normalize_path(&path.to_string_lossy());
        if !path.is_file() {
            self.error = Some(format!("no such file: {}", path.display()));
            return;
        }
        if self.active.is_empty() {
            self.status
                .push_str(" | type :save <name> or :save-as <name> to name this playlist");
        }
        // An M3U file contributes its entries: stream URLs become radio
        // tracks, paths resolve against the file's own directory.
        let tracks: Vec<Track> = if m3u::is_playlist(&path) {
            match m3u::read_file(&path) {
                Ok(entries) => m3u::to_tracks(&entries, path.parent()),
                Err(e) => {
                    self.error = Some(format!("cannot read playlist: {e}"));
                    return;
                }
            }
        } else if archive::is_archive(&path) {
            match archive::list_audio_entries(&path) {
                Ok(entries) => entries
                    .into_iter()
                    .map(|e| Track {
                        path: path.clone(),
                        entry: Some(e.name),
                        ..Default::default()
                    })
                    .collect(),
                Err(e) => {
                    self.error = Some(format!("cannot read archive: {e}"));
                    return;
                }
            }
        } else {
            vec![Track::new(&path)]
        };
        if tracks.is_empty() {
            self.status = format!("No audio inside {}", path.display());
            return;
        }
        let mut added = 0;
        for t in tracks {
            if self.visible_mut().add(t) {
                added += 1;
            }
        }
        if added > 0 {
            if !self.browsing() {
                self.queue.note_added();
            }
            self.persist_current();
            self.rebuild_rows();
            self.status = format!("Added {added} track(s) from {}", path.display());
        } else {
            self.status = format!("Already in playlist: {}", path.display());
        }
    }

    /// Add an internet radio station by URL. The playlist entry keeps the
    /// given name (or the station's host) for good: what the stream says it
    /// is playing belongs to Now Playing, never to the list.
    pub fn add_url(&mut self, url: &str, name: Option<String>) {
        // parse_url validates and doubles as the source of the default
        // name, so a bad URL is reported once, here.
        let parsed = match crate::stream::parse_url(url) {
            Ok(p) => p,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        let name = name.unwrap_or_else(|| parsed.host.clone());
        if self.active.is_empty() {
            self.status
                .push_str(" | type :save <name> or :save-as <name> to name this playlist");
        }
        let mut t = Track::new(url);
        t.title = Some(name.clone());
        if self.visible_mut().add(t) {
            if !self.browsing() {
                self.queue.note_added();
            }
            self.persist_current();
            self.rebuild_rows();
            self.status = format!("Added {name} (radio)");
        } else {
            self.status = format!("Already in playlist: {name}");
        }
    }

    pub fn add_track_to(&mut self, playlist: &str) {
        let Some(idx) = self.selected_track() else {
            self.error = Some(NO_TRACK.into());
            return;
        };
        // The selection indexes whatever the Tracks tab shows: while browsing,
        // that is the browsed copy, not the live playlist.
        self.copy_track_to(idx, !self.browsing(), playlist);
    }

    /// Every saved playlist the context menu can offer as an "add to" target:
    /// all of them except the playlist the menu's track comes from. While a
    /// browsed copy is open, the *live* playlist stays a valid target (the
    /// common case: "copy this into what is playing"), so only the browsed
    /// source is filtered out - and vice versa.
    pub fn add_to_candidates(&self, live: bool) -> Vec<String> {
        let source = if live {
            Some(self.active.clone())
        } else {
            self.browse.as_ref().map(|b| b.name.clone())
        };
        self.playlist_names
            .iter()
            .filter(|n| source.as_deref() != Some(n.as_str()))
            .cloned()
            .collect()
    }

    /// `m`: open the context menu for the selected row of the current tab.
    pub fn open_menu_for_selection(&mut self) {
        let (target, kind, hit) = match self.tab {
            Tab::Playlists => match self.playlists_state.selected() {
                Some(i) => (
                    MenuTarget::Playlist(i),
                    MenuKind::Playlist,
                    Hit::PlaylistRow(i),
                ),
                None => {
                    self.error = Some(NO_PLAYLIST.into());
                    return;
                }
            },
            Tab::NowPlaying => {
                // The selection is a row of `now_view`; the menu needs the
                // track behind it, which a separator may sit above.
                let row = match self.now_state.selected() {
                    Some(r) => r,
                    None => {
                        self.error = Some(NO_TRACK.into());
                        return;
                    }
                };
                match self.now_view.get(row).and_then(|r| r.track()) {
                    Some(index) => (
                        MenuTarget::Track { index, live: true },
                        MenuKind::Root,
                        Hit::NowRow(row),
                    ),
                    None => {
                        self.error = Some(NO_TRACK.into());
                        return;
                    }
                }
            }
            Tab::Tracks => {
                // The rect belongs to the row; the menu needs the track
                // behind it, which a filter may have moved.
                let row = match self.track_state.selected() {
                    Some(r) => r,
                    None => {
                        self.error = Some(NO_TRACK.into());
                        return;
                    }
                };
                match self.view.get(row).and_then(|r| r.track()) {
                    Some(index) => (
                        MenuTarget::Track {
                            index,
                            live: !self.browsing(),
                        },
                        MenuKind::Root,
                        Hit::TrackRow(row),
                    ),
                    None => {
                        self.error = Some(NO_TRACK.into());
                        return;
                    }
                }
            }
        };
        // Anchor just under the row the menu belongs to; the popup is clamped
        // to the screen while drawing. Without a known rect (no draw yet),
        // fall back to the upper-left third.
        let at = self
            .hits
            .entries()
            .iter()
            .rev()
            .find(|(_, h)| *h == hit)
            .map(|(r, _)| {
                (
                    r.x,
                    (r.y + r.height).min(self.screen.height.saturating_sub(1)),
                )
            })
            .unwrap_or((self.screen.width / 4, self.screen.height / 3));
        self.menu = Some(Menu {
            kind,
            sel: 0,
            target,
            at,
        });
    }

    /// Right button press: open the menu on a row, activate a menu
    /// entry, or close whatever is open.
    pub(crate) fn on_right_click(&mut self, x: u16, y: u16) -> bool {
        if self.menu.is_some() {
            match self.hits.at(x, y).map(|(_, h)| h) {
                Some(Hit::MenuEntry(i)) => self.menu_activate(i),
                _ => self.menu = None,
            }
            return true;
        }
        match self.hits.at(x, y).map(|(_, h)| h) {
            Some(Hit::TrackRow(row)) => {
                // A right-click on a separator acts on the track below it.
                let row = self.snap_to_track(row, true).unwrap_or(row);
                self.track_state.select(Some(row));
                // The click carries a *row* of whatever the filter shows, so
                // translate it before the menu can act on it.
                let Some(index) = self.view.get(row).and_then(|r| r.track()) else {
                    return true;
                };
                self.menu = Some(Menu {
                    kind: MenuKind::Root,
                    sel: 0,
                    target: MenuTarget::Track {
                        index,
                        live: !self.browsing(),
                    },
                    at: (x, y.saturating_add(1)),
                });
                true
            }
            Some(Hit::NowRow(p)) => {
                // A right-click on a separator acts on the track below it.
                let p = snap_row_in(&self.now_view, p, true).unwrap_or(p);
                self.now_state.select(Some(p));
                let Some(index) = self.now_view.get(p).and_then(|r| r.track()) else {
                    return true;
                };
                self.menu = Some(Menu {
                    kind: MenuKind::Root,
                    sel: 0,
                    target: MenuTarget::Track { index, live: true },
                    at: (x, y.saturating_add(1)),
                });
                true
            }
            Some(Hit::PlaylistRow(p)) => {
                self.playlists_state.select(Some(p));
                self.menu = Some(Menu {
                    kind: MenuKind::Playlist,
                    sel: 0,
                    target: MenuTarget::Playlist(p),
                    at: (x, y.saturating_add(1)),
                });
                true
            }
            Some(Hit::Header) => {
                self.menu = Some(Menu {
                    kind: MenuKind::Cols,
                    sel: 0,
                    target: MenuTarget::Header,
                    at: (x, y.saturating_add(1)),
                });
                true
            }
            _ => false,
        }
    }

    /// How many entries the current menu level shows.
    pub fn menu_len(&self) -> usize {
        match self.menu {
            Some(Menu {
                kind: MenuKind::Root,
                ..
            }) => 2,
            Some(Menu {
                kind: MenuKind::AddTo,
                target: MenuTarget::Track { live, .. },
                ..
            }) => self.add_to_candidates(live).len().max(1),
            Some(Menu {
                kind: MenuKind::Playlist,
                ..
            }) => 1,
            Some(Menu {
                kind: MenuKind::Cols,
                ..
            }) => Col::ALL.len() + GroupBy::ALL.len(),
            _ => 0,
        }
    }

    /// Execute the selected (or clicked) entry of the open menu.
    pub(crate) fn menu_activate(&mut self, sel: usize) {
        let Some(menu) = self.menu.clone() else {
            return;
        };
        match menu.kind {
            // Toggling keeps the menu open so several columns can be set
            // in one go; the check marks update in place.
            MenuKind::Cols => {
                if sel < Col::ALL.len() {
                    if let Some(c) = Col::ALL.get(sel) {
                        self.cols.toggle(*c);
                    }
                } else if let Some(g) = GroupBy::ALL.get(sel - Col::ALL.len()) {
                    // The grouping choice takes effect at once; the menu stays
                    // open so the check mark can be seen.
                    let g = *g;
                    self.set_grouping(g);
                }
            }
            MenuKind::Playlist => {
                // Deleting a playlist is irreversible, so hand the choice to
                // the same "press y to confirm" guard the `x` key uses.
                if let MenuTarget::Playlist(i) = menu.target {
                    if let Some(name) = self.playlist_names.get(i).cloned() {
                        self.menu = None;
                        self.confirm_remove = Some(i);
                        self.status = format!("Delete playlist {name}? press y to confirm");
                    }
                }
            }
            MenuKind::Root => {
                let MenuTarget::Track { index, live } = menu.target else {
                    return;
                };
                match sel {
                    0 => {
                        self.menu = None;
                        self.remove_track(index, live);
                    }
                    _ => {
                        if self.add_to_candidates(live).is_empty() {
                            self.status = "no other playlists yet - :new <name>".into();
                        } else {
                            let m = self.menu.as_mut().expect("menu open");
                            m.kind = MenuKind::AddTo;
                            m.sel = 0;
                        }
                    }
                }
            }
            MenuKind::AddTo => {
                let MenuTarget::Track { index, live } = menu.target else {
                    return;
                };
                let names = self.add_to_candidates(live);
                if let Some(name) = names.get(sel).cloned() {
                    self.menu = None;
                    self.copy_track_to(index, live, &name);
                }
            }
        }
    }

    /// Copy a track (from the live or a browsed playlist) into another saved
    /// playlist, without touching the source.
    /// Copy a track (from the live or a browsed playlist) into another saved
    /// playlist, without touching the source. When the target is the playlist
    /// that is playing, the in-memory live copy grows with it (queue included),
    /// so the Now Playing section shows the new track right away.
    pub(crate) fn copy_track_to(&mut self, index: usize, live: bool, playlist: &str) {
        let track = if live {
            self.playlist.tracks.get(index).cloned()
        } else {
            self.browse
                .as_ref()
                .and_then(|b| b.tracks.get(index).cloned())
        };
        let Some(track) = track else { return };
        match self.store.load(playlist) {
            Ok(mut pl) => {
                if pl.add(track.clone()) {
                    match self.store.save(&pl) {
                        Ok(_) => {
                            self.status = format!("Added to {playlist} (now {} tracks)", pl.len());
                            if playlist == self.active && self.playlist.add(track) {
                                // The target is the live playlist: grow the
                                // in-memory copy and the queue to match, or
                                // Now Playing keeps showing the old list.
                                self.queue.note_added();
                                self.rebuild_rows();
                            }
                            self.refresh_playlists();
                        }
                        Err(e) => self.error = Some(e.to_string()),
                    }
                } else {
                    self.status = format!("{playlist} already contains that track");
                }
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    pub fn create_from_current(&mut self, name: &str) {
        let name = Store::sanitize(name);
        if name.is_empty() {
            self.error = Some("playlist name is empty".into());
            return;
        }
        if self.store.exists(&name) {
            self.error = Some(format!("{name} already exists"));
            return;
        }
        let mut pl = Playlist::new(&name);
        pl.tracks = self.visible().tracks.clone();
        let count = pl.len();
        match self.store.save(&pl) {
            Ok(path) => {
                // Saving the browsed copy under a new name must not steal the
                // working slot from whatever is playing.
                if !self.browsing() {
                    self.active = name.clone();
                    self.playlist = pl;
                }
                self.dirty = false;
                self.refresh_playlists();
                if let Some(i) = self.playlist_names.iter().position(|n| n == &name) {
                    self.playlists_state.select(Some(i));
                }
                self.status = saved_status(count, &path);
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Remove a track. `live` means the list being edited is the live
    /// playback context, so the queue has to follow along; editing a browsed
    /// copy only changes what is on screen.
    pub fn remove_track(&mut self, index: usize, live: bool) {
        let len = if live {
            self.playlist.len()
        } else {
            self.visible().len()
        };
        if index >= len {
            return;
        }
        let is_playing = live && self.current_index() == Some(index);
        let target = if live {
            &mut self.playlist
        } else {
            self.visible_mut()
        };
        let track = match target.remove(index) {
            Ok(t) => t,
            Err(e) => {
                self.error = Some(e.to_string());
                return;
            }
        };
        if live {
            self.queue.note_removed(index);
        }
        self.persist_edited(live);
        self.rebuild_rows();
        if is_playing {
            // Editing away the track that is playing must not leave the audio
            // running: stop first, then start whatever the queue points at.
            self.start_current(|app| app.queue.current());
        }
        self.status = format!(
            "Removed {} ({} left)",
            track.display_title(),
            if live {
                self.playlist.len()
            } else {
                self.visible().len()
            }
        );
    }

    /// Switch the grouping of the track lists. The selection follows the
    /// same track into its new group instead of staying on a row number -
    /// on the Tracks tab and on Now Playing alike.
    pub fn set_grouping(&mut self, g: GroupBy) {
        let track = self.selected_track();
        let now_track = self.selected_now_track();
        self.group_by = g;
        self.rebuild_view();
        self.rebuild_now_view();
        if let Some(t) = track {
            if let Some(row) = self.row_of(t) {
                self.track_state.select(Some(row));
            }
        }
        if let Some(t) = now_track {
            if let Some(row) = self.now_row_of(t) {
                self.now_state.select(Some(row));
            }
        }
        self.status = match g {
            GroupBy::Off => "Grouping off".to_string(),
            _ => format!("Grouped by {}", g.label()),
        };
    }

    /// Move the selection up/down. `from_now` picks the selection source:
    /// the Now Playing tab's row into the live playlist, else the visible
    /// (possibly filtered) Tracks list. The queue follows whenever the edited
    /// list is the live playlist.
    pub fn move_selected(&mut self, delta: i32, from_now: bool) {
        let live = from_now || !self.browsing();
        // Both tabs move through their *display* list, so a grouped move
        // stops at the separators instead of crossing into another group,
        // where the track would immediately sort back into its own. With
        // grouping off the display list is the playlist itself, and the
        // step lands on the very next track.
        let Some(from_row) = (if from_now {
            self.now_state.selected()
        } else {
            self.track_state.selected()
        }) else {
            return;
        };
        let (idx, to) = {
            let view = if from_now { &self.now_view } else { &self.view };
            let Some(idx) = view.get(from_row).and_then(|r| r.track()) else {
                return;
            };
            // The span of the current group: between the separator above and
            // the separator below.
            let start = (0..=from_row)
                .rev()
                .find(|r| matches!(view[*r], ViewRow::Header(_)))
                .map(|h| h + 1)
                .unwrap_or(0);
            let end = (from_row..view.len())
                .find(|r| matches!(view[*r], ViewRow::Header(_)))
                .unwrap_or(view.len());
            let next = if delta > 0 {
                (from_row + 1..end).find(|r| view[*r].track().is_some())
            } else {
                (start..from_row).rev().find(|r| view[*r].track().is_some())
            };
            let Some(to_row) = next else {
                if self.group_by != GroupBy::Off {
                    self.status = "Already at the end of the group".into();
                }
                return;
            };
            let Some(to) = view[to_row].track() else {
                return;
            };
            (idx, to)
        };
        let target = if live {
            &mut self.playlist
        } else {
            self.visible_mut()
        };
        if let Err(e) = target.swap(idx, to) {
            self.error = Some(e.to_string());
            return;
        }
        self.rebuild_rows();
        // Follow the moved track rather than the row number: the view may
        // have placed it somewhere else entirely.
        if from_now {
            if let Some(row) = self.now_row_of(to) {
                self.now_state.select(Some(row));
            }
        } else if let Some(row) = self.row_of(to) {
            self.track_state.select(Some(row));
        }
        if live {
            self.queue.note_swapped(idx, to);
        }
        self.persist_edited(live);
        self.status = if delta < 0 {
            "Moved up".to_string()
        } else {
            "Moved down".to_string()
        };
    }

    pub fn sort_current(&mut self) {
        let live = !self.browsing();
        // Remember *which* track is playing, not where it sits: sorting moves
        // it, and jumping back to the old index would play a stranger.
        let playing = if live {
            self.current_track()
                .map(|t| (t.path.clone(), t.entry.clone()))
        } else {
            None
        };
        self.visible_mut().sort_tracks();
        self.persist_edited(live);
        if live {
            // The indices moved, so rebuild the order and find the playing
            // track again at its new position.
            self.queue.set_len(self.playlist.len());
            if let Some((path, entry)) = playing {
                if let Some(p) = self
                    .playlist
                    .tracks
                    .iter()
                    .position(|t| t.path == path && t.entry == entry)
                {
                    self.queue.jump_to(p);
                }
            }
        }
        self.rebuild_rows();
        self.sync_selection_to_now_playing();
        self.status = "Sorted by artist, then title".into();
    }

    pub fn clear_current(&mut self) {
        if self.browsing() {
            // The browsed list is a copy: clearing it must not touch what is
            // playing.
            self.browse = None;
            self.rebuild_rows();
            self.status = "Closed the browsed playlist".into();
            return;
        }
        self.audio.stop();
        self.cancel_probe();
        self.playlist.clear();
        self.queue.note_cleared();
        self.persist_current();
        self.rebuild_rows();
        self.status = "Cleared all tracks".into();
    }
}

/// "Saved N track(s) to …" — one track is not "tracks".
fn saved_status(count: usize, path: &std::path::Path) -> String {
    let noun = if count == 1 { "track" } else { "tracks" };
    format!("Saved {count} {noun} to {}", path.display())
}
