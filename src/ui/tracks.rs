use super::*;

// --------------------------------------------------------------------- tracks

pub(crate) fn draw_tracks(f: &mut Frame, app: &mut App, area: Rect, hits: &mut HitMap) {
    // The Tracks tab shows the visible list: a browsed playlist if one is
    // open, else the playlist that is playing.
    let browsing = app.browse.is_some();
    let playing = if browsing {
        None
    } else {
        app.audio.playing_index()
    };
    let paused = app.audio.is_paused();
    let sel_row = app.track_state.selected();

    let filter_note = if app.filter.is_empty() {
        String::new()
    } else {
        format!(" | filter: {}", app.filter)
    };
    let (name, total) = match &app.browse {
        Some(pl) => (pl.name.clone(), pl.len()),
        None => (app.active_display().to_string(), app.playlist.len()),
    };
    let browsing_note = if browsing {
        " | browsing, enter to play"
    } else {
        ""
    };
    let title = format!(
        " {name} ({} of {total}){filter_note}{browsing_note} ",
        app.rows.len()
    );

    if app.rows.is_empty() {
        // A blank table reads like a bug; say what to do instead.
        let hint = if app.visible().is_empty() {
            "No tracks yet.\n\n  :add <folder>    scan a folder recursively\n  :add-file <file> add one track\n  :open <name>     load a saved playlist\n  :help            all keys and commands".to_string()
        } else {
            format!(
                "No tracks match the filter \"{}\".\n\n  Press Esc to clear the filter.",
                app.filter
            )
        };
        let box_ = Paragraph::new(hint)
            .style(Style::default().fg(Color::DarkGray))
            .block(Block::default().borders(Borders::ALL).title(title.clone()));
        f.render_widget(box_, area);
        return;
    }

    // With the cover of the current track available and room to spare, a
    // dimmed full-area render of it is painted first and the table below is
    // drawn over it - same layout either way, the jacket is atmosphere.
    // Over art the selection loses its band (a floating box) and the row
    // turns blue instead.
    let mut backdrop = false;
    if app.show_cover && app.cover.is_some() && area.width >= 60 && area.height >= 5 {
        backdrop = paint_track_background(f, app, area);
    }

    let rows = track_rows(
        app,
        app.visible(),
        &app.view,
        RowCtx {
            sel: sel_row,
            playing,
            paused,
            backdrop,
            hover: match app.hover {
                Some(Hit::TrackRow(i)) => Some(i),
                _ => None,
            },
        },
    );
    let table = track_table(rows, title, backdrop, &app.cols);

    // Same offset-for-life rule as the other two lists: see draw_playlists.
    // The persisted offset is only the starting point - `table_offset`
    // moves it as far as the selection needs, keeping any group separator
    // above the selection in view.
    let offset = table_offset(
        &app.view,
        app.track_state.selected(),
        app.track_offset,
        table_data_rows(area.height),
    );
    let mut st = ratatui::widgets::TableState::default().with_offset(offset);
    st.select(app.track_state.selected());
    f.render_stateful_widget(table, area, &mut st);
    if let Some(i) = st.selected() {
        app.track_state.select(Some(i));
    }
    app.track_offset = st.offset();
    push_list_rows(area, st.offset(), app.view.len(), hits, HitRow::Track);
    push_header_hit(area, hits);
}

/// How many data rows fit under a table's column header: the bordered box's
/// inner height minus the header row. Every row is one line tall.
fn table_data_rows(area_height: u16) -> usize {
    area_height.saturating_sub(3) as usize
}

