# kkmp — a terminal music player

![kkmp demo](assets/demo.gif)

Scan a folder, save it as a named playlist, then play / pause / seek / shuffle /
repeat it — all inside your terminal. One Rust binary, no server, no browser.

> **Disclaimer:** the developer didn't read the code — this whole thing was an
> experiment in what a local AI coding assistant can build.

**Features:** three tabs (Playlists / Tracks / Now Playing) · playlists saved
as plain JSON · recursive folder scan with tags and durations · filtering ·
playlist editing (reorder, remove, rename, add-to, right-click context menu) · shuffle with a seed ·
repeat off/all/one · volume & mute · clickable seek bar · cover-art backdrop ·
mouse support · zip/rar archives play without extracting · resumes where you
left off.

**Formats:** whatever symphonia decodes — mp3, m4a/aac, flac, ogg, wav, and more.
Broken files are reported and skipped, never fatal.

---

## Install

You need Rust (≥ 1.89) and the ALSA development headers:

```bash
# Debian / Ubuntu
sudo apt install libasound2-dev pkg-config build-essential

# Fedora
sudo dnf install alsa-lib-devel gcc
```

No Rust yet? `curl https://sh.rustup.rs -sSf | sh`

Then build and (optionally) install:

```bash
cargo build --release
cp target/release/kkmp ~/.local/bin/kkmp    # or: cargo install --path .
```

## Quick start

```bash
kkmp ~/Music                          # scan a folder and start playing
kkmp ~/Music --new "Everything"       # ...and save it as a playlist
kkmp --load "Road Trip"               # reopen a saved playlist
kkmp ~/Music --shuffle --repeat all   # shuffled, looping
```

Nothing to test with? Generate a demo library (needs ffmpeg):

```bash
./scripts/make-demo-library.sh
kkmp ~/Music/Demo --new demo
```

### Command line

```
kkmp [OPTIONS] [FOLDER]

  --load <name>         load a saved playlist on startup
  --new <name>          save the startup scan under this name
  --start-paused        don't start playing immediately
  --shuffle             shuffle the queue
  --repeat <m>          off (default) | all | one
  --volume <0-100>      starting volume (default 100)
  --config <dir>        playlist directory (default ~/.config/kkmp/playlists)
  --no-probe            skip tag/duration reading (fastest scan)
  --max-depth <n>       folder scan depth (default 6)
  --seek-step <secs>    seek step for left/right (default 10)
  --seed <n>            shuffle seed — same seed, same order
  -h, --help            show help    -V, --version
```

## Keys

Press `?` in the app at any time for the full overlay.

| Key | Action |
| --- | --- |
| `space` / `c` | play / pause |
| `n` / `.` · `p` / `,` | next / previous (restarts the track if >3s in) |
| `s` | stop playback |
| `left` / `right`, `b` / `f` | seek ∓ one step |
| `t` | focus the seek bar (`a`/`d` nudge, `Home`/`End` jump, `Esc` back) |
| `S` · `r` | shuffle on/off · cycle repeat off → all → one |
| `+` / `-` | volume |
| `M` | mute |
| `m` / right-click a track | track menu: remove it, or copy it into another playlist |
| `v` | show / hide cover art |
| `j`/`k`, arrows · `g`/`G` | move selection · top / bottom |
| `1` `2` `3`, `tab` | switch tab |
| `/text` | filter (`esc` clears) |
| `u` / `d` · `x` | move / remove the selected track |
| `enter` | open a playlist · play a track |
| `q` / `esc` | quit (asks first only about a playlist that has no file yet) |
| `ctrl-c` | quit immediately |

The mouse works too: click to select, double-click to play or open,
click/drag the progress bar to seek, click tabs and the header's shuffle /
repeat, wheel scrolls, right-click a track for its context menu and
right-click the table header for the column menu.

### Columns

The table shows `#`, `TITLE`, `ARTIST`, `LENGTH` by default. Right-clicking
the header opens a menu with every column — a tick (`✓`) marks the ones that
are on screen, a blank marks a hidden one — and toggling keeps the menu open
so several columns can be set in one go: `FORMAT` (mp3 / flac / ogg / …),
`YEAR`, `ALBUM` next to the classic four. The choice is stored in the session
file, so it survives a restart; sessions written by older kkmp fall back to
the default four.

