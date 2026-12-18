use super::*;

// ------------------------------------------------------------- overlays

pub(crate) fn draw_notice(f: &mut Frame, text: &str, area: Rect, color: Color, title: &str) {
    let w = (dwidth(text) as u16 + 6).min(area.width.saturating_sub(2));
    let h = 3;
    let popup = center_rect(w.max(10), h, area);
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(text)
            .style(Style::default().fg(color).bg(Color::Black))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" {title} "))
                    .border_style(Style::default().fg(color)),
            )
            .wrap(Wrap { trim: true }),
        popup,
    );
}

pub(crate) fn center_rect(w: u16, h: u16, area: Rect) -> Rect {
    let w = w.min(area.width.saturating_sub(0));
    let h = h.min(area.height.saturating_sub(0));
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect::new(x, y, w, h)
}

/// The floating context menu: the track root (remove / add to), its playlist
/// picker submenu, the column toggles, or the playlist actions. Clamped to
/// the screen, windowed when the list is longer than fits, with its entries
/// registered as click targets.
pub(crate) fn draw_context_menu(
    f: &mut Frame,
    app: &App,
    menu: &Menu,
    area: Rect,
    hits: &mut HitMap,
) {
    let (entries, title) = match menu.kind {
        MenuKind::Root => (
            vec![
                "Remove from playlist".to_string(),
                "Add to playlist  ›".to_string(),
            ],
            " track ",
        ),
        MenuKind::AddTo => {
            let live = match menu.target {
                MenuTarget::Track { live, .. } => live,
                _ => false,
            };
            let mut names = app.add_to_candidates(live);
            if names.is_empty() {
                names.push("(no other playlists)".to_string());
            }
            (names, " add to playlist ")
        }
        MenuKind::Playlist => (vec!["Delete playlist".to_string()], " playlist "),
        // A tick means the column is on the screen; a blank means it is
        // hidden. Toggling keeps the menu open so the marks update in place.
        // The grouping choices live here too: the section separators of the
        // track list are configured right where the columns are.
        MenuKind::Cols => {
            let mut entries: Vec<String> = Col::ALL
                .iter()
                .map(|c| {
                    format!(
                        "{} {}",
                        if app.cols.visible(*c) {
                            "\u{2713}"
                        } else {
                            " "
                        },
                        c.label()
                    )
                })
                .collect();
            entries.extend(GroupBy::ALL.iter().map(|g| {
                format!(
                    "{} Group: {}",
                    if app.group_by == *g { "\u{2713}" } else { " " },
                    g.label()
                )
            }));
            (entries, " table ")
        }
    };

    // Windowing: when the list is longer than the screen allows, keep the
    // cursor visible by scrolling the window.
    let max_rows = (area.height.saturating_sub(4)).clamp(1, 14) as usize;
    let shown = entries.len().min(max_rows);
    let start = if entries.len() > shown {
        menu.sel
            .saturating_sub(shown - 1)
            .min(entries.len() - shown)
    } else {
        0
    };

    let text_w = entries[start..start + shown]
        .iter()
        .map(|e| dwidth(e))
        .max()
        .unwrap_or(0)
        .max(dwidth(title.trim()));
    let w = ((text_w + 4) as u16)
        .min(area.width.saturating_sub(1))
        .max(8);
    let h = (shown as u16 + 2).min(area.height);

    // Anchor at the row, flipping above it when the popup would not fit
    // below, then clamping inside the screen.
    let mut x = menu.at.0;
    let mut y = menu.at.1;
    if x + w > area.width {
        x = area.width.saturating_sub(w);
    }
    if y + h > area.height {
        y = menu.at.1.saturating_sub(h + 1);
    }
    let popup = Rect {
        x,
        y,
        width: w,
        height: h,
    };

    f.render_widget(Clear, popup);
    // The body goes in first; entries are pushed after it, so they win the
    // hit test (later entries take precedence).
    hits.push(popup, Hit::MenuBody);

    let sel_style = Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let lines: Vec<Line> = entries[start..start + shown]
        .iter()
        .enumerate()
        .map(|(row, e)| {
            let style = if start + row == menu.sel {
                sel_style
            } else {
                Style::default()
            };
            Line::from(Span::styled(format!(" {} ", e), style))
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        popup,
    );

    // Entry hit rects: the popup interior starts at (x+1, y+1), one row per
    // entry, matching what was just drawn.
    for (row, i) in (start..start + shown).enumerate() {
        hits.push(
            Rect {
                x: popup.x + 1,
                y: popup.y + 1 + row as u16,
                width: w.saturating_sub(2),
                height: 1,
            },
            Hit::MenuEntry(i),
        );
    }
}

pub(crate) fn draw_help(f: &mut Frame, area: Rect, offset: u16) {
    let lines = help_lines();
    let w = (area.width.saturating_sub(4)).min(96);
    let h = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
    // The overlay is usually taller than the terminal: show the window the
    // offset points at instead of silently dropping the tail.
    let inner = h.saturating_sub(2) as usize;
    let start = (offset as usize).min(lines.len().saturating_sub(inner));
    let popup = center_rect(w, h, area);
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(lines[start..].to_vec())
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" keys and commands (j/k or PgUp/PgDn scroll, ? closes) ")
                    .border_style(Style::default().fg(Color::Cyan)),
            )
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(Color::Reset).bg(Color::Reset)),
        popup,
    );
}

