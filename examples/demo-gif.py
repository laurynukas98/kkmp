#!/usr/bin/env python3
"""Record a demo GIF of the real TUI.

Runs the built binary in a real pty, drives a scripted key sequence, rebuilds
the terminal grid with pyte (a real VT emulator, so colours and the cursor are
faithful), renders each distinct screen with Pillow and assembles a GIF with
ffmpeg (palette-optimised, small).

Playback uses the real sound device when one exists (a host without one falls
back to the simulated transport automatically, which also animates fine).
Set KKMP_NO_AUDIO=1 to force the silent path deliberately.

Usage:
    cargo build --release
    KKMP_BIN=./target/release/kkmp python3 examples/demo-gif.py
    # -> assets/demo.gif
"""
import errno
import fcntl
import os
import pty
import signal
import struct
import subprocess
import sys
import termios
import time

import pyte
from PIL import Image, ImageDraw, ImageFont

ROWS, COLS = 30, 100
CELL_W, CELL_H, PAD = 10, 20, 12
# Every scripted hold is multiplied by this, so the finished gif reads at a
# pace a viewer can follow in the README without pausing it.
PACE = 1.25
# First candidate must cover the glyphs the TUI uses: \u{25b6} \u{23f8} \u{25a0} …
# (Adwaita Mono does; Noto Sans Mono renders the pause glyph as tofu).
FONT_CANDIDATES = [
    "/usr/share/fonts/adwaita-mono-fonts/AdwaitaMono-Regular.ttf",
    "/usr/share/fonts/google-noto/NotoSansMono-Regular.ttf",
    "/usr/share/fonts/google-noto-vf/NotoSansMono[wght].ttf",
    "/usr/share/fonts/dejavu-sans-fonts/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    # FreeMono is the fallback on hosts without the ones above, and it is
    # one of the few monospace faces that carries the pause glyph too.
    "/usr/share/fonts/truetype/freefont/FreeMono.ttf",
]
# pyte style name -> RGB. pyte lowercases SGR names ("green", "brightblack");
# catppuccin-mocha-ish values, matching the terminal the GIFs were authored in.
COLORS = {
    "reset": (205, 214, 244),
    "black": (88, 91, 112),
    "brightblack": (108, 112, 134),
    "red": (243, 139, 168),
    "brightred": (243, 139, 168),
    "green": (166, 227, 161),
    "brightgreen": (166, 227, 161),
    "yellow": (249, 226, 175),
    "brightyellow": (249, 226, 175),
    "blue": (137, 180, 250),
    "brightblue": (137, 180, 250),
    "magenta": (245, 194, 231),
    "brightmagenta": (245, 194, 231),
    "cyan": (148, 226, 213),
    "brightcyan": (148, 226, 213),
    "white": (166, 173, 200),
    "brightwhite": (186, 194, 222),
}


def resolve_color(v, default):
    """pyte color value -> RGB. Truecolor arrives as a '#rrggbb'-style hex
    string (the cover backdrop uses Color::Rgb); named ANSI colors as names."""
    if v is None or v == "default":
        return default
    if isinstance(v, str) and len(v) == 6:
        try:
            return tuple(int(v[i:i + 2], 16) for i in (0, 2, 4))
        except ValueError:
            return default
    return COLORS.get(str(v).lower(), default)


def find_font():
    for path in FONT_CANDIDATES:
        if os.path.exists(path):
            return path
    sys.exit("no monospace TTF found; tried: " + ", ".join(FONT_CANDIDATES))


def render(screen, font):
    """One terminal grid -> PIL image."""
    img = Image.new("RGB", (PAD * 2 + COLS * CELL_W, PAD * 2 + ROWS * CELL_H),
                    (17, 17, 27))
    d = ImageDraw.Draw(img)
    for y in range(ROWS):
        line = screen.buffer[y]
        for x in range(COLS):
            ch = line[x].data
            if ch == " " or not ch:
                continue
            st = line[x]
            fg = resolve_color(st.fg, COLORS["reset"])
            if st.reverse:
                fg, bg = resolve_color(st.bg, (17, 17, 27)), fg
            else:
                bg = resolve_color(st.bg, (17, 17, 27))
            px, py = PAD + x * CELL_W, PAD + y * CELL_H
            if bg != (17, 17, 27):
                d.rectangle([px - 1, py - 1, px + CELL_W, py + CELL_H], fill=bg)
            d.text((px, py), ch, font=font, fill=fg)
            if st.bold:
                # cheap bold: redraw offset by one pixel
                d.text((px + 1, py), ch, font=font, fill=fg)
    return img


