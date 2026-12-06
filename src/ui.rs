use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Gauge, List, ListItem, ListState, Paragraph, Row, Table, Wrap,
};
use ratatui::Frame;

use crate::app::{fmt_time, fmt_time_opt, App, Col, Cols, Focus, Menu, MenuKind, Mode, Tab};
use crate::audio::VIZ_BANDS;
use crate::playlist::{Playlist, RepeatMode};

/// Terminal cells a string occupies: fullwidth and CJK glyphs take two,
/// while `chars().count()` would count them as one and every pad built on it
/// pushes later spans past the right edge.
fn dwidth(s: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(s)
}

const PLAY: char = '\u{25b6}';
const PAUSE: char = '\u{23f8}';
const STOP: char = '\u{25a0}';

/// What a click (or drag) at a screen position means. `draw` builds one of
/// these every frame from the very rects the widgets occupy, so hit testing
/// can never drift from the layout the user actually sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// One of the tab titles in the header row.
    Tab(Tab),
    /// The play/pause glyph in the now-playing block.
    Transport,
    /// The seek gauge; the click's column gives the fraction.
    Seek,
    /// The shuffle indicator in the header: toggles shuffle.
    Shuffle,
    /// The repeat indicator in the header: cycles off -> all -> one.
    Repeat,
    PlaylistRow(usize),
    TrackRow(usize),
    NowRow(usize),
    /// The column header row of a track table: right-click opens the
    /// show / hide columns menu.
    Header,
    /// The track context menu popup itself: swallows clicks so they never
    /// reach the rows underneath.
    MenuBody,
    /// One entry of the open context menu (index into its entry list).
    MenuEntry(usize),
}

/// Screen rectangles of every clickable thing, rebuilt each frame.
#[derive(Debug, Clone, Default)]
pub struct HitMap {
    entries: Vec<(Rect, Hit)>,
}

impl HitMap {
    /// Record what `rect` means. Later entries win in [`HitMap::at`], which
    /// keeps nested regions (a gauge inside the now-playing block) resolvable.
    pub fn push(&mut self, rect: Rect, hit: Hit) {
        self.entries.push((rect, hit));
    }

    /// All recorded regions, in push order (for debugging and tests).
    pub fn entries(&self) -> &[(Rect, Hit)] {
        &self.entries
    }

    /// The clickable thing at (x, y), if any.
    pub fn at(&self, x: u16, y: u16) -> Option<(Rect, Hit)> {
        self.entries
            .iter()
            .rev()
            .find(|(r, _)| {
                r.width > 0
                    && r.height > 0
                    && x >= r.x
                    && x < r.x + r.width
                    && y >= r.y
                    && y < r.y + r.height
            })
            .map(|(r, h)| (*r, *h))
    }
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    app.screen = area;
    update_viz(app);
    let mut hits = HitMap::default();
    let now_h = if app.audio.playing_index().is_some() {
        4
    } else {
        2
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(now_h),
            Constraint::Min(5),
            Constraint::Length(1),
        ])
        .split(area);

    draw_tabs(f, app, chunks[0], &mut hits);
    draw_viz(f, app, area);
    draw_now_playing(f, app, chunks[1], &mut hits);

    match app.tab {
        Tab::Playlists => draw_playlists(f, app, chunks[2], &mut hits),
        Tab::Tracks => draw_tracks(f, app, chunks[2], &mut hits),
        Tab::NowPlaying => draw_now_list(f, app, chunks[2], &mut hits),
    }
    // The context menu floats over everything but the help overlay.
    if let Some(menu) = app.menu.clone() {
        draw_context_menu(f, app, &menu, area, &mut hits);
    }
    draw_footer(f, app, chunks[3]);
    // Hover always describes what is under the pointer *now*, so scrolling or
    // a tab switch cannot leave a stale highlight behind.
    app.hover = app
        .mouse_pos
        .and_then(|(x, y)| hits.at(x, y).map(|(_, h)| h));
    app.hits = hits;

    if app.help {
        draw_help(f, area);
    }
    if let Some(e) = &app.shown_error {
        draw_notice(f, e, area, Color::Red, " error ");
    } else if app.audio.audio_dead() && app.error.is_none() {
        draw_notice(
            f,
            "no audio device: running silent, position is simulated",
            area,
            Color::DarkGray,
            " audio ",
        );
    }
    if app.confirm_remove.is_some() {
        // The confirm prompt is surfaced through the status line.
    }
    if let Some(msg) = loading_message(app) {
        draw_loading(f, &msg);
    }
}

