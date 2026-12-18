#!/usr/bin/env bash
# One entry point for every check kkmp has. CI runs exactly this script, so a
# green local run and a green CI run mean the same thing.
#
#   ./scripts/check.sh                 # fmt + clippy + the headless test suite
#   ./scripts/check.sh --real-audio    # ...on a real sound card, incl. the ignored test
#   ./scripts/check.sh --with-pty      # ...plus the real-TUI-in-a-real-pty driver (needs ffmpeg)
#   ./scripts/check.sh --pty-only      # just the pty driver (what CI runs as step 2)
#
# Anything you pass is a switch, not a cargo arg: cargo flags belong to cargo.
set -euo pipefail
cd "$(dirname "$0")/.."

WITH_PTY=0
PTY_ONLY=0
REAL_AUDIO=0
for arg in "$@"; do
  case "$arg" in
    --with-pty)   WITH_PTY=1 ;;
    --pty-only)   PTY_ONLY=1; WITH_PTY=1 ;;
    --real-audio) REAL_AUDIO=1 ;;
    -h|--help)    sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *)            echo "check.sh: unknown option '$arg' (try --help)" >&2; exit 2 ;;
  esac
done

if [ "$REAL_AUDIO" = 1 ]; then
  unset KKMP_NO_AUDIO || true
  echo "== audio: real device =="
else
  # No sound card, or a runner that has one we should not touch: Audio::open()
  # falls back to a wall-clock transport, which keeps the suite deterministic.
  export KKMP_NO_AUDIO=1
  echo "== audio: forced silent fallback (KKMP_NO_AUDIO=1) =="
fi

if [ "$PTY_ONLY" = 1 ]; then
  echo "== skipping 1/3..3/3 (--pty-only) =="
else
  echo "== 1/3 cargo fmt =="
  cargo fmt --check

  echo "== 2/3 cargo clippy -D warnings =="
  cargo clippy --release --all-targets -- -D warnings

  echo "== 3/3 cargo test =="
  if [ "$REAL_AUDIO" = 1 ]; then
    # --include-ignored is a libtest flag, so it goes after the separator.
    cargo test --release -- --include-ignored
  else
    cargo test --release
  fi
fi

if [ "$WITH_PTY" = 1 ]; then
  if ! command -v ffmpeg >/dev/null; then
    echo "the pty driver needs ffmpeg to build the demo library" >&2
    exit 1
  fi
  echo "== pty: the real TUI in a real pty =="
  cargo build --release
  demo="${KKMP_DEMO:-$HOME/Music/Demo}"
  [ -d "$demo" ] || ./scripts/make-demo-library.sh "$demo"
  # A leftover config dir restores the previous run's session, but frame 1 of
  # the driver asserts a fresh startup scan: every run starts empty.
  KKMP_CFG="${KKMP_CFG:-/tmp/kkmp-pty-check}"
  rm -rf "$KKMP_CFG"
  # The pty phase verifies the real environment, so it does not inherit the
  # test suite's forced-silent mode: with a sound card the stream frame can
  # prove the whole metadata path, and without one kkmp falls back to its
  # simulated transport and the driver says so loudly.
  KKMP_BIN="$PWD/target/release/kkmp" \
  KKMP_FOLDER="$demo" \
  KKMP_CFG="$KKMP_CFG" \
    env -u KKMP_NO_AUDIO python3 -u examples/ptydrive.py
fi

echo "== all checks passed =="