pub(crate) fn help_lines() -> Vec<Line<'static>> {
    let rows: &[(&str, &str)] = &[
        ("space / c", "play or pause"),
        ("n / .", "next track"),
        ("p / ,", "previous track (restarts if >3s in)"),
        ("s", "stop playback"),
        ("left / right, b / f", "seek -+10s"),
        (
            "t",
            "focus the seek bar, then a/d to nudge, up/down for coarse, Home/End to jump",
        ),
        ("S", "toggle shuffle"),
        ("r", "cycle repeat: off -> all -> one"),
        ("+ / -", "volume"),
        ("M", "mute"),
        (
            "media keys / playerctl",
            "external transport over MPRIS2 on Linux",
        ),
        ("v", "show or hide the cover art backdrop"),
        ("j / k or up / down", "move selection"),
        (
            "m / right-click",
            "row menu: remove a track, copy it elsewhere, or delete a playlist",
        ),
        ("g / G", "jump to top / bottom"),
        ("1 2 3 or tab", "Playlists / Tracks / Now Playing"),
        (
            "mouse",
            "click selects, double-click plays/opens, click or drag the bar to seek, wheel scrolls, click a tab",
        ),
        (
            "mouse, header",
            "click shuffle to toggle it, click repeat to cycle off -> all -> one, click volume to mute/unmute",
        ),
        (
            "right-click header",
            "show / hide columns and choose the list grouping",
        ),
        (
            "enter in Playlists",
            "browse a playlist; playing one of its tracks switches to it",
        ),
        (
            "tab 3",
            "Now Playing always shows the playlist that is playing",
        ),
        ("/text", "filter the track list"),
        ("u / d", "move the selected track up / down in the playlist"),
        ("x", "remove the selected track from the playlist"),
        ("x in Playlists", "delete that playlist (asks to confirm)"),
        ("w / W", "save the playlist / save it under a new name"),
        ("I", "add a folder to the playlist"),
        ("A", "copy the selected track into another playlist"),
        ("N / R", "new playlist / rename the current one"),
        ("o", "open a playlist · play a track (like enter)"),
        ("PageUp / PageDown", "scroll the list"),
        (
            ":add FOLDER",
            "scan a folder recursively and add its audio files",
        ),
        (":add-file F", "add one file"),
        (":add-url URL [NAME]", "add an internet radio station (http:// or https://)"),
        (":save | :save-as N", "write the playlist (as a new name)"),
        (":new N / :open N", "create / load a playlist"),
        (":list", "list saved playlists"),
        (":rename N", "rename the current playlist"),
        (":delete N", "delete a saved playlist (asks to confirm)"),
        (":play :pause :resume :stop", "transport"),
        (":next :prev :restart", "track navigation"),
        (":seek 90 | :seek -30 | :seek 1:30", "jump or nudge by time"),
        (":fwd N / :back N", "skip forward / back N seconds"),
        (":vol 40 | :mute", "volume"),
        (":shuffle on|off", "shuffle"),
        (":repeat off|all|one", "repeat mode"),
        (":remove [n] | :up | :down", "edit the playlist"),
        (":sort", "sort by artist then title"),
        (":group artist|album|year|off", "group the track list into sections"),
        (":clear tracks", "remove every track from this playlist"),
        (":add-to NAME", "add the selected track to another playlist"),
        (":probe", "read durations and tags for tracks missing them"),
        (":paths on|off", "show file names instead of tags"),
        (":seed N", "shuffle seed"),
        ("q / esc", "quit (asks first if there are unsaved changes)"),
        (":help | :quit [--force]", "help / exit"),
    ];
    rows.iter()
        .map(|(k, v)| {
            Line::from(vec![
                Span::styled(format!("{k:<24}"), Style::default().fg(Color::Yellow)),
                Span::raw(*v),
            ])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    /// Fullwidth glyphs occupy two cells, so the cut never splits one and the
    /// result still fits the requested width.
    #[test]
    fn truncate_counts_fullwidth_glyphs_as_two_cells() {
        let s = truncate("・－ab", 5);
        assert_eq!(s, "・－…");
        assert_eq!(dwidth(&s), 5);
        // ASCII keeps the old behaviour: w - 1 chars plus the ellipsis.
        assert_eq!(truncate("abcdef", 4), "abc…");
        // Strings that fit are untouched.
        assert_eq!(truncate("・－ab", 6), "・－ab");
    }

    /// A tiny solid-colour PNG, so the background path has real art to chew on.
    fn tiny_cover() -> crate::cover::Cover {
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([180, 40, 40]));
        let mut data = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut data),
                image::ImageFormat::Png,
            )
            .unwrap();
        crate::cover::Cover::new("image/png".into(), data)
    }

    fn app_with_cover() -> App {
        let dir = std::env::temp_dir().join(format!("kkmp_ui_bg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = App::new(ratatui_test_store(&dir), 1, false, 4, 10);
        for name in ["alpha", "beta"] {
            app.playlist
                .add(crate::track::Track::new(std::path::Path::new(&format!(
                    "/fake/{name}.mp3"
                ))));
            app.queue.note_added();
        }
        app.rebuild_rows();
        app.tab = Tab::Tracks;
        app.cover = Some(tiny_cover());
        app
    }

    fn ratatui_test_store(dir: &std::path::Path) -> crate::storage::Store {
        crate::storage::Store::open_at(dir.join("cfg")).unwrap()
    }

    fn buffer_text(t: &Terminal<TestBackend>) -> String {
        let buf = t.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn the_track_list_draws_over_a_dimmed_cover_background() {
        let mut app = app_with_cover();
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();

        let text = buffer_text(&term);
        assert!(text.contains("alpha"), "titles must stay readable: {text}");
        assert!(text.contains("beta"));

        // Some cell inside the list must carry the artwork as its background
        // (truecolor, or 256-colour when COLORTERM is absent as in tests).
        let buf = term.backend().buffer().clone();
        let is_art = |c: Color| matches!(c, Color::Rgb(..) | Color::Indexed(_));
        let has_art =
            (0..buf.area.height).any(|y| (0..buf.area.width).any(|x| is_art(buf[(x, y)].bg)));
        assert!(has_art, "the cover background was not painted");
    }

    #[test]
    fn the_stat_formatters_read_like_a_player() {
        assert_eq!(fmt_hz(44100), "44.1kHz");
        assert_eq!(fmt_hz(48000), "48kHz");
        assert_eq!(fmt_hz(96000), "96kHz");
        assert_eq!(fmt_hz(22050), "22050Hz");
        assert_eq!(fmt_bytes(512), "512B");
        assert_eq!(fmt_bytes(34 * 1024 * 1024), "34.0M");
        assert_eq!(fmt_bytes(2 * 1024 * 1024 * 1024), "2.0G");
    }

    #[test]
    fn the_now_playing_box_shows_technical_stats_of_the_current_track() {
        let mut app = app_with_cover();
        let t = &mut app.playlist.tracks[0];
        t.sample_rate = Some(44100);
        t.file_size = Some(34 * 1024 * 1024);
        t.set_duration(Some(std::time::Duration::from_secs(250)));
        app.queue.jump_to(0);
        // The now playing box only opens up to four rows while something is
        // loaded, so the test has to be in that state.
        app.audio.set_playing_index(0);
        let mut term = Terminal::new(TestBackend::new(120, 24)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(&term);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines.get(2).is_some_and(|l| l.contains("44.1kHz")),
            "stats belong on the now playing title line: {text}"
        );
        assert!(
            !lines[0].contains("44.1kHz"),
            "the header must no longer carry the stats: {text}"
        );
        assert!(text.contains("1.1Mbps"), "missing bitrate: {text}");
        assert!(text.contains("34.0M"), "missing size: {text}");
        // ...after the clickable part, so the shuffle/repeat rects still hold.
        let sh = app
            .hits
            .entries()
            .iter()
            .find(|(_, h)| *h == Hit::Shuffle)
            .map(|(r, _)| *r);
        assert!(sh.is_some(), "shuffle must stay clickable");
    }

    #[test]
    fn the_now_playing_list_shows_the_cover_backdrop_too() {
        let mut app = app_with_cover();
        app.tab = Tab::NowPlaying;
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();

        let text = buffer_text(&term);
        assert!(text.contains("alpha") && text.contains("beta"));
        let buf = term.backend().buffer().clone();
        let is_art = |c: Color| matches!(c, Color::Rgb(..) | Color::Indexed(_));
        let has_art =
            (0..buf.area.height).any(|y| (0..buf.area.width).any(|x| is_art(buf[(x, y)].bg)));
        assert!(has_art, "the Now Playing list lost the cover backdrop");
    }

    #[test]
    fn the_playlist_selection_band_matches_the_table_sections() {
        let mut app = app_with_cover();
        app.playlist_meta = vec![("alpha".into(), 2, std::time::Duration::from_secs(30))];
        app.tab = Tab::Playlists;
        app.playlists_state.select(Some(0));
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer().clone();
        // First item row sits under the block border of the list body.
        assert_eq!(
            buf[(5, 5)].bg,
            strip(),
            "playlists selection must use the same band as tracks/now playing"
        );
    }

    #[test]
    fn without_cover_art_the_plain_table_still_renders() {
        let mut app = app_with_cover();
        app.cover = None;
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(&term);
        assert!(text.contains("alpha") && text.contains("beta"));
        let buf = term.backend().buffer().clone();
        // The only truecolor backgrounds allowed without art are the flat
        // header/selection STRIP bands.
        let mut painted = 0;
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let bg = buf[(x, y)].bg;
                if matches!(bg, Color::Rgb(..)) && bg != STRIP {
                    painted += 1;
                }
            }
        }
        assert_eq!(painted, 0, "no art, no painted background");
    }

    #[test]
    fn the_256_palette_hits_exact_colours() {
        // Colours that exist in the palette come back exactly.
        for (r, g, b) in [(255, 0, 0), (0, 0, 0), (255, 255, 255), (95, 135, 0)] {
            let c = palette256()[nearest256(r, g, b) as usize];
            assert_eq!(c, [r, g, b]);
        }
        // The dim STRIP blue-grey must land near its dark-grey ramp, not on
        // a bright primary (that misparse is what the fallback avoids).
        let i = nearest256(28, 30, 44) as usize;
        let c = palette256()[i];
        let d = (c[0] as i32 - 28).abs() + (c[1] as i32 - 30).abs() + (c[2] as i32 - 44).abs();
        assert!(d <= 25, "nearest for the strip colour drifted: {c:?}");
    }

    fn draw_at(app: &mut App, w: u16, h: u16) {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| super::draw(f, app)).unwrap();
    }

    #[test]
    fn the_hit_map_follows_the_layout() {
        let mut app = app_with_cover();
        draw_at(&mut app, 100, 24);
        // Tab titles: " Playlists " fills cols 0..11, the divider col 11,
        // " Tracks " 12..20, divider 20, " Now Playing " 21..34.
        let hit = |x, y| app.hits.at(x, y).map(|(_, h)| h);
        assert_eq!(hit(3, 0), Some(Hit::Tab(Tab::Playlists)));
        assert_eq!(hit(13, 0), Some(Hit::Tab(Tab::Tracks)));
        assert_eq!(hit(22, 0), Some(Hit::Tab(Tab::NowPlaying)));
        // Stopped, the now-playing block is three rows: border, the head
        // line, border. The transport glyph is its first two cells.
        assert_eq!(hit(1, 2), Some(Hit::Transport));
        // Stopped, the list block starts at row 4: border 4, header 5, data 6-7.
        assert_eq!(hit(50, 6), Some(Hit::TrackRow(0)));
        assert_eq!(hit(50, 7), Some(Hit::TrackRow(1)));
        assert_eq!(hit(50, 8), None);
        assert_eq!(hit(0, 5), None, "the border is not clickable");
        // The header row is a hit target: right-click opens the column menu.
        assert_eq!(hit(50, 5), Some(Hit::Header));
    }

    #[test]
    fn hover_underlines_the_row_under_the_pointer() {
        let mut app = app_with_cover();
        // A Moved event sets hover immediately; the draw then paints it.
        app.mouse_pos = Some((50, 6));
        app.hover = Some(Hit::TrackRow(0));
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        term.draw(|f| super::draw(f, &mut app)).unwrap();
        assert_eq!(app.hover, Some(Hit::TrackRow(0)));
        // Title column of the first data row carries the underline ...
        let buf = term.backend().buffer();
        assert!(
            buf.cell((10u16, 6u16))
                .unwrap()
                .modifier
                .contains(Modifier::UNDERLINED),
            "hovered row should be underlined"
        );
        // ... and the row below (not hovered) does not.
        assert!(
            !buf.cell((10u16, 7u16))
                .unwrap()
                .modifier
                .contains(Modifier::UNDERLINED),
            "only the hovered row is underlined"
        );
        // Moving the pointer re-derives hover on the next draw.
        app.mouse_pos = Some((50, 7));
        term.draw(|f| super::draw(f, &mut app)).unwrap();
        assert_eq!(app.hover, Some(Hit::TrackRow(1)));
    }

    #[test]
    fn hovering_a_tab_underlines_it() {
        let mut app = app_with_cover();
        // " Tracks " lives at cols 12..20 of the header row.
        app.mouse_pos = Some((14, 0));
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        term.draw(|f| super::draw(f, &mut app)).unwrap();
        assert_eq!(app.hover, Some(Hit::Tab(Tab::Tracks)));
        let buf = term.backend().buffer();
        assert!(
            buf.cell((14u16, 0u16))
                .unwrap()
                .modifier
                .contains(Modifier::UNDERLINED),
            "hovered tab title should be underlined"
        );
        // A different tab (" Playlists " at cols 0..11) is untouched.
        assert!(
            !buf.cell((3u16, 0u16))
                .unwrap()
                .modifier
                .contains(Modifier::UNDERLINED),
            "only the hovered title is underlined"
        );
        // Moving away clears the underline on the next draw.
        app.mouse_pos = Some((50, 6));
        term.draw(|f| super::draw(f, &mut app)).unwrap();
        assert_eq!(app.hover, Some(Hit::TrackRow(0)));
        let buf = term.backend().buffer();
        assert!(
            !buf.cell((14u16, 0u16))
                .unwrap()
                .modifier
                .contains(Modifier::UNDERLINED),
            "the underline follows the pointer"
        );
    }

    #[test]
    fn the_header_state_parts_are_click_targets() {
        let mut app = app_with_cover();
        draw_at(&mut app, 100, 24);
        let mut sh = None;
        let mut rp = None;
        let mut vo = None;
        for c in 0..100u16 {
            match app.hits.at(c, 0).map(|(_, h)| h) {
                Some(Hit::Shuffle) => sh = Some(c),
                Some(Hit::Repeat) => rp = Some(c),
                Some(Hit::Vol) => vo = Some(c),
                _ => {}
            }
        }
        let (sh, rp, vo) = (
            sh.expect("shuffle rect"),
            rp.expect("repeat rect"),
            vo.expect("volume rect"),
        );
        // The scan keeps the last column each rect covers: right-aligned,
        // so the volume part ends exactly at the screen's right edge.
        assert!(sh < rp, "shuffle precedes repeat");
        assert!(rp < vo, "volume follows repeat");
        assert_eq!(vo, 99, "the state line ends at the right edge");
    }

    #[test]
    fn the_gauge_becomes_clickable_while_playing() {
        let mut app = app_with_cover();
        app.audio.set_playing_index(0);
        app.audio
            .set_sim_duration(Some(std::time::Duration::from_secs(60)));
        draw_at(&mut app, 100, 24);
        // Playing: the now-playing block is rows 1-4, inner lines 2 (head)
        // and 3 (gauge).
        let (rect, hit) = app.hits.at(50, 3).unwrap();
        assert_eq!(hit, Hit::Seek);
        assert_eq!((rect.x, rect.y, rect.width, rect.height), (1, 3, 98, 1));
        assert_eq!(app.hits.at(1, 2).map(|(_, h)| h), Some(Hit::Transport));
    }
}