/// What the loading overlay should say right now, in priority order: a phase
/// the app set explicitly, the incremental metadata pass, and the playback
/// worker opening a track.
fn loading_message(app: &App) -> Option<String> {
    if let Some(m) = app.loading.as_ref() {
        return Some(m.clone());
    }
    if let Some(q) = app.probe_queue.as_ref() {
        return Some(format!("Reading titles & tags… {}/{}", q.cursor, q.total));
    }
    if app.audio.is_loading() {
        return Some("Loading track…".into());
    }
    None
}

const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// A small centred panel with a spinner: the loading screen for scans, the
/// metadata pass and track opening. Drawn last, over everything.
fn draw_loading(f: &mut Frame, msg: &str) {
    let area = f.area();
    if area.width < 10 || area.height < 4 {
        return;
    }
    let tick = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as usize / 80)
        .unwrap_or(0);
    let text = format!("{} {}", SPINNER[tick % SPINNER.len()], msg);
    let w = (dwidth(&text) as u16 + 6).min(area.width.saturating_sub(2));
    let rect = Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - 3) / 2,
        width: w,
        height: 3,
    };
    let block = Block::bordered();
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            text,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )))
        .alignment(ratatui::layout::Alignment::Center),
        inner,
    );
}

fn draw_tabs(f: &mut Frame, app: &App, area: Rect, hits: &mut HitMap) {
    let sel = Tab::ALL.iter().position(|t| *t == app.tab).unwrap_or(0);

    // Tabs on the left, playback state on the right. Splitting the row keeps the
    // two from drawing over each other in a narrow terminal.
    let (sh, rp, vo) = playback_state(app);
    let state = format!("{sh}  {rp}  {vo}");
    let want = (state.chars().count() + 2) as u16;
    let (left, right) = if area.width > want + 12 {
        let w = area.width - want;
        (
            Rect { width: w, ..area },
            Rect {
                x: area.x + w,
                width: want,
                ..area
            },
        )
    } else {
        (area, Rect::default())
    };

    // Hit rects for the tab titles: laid out left to right separated by the
    // one-column divider, so the offsets are plain cumulative title widths.
    // Computed before painting, because the hover underline is decided while
    // building the spans below - the generic hover re-derivation at the end
    // of draw() would lag a frame.
    let mut tab_rects: Vec<Rect> = Vec::new();
    if left.width > 0 {
        let mut x = left.x;
        for t in Tab::ALL {
            let w = t.title().chars().count() as u16;
            tab_rects.push(Rect {
                x,
                y: area.y,
                width: w,
                height: 1,
            });
            hits.push(tab_rects.last().copied().unwrap(), Hit::Tab(t));
            x += w + 1;
        }
    }
    let hovered_tab = app.mouse_pos.and_then(|(x, y)| {
        tab_rects
            .iter()
            .position(|r| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height)
            .map(|i| Tab::ALL[i])
    });

    // Hand-built instead of the Tabs widget: Tabs has no per-tab style, and
    // the hover underline has to land on a single title. The one-column
    // divider between titles is a plain space, so its style never shows.
    let mut spans: Vec<Span> = Vec::new();
    for (i, t) in Tab::ALL.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
        }
        let mut style = if i == sel {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        // Same hover cue as every other clickable: a plain underline.
        if hovered_tab == Some(*t) {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        spans.push(Span::styled(t.title().to_string(), style));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), left);

    if right.width > 0 {
        // Right-aligned: the text ends at the rect's right edge, so its start
        // (and the click rects for the two toggles) are computable here.
        let len = state.chars().count() as u16;
        let x0 = right.x + right.width - len;
        let sh_w = sh.chars().count() as u16;
        let rp_w = rp.chars().count() as u16;
        hits.push(
            Rect {
                x: x0,
                y: area.y,
                width: sh_w,
                height: 1,
            },
            Hit::Shuffle,
        );
        hits.push(
            Rect {
                x: x0 + sh_w + 2,
                y: area.y,
                width: rp_w,
                height: 1,
            },
            Hit::Repeat,
        );
        let hov = |h: Hit| app.hover == Some(h);
        let part = |s: &str, hovered: bool| {
            let mut style = Style::default().fg(Color::Cyan);
            if hovered {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            Span::styled(s.to_string(), style)
        };
        let line = Line::from(vec![
            part(&sh, hov(Hit::Shuffle)),
            Span::raw("  "),
            part(&rp, hov(Hit::Repeat)),
            Span::raw("  "),
            Span::styled(vo, Style::default().fg(Color::Cyan)),
        ]);
        f.render_widget(
            Paragraph::new(line).alignment(ratatui::layout::Alignment::Right),
            right,
        );
    }
}

