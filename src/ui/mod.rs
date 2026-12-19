use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Gauge, List, ListItem, ListState, Paragraph, Row, Table, Wrap,
};
use ratatui::Frame;

use crate::app::{
    fmt_time, fmt_time_opt, App, Col, Cols, Focus, GroupBy, Menu, MenuKind, MenuTarget, Mode, Tab,
    ViewRow,
};
use crate::audio::VIZ_BANDS;
use crate::playlist::{Playlist, RepeatMode};

mod overlays;
mod tracks;

/// The flat band under the header and behind the selected row. Over the
/// cover backdrop, transparent cells would turn the header and selection
/// into a noisy patchwork of art colours; this keeps them deliberate
/// bands, and on the plain table it just reads as a subtly darker row.
const STRIP: Color = Color::Rgb(28, 30, 44);
use overlays::*;
use tracks::*;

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
    /// The volume indicator in the header: toggles mute.
    Vol,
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

/// Which list a row rectangle belongs to.
#[derive(Clone, Copy)]
enum HitRow {
    Playlist,
    Track,
    Now,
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
        // Stopped keeps one inner row: the box stays readable (glyph, title,
        // position of the last track) instead of collapsing to bare borders.
        3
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
        draw_help(f, area, app.help_offset);
    }
    if let Some(e) = &app.shown_error {
        draw_notice(f, e, area, Color::Red, " error ");
    } else if app.audio.audio_dead()
        && app.error.is_none()
        // A box over the list for the whole session is not information, it
        // is an obstruction: the idle frames already carried the notice, and
        // while something plays the moving position bar is the signal.
        && !(app.audio.playing_index().is_some() && !app.audio.is_paused())
    {
        // A panicked worker is not a missing device: say what actually
        // happened instead of promising simulated playback that never comes.
        let (text, color) = if app.audio.worker_lost() {
            (
                format!(
                    "playback stopped: {} - restart kkmp to play again",
                    app.audio
                        .audio_error()
                        .unwrap_or_else(|| "an internal error".to_string())
                ),
                Color::Red,
            )
        } else {
            (
                "no audio device: running silent, position is simulated".to_string(),
                Color::DarkGray,
            )
        };
        draw_notice(f, &text, area, color, " audio ");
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
    let all_parts = {
        let (sh, rp, vo) = playback_state(app);
        [(sh, Hit::Shuffle), (rp, Hit::Repeat), (vo, Hit::Vol)]
    };
    let state = all_parts
        .iter()
        .map(|(s, _)| s.as_str())
        .collect::<Vec<_>>()
        .join("  ");
    let want = (state.chars().count() + 2) as u16;
    // The tab titles need their full width to stay readable, so the narrow
    // fallback packs state parts beside them instead of truncating either.
    let tab_w: u16 = Tab::ALL
        .iter()
        .map(|t| t.title().chars().count() as u16)
        .sum::<u16>()
        + Tab::ALL.len().saturating_sub(1) as u16;
    let (left, right, parts) = if area.width > want + 12 {
        let w = area.width - want;
        (
            Rect { width: w, ..area },
            Rect {
                x: area.x + w,
                width: want,
                ..area
            },
            all_parts.to_vec(),
        )
    } else {
        // Narrow: the tabs keep their full width and as many state parts as
        // fit join them at the right edge, most valuable first - volume also
        // appears in the now playing box, while repeat and shuffle appear
        // nowhere else. Kept parts go back to their usual order. The tab
        // titles carry their own padding, so no extra gap is added.
        let mut by_value = all_parts.to_vec();
        by_value.sort_by_key(|(_, h)| match h {
            Hit::Repeat => 0,
            Hit::Shuffle => 1,
            Hit::Vol => 2,
            _ => 3,
        });
        let mut kept: Vec<(String, Hit)> = Vec::new();
        let mut used = tab_w;
        for (s, hit) in by_value {
            let gap = if kept.is_empty() { 0 } else { 2 };
            if used + gap + s.chars().count() as u16 <= area.width {
                used += gap + s.chars().count() as u16;
                kept.push((s, hit));
            }
        }
        kept.sort_by_key(|(_, h)| {
            [Hit::Shuffle, Hit::Repeat, Hit::Vol]
                .iter()
                .position(|c| c == h)
                .unwrap_or(3)
        });
        let right = if kept.is_empty() {
            Rect::default()
        } else {
            Rect {
                x: area.x + tab_w,
                width: area.width - tab_w,
                ..area
            }
        };
        (area, right, kept)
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
            let rect = Rect {
                x,
                y: area.y,
                width: w,
                height: 1,
            };
            tab_rects.push(rect);
            hits.push(rect, Hit::Tab(t));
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
        // (and the click rects) are computable here.
        let width_of = |s: &str| s.chars().count() as u16;
        let len: u16 = parts.iter().map(|(s, _)| width_of(s)).sum::<u16>()
            + 2 * parts.len().saturating_sub(1) as u16;
        let mut x = right.x + right.width - len;
        for (s, hit) in &parts {
            hits.push(
                Rect {
                    x,
                    y: area.y,
                    width: width_of(s),
                    height: 1,
                },
                *hit,
            );
            x += width_of(s) + 2;
        }
        let hov = |h: Hit| app.hover == Some(h);
        let part = |s: &str, hovered: bool| {
            let mut style = Style::default().fg(Color::Cyan);
            if hovered {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            Span::styled(s.to_string(), style)
        };
        let mut spans: Vec<Span> = Vec::new();
        for (i, (s, hit)) in parts.iter().enumerate() {
            if i > 0 {
                spans.push(Span::raw("  "));
            }
            spans.push(part(s, hov(*hit)));
        }
        let line = Line::from(spans);
        f.render_widget(
            Paragraph::new(line).alignment(ratatui::layout::Alignment::Right),
            right,
        );
    }
}

/// Technical detail of the current track for the header. A file is measured
/// from the bytes played - sample rate, average encoded bitrate, played
/// size. A station states its own numbers when the stream opens, and there
/// are no bytes played to measure yet. Empty when nothing is known.
fn track_stats(app: &App) -> String {
    let Some(t) = app.current_track() else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    if t.is_stream() {
        if let Some(broadcast) = app.audio.broadcast() {
            parts.extend(stream_stats(&broadcast));
        }
    } else {
        if let Some(hz) = t.sample_rate {
            parts.push(fmt_hz(hz));
        }
        if let (Some(size), Some(dur)) = (t.file_size, t.duration()) {
            if !dur.is_zero() {
                parts.push(fmt_bitrate(size, dur));
            }
            parts.push(fmt_bytes(size));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("  {}", parts.join("  "))
    }
}

/// What a station's stated broadcast reads like beside the song: rate, then
/// bitrate, then channels. A station that states nothing contributes nothing
/// rather than a row of blanks.
pub fn stream_stats(broadcast: &crate::stream::Broadcast) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(hz) = broadcast.sample_rate {
        parts.push(fmt_hz(hz));
    }
    if let Some(kbps) = broadcast.bitrate_kbps {
        parts.push(fmt_kbps(f64::from(kbps)));
    }
    if let Some(channels) = broadcast.channels {
        parts.push(fmt_channels(channels));
    }
    parts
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
    fmt_kbps(size as f64 * 8.0 / dur.as_secs_f64() / 1000.0)
}

/// A bitrate as a listener reads one: "192kbps", "1.0Mbps".
pub fn fmt_kbps(kbps: f64) -> String {
    if kbps >= 1000.0 {
        format!("{:.1}Mbps", kbps / 1000.0)
    } else {
        format!("{kbps:.0}kbps")
    }
}

/// Channel count as a listener would say it. Anything unusual keeps its number.
pub fn fmt_channels(channels: u8) -> String {
    match channels {
        1 => "mono".to_string(),
        2 => "stereo".to_string(),
        n => format!("{n} channels"),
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

    let is_stream = track.is_some_and(|t| t.is_stream());
    let (title, artist) = match track {
        // A live station shows the stream's own metadata here and only
        // here: the playlist entry keeps the name it was added under,
        // however the station describes itself minute to minute.
        Some(t) if t.is_stream() => match app.audio.radio_meta() {
            Some(m) => (m.title, m.artist.unwrap_or_default()),
            None => (t.display_title(), String::new()),
        },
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
    // The badge has its own width: the right-aligned stats must not crowd it.
    const LIVE_BADGE: &str = "\u{25cf} LIVE  ";
    let head_w =
        2 + dwidth(&title) + 2 + dwidth(&artist) + if is_stream { dwidth(LIVE_BADGE) } else { 0 };
    let pad = (area.width as usize)
        .saturating_sub(2)
        .saturating_sub(head_w + dwidth(&stats));
    let mut head_spans = vec![Span::styled(
        format!("{state} "),
        Style::default()
            .fg(if playing && !app.audio.is_paused() {
                Color::Green
            } else {
                Color::DarkGray
            })
            .add_modifier(Modifier::BOLD),
    )];
    if is_stream {
        head_spans.push(Span::styled(
            LIVE_BADGE,
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    head_spans.push(Span::styled(
        title,
        Style::default().add_modifier(Modifier::BOLD),
    ));
    head_spans.push(Span::raw("  "));
    head_spans.push(Span::styled(artist, Style::default().fg(Color::Gray)));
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
    // A live stream has no position and no end: the bar says so instead of
    // showing a time that never moves.
    let is_stream = app.current_track().is_some_and(|t| t.is_stream());
    // Elapsed / total time instead of ratatui's default percentage label.
    let label = if is_stream {
        format!("{} LIVE", "\u{25cf}")
    } else {
        match dur {
            Some(d) if d.as_secs_f64() > 0.0 => format!(
                "{} / {}",
                crate::app::fmt_time(pos.min(d)),
                crate::app::fmt_time(d)
            ),
            _ => String::from("--:-- / --:--"),
        }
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
            Paragraph::new("<- a/d to nudge, up/down for coarse, Home/End to jump ->")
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
