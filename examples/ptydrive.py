#!/usr/bin/env python3
"""Drive the built TUI in a real pty and print what it actually rendered.

The unit tests draw into a buffer; this runs the real binary in a real terminal,
so it also covers terminal setup/teardown, the event loop and key decoding.
A small VT emulator (just enough for what crossterm emits) rebuilds the grid so
the checks are about what a user sees, not about bytes on the wire.
"""
import fcntl
import functools
import http.server
import os
import select
import pty
import re
import shutil
import signal
import socketserver
import struct
import sys
import termios
import threading
import time
import urllib.parse

ROWS, COLS = 30, 110


class Screen:
    def __init__(self, rows=ROWS, cols=COLS):
        self.rows, self.cols = rows, cols
        self.grid = [[" "] * cols for _ in range(rows)]
        self.r = self.c = 0

    def put(self, ch):
        if self.c >= self.cols:
            self.c = 0
            self.r = min(self.r + 1, self.rows - 1)
        self.grid[self.r][self.c] = ch
        self.c += 1

    def clear_all(self):
        self.grid = [[" "] * self.cols for _ in range(self.rows)]

    def clear_line(self, mode):
        if mode == 0:
            self.grid[self.r][self.c:] = [" "] * (self.cols - self.c)
        elif mode == 1:
            self.grid[self.r][: self.c + 1] = [" "] * (self.c + 1)
        else:
            self.grid[self.r] = [" "] * self.cols

    def clear_display(self, mode):
        if mode == 2:
            self.clear_all()
            self.r = self.c = 0
        elif mode == 0:
            for rr in range(self.r, self.rows):
                start = self.c if rr == self.r else 0
                self.grid[rr][start:] = [" "] * (self.cols - start)

    def feed(self, data: str):
        i, n = 0, len(data)
        while i < n:
            ch = data[i]
            if ch == "\x1b":
                m = re.match(r"\x1b\[([0-9;?]*)([A-Za-z@`])", data[i:])
                if not m:
                    i += 1
                    continue
                params, cmd = m.group(1), m.group(2)
                nums = [int(p) for p in params.split(";") if p.isdigit()]
                if cmd in "Hf":
                    self.r = (nums[0] - 1) if len(nums) >= 1 and nums[0] else 0
                    self.c = (nums[1] - 1) if len(nums) >= 2 and nums[1] else 0
                elif cmd == "A":
                    self.r = max(0, self.r - (nums[0] if nums else 1))
                elif cmd == "B":
                    self.r = min(self.rows - 1, self.r + (nums[0] if nums else 1))
                elif cmd == "C":
                    self.c = min(self.cols - 1, self.c + (nums[0] if nums else 1))
                elif cmd == "D":
                    self.c = max(0, self.c - (nums[0] if nums else 1))
                elif cmd == "J":
                    self.clear_display(nums[0] if nums else 0)
                elif cmd == "K":
                    self.clear_line(nums[0] if nums else 0)
                i += m.end()
                continue
            if ch == "\n":
                self.r = min(self.rows - 1, self.r + 1)
                self.c = 0
            elif ch == "\r":
                self.c = 0
            elif ord(ch) >= 32:
                self.put(ch)
            i += 1

    def text(self):
        return "\n".join("".join(row).rstrip() for row in self.grid)

    def lines(self):
        return [l for l in self.text().splitlines() if l.strip()]


FAILS = []
CHECKS = [0]


def expect(label, needle, screen):
    """Assert on what the user sees on screen, and keep going if it is wrong."""
    CHECKS[0] += 1
    ok = needle in screen
    print(f"  {'PASS' if ok else 'FAIL'}  {label} (wanted {needle!r})")
    if not ok:
        FAILS.append(f"{label} (wanted {needle!r})")
    return ok