/// The offset a track table should be drawn at: the persisted offset moved
/// only as far as the selection needs - ratatui's own "scroll into view"
/// rule - plus one addition of our own. When the row above the selected
/// track is a group separator, that separator must stay visible too:
/// ratatui stops scrolling as soon as the selection itself is visible, so
/// without this the separator above a group's first track - and the list's
/// very first separator, which can never be selected - stays clipped off
/// the top for good. Pulling the window up never hides the selection; it
/// only makes room for one more row above it (unless the window is a single
/// row, where the selection wins).
pub(crate) fn table_offset(
    view: &[ViewRow],
    selected: Option<usize>,
    offset: usize,
    visible_rows: usize,
) -> usize {
    let Some(sel) = selected.filter(|s| *s < view.len()) else {
        return offset;
    };
    if visible_rows == 0 {
        return offset;
    }
    // ratatui clamps the offset into the list; mirror that so a persisted
    // value cannot drift past the end.
    let mut off = offset.min(view.len() - 1);
    // Scroll down, then up, until the selected row is inside the window.
    if sel >= off + visible_rows {
        off = sel + 1 - visible_rows;
    }
    if sel < off {
        off = sel;
    }
    // Keep the separator above the selection in view when there is room.
    if sel > 0 && matches!(view[sel - 1], ViewRow::Header(_)) && off > sel - 1 {
        off = (sel - 1).max(sel.saturating_sub(visible_rows - 1));
    }
    off
}

/// How much of the cover's brightness survives as the list background.
const BG_DIM: f32 = 0.28;

/// 24-bit colour or not: terminals without it mangle `38;2;r;g;b` SGR
/// sequences (conhost-style parsers read them as `38;5;n` chains, turning
/// the dim art into bright noise). Nearly every truecolor terminal sets
/// COLORTERM, so that is the reliable tell.
pub(crate) fn truecolor() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        std::env::var("COLORTERM")
            .map(|v| {
                let v = v.to_ascii_lowercase();
                v.contains("truecolor") || v.contains("24bit")
            })
            .unwrap_or(false)
    })
}

/// The xterm-256 palette: 16 basics, then the 6x6x6 colour cube.
pub(crate) fn palette256() -> &'static [[u8; 3]; 256] {
    static P: std::sync::OnceLock<Box<[[u8; 3]; 256]>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let mut p: Box<[[u8; 3]; 256]> = Box::new([[0u8; 3]; 256]);
        let basics = [
            [0, 0, 0],
            [128, 0, 0],
            [0, 128, 0],
            [128, 128, 0],
            [0, 0, 128],
            [128, 0, 128],
            [0, 128, 128],
            [192, 192, 192],
            [128, 128, 128],
            [255, 0, 0],
            [0, 255, 0],
            [255, 255, 0],
            [0, 0, 255],
            [255, 0, 255],
            [0, 255, 255],
            [255, 255, 255],
        ];
        p[..16].copy_from_slice(&basics);
        let levels = [0u8, 95, 135, 175, 215, 255];
        for r in 0..6 {
            for g in 0..6 {
                for b in 0..6 {
                    p[16 + 36 * r + 6 * g + b] = [levels[r], levels[g], levels[b]];
                }
            }
        }
        // Greyscale ramp 232..255: 8 + 10 * (i - 232).
        for i in 232..256 {
            let v = 8 + 10 * (i - 232) as u8;
            p[i] = [v, v, v];
        }
        p
    })
}

/// Nearest xterm-256 index to an RGB triple (squared distance - good
/// enough for dim artwork).
pub(crate) fn nearest256(r: u8, g: u8, b: u8) -> u8 {
    let mut best = 0u8;
    let mut best_d = i32::MAX;
    for (i, c) in palette256().iter().enumerate() {
        let d = (c[0] as i32 - r as i32).pow(2)
            + (c[1] as i32 - g as i32).pow(2)
            + (c[2] as i32 - b as i32).pow(2);
        if d < best_d {
            best_d = d;
            best = i as u8;
        }
    }
    best
}

/// Downconvert a colour when the terminal cannot do 24-bit itself.
pub(crate) fn to_palette(c: Color) -> Color {
    match c {
        Color::Rgb(r, g, b) if !truecolor() => Color::Indexed(nearest256(r, g, b)),
        other => other,
    }
}

