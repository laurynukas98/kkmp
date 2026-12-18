#!/usr/bin/env bash
# Builds a small demo library so you can see kkmp's scanning, tag reading,
# buffering and error handling without pointing it at your real music.
#
# Needs ffmpeg. Writes to ~/Music/Demo by default:
#   ./scripts/make-demo-library.sh [target-dir]
set -euo pipefail

DEST="${1:-$HOME/Music/Demo}"

# rm -rf only ever targets the throwaway demo dir; a mistyped argument must
# not take out a real directory. (An empty argument cannot reach here: the
# ${1:-...} default above replaces it.)
case "$DEST" in
  "/"|"$HOME")
    echo "make-demo-library.sh: refusing to wipe '$DEST' (pass a target-dir)" >&2
    exit 1
    ;;
esac

command -v ffmpeg >/dev/null || { echo "ffmpeg is required to generate the demo tracks" >&2; exit 1; }

rm -rf "$DEST"
mkdir -p "$DEST/Plaid" "$DEST/Autechre" "$DEST/Unsorted"

# track(freq, seconds, title, artist, album, number, year, codec, out-path)
make_track() {
  local freq="$1" len="$2" title="$3" artist="$4" album="$5" num="$6" year="$7" kind="$8" out="$9"
  local codec ext
  case "$kind" in
    mp3)  codec="libmp3lame -q:a 5" ext=mp3 ;;
    m4a)  codec="aac -b:a 160k"     ext=m4a ;;
    flac) codec="flac"              ext=flac ;;
    ogg)  codec="libvorbis -q 5"    ext=ogg ;;
    *) echo "unknown kind $kind" >&2; return 1 ;;
  esac
  # ffmpeg will not create missing folders for us.
  mkdir -p "$(dirname "$out")"
  # A 0.3s fade in and a 1s fade out make the tracks easy to tell apart.
  ffmpeg -v error -f lavfi -i "sine=frequency=$freq:sample_rate=44100:duration=$len" \
    -af "afade=t=in:d=0.3,afade=t=out:st=$((len - 1)):d=1" \
    -c:a $codec -y \
    -metadata title="$title" -metadata artist="$artist" -metadata album="$album" \
    -metadata track="$num" -metadata date="$year" \
    "$out.$ext"
  printf '  %-12s %s\n' "$ext" "$out.$ext"
}

echo "generating $DEST"

# --- One artist, two albums, so sorting by album reads naturally -----------
make_track 261.63 22 "Cornerfish"     "Plaid" "Scifi Messages" 1 2021 mp3  "$DEST/Plaid/Scifi Messages/01"
make_track 293.66 19 "Chasingsnake"   "Plaid" "Scifi Messages" 2 2021 mp3  "$DEST/Plaid/Scifi Messages/02"
make_track 329.63 17 "Ghostyard"      "Plaid" "Scifi Messages" 3 2021 m4a  "$DEST/Plaid/Scifi Messages/03"
make_track 349.23 24 "Bane"           "Plaid" "Tired Sounds"    1 2023 flac "$DEST/Plaid/Tired Sounds/01"
make_track 392.00 20 "Monkey Bounce"  "Plaid" "Tired Sounds"    2 2023 ogg  "$DEST/Plaid/Tired Sounds/02"

# --- A second artist, mixed file types ------------------------------------
make_track 196.00 26 "Second Scene"   "Autechre" "elsequad"     1 2024 m4a  "$DEST/Autechre/elsequad/01"
make_track 220.00 18 "Second Last"    "Autechre" "elsequad"     2 2024 flac "$DEST/Autechre/elsequad/02"
make_track 246.94 21 "Gpr on 1-8"     "Autechre" "elsequad"     3 2024 ogg  "$DEST/Autechre/elsequad/03"

# --- Deliberate problems, to show how kkmp handles bad data ----------------
echo "generating the deliberately broken files"
# No tags at all: kkmp should fall back to the file name.
ffmpeg -v error -f lavfi -i "sine=frequency=174.6:sample_rate=44100:duration=16" \
  -af "afade=t=in:d=0.3,afade=t=out:st=15:d=1" -c:a libmp3lame -q:a 6 -y \
  "$DEST/Unsorted/a-file-nobody-named.mp3"
printf '  %-12s %s\n' "mp3" "$DEST/Unsorted/a-file-nobody-named.mp3  (untagged: the title falls back to the file name)"

# Not audio at all, and an empty file: both must be reported, not crash.
head -c 400 /dev/urandom > "$DEST/Unsorted/not-really-a-song.mp3"
: > "$DEST/Unsorted/empty.flac"
printf '  %-12s %s\n' "broken" "$DEST/Unsorted/not-really-a-song.mp3 (400 random bytes)"
printf '  %-12s %s\n' "empty"  "$DEST/Unsorted/empty.flac (0 bytes)"

echo
echo "done. $(find "$DEST" -type f | wc -l) files, $(du -sh "$DEST" | cut -f1)"
echo
echo "run it with:  kkmp --new demo"