class Recorder:
    def __init__(self, binary, folder, config):
        self.frames = []          # rendered PIL images
        self.seen = set()         # text hashes of frames already captured
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.environ["TERM"] = "xterm-256color"
            # KKMP_NO_AUDIO, if set, is inherited: silent transport, animated bar.
            os.execvp(binary, [binary, folder, "--config", config,
                               "--new", "Demo", "--start-paused", "--seed", "7",
                               "--volume", "25"])
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ,
                    struct.pack("HHHH", ROWS, COLS, 0, 0))
        fcntl.fcntl(self.fd, fcntl.F_SETFL, os.O_NONBLOCK)
        self.screen = pyte.Screen(COLS, ROWS)
        self.stream = pyte.ByteStream(self.screen)
        self.dir = "/tmp/kkmp-demo-gif"
        os.makedirs(self.dir, exist_ok=True)

    def capture(self):
        key = self.screen.cursor
        buf = "\n".join("".join(c.data for c in row.values()) for row in self.screen.buffer.values())
        key = (key, buf)
        if key in self.seen:
            return
        self.seen.add(key)
        font = render.font
        self.frames.append(render(self.screen, font))

    def pump(self, seconds):
        """Read pty output for `seconds`, capturing a frame only once the
        output has settled. Capturing right after a read catches half-applied
        redraws (a big repaint arrives over several 64 KiB reads) - in the
        GIF those showed as the backdrop 'reloading' and the progress bar
        losing chunks it never loses live. The app repaints on a ~120 ms
        frame budget, so 80 ms of silence reliably separates one complete
        repaint from the next."""
        end = time.time() + seconds
        last_byte = None
        while time.time() < end:
            try:
                d = os.read(self.fd, 65536)
            except OSError as e:
                if e.errno not in (errno.EAGAIN, errno.EWOULDBLOCK):
                    break
                d = b""
            if d:
                self.stream.feed(d)
                last_byte = time.time()
            elif last_byte is not None and time.time() - last_byte >= 0.08:
                self.capture()
                last_byte = None
            time.sleep(0.01)
        if last_byte is not None:
            self.capture()

    def send(self, keys, hold=0.5):
        for k in keys:
            os.write(self.fd, k.encode())
            time.sleep(0.06)
        # PACE stretches every hold so the finished gif reads slowly enough
        # to follow in the README without pausing it.
        self.pump(hold * PACE)

    def close(self):
        try:
            os.kill(self.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        try:
            os.waitpid(self.pid, 0)
        except ChildProcessError:
            pass
        os.close(self.fd)


def main():
    binary = os.environ.get("KKMP_BIN", "./target/release/kkmp")
    folder = os.path.expanduser(os.environ.get("KKMP_FOLDER", "~/Music/Demo"))
    config = os.environ.get("KKMP_CFG", "/tmp/kkmpdemo")
    # Optional filter to type into the Tracks tab; libraries differ.
    demo_filter = os.environ.get("KKMP_FILTER", "")
    out = os.path.join(os.path.dirname(__file__), "..", "assets", "demo.gif")
    out = os.path.abspath(out)
    if not os.path.exists(binary):
        sys.exit(f"{binary} missing — run: cargo build --release")
    os.path.isdir(config) or os.makedirs(config)

    render.font = ImageFont.truetype(find_font(), 17)
    rec = Recorder(binary, folder, config)
    try:
        # With a live device there is no popup at all; on a headless box the
        # startup error popup auto-clears after 8 s — and a large zip needs a
        # few seconds to scan. Give it time to go.
        rec.pump(12.0)

        rec.send([" "], hold=0.5)   # play
        # Let the position bar advance for a while before the choreography.
        rec.pump(9.0)

        rec.send(["2"], hold=0.8)   # Tracks tab (cover backdrop)
        rec.send(["v"], hold=0.8)   # hide the backdrop
        rec.send(["v"], hold=1.2)   # ...and bring it back
        if demo_filter:
            rec.send(["/" + demo_filter], hold=0.8)
            rec.send(["\r"], hold=1.2)
            rec.send(["\x1b"], hold=0.8)
        rec.send(["3"], hold=0.8)   # Now Playing
        rec.send(["?"], hold=2.0)   # key overlay
        rec.send(["?"], hold=0.6)   # dismiss
        rec.send(["2"], hold=0.8)   # Tracks again
        rec.send(["j"], hold=0.4)   # pick another track
        rec.send(["m"], hold=1.4)   # track context menu (remove / add to)
        rec.send(["j"], hold=1.0)   # highlight "Add to playlist  >"
        rec.send(["\x1b"], hold=0.8)  # Esc closes it
    finally:
        rec.close()

    os.makedirs(os.path.dirname(out), exist_ok=True)
    # ffmpeg wants a uniform frame rate; hold each distinct frame 0.4 s.
    for i, img in enumerate(rec.frames):
        img.save(f"{rec.dir}/f{i:04d}.png")
    subprocess.run([
        "ffmpeg", "-y", "-loglevel", "error",
        "-framerate", "2.0", "-i", f"{rec.dir}/f%04d.png",
        # 236 colours (GIF89a's practical max): the dimmed cover art has
        # hundreds of distinct RGBs and 64 banded it into mush versus what
        # the terminal shows.
        "-vf", "split[s0][s1];[s0]palettegen=max_colors=236[p];"
               "[s1][p]paletteuse=dither=bayer:bayer_scale=3",
        "-loop", "0", out,
    ], check=True)
    size = os.path.getsize(out) / 1e6
    print(f"{len(rec.frames)} distinct frames -> {out} ({size:.2f} MB)")
    if size > 4:
        sys.exit("GIF is over 4 MB; shorten the key script or shrink the grid")


if __name__ == "__main__":
    sys.exit(main())