/// Technical detail of the current track for the header: sample rate,
/// average encoded bitrate and played size. Empty when nothing is known
/// yet (unsampled tracks, no duration).
fn track_stats(app: &App) -> String {
    let Some(t) = app.current_track() else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(hz) = t.sample_rate {
        parts.push(fmt_hz(hz));
    }
    if let (Some(size), Some(dur)) = (t.file_size, t.duration()) {
        if !dur.is_zero() {
            parts.push(fmt_bitrate(size, dur));
        }
        parts.push(fmt_bytes(size));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("  {}", parts.join("  "))
    }
}

/// 44100 -> "44.1kHz", 48000 -> "48kHz", odd rates keep their Hz value.
pub fn fmt_hz(hz: u32) -> String {
    let k = f64::from(hz) / 1000.0;
    let tenths_f = (k * 10.0).round();
    if (k * 10.0 - tenths_f).abs() < 1e-6 {
        let tenths = tenths_f as i64;
        if tenths % 10 == 0 {
            format!("{}kHz", tenths / 10)
        } else {
            format!("{:.1}kHz", k)
        }
    } else {
        format!("{hz}Hz")
    }
}

/// Average encoded bitrate: played bytes over duration.
fn fmt_bitrate(size: u64, dur: std::time::Duration) -> String {
    let kbps = size as f64 * 8.0 / dur.as_secs_f64() / 1000.0;
    if kbps >= 1000.0 {
        format!("{:.1}Mbps", kbps / 1000.0)
    } else {
        format!("{kbps:.0}kbps")
    }
}

/// Binary-unit size: 512 -> "512B", 34 MiB -> "34.0M".
pub fn fmt_bytes(b: u64) -> String {
    const UNITS: [&str; 4] = ["B", "K", "M", "G"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b}B")
    } else {
        format!("{:.1}{}", v, UNITS[i])
    }
}

/// Shuffle / repeat / volume / mute, always visible in the header, as three
/// clickable parts joined by two spaces.
fn playback_state(app: &App) -> (String, String, String) {
    let vol = if app.muted_from.is_some() {
        "muted".to_string()
    } else {
        format!("{}%", (app.volume * 100.0).round() as i32)
    };
    (
        format!(
            "shuffle {}",
            if app.queue.shuffle_enabled() {
                "on"
            } else {
                "off"
            }
        ),
        format!("repeat {}", app.repeat.label()),
        format!("vol {}", vol),
    )
}

