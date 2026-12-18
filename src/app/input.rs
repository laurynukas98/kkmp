use super::*;

impl App {
    /// Mouse input: clicks select rows, open playlists and switch tabs; the
    /// transport glyph toggles play; the gauge seeks on click *and* on drag;
    /// the wheel scrolls the active list. A second click on the same row
    /// within the double-click window activates it (play / open).
    /// Returns true when the screen changed, so the loop repaints at once.
    pub fn on_mouse(&mut self, m: crossterm::event::MouseEvent) -> bool {
        use crossterm::event::{MouseButton, MouseEventKind};
        // Hover first, for every event kind: the pointer moved or the layout
        // may now mean something different under it.
        self.mouse_pos = Some((m.column, m.row));
        let hover = self.hits.at(m.column, m.row).map(|(_, h)| h);
        let hover_changed = hover != self.hover;
        self.hover = hover;
        match m.kind {
            MouseEventKind::Moved => return hover_changed,
            MouseEventKind::Down(MouseButton::Left) => self.mouse_held = true,
            MouseEventKind::Up(_) => self.mouse_held = false,
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.mouse_held {
                    if let Some((rect, Hit::Seek)) = self.hits.at(m.column, m.row) {
                        self.seek_from_gauge(rect, m.column);
                        return true;
                    }
                }
                return false;
            }
            MouseEventKind::Drag(_) => return false,
            MouseEventKind::ScrollUp => {
                self.scroll_list(-3);
                return true;
            }
            MouseEventKind::ScrollDown => {
                self.scroll_list(3);
                return true;
            }
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => return false,
            MouseEventKind::Down(MouseButton::Right) => {
                return self.on_right_click(m.column, m.row) || hover_changed;
            }
            MouseEventKind::Down(_) => {}
        }
        if !matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
            return hover_changed;
        }
        // With the context menu open, clicks are either entries (activate)
        // or "somewhere else" (close, and carry on as a normal click when
        // there is something to click). The popup body itself swallows the
        // click so it never reaches the rows underneath.
        if self.menu.is_some() {
            match self.hits.at(m.column, m.row).map(|(_, h)| h) {
                Some(Hit::MenuEntry(i)) => {
                    self.menu_activate(i);
                    return true;
                }
                Some(Hit::MenuBody) => return true,
                _ => self.menu = None,
            }
        }
        let Some((rect, hit)) = self.hits.at(m.column, m.row) else {
            return hover_changed;
        };
        let double = self
            .last_click
            .as_ref()
            .is_some_and(|(h, t)| *h == hit && t.elapsed() < self.double_click_window);
        self.last_click = Some((hit, std::time::Instant::now()));
        let acted = match hit {
            Hit::Tab(t) => {
                self.tab = t;
                self.focus = Focus::List;
                true
            }
            // Left-clicking the header does nothing; the column menu is
            // right-click only.
            Hit::Header => false,
            Hit::Transport => {
                self.toggle_play();
                true
            }
            Hit::Seek => {
                self.seek_from_gauge(rect, m.column);
                true
            }
            Hit::Shuffle => {
                self.toggle_shuffle();
                true
            }
            Hit::Repeat => {
                self.cycle_repeat();
                true
            }
            Hit::Vol => {
                self.toggle_mute();
                true
            }
            Hit::PlaylistRow(i) => {
                self.playlists_state.select(Some(i));
                if double {
                    self.open_selected_playlist();
                }
                true
            }
            Hit::TrackRow(p) => {
                // A click on a separator lands on its first track instead.
                let p = self.snap_to_track(p, true).unwrap_or(p);
                self.track_state.select(Some(p));
                if double {
                    self.play_selected();
                }
                true
            }
            Hit::NowRow(p) => {
                // A click on a separator lands on its first track instead.
                let p = snap_row_in(&self.now_view, p, true).unwrap_or(p);
                self.now_state.select(Some(p));
                if double {
                    self.play_selected();
                }
                true
            }
            // Handled by the menu interplay above; unreachable here.
            Hit::MenuEntry(_) | Hit::MenuBody => false,
        };
        acted || hover_changed
    }

    /// A click (or drag) at `column` inside the gauge `rect` seeks to that
    /// fraction of the current track.
    pub(crate) fn seek_from_gauge(&mut self, rect: Rect, column: u16) {
        let width = rect.width.max(1) as f64;
        let frac = f64::from(column.saturating_sub(rect.x)) / width;
        self.seek_to_fraction(frac);
    }

    /// Play the selection of the list on screen: the Now Playing tab works on
    /// the live playlist, the Tracks tab on whatever it shows - and playing
    /// from a browsed playlist adopts it as the live context.
    pub fn play_selected(&mut self) {
        let from_now = self.tab == Tab::NowPlaying;
        let sel = if from_now {
            self.selected_now_track()
        } else {
            self.selected_track()
        };
        let sel = match sel {
            Some(i) => Some(i),
            None if from_now || !self.browsing() => None,
            None => {
                self.error = Some(NO_TRACK.into());
                return;
            }
        };
        if !from_now && self.browse.is_some() {
            self.adopt_browse();
        }
        let idx = match sel.or_else(|| self.current_index()) {
            Some(i) => i,
            None => {
                if self.visible().is_empty() {
                    self.error = Some("no tracks to play".into());
                }
                return;
            }
        };
        self.queue.jump_to(idx);
        self.start_current(|app| app.queue.current());
    }

    pub fn toggle_play(&mut self) {
        if self.visible().is_empty() {
            self.error = Some("no tracks to play".into());
            return;
        }
        if self.audio.playing_index().is_some() {
            self.audio.toggle_pause();
            self.status = if self.audio.is_paused() {
                "Paused".into()
            } else {
                "Playing".into()
            };
        } else {
            self.play_selected();
        }
    }

    pub fn pause(&mut self) {
        self.audio.pause();
    }

    pub fn resume(&mut self) {
        self.audio.resume();
    }

    pub fn stop(&mut self) {
        self.audio.stop();
        self.status = "Stopped".into();
    }

    /// q / Esc: quit, but never silently throw away unsaved playlist edits.
    pub(crate) fn request_quit(&mut self) {
        // Same guard as :quit - losing an hour of editing by tapping one
        // key is the worst possible surprise.
        if self.dirty {
            self.error = Some(UNSAVED_GUIDE.into());
        } else {
            self.quit = true;
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => self.quit = true,
                KeyCode::Char('p') | KeyCode::Char('n') => self.resume(),
                KeyCode::Char('l') => {}
                _ => {}
            }
            return;
        }
        match self.mode {
            Mode::Command => self.on_command_key(key),
            Mode::Normal => self.on_normal_key(key),
        }
    }

    /// Keys while the track context menu is open.
    pub(crate) fn on_menu_key(&mut self, key: KeyEvent) {
        let len = self.menu_len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(m) = &mut self.menu {
                    m.sel = m.sel.saturating_sub(1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(m) = &mut self.menu {
                    m.sel = (m.sel + 1).min(len.saturating_sub(1));
                }
            }
            KeyCode::Enter => {
                let sel = self.menu.as_ref().map(|m| m.sel).unwrap_or(0);
                self.menu_activate(sel);
            }
            KeyCode::Esc => {
                // In the submenu, Esc goes one level up; at the root it
                // closes the menu.
                let back = matches!(self.menu.as_ref().map(|m| m.kind), Some(MenuKind::AddTo));
                if back {
                    if let Some(m) = &mut self.menu {
                        m.kind = MenuKind::Root;
                        m.sel = 0;
                    }
                } else {
                    self.menu = None;
                }
            }
            _ => {}
        }
    }

    pub(crate) fn on_normal_key(&mut self, key: KeyEvent) {
        // The context menu is modal: it owns every key while open.
        if self.menu.is_some() {
            self.on_menu_key(key);
            return;
        }

        // A pending "delete this playlist?" prompt swallows the next key.
        if let Some(idx) = self.confirm_remove.take() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    if let Some(name) = self.playlist_names.get(idx).cloned() {
                        self.delete_playlist(&name);
                    }
                }
                KeyCode::Esc => self.status = "Delete cancelled".into(),
                _ => self.status = "Delete cancelled".into(),
            }
            return;
        }

        // The seek bar owns the horizontal keys while it is focused.
        if self.focus == Focus::SeekBar {
            match key.code {
                KeyCode::Esc | KeyCode::Char('t') => self.focus = Focus::List,
                KeyCode::Left | KeyCode::Char('a') | KeyCode::Char('h') => {
                    self.seek_to_fraction(self.fraction() - 0.02)
                }
                KeyCode::Right | KeyCode::Char('d') | KeyCode::Char('l') => {
                    self.seek_to_fraction(self.fraction() + 0.02)
                }
                KeyCode::Up => self.seek_to_fraction((self.fraction() - 0.2).max(0.0)),
                KeyCode::Down => self.seek_to_fraction((self.fraction() + 0.2).min(1.0)),
                KeyCode::Home => self.seek_to_fraction(0.0),
                KeyCode::End => self.seek_to_fraction(1.0),
                KeyCode::Char(' ') => self.toggle_play(),
                // Transport stays global even while the seek bar owns the
                // horizontal keys.
                KeyCode::Char('n') | KeyCode::Char(']') => self.next_track(),
                KeyCode::Char('p') | KeyCode::Char('[') => self.previous_track(),
                KeyCode::Char('s') => self.stop(),
                _ => {}
            }
            return;
        }

        // While the help overlay is open, navigation keys scroll it instead
        // of reaching the list behind: it is taller than most terminals and
        // used to silently cut off its own command list.
        if self.help {
            let scrolled = match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.help_offset = self.help_offset.saturating_sub(1);
                    true
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.help_offset = self.help_offset.saturating_add(1);
                    true
                }
                KeyCode::PageUp => {
                    self.help_offset = self.help_offset.saturating_sub(10);
                    true
                }
                KeyCode::PageDown => {
                    self.help_offset = self.help_offset.saturating_add(10);
                    true
                }
                KeyCode::Home | KeyCode::Char('g') => {
                    self.help_offset = 0;
                    true
                }
                KeyCode::End | KeyCode::Char('G') => {
                    self.help_offset = u16::MAX;
                    true
                }
                _ => false,
            };
            if scrolled {
                return;
            }
        }

        // Global keys.
        match key.code {
            KeyCode::Char(':') => {
                self.mode = Mode::Command;
                self.input.clear();
                return;
            }
            KeyCode::Char('/') => {
                self.mode = Mode::Command;
                self.input = "/".into();
                return;
            }
            KeyCode::Char('?') => {
                self.help = !self.help;
                if self.help {
                    self.help_offset = 0;
                }
                return;
            }
            KeyCode::Esc => {
                // Esc closes what is open first - help, a browsed playlist, a
                // filter - and only quits when there is nothing left to close,
                // under the same guard as q.
                if self.help {
                    self.help = false;
                    return;
                }
                self.error = None;
                if self.browse.is_some() {
                    // Leave the browsed copy; Tracks goes back to the live list.
                    self.browse = None;
                    self.cancel_probe();
                    self.rebuild_rows();
                    self.status = "Back to the playing playlist".into();
                    return;
                }
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.rebuild_rows();
                    self.status = "Filter cleared".into();
                    return;
                }
                self.request_quit();
                return;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.cycle_tab(if key.code == KeyCode::BackTab { -1 } else { 1 });
                return;
            }
            KeyCode::Char('1') | KeyCode::Char('2') | KeyCode::Char('3') => {
                self.tab = match key.code {
                    KeyCode::Char('1') => Tab::Playlists,
                    KeyCode::Char('2') => Tab::Tracks,
                    _ => Tab::NowPlaying,
                };
                self.focus = Focus::List;
                return;
            }
            _ => {}
        }

        // Transport and mixer keys, available everywhere.
        match key.code {
            KeyCode::Char(' ') | KeyCode::Char('c') => {
                self.toggle_play();
                return;
            }
            KeyCode::Char('n') | KeyCode::Char(']') => {
                self.next_track();
                return;
            }
            KeyCode::Char('p') | KeyCode::Char('[') => {
                self.previous_track();
                return;
            }
            KeyCode::Char('s') => {
                self.stop();
                return;
            }
            KeyCode::Char('q') => {
                self.request_quit();
                return;
            }
            KeyCode::Char('S') => {
                self.toggle_shuffle();
                return;
            }
            KeyCode::Char('r') => {
                self.cycle_repeat();
                return;
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                let v = (self.volume * 100.0).round() as i32 + 5;
                self.set_volume(v as f32 / 100.0);
                self.status = format!("Volume {:.0}%", self.volume * 100.0);
                return;
            }
            KeyCode::Char('-') | KeyCode::Char('_') => {
                let v = (self.volume * 100.0).round() as i32 - 5;
                self.set_volume(v as f32 / 100.0);
                self.status = format!("Volume {:.0}%", self.volume * 100.0);
                return;
            }
            KeyCode::Char('m') => {
                self.open_menu_for_selection();
                return;
            }
            KeyCode::Char('M') => {
                self.toggle_mute();
                return;
            }
            KeyCode::Char('v') => {
                self.show_cover = !self.show_cover;
                self.cover_bg = None;
                self.status = if self.show_cover {
                    "Cover backdrop shown"
                } else {
                    "Cover backdrop hidden"
                }
                .into();
                return;
            }
            KeyCode::Char('t') => {
                if self.audio.playing_index().is_some() {
                    self.focus = Focus::SeekBar;
                    self.status = "Seek bar focused: arrows to move, Esc to leave".into();
                } else {
                    self.error = Some("nothing is playing".into());
                }
                return;
            }
            _ => {}
        }

        // Tab-specific keys.
        match self.tab {
            Tab::Playlists => match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.scroll_list(-1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll_list(1),
                KeyCode::PageUp => self.scroll_list(-10),
                KeyCode::PageDown => self.scroll_list(10),
                KeyCode::Home => self.scroll_list(-10_000),
                KeyCode::End => self.scroll_list(10_000),
                KeyCode::Char('g') => self.scroll_list(-10_000),
                KeyCode::Char('G') => self.scroll_list(10_000),
                KeyCode::Enter | KeyCode::Char('o') | KeyCode::Char('l') => {
                    self.open_selected_playlist()
                }
                KeyCode::Char('x') | KeyCode::Char('D') => {
                    match self.selected_playlist().map(|s| s.to_string()) {
                        Some(name) => {
                            let idx = self
                                .playlist_names
                                .iter()
                                .position(|n| *n == name)
                                .unwrap_or(usize::MAX);
                            self.confirm_remove = Some(idx);
                            self.status = format!("Delete playlist {name}? press y to confirm");
                        }
                        None => self.error = Some("no playlist selected".into()),
                    }
                }
                KeyCode::Char('N') => {
                    self.mode = Mode::Command;
                    self.input = ":new ".into();
                }
                KeyCode::Char('R') => {
                    self.mode = Mode::Command;
                    self.input = ":rename ".into();
                }
                _ => {}
            },
            Tab::Tracks => match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.scroll_list(-1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll_list(1),
                KeyCode::PageUp => self.scroll_list(-10),
                KeyCode::PageDown => self.scroll_list(10),
                KeyCode::Home => self.scroll_list(-10_000),
                KeyCode::End => self.scroll_list(10_000),
                KeyCode::Char('g') => self.scroll_list(-10_000),
                KeyCode::Char('G') => self.scroll_list(10_000),
                KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('b') => {
                    self.seek_by(-(self.seek_step as i64))
                }
                KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('f') => {
                    self.seek_by(self.seek_step as i64)
                }
                KeyCode::Char(',') => self.previous_track(),
                KeyCode::Char('.') => self.next_track(),
                // Playing from a browsed playlist adopts it as the live one.
                KeyCode::Enter | KeyCode::Char('o') => self.play_selected(),
                KeyCode::Char('u') => self.move_selected(-1, false),
                KeyCode::Char('d') => self.move_selected(1, false),
                KeyCode::Char('x') => match self.selected_track() {
                    Some(i) => {
                        let live = !self.browsing();
                        self.remove_track(i, live)
                    }
                    None => self.error = Some(NO_TRACK.into()),
                },
                KeyCode::Char('I') => {
                    self.mode = Mode::Command;
                    self.input = ":add ".into();
                }
                KeyCode::Char('A') => {
                    self.mode = Mode::Command;
                    self.input = ":add-to ".into();
                }
                KeyCode::Char('w') => self.save_playlist(None),
                KeyCode::Char('W') => {
                    self.mode = Mode::Command;
                    self.input = ":save-as ".into();
                }
                _ => {}
            },
            // The Now Playing tab is the live playlist: selection and editing
            // work on it directly, never on a browsed copy.
            Tab::NowPlaying => match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.scroll_list(-1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll_list(1),
                KeyCode::PageUp => self.scroll_list(-10),
                KeyCode::PageDown => self.scroll_list(10),
                KeyCode::Home => self.scroll_list(-10_000),
                KeyCode::End => self.scroll_list(10_000),
                KeyCode::Char('g') => self.scroll_list(-10_000),
                KeyCode::Char('G') => self.scroll_list(10_000),
                KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('b') => {
                    self.seek_by(-(self.seek_step as i64))
                }
                KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('f') => {
                    self.seek_by(self.seek_step as i64)
                }
                KeyCode::Char(',') => self.previous_track(),
                KeyCode::Char('.') => self.next_track(),
                KeyCode::Enter | KeyCode::Char('o') => self.play_selected(),
                KeyCode::Char('u') => self.move_selected(-1, true),
                KeyCode::Char('d') => self.move_selected(1, true),
                KeyCode::Char('x') => match self.selected_now_track() {
                    Some(i) => self.remove_track(i, true),
                    None => self.error = Some(NO_TRACK.into()),
                },
                _ => {}
            },
        }
    }

    pub(crate) fn fraction(&self) -> f64 {
        match self.current_duration() {
            Some(d) if d.as_secs_f64() > 0.0 => {
                (self.audio.position().as_secs_f64() / d.as_secs_f64()).clamp(0.0, 1.0)
            }
            _ => 0.0,
        }
    }

    /// Move the selection in whichever list is on screen.
    pub fn scroll_list(&mut self, delta: i32) {
        match self.tab {
            Tab::Playlists => {
                let len = self.playlist_names.len();
                if len == 0 {
                    return;
                }
                let cur = self.playlists_state.selected().unwrap_or(0) as i32;
                let next = (cur + delta).clamp(0, len as i32 - 1) as usize;
                self.playlists_state.select(Some(next));
            }
            Tab::NowPlaying => {
                let len = self.now_view.len();
                if len == 0 {
                    return;
                }
                let cur = self.now_state.selected().unwrap_or(0) as i32;
                let next = (cur + delta).clamp(0, len as i32 - 1) as usize;
                self.now_state
                    .select(Some(step_row(&self.now_view, cur as usize, next, delta)));
            }
            _ => {
                let len = self.view.len();
                if len == 0 {
                    return;
                }
                let cur = self.track_state.selected().unwrap_or(0) as i32;
                let next = (cur + delta).clamp(0, len as i32 - 1) as usize;
                // Separators are drawn but never selected: step over them,
                // and at a boundary take the first track on the other side.
                self.track_state
                    .select(Some(step_row(&self.view, cur as usize, next, delta)));
            }
        }
    }

    pub fn scroll_tracks(&mut self, delta: i32) {
        self.scroll_list(delta);
    }

    pub fn cycle_tab(&mut self, dir: i32) {
        self.tab = match (self.tab, dir) {
            (Tab::Playlists, 1) | (Tab::NowPlaying, -1) => Tab::Tracks,
            (Tab::Tracks, 1) | (Tab::Playlists, -1) => Tab::NowPlaying,
            (Tab::NowPlaying, 1) | (Tab::Tracks, -1) => Tab::Playlists,
            (t, _) => t,
        };
        self.focus = Focus::List;
    }

    pub fn open_selected_playlist(&mut self) {
        let Some(name) = self.selected_playlist().map(|s| s.to_string()) else {
            return;
        };
        if self.audio.playing_index().is_some() {
            // Something is playing: open for browsing so playback and the
            // Now Playing tab keep using the playlist that is playing.
            self.browse_playlist(&name);
        } else {
            self.open_playlist(&name);
            self.tab = Tab::Tracks;
        }
    }

    pub(crate) fn on_command_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.input.clear();
            }
            KeyCode::Enter | KeyCode::Down => {
                let line = self.input.trim().to_string();
                self.mode = Mode::Normal;
                self.input.clear();
                if line == self.filter || line.is_empty() {
                    return;
                }
                if let Some(rest) = line.strip_prefix('/') {
                    self.filter = rest.to_string();
                    self.rebuild_rows();
                    self.tab = Tab::Tracks;
                    self.status = format!(
                        "Filter \"{}\": {}/{} tracks",
                        self.filter,
                        self.rows.len(),
                        self.playlist.len()
                    );
                } else {
                    self.run_command(&line);
                }
            }
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Char(c) => self.input.push(c),
            _ => {}
        }
    }

    /// Run a `:` command. Returns Err for bad syntax (shown in the status bar).
    pub fn run_command(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        match parse_command(line, &self.filter) {
            Ok(cmd) => self.exec(cmd),
            Err(msg) => self.error = Some(msg),
        }
    }

    pub(crate) fn exec(&mut self, cmd: AppCommand) {
        match cmd {
            AppCommand::Help => {
                self.help = true;
                self.help_offset = 0;
            }
            AppCommand::Quit { force } => {
                if self.dirty && !force {
                    self.error = Some(UNSAVED_GUIDE.into());
                } else {
                    self.quit = true;
                }
            }
            AppCommand::Add(path) => self.add_folder(Path::new(&path)),
            AppCommand::AddFile(path) => self.add_file(Path::new(&path)),
            AppCommand::AddUrl(url, name) => self.add_url(&url, name),
            AppCommand::Save(as_name) => self.save_playlist(as_name.as_deref()),
            AppCommand::SaveAs(name) => self.create_from_current(&name),
            AppCommand::New(name) => self.create_playlist(&name),
            AppCommand::Open(name) => {
                self.open_playlist(&name);
                self.tab = Tab::Tracks;
            }
            AppCommand::List => {
                self.tab = Tab::Playlists;
                self.refresh_playlists();
                self.status = format!("{} playlist(s)", self.playlist_names.len());
            }
            AppCommand::Rename(name) => self.rename_playlist(&name),
            AppCommand::Delete(name) => {
                if self.confirm_remove.is_none() {
                    // Only a playlist that exists can be confirmed away: an
                    // unknown name is reported, not a prompt that does nothing.
                    match self.playlist_names.iter().position(|n| n == &name) {
                        Some(idx) => {
                            self.confirm_remove = Some(idx);
                            self.status = format!("Delete playlist {name}? press y to confirm");
                        }
                        None => self.error = Some(format!("no playlist named {name}")),
                    }
                }
            }
            AppCommand::Play => self.play_selected(),
            AppCommand::Pause => {
                self.pause();
                self.status = "Paused".into();
            }
            AppCommand::Resume => {
                self.resume();
                self.status = "Playing".into();
            }
            AppCommand::Stop => self.stop(),
            AppCommand::Next => self.next_track(),
            AppCommand::Previous => self.previous_track(),
            AppCommand::Restart => {
                if self.playing_or_error() {
                    self.seek_to(Duration::ZERO);
                }
            }
            AppCommand::SeekTo(secs) => self.jump_to_seconds(secs),
            AppCommand::SeekBy(delta) => self.seek_by(delta),
            AppCommand::Volume(v) => {
                self.set_volume(v);
                self.status = format!("Volume {:.0}%", self.volume * 100.0);
            }
            AppCommand::Mute => self.toggle_mute(),
            AppCommand::Shuffle(on) => {
                self.set_shuffle(on);
                self.status = format!("Shuffle {}", if on { "on" } else { "off" });
            }
            AppCommand::Repeat(mode) => {
                self.set_repeat(mode);
                self.status = format!("Repeat {}", mode.label());
            }
            AppCommand::Remove(idx) => {
                let live = !self.browsing();
                match idx {
                    Some(i) => self.remove_track(i, live),
                    None => match self.selected_track() {
                        Some(i) => self.remove_track(i, live),
                        None => self.error = Some(NO_TRACK.into()),
                    },
                }
            }
            AppCommand::Move(delta) => self.move_selected(delta, false),
            AppCommand::Group(mode) => self.set_grouping(mode),
            AppCommand::Sort => self.sort_current(),
            AppCommand::ClearTracks => self.clear_current(),
            AppCommand::AddTo(name) => match self.selected_track() {
                Some(_) => {
                    let name = name.unwrap_or_else(|| {
                        if self.active.is_empty() {
                            "default".to_string()
                        } else {
                            self.active.clone()
                        }
                    });
                    self.add_track_to(&name);
                }
                None => self.error = Some(NO_TRACK.into()),
            },
            AppCommand::Probe => {
                let total = self.visible().len();
                if total == 0 {
                    self.status = "Nothing to read metadata for".into();
                } else {
                    // Incremental like the add-folder pass: the loading
                    // overlay and the status line show progress instead of
                    // a frozen UI while the tags are read.
                    self.start_probe_pass();
                    self.status = format!("Reading durations and tags for {total} track(s)...");
                }
            }
            AppCommand::Paths(on) => self.show_path = on,
            AppCommand::Reseed(seed) => {
                self.seed = seed;
                self.queue.reseed(seed);
                self.status = format!("Shuffle seed set to {seed}");
            }
            AppCommand::Unknown(name) => {
                self.error = Some(format!("unknown command :{name} - try :help"));
            }
        }
    }
}