## Commands

Press `:` to open the command line (`:help` lists everything). The common ones:

```
:add FOLDER          scan a folder and add its audio files
:save / :save-as N   write the playlist (optionally under a new name)
:new N / :open N     create / load a playlist
:play :pause :next :prev :restart
:seek 90 | :seek -30 | :seek 1:30
:vol 40 · :mute · :shuffle on|off · :repeat off|all|one
:remove [n] · :up · :down · :sort · :clear
:add-to NAME         add the selected track to another playlist
:paths on|off        show file names instead of tags
:quit [--force]
```

## How the tabs work

- **Playlists** — your saved playlists. `enter` opens one.
- **Tracks** — the playlist you're working on: filter, reorder, remove, add.
  `enter` plays a track and adopts that playlist for playback.
- **Now Playing** — always the playlist that is actually playing, no matter
  what the Tracks tab is showing.

Both track tables share the column set from the header menu, and the flexible
columns (title, artist, album) widen to fill the space when one is hidden.

Playlists live in `~/.config/kkmp/playlists/*.json` — plain, editable JSON.

**Autosave** — once a playlist exists on disk, every edit persists right away:
removing, moving, sorting, clearing and copying tracks into it all write the
file immediately, and the in-memory list (and Now Playing) always matches it.
The unsaved marker only remains for a fresh scan that has no file yet — name
it with `:save` / `w` / `--new` and it joins the autosaved world. There is no
undo: an edit is permanent once made.
Use `--config <dir>` for separate libraries.

## No sound?

kkmp never crashes without an audio device — it says so on screen and simulates
the transport so you can still use the interface. If you expected sound:

1. `aplay -l` — does the system see a card?
2. Try another player (`aplay /usr/share/sounds/freedesktop/stereo/complete.oga`).
3. `M` mutes — press it again to unmute.
4. `KKMP_NO_AUDIO=1` forces silent mode on purpose; unset it for real playback.

## Development

```bash
./scripts/check.sh              # fmt + clippy + tests (headless)
./scripts/check.sh --real-audio # ...on a real sound card
./scripts/check.sh --with-pty   # ...plus the real TUI driven in a real pty
```

CI runs exactly these scripts, so a green local run means a green CI run.

## Extras

**Header equalizer** — while something plays, a little wave of block glyphs
(▁▂▃▄▅▆█) dances in the clear space at the top middle of the screen,
reacting to the music: every sample that reaches the sound device feeds
sixteen resonator bands log-spaced from 40 Hz to 14 kHz, so bass thumps
light the left end of the wave and cymbals the right. Music carries far
more energy in the bass than in the treble, so a band's glyph is measured
against its own recent peak (a few-second memory) rather than in absolute
levels, and gated by silence: without that, a bass-heavy mix pins the left
half of the wave for the whole track; with it, every stretch of the wave
shows how loud that band is right now compared to its recent self.
The wave wears the cover's dominating colour when art is shown (plain white
without one), so it belongs to the jacket. It only appears in clear space —
if the tab titles or the shuffle/repeat/volume indicators own those cells,
the wave disappears instead of overlapping them. With no sound device (or
`KKMP_NO_AUDIO=1`) a synthetic wave keeps it moving.

**Archives** — point kkmp at a folder with `.zip` or `.rar` files and their
audio entries show up as ordinary tracks, read in place with nothing extracted
to disk. (RAR entries are decompressed into memory one at a time — the format
has no random access.)

**Cover art** — embedded art (ID3, FLAC pictures, vorbis comments) or a
`cover.jpg` next to the track is painted as a dimmed backdrop behind the track
list, using colored block characters so it works in any terminal. `v` toggles
it.

**Window title** — the terminal tab/window title follows the playing track:
`Artist - Title`, or just the title when there is no artist tag, and `kkmp`
when nothing is loaded.

**Resume** — kkmp remembers where it stopped: playlist, track, position,
volume, shuffle, repeat and play/pause state, saved to
`~/.config/kkmp/session.json` while it runs and on exit. Relaunch `kkmp` with
no arguments and it picks up right there (paused sessions come back paused).
Explicit `--load` / folder arguments always win over the saved session; the
file is best-effort, so a corrupted one just means a fresh start.

## License

MIT