fn draw_now_playing(f: &mut Frame, app: &mut App, area: Rect, hits: &mut HitMap) {
    let playing = app.audio.playing_index().is_some();
    let track = app.current_track();
    let pos = app.audio.position();
    let dur = app.current_duration();

    let state = if !playing {
        STOP
    } else if app.audio.is_paused() {
        PAUSE
    } else {
        PLAY
    };

    let (title, artist) = match track {
        Some(t) => (t.display_title(), t.display_artist()),
        None if playing => ("(loading...)".into(), String::new()),
        None if app.playlist.is_empty() => ("no tracks yet".into(), String::new()),
        None => ("not playing".into(), String::new()),
    };

    let vol = app.volume;
    // The technical detail (sample rate / bitrate / size) rides right-aligned
    // on the title line: inside the now playing box, just below the header
    // row it used to live on. Widths are taken before the spans move the
    // title/artist strings.
    let stats = track_stats(app);
    let head_w = 2 + dwidth(&title) + 2 + dwidth(&artist);
    let pad = (area.width as usize)
        .saturating_sub(2)
        .saturating_sub(head_w + dwidth(&stats));
    let mut head_spans = vec![
        Span::styled(
            format!("{state} "),
            Style::default()
                .fg(if playing && !app.audio.is_paused() {
                    Color::Green
                } else {
                    Color::DarkGray
                })
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(title, Style::default().add_modifier(Modifier::BOLD)),
        Span::raw("  "),
        Span::styled(artist, Style::default().fg(Color::Gray)),
    ];
    if !stats.is_empty() {
        head_spans.push(Span::raw(" ".repeat(pad)));
        head_spans.push(Span::styled(stats, Style::default().fg(Color::DarkGray)));
    }
    let head = Line::from(head_spans);

    let meta = Line::from(vec![
        Span::styled(
            format!("{} / {}", fmt_time(pos), fmt_time_opt(dur)),
            Style::default().fg(Color::Yellow),
        ),
        Span::raw("   "),
        Span::styled(
            format!(
                "vol {}",
                if vol <= 0.0 {
                    "muted".to_string()
                } else {
                    format!("{:.0}%", vol * 100.0)
                }
            ),
            Style::default().fg(if vol > 0.0 {
                Color::Yellow
            } else {
                Color::DarkGray
            }),
        ),
        Span::raw("   "),
        Span::styled(
            format!(
                "shuffle {}",
                if app.queue.shuffle_enabled() {
                    "on"
                } else {
                    "off"
                }
            ),
            Style::default().fg(if app.queue.shuffle_enabled() {
                Color::Magenta
            } else {
                Color::DarkGray
            }),
        ),
        Span::raw("   "),
        Span::styled(
            format!("repeat {}", app.repeat.label()),
            Style::default().fg(if app.repeat == RepeatMode::Off {
                Color::DarkGray
            } else {
                Color::Blue
            }),
        ),
        Span::raw("   "),
        Span::styled(
            format!("{} track(s)", app.playlist.len()),
            Style::default().fg(Color::DarkGray),
        ),
    ]);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(" now playing ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    // The transport glyph is the first two cells of the first inner line.
    hits.push(
        Rect {
            x: inner.x,
            y: inner.y,
            width: 2,
            height: 1,
        },
        Hit::Transport,
    );
    if area.height < 4 {
        f.render_widget(Paragraph::new(head), inner);
    } else {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .split(inner);
        f.render_widget(Paragraph::new(head), rows[0]);
        f.render_widget(Paragraph::new(meta), rows[1]);
        hits.push(rows[2], Hit::Seek);
        draw_seek_bar(f, app, rows[2]);
    }
}

fn draw_seek_bar(f: &mut Frame, app: &App, area: Rect) {
    let pos = app.audio.position();
    let dur = app.current_duration();
    // Elapsed / total time instead of ratatui's default percentage label.
    let label = match dur {
        Some(d) if d.as_secs_f64() > 0.0 => format!(
            "{} / {}",
            crate::app::fmt_time(pos.min(d)),
            crate::app::fmt_time(d)
        ),
        _ => String::from("--:-- / --:--"),
    };
    let frac = match dur {
        Some(d) if d.as_secs_f64() > 0.0 => (pos.as_secs_f64() / d.as_secs_f64()).clamp(0.0, 1.0),
        _ => 0.0,
    };
    let focused = app.focus == Focus::SeekBar;
    // The explicit black bg matters: ratatui draws the label with the gauge's
    // fg/bg swapped, and an unset bg resolves to Color::Reset — the terminal's
    // default foreground, i.e. white on a dark theme. The label would then be
    // white-on-white whenever the bar fills past its midpoint and the centered
    // label lands on the filled part.
    let gauge = Gauge::default()
        .gauge_style(
            Style::default()
                .fg(if focused { Color::Cyan } else { Color::White })
                .bg(Color::Black),
        )
        .ratio(frac)
        .label(label);
    f.render_widget(gauge, area);
    if focused {
        f.render_widget(
            Paragraph::new("<- a/d to nudge, left/right for coarse, Home/End to jump ->")
                .style(Style::default().fg(Color::DarkGray)),
            area,
        );
    }
}

// ------------------------------------------------------------------ playlists

fn draw_playlists(f: &mut Frame, app: &mut App, area: Rect, hits: &mut HitMap) {
    let items: Vec<ListItem> = app
        .playlist_meta
        .iter()
        .enumerate()
        .map(|(pos, (name, count, total))| {
            let active = *name == app.active;
            // Same hover cue as the other two sections: an underline.
            let mut style = if active {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            if app.hover == Some(Hit::PlaylistRow(pos)) {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            let mut spans = vec![
                Span::styled(if active { "> " } else { "  " }, style),
                Span::styled(name.clone(), style),
                Span::styled(
                    format!(
                        " {count:>4} track(s)   {}",
                        crate::app::fmt_duration_long(*total)
                    ),
                    Style::default().fg(Color::DarkGray),
                ),
            ];
            if active && app.dirty {
                spans.push(Span::styled("  *unsaved", Style::default().fg(Color::Red)));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let title = if app.playlist_names.is_empty() {
        if app.playlist.is_empty() {
            String::from(" playlists - none yet, run :add <folder> ")
        } else {
            // There is a working playlist that was never written to disk.
            format!(
                " playlists - nothing saved yet, run :save <name> ({} has {} track(s)) ",
                app.active_display(),
                app.playlist.len()
            )
        }
    } else {
        format!(" playlists ({}) ", app.playlist_names.len())
    };
    let count = items.len();
    // The same selection band as the two table sections: the dark strip, not
    // a brighter grey, so moving around feels identical in all three lists.
    let list = List::new(items).highlight_style(Style::default().bg(strip()));
    // The offset survives between frames: ratatui scrolls a list only as
    // far as the selection needs, so a click on an already-visible row
    // leaves the view exactly where the user put it.
    let mut st = ListState::default().with_offset(app.playlist_offset);
    st.select(app.playlists_state.selected());
    f.render_stateful_widget(
        list.block(Block::default().borders(Borders::ALL).title(title)),
        area,
        &mut st,
    );
    if let Some(i) = st.selected() {
        app.playlists_state.select(Some(i));
    }
    app.playlist_offset = st.offset();
    push_list_rows(area, st.offset(), count, hits, HitRow::Playlist);
}

// --------------------------------------------------------------------- tracks

fn draw_tracks(f: &mut Frame, app: &mut App, area: Rect, hits: &mut HitMap) {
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
        &app.rows,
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
    let mut st = ratatui::widgets::TableState::default().with_offset(app.track_offset);
    st.select(app.track_state.selected());
    f.render_stateful_widget(table, area, &mut st);
    if let Some(i) = st.selected() {
        app.track_state.select(Some(i));
    }
    app.track_offset = st.offset();
    push_list_rows(area, st.offset(), app.rows.len(), hits, HitRow::Track);
    push_header_hit(area, hits);
}

/// How much of the cover's brightness survives as the list background.
const BG_DIM: f32 = 0.28;

/// 24-bit colour or not: terminals without it mangle `38;2;r;g;b` SGR
/// sequences (conhost-style parsers read them as `38;5;n` chains, turning
/// the dim art into bright noise). Nearly every truecolor terminal sets
/// COLORTERM, so that is the reliable tell.
fn truecolor() -> bool {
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
fn palette256() -> &'static [[u8; 3]; 256] {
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
fn nearest256(r: u8, g: u8, b: u8) -> u8 {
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
fn to_palette(c: Color) -> Color {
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
fn paint_track_background(f: &mut Frame, app: &mut App, area: Rect) -> bool {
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
fn draw_now_list(f: &mut Frame, app: &mut App, area: Rect, hits: &mut HitMap) {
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

    let idxs: Vec<usize> = (0..app.playlist.len()).collect();
    let rows = track_rows(
        app,
        &app.playlist,
        &idxs,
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
    let mut st = ratatui::widgets::TableState::default().with_offset(app.now_offset);
    st.select(app.now_state.selected());
    f.render_stateful_widget(table, area, &mut st);
    if let Some(i) = st.selected() {
        app.now_state.select(Some(i));
    }
    app.now_offset = st.offset();
    push_list_rows(area, st.offset(), app.playlist.len(), hits, HitRow::Now);
    push_header_hit(area, hits);
}

/// Which list a row rectangle belongs to.
#[derive(Clone, Copy)]
enum HitRow {
    Playlist,
    Track,
    Now,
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
fn update_viz(app: &mut App) {
    let playing = app.audio.playing_index().is_some() && !app.audio.is_paused();
    if !playing {
        app.viz = [0.0; VIZ_BANDS];
        return;
    }
    let raw: [f32; VIZ_BANDS] = if app.audio.simulated {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f32())
            .unwrap_or(0.0);
        let mut a = [0.0; VIZ_BANDS];
        for (i, s) in a.iter_mut().enumerate() {
            let f = 1.3 + i as f32 * 0.7;
            *s = (0.35 + 0.3 * (t * f).sin() + 0.25 * (t * f * 2.7 + i as f32).sin()).max(0.0);
        }
        a
    } else {
        app.audio.levels().unwrap_or([0.0; VIZ_BANDS])
    };
    for (v, r) in app.viz.iter_mut().zip(raw) {
        *v = r.max(*v * 0.8);
    }
}

/// The header equalizer: a row of block glyphs centred on the top line while
/// something plays. It only appears in clear space - if text owns any of
/// those cells, the wave disappears entirely.
fn draw_viz(f: &mut Frame, app: &App, area: Rect) {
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

fn push_header_hit(area: Rect, hits: &mut HitMap) {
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

fn push_list_rows(area: Rect, offset: usize, count: usize, hits: &mut HitMap, kind: HitRow) {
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
struct RowCtx {
    sel: Option<usize>,
    playing: Option<usize>,
    paused: bool,
    backdrop: bool,
    hover: Option<usize>,
}

fn track_rows<'a>(app: &App, pl: &'a Playlist, idxs: &[usize], ctx: RowCtx) -> Vec<Row<'a>> {
    idxs.iter()
        .enumerate()
        .map(|(row, &idx)| {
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

/// The flat band under the header and behind the selected row. Over the
/// cover backdrop, transparent cells would turn the header and selection
/// into a noisy patchwork of art colours; this keeps them deliberate
/// bands, and on the plain table it just reads as a subtly darker row.
const STRIP: Color = Color::Rgb(28, 30, 44);

/// The band's colour, safe for whatever the terminal can actually parse:
/// plain dark grey on a non-24-bit terminal, where the RGB value would be
/// misparsed into a random ANSI colour.
fn strip() -> Color {
    if truecolor() {
        STRIP
    } else {
        Color::Indexed(236)
    }
}

fn track_table<'a>(rows: Vec<Row<'a>>, title: String, backdrop: bool, cols: &Cols) -> Table<'a> {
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

// --------------------------------------------------------------------- footer

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let left = match app.mode {
        Mode::Command => {
            if app.input.starts_with('/') {
                format!(
                    "filter: {}_ (enter to apply, esc to cancel)",
                    &app.input[1..]
                )
            } else {
                format!("command: {}_ (:help for commands)", app.input)
            }
        }
        Mode::Normal => match app.confirm_remove {
            Some(_) => app.status.clone(),
            None => app.status.clone(),
        },
    };
    let hints = if app.mode == Mode::Command {
        String::new()
    } else {
        format!(
            " {} {} space next/prev . , shuffle S repeat r vol +/- tab :help quit q/esc",
            PLAY, PAUSE
        )
    };
    // The hints are the part the user needs, so the status gives way to them
    // rather than pushing them off the right edge.
    let hints_w = hints.chars().count() as u16;
    let status_w = if hints_w > 0 && area.width > hints_w + 12 {
        area.width - hints_w
    } else {
        area.width
    };
    let line = Line::from(vec![
        Span::styled(
            truncate(&left, status_w.saturating_sub(1) as usize),
            Style::default().fg(Color::Black).bg(Color::Gray),
        ),
        Span::styled(hints, Style::default().fg(Color::DarkGray)),
    ]);
    f.render_widget(Paragraph::new(line), area);
}

fn truncate(s: &str, w: usize) -> String {
    if w == 0 {
        return String::new();
    }
    if dwidth(s) <= w {
        return s.to_string();
    }
    // Leave one cell for the ellipsis and keep whole glyphs: a fullwidth
    // glyph never straddles the cut.
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > w.saturating_sub(1) {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('\u{2026}');
    out
}

// ------------------------------------------------------------- overlays

fn draw_notice(f: &mut Frame, text: &str, area: Rect, color: Color, title: &str) {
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

fn center_rect(w: u16, h: u16, area: Rect) -> Rect {
    let w = w.min(area.width.saturating_sub(0));
    let h = h.min(area.height.saturating_sub(0));
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect::new(x, y, w, h)
}

/// The floating track context menu: root (remove / add to) or the playlist
/// picker submenu. Clamped to the screen, windowed when the list is longer
/// than fits, with its entries registered as click targets.
fn draw_context_menu(f: &mut Frame, app: &App, menu: &Menu, area: Rect, hits: &mut HitMap) {
    let (entries, title) = match menu.kind {
        MenuKind::Root => (
            vec![
                "Remove from playlist".to_string(),
                "Add to playlist  ›".to_string(),
            ],
            " track ",
        ),
        MenuKind::AddTo => {
            let mut names = app.add_to_candidates(menu.live);
            if names.is_empty() {
                names.push("(no other playlists)".to_string());
            }
            (names, " add to playlist ")
        }
        // A tick means the column is on the screen; a blank means it is
        // hidden. Toggling keeps the menu open so the marks update in place.
        MenuKind::Cols => (
            Col::ALL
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
                .collect(),
            " columns ",
        ),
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

fn draw_help(f: &mut Frame, area: Rect) {
    let lines = help_lines();
    let w = (area.width.saturating_sub(4)).min(96);
    let h = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
    let popup = center_rect(w, h, area);
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" keys and commands (press ? again to close) ")
                    .border_style(Style::default().fg(Color::Cyan)),
            )
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(Color::Reset).bg(Color::Reset)),
        popup,
    );
}

fn help_lines() -> Vec<Line<'static>> {
    let rows: &[(&str, &str)] = &[
        ("space / c", "play or pause"),
        ("n / .", "next track"),
        ("p / ,", "previous track (restarts if >3s in)"),
        ("s", "stop playback"),
        ("left / right, b / f", "seek -+10s"),
        (
            "t",
            "focus the seek bar, then a/d to nudge, Home/End to jump",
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
            "track menu: remove from playlist, or copy it into another one",
        ),
        ("g / G", "jump to top / bottom"),
        ("1 2 3 or tab", "Playlists / Tracks / Now Playing"),
        (
            "mouse",
            "click selects, double-click plays/opens, click or drag the bar to seek, wheel scrolls, click a tab",
        ),
        (
            "mouse, header",
            "click shuffle to toggle it, click repeat to cycle off -> all -> one",
        ),
        (
            "right-click header",
            "show / hide columns; a tick marks the shown ones",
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
        (
            ":add FOLDER",
            "scan a folder recursively and add its audio files",
        ),
        (":add-file F", "add one file"),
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
            buf[(5, 4)].bg,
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
        // Stopped, the now-playing block is two rows of border: the transport
        // glyph slot is the first inner cell of the only inner line.
        assert_eq!(hit(1, 2), Some(Hit::Transport));
        // Stopped, the list block starts at row 3: border 3, header 4, data 5-6.
        assert_eq!(hit(50, 5), Some(Hit::TrackRow(0)));
        assert_eq!(hit(50, 6), Some(Hit::TrackRow(1)));
        assert_eq!(hit(50, 7), None);
        assert_eq!(hit(0, 4), None, "the border is not clickable");
        // The header row is a hit target: right-click opens the column menu.
        assert_eq!(hit(50, 4), Some(Hit::Header));
    }

    #[test]
    fn hover_underlines_the_row_under_the_pointer() {
        let mut app = app_with_cover();
        // A Moved event sets hover immediately; the draw then paints it.
        app.mouse_pos = Some((50, 5));
        app.hover = Some(Hit::TrackRow(0));
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        term.draw(|f| super::draw(f, &mut app)).unwrap();
        assert_eq!(app.hover, Some(Hit::TrackRow(0)));
        // Title column of the first data row carries the underline ...
        let buf = term.backend().buffer();
        assert!(
            buf.cell((10u16, 5u16))
                .unwrap()
                .modifier
                .contains(Modifier::UNDERLINED),
            "hovered row should be underlined"
        );
        // ... and the row below (not hovered) does not.
        assert!(
            !buf.cell((10u16, 6u16))
                .unwrap()
                .modifier
                .contains(Modifier::UNDERLINED),
            "only the hovered row is underlined"
        );
        // Moving the pointer re-derives hover on the next draw.
        app.mouse_pos = Some((50, 6));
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
        app.mouse_pos = Some((50, 5));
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
        for c in 0..100u16 {
            match app.hits.at(c, 0).map(|(_, h)| h) {
                Some(Hit::Shuffle) => sh = Some(c),
                Some(Hit::Repeat) => rp = Some(c),
                _ => {}
            }
        }
        let (sh, rp) = (sh.expect("shuffle rect"), rp.expect("repeat rect"));
        // Right-aligned: the vol part sits between the repeat word and the edge.
        assert!(sh < rp, "shuffle precedes repeat");
        assert!(rp + 10 < 100, "state line ends inside the screen");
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