/// Paint the cover as a dimmed backdrop inside `area`'s inner box. The
/// track table is then rendered over it as usual: ratatui only overwrites a
/// cell's background when a style explicitly sets one, so artwork shows
/// through between and around the glyphs while columns, alignment and scroll
/// stay pixel-identical to the plain table. Returns false when there is
/// nothing to paint (no decode) and the caller just draws the plain table.
pub(crate) fn paint_track_background(f: &mut Frame, app: &mut App, area: Rect) -> bool {
    let inner = Block::bordered().inner(area);
    // The art lives below the header row: the picture is fitted to the body
    // area so the header never covers (or crops) its top edge.
    let body = Rect {
        x: inner.x,
        y: inner.y + 1,
        width: inner.width,
        height: inner.height.saturating_sub(1),
    };
    if body.height == 0 {
        return false;
    }
    let key = (body.width, body.height);
    if app.cover_bg.as_ref().map(|(k, _)| *k) != Some(key) {
        let grid = app.cover.as_ref().and_then(|c| {
            crate::cover::background_cells(c, key.0 as usize, key.1 as usize, BG_DIM)
        });
        app.cover_bg = grid.map(|g| (key, g));
    }
    let Some((_, grid)) = app.cover_bg.clone() else {
        return false;
    };

    let buf = f.buffer_mut();
    for (y, row) in grid.iter().enumerate() {
        for (x, (ch, fg, bg)) in row.iter().enumerate() {
            let cell = &mut buf[(body.x + x as u16, body.y + y as u16)];
            cell.set_symbol(&ch.to_string());
            cell.fg = to_palette(*fg);
            cell.bg = to_palette(*bg);
        }
    }
    true
}

/// The Now Playing tab: the playlist that is actually playing, unfiltered and
/// with its own selection, no matter what the Tracks tab is browsing.
pub(crate) fn draw_now_list(f: &mut Frame, app: &mut App, area: Rect, hits: &mut HitMap) {
    let title = format!(
        " now playing: {} ({} tracks) ",
        app.active_display(),
        app.playlist.len()
    );
    if app.playlist.is_empty() {
        let box_ = Paragraph::new(
            "Nothing is loaded.\n\n  1   open the Playlists tab and pick one\n  :add <folder>    scan a folder recursively\n  :help            all keys and commands",
        )
        .style(Style::default().fg(Color::DarkGray))
        .block(Block::default().borders(Borders::ALL).title(title));
        f.render_widget(box_, area);
        return;
    }

    // Same atmosphere as the Tracks tab: the current jacket dimmed behind the
    // list, with the table rendered over it.
    let mut backdrop = false;
    if app.show_cover && app.cover.is_some() && area.width >= 60 && area.height >= 5 {
        backdrop = paint_track_background(f, app, area);
    }

    // The Now Playing list is the live queue: grouped by the same choice as
    // the Tracks tab (`group_by`), flat while grouping is off.
    let rows = track_rows(
        app,
        &app.playlist,
        &app.now_view,
        RowCtx {
            sel: app.now_state.selected(),
            playing: app.audio.playing_index(),
            paused: app.audio.is_paused(),
            backdrop,
            hover: match app.hover {
                Some(Hit::NowRow(i)) => Some(i),
                _ => None,
            },
        },
    );
    let table = track_table(rows, title, backdrop, &app.cols);

    // Same offset-for-life rule as the other two lists: see draw_playlists.
    let offset = table_offset(
        &app.now_view,
        app.now_state.selected(),
        app.now_offset,
        table_data_rows(area.height),
    );
    let mut st = ratatui::widgets::TableState::default().with_offset(offset);
    st.select(app.now_state.selected());
    f.render_stateful_widget(table, area, &mut st);
    if let Some(i) = st.selected() {
        app.now_state.select(Some(i));
    }
    app.now_offset = st.offset();
    push_list_rows(area, st.offset(), app.now_view.len(), hits, HitRow::Now);
    push_header_hit(area, hits);
}

/// Record one hit rect per *visible* row of a bordered list or table, so a
/// click maps to the row index under the pointer even while scrolled. Tables
/// spend their first inner row on the header; lists do not.
/// The header row is the first inner line of a bordered table: right-click
/// there to open the column menu.
/// Block glyphs for the header equalizer, quiet to loud.
const VIZ_GLYPHS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "", "█"];

