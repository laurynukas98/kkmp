# kkmp — a terminal music player

![kkmp demo](assets/demo.gif)

Scan a folder, save it as a named playlist, then play / pause / seek / shuffle /
repeat it — all inside your terminal. One Rust binary, no server, no browser.

> **Disclaimer:** the developer didn't read the code — this whole thing was an
> experiment in what a local AI coding assistant can build.

**Features:** three tabs (Playlists / Tracks / Now Playing) · playlists saved
as plain JSON · recursive folder scan with tags and durations · filtering ·
playlist editing (reorder, remove, rename, add-to, right-click context menu) · shuffle with a seed ·
repeat off/all/one · volume & mute · clickable seek bar · cover-art backdrop
(embedded art, or a cover/folder jacket file on disk or inside the archive) ·
mouse support · zip/rar/7z archives play without extracting · cue-sheet albums split into tracks · loading screen for scans, tags and track opens · resumes where you
left off · MPRIS2 over D-Bus on Linux: media keys and desktop widgets (or
`playerctl`) see and control playback; without a session bus it stays off.

**Formats:** whatever symphonia decodes — mp3, m4a/aac, flac, ogg, wav, and more.
Broken files are reported and skipped, never fatal.

---

## Install

You need Rust (≥ 1.89); on Linux, also the ALSA development headers:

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

### Windows

With Rust installed (`winget install Rustlang.Rustup`, then open a new
terminal):

```powershell
cargo build --release
# the binary is target\release\kkmp.exe - put it anywhere on your PATH:
New-Item -ItemType Directory -Force "$HOME\bin" | Out-Null
Copy-Item target\release\kkmp.exe "$HOME\bin\kkmp.exe"
# or install straight into ~/.cargo/bin:
cargo install --path .
```

Run it from any directory - playlists and session live in `%APPDATA%\kkmp`
(override with `KKMP_HOME` or `--config <dir>`):

```powershell
kkmp "$HOME\Music"
kkmp --load "Road Trip"
```

Any VT-capable console works: Windows Terminal, PowerShell or cmd on
Windows 10+. From Linux you can cross-build the same exe with
`rustup target add x86_64-pc-windows-gnu` + mingw-w64 and
`cargo build --release --target x86_64-pc-windows-gnu`.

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

Every run regenerates it: two artists in mixed codecs, untagged and broken
files, an album jacket image, a cue sheet that splits one image into three
pseudo-tracks, and an archive that plays like a folder.

### Command line

```
kkmp [OPTIONS] [FOLDER]

  --load <name>         load a saved playlist on startup
  --new <name>          save the startup scan under this name
  --start-paused        don't start playing immediately
  --shuffle             shuffle the queue
  --repeat <m>          off (default) | all | one
  --volume <0-100>      starting volume (default 100)
  --config <dir>        playlist directory (default: platform config,
                       %APPDATA%\kkmp on Windows, ~/.config/kkmp elsewhere)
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
| `t` | focus the seek bar (`a`/`d` nudge, `Up`/`Down` coarse, `Home`/`End` jump, `Esc` back) |
| `S` · `r` | shuffle on/off · cycle repeat off → all → one |
| `+` / `-` | volume |
| `M` | mute |
| `m` / right-click a track | track menu: remove it, or copy it into another playlist |
| right-click a playlist · `x` on it | delete that playlist (asks to confirm) |
| `v` | show / hide cover art |
| `j`/`k`, arrows · `g`/`G` | move selection · top / bottom |
| `PageUp` / `PageDown` | scroll the list |
| `1` `2` `3`, `tab` | switch tab |
| `/text` | filter (`esc` clears) |
| `u` / `d` · `x` | move / remove the selected track |
| `w` / `W` | save the playlist · save it under a new name |
| `I` · `A` | add a folder · copy the selected track into another playlist |
| `N` · `R` | new playlist · rename the current one |
| `enter` / `o` | open a playlist · play a track |
| `q` / `esc` | quit (asks first only about a playlist that has no file yet) |
| `ctrl-c` | quit immediately |

The mouse works too: click to select, double-click to play or open,
click/drag the progress bar to seek, click tabs and the header's shuffle /
repeat / volume (mute), wheel scrolls, right-click a track for its context menu, right-click
a playlist in the Playlists tab to delete it, and right-click the table
header for the column and grouping menu.

### Columns

The table shows `#`, `TITLE`, `ARTIST`, `LENGTH` by default. Right-clicking
the header opens a menu with every column — a tick (`✓`) marks the ones that
are on screen, a blank marks a hidden one — and toggling keeps the menu open
so several columns can be set in one go: `FORMAT` (mp3 / flac / ogg / …),
`YEAR`, `ALBUM` next to the classic four. The same menu also chooses how the
list is grouped — `Group: off / artist / album / year` puts a separator line
before each section, sorted and stable inside it — and `:group artist`
does the same from the command line. Grouping shapes **both** track tables:
the Tracks tab and Now Playing alike. Both choices are stored in the session
file, so they survive a restart; sessions written by older kkmp fall back to
the default four columns and no grouping.