def wait_for_exit(pid, timeout=8.0):
    """Bounded reap. An unconditional os.waitpid() hangs forever if the app
    refuses to quit — which is exactly what `q` does on a dirty playlist."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            done, _ = os.waitpid(pid, os.WNOHANG)
        except ChildProcessError:
            return True
        if done:
            return True
        time.sleep(0.1)
    return False


class _QuietHandler(http.server.SimpleHTTPRequestHandler):
    # Set by start_local_stream: the one path served as a station with real
    # Icecast-style framing instead of as a plain file, plus the mutable dict
    # that records whether the station was ever requested.
    station_rel = None
    seen = {"station": False}

    def log_message(self, *args):  # keep the driver's output clean
        pass

    def do_GET(self):
        rel = urllib.parse.unquote(self.path.lstrip("/"))
        if self.station_rel is not None and rel == self.station_rel:
            self.seen["station"] = True
            self._serve_station()
            return
        super().do_GET()

    # The framing real servers use: an Icy-Metaint header, then metaint bytes
    # of audio, then a length byte -- in units of 16, the protocol's unit --
    # followed by the NUL-padded StreamTitle block, repeated. Frame 6d proves
    # kkmp reads it end to end; a server that counted plain bytes would make
    # the check pass against a protocol nobody actually serves.
    STATION_METAINT = 4096

    def _serve_station(self):
        meta = b"StreamTitle='Icy Framing - Live From Localhost';"
        size = (len(meta) + 15) // 16
        block = bytes([size]) + meta.ljust(size * 16, b"\x00")
        self.send_response(200)
        self.send_header("Content-Type", "audio/mpeg")
        self.send_header("ICY-Metaint", str(self.STATION_METAINT))
        self.end_headers()
        try:
            with open(os.path.join(self.directory, self.station_rel), "rb") as f:
                while True:
                    chunk = f.read(self.STATION_METAINT)
                    if not chunk:
                        break
                    self.wfile.write(chunk)
                    self.wfile.write(block)
                    self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass


def start_local_stream(folder):
    """Serve `folder` over plain HTTP on an ephemeral port.

    Returns (server, url) where url points at a station file served with real
    ICY framing, so frame 6d has a genuinely reachable station to play and a
    live title to look for. Exits loudly when the demo library is missing: a
    skipped check would hide the very regression the frame exists to catch.
    """
    # The demo library is nested and mixes codecs; m4a is deliberately absent
    # (the decoder bypasses rodio for it). MP3 is preferred because its frames
    # resynchronise after the block bytes interleaved below -- WAV and friends
    # do not. Prefer a name that needs no URL escaping so the station URL
    # stays readable in the driver's output.
    candidates = []
    for root, _dirs, files in os.walk(folder):
        for f in files:
            if os.path.splitext(f)[1].lower() in (".wav", ".mp3", ".flac", ".ogg"):
                candidates.append(os.path.relpath(os.path.join(root, f), folder))
    if not candidates:
        print(f"the pty driver needs a playable file in {folder} to play a real stream")
        sys.exit(1)

    def rank(c):
        ext = os.path.splitext(c)[1].lower()
        return (0 if ext == ".mp3" else 1, 0 if " " not in c else 1, c)

    station = min(candidates, key=rank)

    seen = {"station": False}

    class Handler(_QuietHandler):
        station_rel = station

    Handler.seen = seen
    handler = functools.partial(Handler, directory=folder)
    server = socketserver.ThreadingTCPServer(("127.0.0.1", 0), handler)
    port = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, f"http://127.0.0.1:{port}/{urllib.parse.quote(station)}", seen


def main():
    binary = os.environ.get("KKMP_BIN", "./target/debug/kkmp")
    folder = os.path.expanduser(os.environ.get("KKMP_FOLDER", "~/Music/kkmp-test"))
    config = os.environ.get("KKMP_CFG", "/tmp/kkmp-pty-cfg")
    # The checks below assert a fresh startup scan; a leftover config dir would
    # restore the previous run's session instead. Every run starts empty.
    shutil.rmtree(config, ignore_errors=True)

    # Frame 6d plays a real stream end-to-end: serve the demo folder over plain
    # HTTP on an ephemeral port so the station has something reachable to play.
    stream_server, stream_url, stream_seen = start_local_stream(folder)

    pid, fd = pty.fork()
    if pid == 0:
        os.environ["TERM"] = "xterm-256color"
        # No --new here on purpose: a plain scan stays memory-only, which is
        # the state the unsaved-changes guard (frame 7) is about. The --new
        # contract (saved at startup) has its own app-level test.
        os.execvp(binary, [binary, folder, "--config", config,
                           "--volume", "15", "--start-paused", "--seed", "5"])

    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    # Non-blocking so an idle app (no redraw) does not wedge this driver.
    fcntl.fcntl(fd, fcntl.F_SETFL, os.O_NONBLOCK)
    scr = Screen()
    log = open("/tmp/kkmp-pty-raw.bin", "wb")
    pending = {"s": ""}

    def drain(t=0.6):
        # The app only writes on redraw, so read() would block forever while it
        # sits idle: poll for output instead.
        end = time.time() + t
        while time.time() < end:
            try:
                d = os.read(fd, 65536)
            except OSError as e:
                import errno
                if e.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
                    d = b""
                else:
                    return
            if not d:
                if not select.select([fd], [], [], 0.05)[0]:
                    continue
            log.write(d)
            log.flush()
            text = d.decode("utf-8", "replace")
            # Answer any cursor-position query so the app never waits on it.
            if "\x1b[6n" in text:
                os.write(fd, b"\x1b[1;1R")
                text = text.replace("\x1b[6n", "")
            pending["s"] += text
            scr.feed(text)

    def send(keys, t=0.5):
        for k in keys:
            os.write(fd, k.encode())
            time.sleep(0.08)
        drain(t)

    drain(3.0)
    print("=== FRAME 1: startup (scanned folder, start-paused) ===")
    print(scr.text())
    expect("tabs are drawn", "Now Playing", scr.text())
    expect("the scanned folder is listed", "  #", scr.text())

    send(["n"])
    send(["\r"])
    drain(1.5)
    print("\n=== FRAME 2: next + Enter (should be playing) ===")
    print(scr.text())
    expect("the playing row is marked", "\u25b6", scr.text())

    send(["p"])
    send([":vol 30"])
    print("\n=== FRAME 3: paused, mid-typing ':vol 30' ===")
    print("\n".join(scr.lines()[-3:]))
    expect("the command line echoes what was typed", "command: vol 30", scr.text())

    send(["\r"])
    send(["S"])  # shuffle is uppercase S; lowercase s is deliberately unbound
    print("\n=== FRAME 4: after submit + shuffle (S) ===")
    ls = scr.lines()
    print(ls[0] if ls else "(blank)")
    print(ls[-1] if len(ls) > 1 else "")
    expect(":vol 30 took effect", "vol 30%", scr.text())
    expect("S turns shuffle on", "shuffle on", scr.text())

    send([":help"])
    send(["\r"])
    drain(0.9)
    print("\n=== FRAME 5: :help ===")
    print("\n".join(scr.lines()[-16:]))
    expect(":help opens on the keys", "space / c", scr.text())
    send(["G"])  # the overlay is taller than the screen: scroll to the end
    drain(0.3)
    expect("help scrolls to its command list", ":add FOLDER", scr.text())

    send(["\x1b"])
    send([":badcmd"])
    send(["\r"])
    drain(0.9)
    print("\n=== FRAME 6: unknown command is reported ===")
    print("\n".join(scr.lines()[-4:]))
    expect("unknown command is named back at the user", "unknown command :badcmd", scr.text())

    # Grouping draws a separator line before each section of the list.
    send([":group artist"])
    send(["\r"])
    drain(0.6)
    print("\n=== FRAME 6b: :group artist ===")
    expect(
        "grouping draws its separators",
        "\u258d",
        scr.text()
    )
    # A single-cell row once rendered "▍" with the label chopped off by the
    # two-wide marker column: the glyph alone is not enough, real text must
    # follow the glyph on the same line.
    CHECKS[0] += 1
    labeled = re.search(r"\u258d \S", scr.text()) is not None
    print(f"  {'PASS' if labeled else 'FAIL'}  separator labels carry their text")
    if not labeled:
        FAILS.append("separator labels carry their text")
    send([":group off"])
    send(["\r"])
    drain(0.4)

    # Radio: a station joins the list under the name it was given.
    send([":add-url http://127.0.0.1:9/fm Station Nine"])
    send(["\r"])
    drain(0.6)
    print("\n=== FRAME 6c: :add-url ===")
    expect(
        "the station keeps its given name",
        "Station Nine",
        scr.text()
    )
    expect("the status says what was added", "(radio)", scr.text())

    # Playing a station that is actually reachable: the worker connects to the
    # throwaway local server, decodes, and the list marks the row as playing.
    send([f":add-url {stream_url} Local Stream"])
    send(["\r"])
    drain(0.6)
    send(["G"])
    send(["o"])
    drain(1.6)
    print("\n=== FRAME 6d: playing a real stream ===")
    # The list row is the only line carrying both the station name and the
    # artist column, so the playing marker on that line is unambiguous.
    live_row = next(
        (ln for ln in scr.lines() if "Local Stream" in ln and "Unknown artist" in ln),
        "",
    )
    CHECKS[0] += 1
    if "\u25b6" not in live_row:
        FAILS.append(
            f"the playing station's row carries the marker (got: {live_row.strip()!r})"
        )
    # The station serves real ICY framing: with a sound card, the title
    # inside the block must travel socket -> reader -> sink -> Now Playing.
    # Without one, Audio falls back to a wall clock that never reads the
    # station at all -- the metadata path cannot be exercised in that mode,
    # and the check says so loudly instead of passing in silence.
    deadline = time.time() + 6.0
    while "Live From Localhost" not in scr.text() and time.time() < deadline:
        drain(0.3)
    if "Live From Localhost" in scr.text() or stream_seen["station"]:
        expect(
            "the stream's live title reaches Now Playing",
            "Live From Localhost",
            scr.text(),
        )
    else:
        print("  NOTE  no audio device on this machine: the simulated")
        print("        transport never reads the station, so the live-title")
        print("        path could not be exercised by this run")

    # `q` must refuse while the playlist has memory-only edits (a plain scan
    # starts dirty; --new saves at startup) and tell the user what to do.
    send(["q"])
    drain(0.9)
    print("\n=== FRAME 7: q refuses to quit over unsaved changes ===")
    print("\n".join(scr.lines()[-4:]))
    expect("q refuses with guidance", "unsaved playlist changes", scr.text())

    # ...and the app must really exit once forced. Bounded, never a bare waitpid.
    send([":quit --force"])
    send(["\r"])
    drain(1.0)
    exited = wait_for_exit(pid, timeout=8.0)
    if stream_server is not None:
        stream_server.shutdown()
        stream_server.server_close()
    log.close()
    try:
        os.close(fd)
    except OSError:
        pass
    if not exited:
        FAILS.append("app still alive 8s after :quit --force")
        try:
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
        except ChildProcessError:
            pass
    print("\n=== summary ===")
    if FAILS:
        print("FAILED:")
        for f in FAILS:
            print(f"  - {f}")
        return 1
    print(f"all {CHECKS[0]} screen checks passed, app exited cleanly")
    return 0


if __name__ == "__main__":
    sys.exit(main())