/// Refresh the header equalizer's levels: instant attack, gentle release.
/// With no audio device there is no sound to react to, so a synthetic wave
/// keeps the animation alive (and the demo gif moving).
pub(crate) fn update_viz(app: &mut App) {
    let playing = app.audio.playing_index().is_some() && !app.audio.is_paused();
    if !playing {
        app.viz = [0.0; VIZ_BANDS];
        return;
    }
    let raw: [f32; VIZ_BANDS] = if app.audio.simulated {
        synthetic_viz(viz_clock(std::time::SystemTime::now()))
    } else {
        app.audio.levels().unwrap_or([0.0; VIZ_BANDS])
    };
    for (v, r) in app.viz.iter_mut().zip(raw) {
        *v = r.max(*v * 0.8);
    }
}

/// Seconds for the simulated wave, kept small on purpose: an f32 clock cast
/// straight from the epoch moves in 128-second steps, which froze the wave
/// into a still between redraws. Wrapping to ten minutes keeps every frame's
/// step representable.
fn viz_clock(now: std::time::SystemTime) -> f32 {
    (now.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() % 600.0)
        .unwrap_or(0.0)) as f32
}

/// The simulated transport's equalizer wave: a few detuned sines per band,
/// so the header dances on a host without a sound card.
fn synthetic_viz(t: f32) -> [f32; VIZ_BANDS] {
    let mut a = [0.0; VIZ_BANDS];
    for (i, s) in a.iter_mut().enumerate() {
        let f = 1.3 + i as f32 * 0.7;
        *s = (0.35 + 0.3 * (t * f).sin() + 0.25 * (t * f * 2.7 + i as f32).sin()).max(0.0);
    }
    a
}

/// The header equalizer: a row of block glyphs centred on the top line while
/// something plays. It only appears in clear space - if text owns any of
/// those cells, the wave disappears entirely.
pub(crate) fn draw_viz(f: &mut Frame, app: &App, area: Rect) {
    if app.audio.playing_index().is_none() || app.audio.is_paused() {
        return;
    }
    let w = (VIZ_BANDS + 2) as u16;
    let width = area.width;
    if width < w + 2 {
        return;
    }
    let x0 = (width - w) / 2;
    let buf = f.buffer_mut();
    for x in x0..x0 + w {
        if buf.cell((x, 0)).is_some_and(|c| c.symbol() != " ") {
            // Tab titles or the shuffle / repeat / vol indicators live here:
            // stay out of their way.
            return;
        }
    }
    for (i, v) in app.viz.iter().enumerate() {
        let glyph = VIZ_GLYPHS[(v.clamp(0.0, 1.0) * 7.99) as usize];
        if let Some(cell) = buf.cell_mut((x0 + i as u16, 0)) {
            cell.set_symbol(glyph).set_fg(Color::White);
        }
    }
}

pub(crate) fn push_header_hit(area: Rect, hits: &mut HitMap) {
    let inner = Block::default().borders(Borders::ALL).inner(area);
    hits.push(
        Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: 1,
        },
        Hit::Header,
    );
}

pub(crate) fn push_list_rows(
    area: Rect,
    offset: usize,
    count: usize,
    hits: &mut HitMap,
    kind: HitRow,
) {
    let inner = Block::default().borders(Borders::ALL).inner(area);
    let first = if matches!(kind, HitRow::Playlist) {
        0
    } else {
        1
    };
    for v in first..inner.height as usize {
        let i = offset + (v - first);
        if i >= count {
            break;
        }
        let hit = match kind {
            HitRow::Playlist => Hit::PlaylistRow(i),
            HitRow::Track => Hit::TrackRow(i),
            HitRow::Now => Hit::NowRow(i),
        };
        hits.push(
            Rect {
                x: inner.x,
                y: inner.y + v as u16,
                width: inner.width,
                height: 1,
            },
            hit,
        );
    }
}

/// Build the visible table rows for `pl`, showing the entries named by
/// `idxs` (row order). `playing` marks the live track; `None` hides markers.
/// Everything track_rows needs to know about one row's state, bundled to
/// keep the signature short.
#[derive(Clone, Copy)]
pub(crate) struct RowCtx {
    sel: Option<usize>,
    playing: Option<usize>,
    paused: bool,
    backdrop: bool,
    hover: Option<usize>,
}

/// The number of table columns the current column choice shows.
fn col_count(app: &App) -> usize {
    Col::ALL.iter().filter(|c| app.cols.visible(**c)).count()
}