### Radio

`:add-url http://host/stream [NAME]` (or `:radio …`) adds an internet radio
station; `:add-file LIST.m3u` loads a station list, and a folder scan
(`:add FOLDER`) picks up `.m3u` files it finds, resolving their relative
paths against the list's own directory. Stations are ordinary playlist
entries: the name you give them is theirs for good. What the stream says is
playing — its Icecast/Shoutcast metadata — shows up in **Now Playing** next
to a `● LIVE` badge, and never in the list.

A station also states what it broadcasts, in the response headers, and those
numbers ride beside the song where a file's measured ones ride: `44.1kHz
192kbps stereo`. They are the station's own configuration rather than a
measurement of the bytes played, and plenty of stations state nothing at all
— then there is simply nothing to show. A file's detail is measured, a
station's is told, and kkmp never fills in what a station did not say.

Both `http://` and `https://` work: kkmp carries its own TLS stack (rustls)
and checks certificates against the bundled Mozilla roots, so an `https://`
station is carried in full - and one whose certificate does not verify is
reported, never silently downgraded to plain HTTP. A live stream cannot be
seeked, and the app says so instead of pretending. A station that stops
sending audio stops playback and names itself in the status line - press play
to reconnect; it never silently skips to the next track.

## Commands

Press `:` to open the command line (`:help` lists everything). The common ones:

```
:add FOLDER          scan a folder and add its audio files
:add-url URL [NAME]  add an internet radio station (http:// or https://)
:add-file LIST.m3u   add stations (and files) from an M3U list
:save / :save-as N   write the playlist (optionally under a new name)
:new N / :open N     create / load a playlist
:play :pause :next :prev :restart
:seek 90 | :seek -30 | :seek 1:30
:vol 40 · :mute · :shuffle on|off · :repeat off|all|one
:remove [n] · :up · :down · :sort · :clear
:group artist|album|year|off   group the track list into sections
:add-to NAME         add the selected track to another playlist
:paths on|off        show file names instead of tags
:quit [--force]
```

### External control (Linux)

kkmp exposes MPRIS2 over D-Bus, so media keys, `playerctl` and desktop
widgets see and control playback: play/pause, next/previous, seek and
volume, with live metadata and position. Without a session bus (bare tty,
CI) it stays off and nothing changes.

## How the tabs work

- **Playlists** — your saved playlists.
- **Tracks** — the playlist you're working on: filter, reorder, remove, add.
  `enter` plays a track and adopts that playlist for playback.
- **Now Playing** — always the playlist that is actually playing, no matter
  what the Tracks tab is showing. Grouped by the same choice as the Tracks
  tab (flat while grouping is off).

Both track tables share the column set and the grouping from the header menu,
and the flexible columns (title, artist, album) widen to fill the space when
one is hidden.

Playlists live in the platform config folder — `~/.config/kkmp/playlists/*.json`
on Linux/macOS, `%APPDATA%\kkmp\playlists` on Windows — plain, editable JSON.

**Autosave** — once a playlist exists on disk, every edit persists right away:
removing, moving, sorting, clearing and copying tracks into it all write the
file immediately, and the in-memory list (and Now Playing) always matches it.
The unsaved marker only remains for a fresh scan that has no file yet — name
it with `:save` / `w` / `--new` and it joins the autosaved world. There is no
undo: an edit is permanent once made.
Use `--config <dir>` for separate libraries.

## Development

```bash
./scripts/check.sh              # fmt + clippy + tests (headless)
./scripts/check.sh --real-audio # ...on a real sound card
./scripts/check.sh --with-pty   # ...plus the real TUI driven in a real pty
```

CI runs exactly these scripts, so a green local run means a green CI run.

## License

MIT