/// The widest visible column: where a group separator's label has room to
/// read. The numbers mirror `track_table`'s column widths; the flexible
/// columns only grow wider, which helps the label fit.
fn widest_visible_col(app: &App) -> Option<Col> {
    let width_of = |c: Col| -> u16 {
        match c {
            Col::Num => 4,
            Col::Title => 42,
            Col::Artist => 30,
            Col::Length => 8,
            Col::Format => 6,
            Col::Year => 6,
            Col::Album => 20,
        }
    };
    Col::ALL
        .iter()
        .copied()
        .filter(|c| app.cols.visible(*c))
        .max_by_key(|c| width_of(*c))
}

pub(crate) fn track_rows<'a>(
    app: &App,
    pl: &'a Playlist,
    view: &[ViewRow],
    ctx: RowCtx,
) -> Vec<Row<'a>> {
    view.iter()
        .enumerate()
        .map(|(row, vr)| {
            // A separator row: the label goes into the widest visible column
            // (the marker column is two wide, and a table cell never spans),
            // with the other columns left empty.
            if let ViewRow::Header(label) = vr {
                let mut cells: Vec<Cell> = vec![Cell::from(""); col_count(app) + 1];
                let at = widest_visible_col(app).unwrap_or(Col::Num);
                let pos = 1 + Col::ALL
                    .iter()
                    .take_while(|c| **c != at)
                    .filter(|c| app.cols.visible(**c))
                    .count();
                cells[pos] = Cell::from(Span::styled(
                    format!("\u{258d} {label}"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
                return Row::new(cells);
            }
            let idx = match vr.track() {
                Some(i) => i,
                None => return Row::new(Vec::<Cell>::new()),
            };
            let t = &pl.tracks[idx];
            let is_playing = ctx.playing == Some(idx);
            let is_sel = ctx.sel == Some(row);
            let backdrop = ctx.backdrop;
            let paused = ctx.paused;
            let marker = if is_playing {
                if paused {
                    PAUSE
                } else {
                    PLAY
                }
            } else {
                ' '
            };
            // An explicit fg, not "unset": over the cover backdrop an unset
            // fg would inherit the (dimmed, near-black) art colour and the
            // text would vanish. Color::Reset is the terminal default, so on
            // the plain table this looks exactly like before.
            // Over the art backdrop a band would float as a box, so the
            // selection turns the row's text blue instead.
            let sel_fg = if ctx.backdrop {
                Color::Blue
            } else {
                Color::Reset
            };
            let mut base = Style::default().fg(Color::Reset);
            if is_playing {
                base = base.fg(Color::Green).add_modifier(Modifier::BOLD);
            } else if is_sel {
                base = base.fg(sel_fg);
                if !backdrop {
                    base = base.bg(strip());
                } else {
                    base = base.add_modifier(Modifier::BOLD);
                }
            }
            // Hover is a plain underline on every list, the same cue in all
            // three sections - never a band, so it cannot be mistaken for the
            // selection.
            let hov = ctx.hover == Some(row);
            if hov {
                base = base.add_modifier(Modifier::UNDERLINED);
            }
            let name_col = if app.show_path {
                t.path
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default()
            } else {
                t.display_title()
            };
            let known = t.duration().is_some();
            // Metadata columns (artist, format, year, album) share one style:
            // dim unless the row is playing or selected, underlined on hover.
            let meta = {
                let mut s = Style::default().fg(if is_playing {
                    Color::Green
                } else if is_sel {
                    sel_fg
                } else {
                    Color::DarkGray
                });
                if hov {
                    s = s.add_modifier(Modifier::UNDERLINED);
                }
                s
            };
            let mut cells = vec![Cell::from(Span::styled(marker.to_string(), base))];
            for &c in Col::ALL.iter() {
                if !app.cols.visible(c) {
                    continue;
                }
                cells.push(match c {
                    Col::Num => Cell::from(Span::styled(format!("{}", idx + 1), base)),
                    Col::Title => Cell::from(Span::styled(name_col.clone(), base)),
                    Col::Artist => Cell::from(Span::styled(t.display_artist(), meta)),
                    Col::Format => Cell::from(Span::styled(t.display_format(), meta)),
                    Col::Year => Cell::from(Span::styled(
                        t.year.clone().unwrap_or_else(|| "?".to_string()),
                        meta,
                    )),
                    Col::Album => Cell::from(Span::styled(
                        t.album.clone().unwrap_or_else(|| "?".to_string()),
                        meta,
                    )),
                    Col::Length => Cell::from(Span::styled(
                        if known {
                            fmt_time_opt(t.duration())
                        } else {
                            "?".to_string()
                        },
                        {
                            let mut s = Style::default().fg(if known {
                                if is_playing {
                                    Color::Green
                                } else if is_sel {
                                    sel_fg
                                } else {
                                    Color::Reset
                                }
                            } else {
                                Color::DarkGray
                            });
                            if hov {
                                s = s.add_modifier(Modifier::UNDERLINED);
                            }
                            s
                        },
                    )),
                });
            }
            Row::new(cells)
        })
        .collect()
}

/// The band's colour, safe for whatever the terminal can actually parse:
/// plain dark grey on a non-24-bit terminal, where the RGB value would be
/// misparsed into a random ANSI colour.
pub(crate) fn strip() -> Color {
    if truecolor() {
        STRIP
    } else {
        Color::Indexed(236)
    }
}

pub(crate) fn track_table<'a>(
    rows: Vec<Row<'a>>,
    title: String,
    backdrop: bool,
    cols: &Cols,
) -> Table<'a> {
    // No background band: over the backdrop it turned into a floating box.
    // Only the visible columns get a header cell and a width; the flexible
    // ones (title, artist, album) split the slack between them, so hiding
    // one lets the others widen instead of leaving a gap.
    let spec: Vec<(&'static str, u16, Option<u16>)> = Col::ALL
        .iter()
        .filter(|c| cols.visible(**c))
        .map(|c| match c {
            Col::Num => ("#", 0, Some(4)),
            Col::Title => ("TITLE", 42, None),
            Col::Artist => ("ARTIST", 30, None),
            Col::Length => ("LENGTH", 0, Some(8)),
            Col::Format => ("FORMAT", 0, Some(6)),
            Col::Year => ("YEAR", 0, Some(6)),
            Col::Album => ("ALBUM", 20, None),
        })
        .collect();
    let total_flex: u16 = spec.iter().map(|(_, f, _)| f).sum();
    let mut header: Vec<Cell> = vec![Cell::from("")];
    let mut widths: Vec<Constraint> = vec![Constraint::Length(2)];
    for (label, flex, fixed) in &spec {
        header.push(Cell::from(*label));
        widths.push(match fixed {
            Some(w) => Constraint::Length(*w),
            None if total_flex > 0 => {
                Constraint::Percentage((f32::from(*flex) * 100.0 / f32::from(total_flex)) as u16)
            }
            None => Constraint::Min(6),
        });
    }
    let header = Row::new(header).style(
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .row_highlight_style(if backdrop {
            // The blue text is the selection cue; no floating band over art.
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().bg(strip()).add_modifier(Modifier::BOLD)
        })
        .block(Block::default().borders(Borders::ALL).title(title))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_simulated_clock_moves_between_frames() {
        // An f32 clock cast straight from the epoch moves in 128-second
        // steps: two frames a redraw apart read the same second and the wave
        // freezes into a still. Wrapped seconds must move.
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_797_000_000);
        let later = now + std::time::Duration::from_millis(120);
        let a = viz_clock(now);
        let b = viz_clock(later);
        assert!(
            (a - b).abs() > 1e-3,
            "the clock froze between frames: {a} then {b}"
        );
    }

    #[test]
    fn the_simulated_wave_dances_and_varies() {
        // Every band on one value would draw a solid bar instead of a wave.
        let a = synthetic_viz(100.0);
        assert!(
            a.windows(2).any(|w| (w[0] - w[1]).abs() > 1e-3),
            "the wave is flat across bands: {a:?}"
        );
        // And it must keep moving as the clock moves.
        let b = synthetic_viz(100.12);
        assert!(
            a.iter().zip(&b).any(|(x, y)| (x - y).abs() > 1e-4),
            "the wave is frozen in time: {a:?}"
        );
    }
}
