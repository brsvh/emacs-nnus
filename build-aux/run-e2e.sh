#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
#
# Run isolated Tier-1 (fast offline) or Tier-2 (full release) E2E suites.
# Never reads or modifies the caller's real $HOME or XDG directories.
# Tier-2 performs zero silent skips: missing required live services,
# display environments, or corpora fail immediately.
set -eu

MODE="tier1"
SRC_ROOT="."
BUILD_ROOT="."
BUDGET_SECS="${NNUS_E2E_TIER1_BUDGET_SECS:-60}"
CARGO_BIN="${CARGO:-cargo}"
EMACS_BIN="${EMACS:-emacs}"
TEXTUI_DIR="${TEXTUI_DIR:-}"

usage() {
  cat <<'EOF'
Usage: run-e2e.sh [--tier1|--tier2] [--srcdir DIR] [--builddir DIR]
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --tier1) MODE="tier1" ;;
    --tier2) MODE="tier2" ;;
    --srcdir)
      shift
      SRC_ROOT="${1:?missing --srcdir argument}"
      ;;
    --builddir)
      shift
      BUILD_ROOT="${1:?missing --builddir argument}"
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "run-e2e.sh: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
  shift
done

SRC_ABS="$(cd "$SRC_ROOT" && pwd)"
BUILD_ABS="$(cd "$BUILD_ROOT" && pwd)"
MANIFEST="$SRC_ABS/Cargo.toml"
TARGET_DIR="$BUILD_ABS/target"

SANDBOX="$(mktemp -d "${TMPDIR:-/tmp}/nnus-e2e.XXXXXX")"
trap 'rm -rf "$SANDBOX"' EXIT

ISO_HOME="$SANDBOX/home"
ISO_CFG="$SANDBOX/xdg_config"
ISO_DATA="$SANDBOX/xdg_data"
ISO_CACHE="$SANDBOX/xdg_cache"
ISO_STATE="$SANDBOX/xdg_state"
ISO_GNUPG="$SANDBOX/gnupg"
mkdir -p "$ISO_HOME" "$ISO_CFG" "$ISO_DATA" "$ISO_CACHE" "$ISO_STATE"
mkdir -p "$ISO_GNUPG"
chmod 700 "$ISO_GNUPG"

# Prefer an isolated tmpfs directory when XDG_RUNTIME_DIR is available.
if [ -n "${XDG_RUNTIME_DIR:-}" ] && [ -d "$XDG_RUNTIME_DIR" ]; then
  ISO_RUN="$(mktemp -d "$XDG_RUNTIME_DIR/nnus-e2e.XXXXXX")"
  trap 'rm -rf "$SANDBOX" "$ISO_RUN"' EXIT
else
  ISO_RUN="$SANDBOX/xdg_run"
  mkdir -p "$ISO_RUN"
fi
chmod 700 "$ISO_RUN"

resolve_bin() {
  name="$1"
  for cand in \
    "$TARGET_DIR/debug/$name" \
    "$TARGET_DIR/release/$name"; do
    if [ -x "$cand" ]; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  return 1
}

ensure_bins() {
  if ! NNUSD_BIN="$(resolve_bin nnusd)" ||
    ! NNUSCTL_BIN="$(resolve_bin nnusctl)"; then
    "$CARGO_BIN" build --manifest-path "$MANIFEST" \
      --target-dir "$TARGET_DIR" --locked --bin nnusd --bin nnusctl
    NNUSD_BIN="$(resolve_bin nnusd)"
    NNUSCTL_BIN="$(resolve_bin nnusctl)"
  fi
  export NNUSD_BIN NNUSCTL_BIN
}

find_textui() {
  if [ -n "$TEXTUI_DIR" ] && [ -d "$TEXTUI_DIR" ]; then
    printf '%s\n' "$TEXTUI_DIR"
    return 0
  fi
  if [ -d "/tmp/nnus-probe/textui" ]; then
    printf '%s\n' "/tmp/nnus-probe/textui"
    return 0
  fi
  return 1
}

find_dovecot_imap() {
  if [ -n "${NNUS_DOVECOT_IMAP:-}" ] && [ -x "$NNUS_DOVECOT_IMAP" ]; then
    printf '%s\n' "$NNUS_DOVECOT_IMAP"
    return 0
  fi
  if command -v doveadm >/dev/null 2>&1; then
    da="$(command -v doveadm)"
    cand="$(dirname "$(dirname "$da")")/libexec/dovecot/imap"
    if [ -x "$cand" ]; then
      printf '%s\n' "$cand"
      return 0
    fi
  fi
  for cand in /nix/store/*-dovecot-*/libexec/dovecot/imap; do
    if [ -x "$cand" ]; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  return 1
}

run_emacs_ert() {
  eb="$1"
  tx="$(find_textui || true)"
  echo "run-e2e: Emacs live-daemon ERT ($eb)"
  if [ -n "$tx" ]; then
    HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
      XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
      XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
      GNUPGHOME="$ISO_GNUPG" \
      "$eb" --batch -Q -L "$SRC_ABS/lisp" -L "$tx" \
      -l "$SRC_ABS/test/nnus/run-tests.el"
  else
    HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
      XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
      XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
      GNUPGHOME="$ISO_GNUPG" \
      "$eb" --batch -Q -L "$SRC_ABS/lisp" \
      -l "$SRC_ABS/test/nnus/run-tests.el"
  fi
}

run_frame_latency_for_emacs() {
  eb="$1"
  tx="$2"
  fb_dir="$SANDBOX/frame-$(basename "$eb")-$$"
  mkdir -p "$fb_dir"
  fb_db="$fb_dir/meta.sqlite"
  fb_sock="$fb_dir/nnusd.sock"
  fb_tsv="$fb_dir/seed.tsv"

  # Seed 500 synthetic articles for real frame scroll & command bench.
  awk 'BEGIN {
    fmt = "comp.frame.bench\t%d\tFrame Bench Subject %d\t"
    fmt = fmt "Alice <a@bench.test>\tThu, 01 Jan 2026 00:%02d:%02d +0000\t"
    fmt = fmt "<fb-%d@bench.test>\t%s\t240\t12\t"
    fmt = fmt "Xref: local comp.frame.bench:%d\n"
    for (i = 1; i <= 500; i++) {
      ref = (i > 1 && i % 5 != 1) ? sprintf("<fb-%d@bench.test>", i - 1) : ""
      printf fmt, i, i, int((i / 60) % 60), i % 60, i, ref, i
    }
  }' >"$fb_tsv"
  HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
    XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
    XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
    "$NNUSCTL_BIN" db import-tsv "$fb_tsv" \
    --server local-nntp --db "$fb_db" >/dev/null

  HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
    XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
    XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
    "$NNUSD_BIN" --foreground --socket "$fb_sock" --db "$fb_db" \
    >/dev/null 2>&1 &
  dpid=$!
  waited=0
  while [ ! -S "$fb_sock" ] && [ "$waited" -lt 200 ]; do
    sleep 0.02
    waited=$((waited + 1))
  done
  if [ ! -S "$fb_sock" ]; then
    kill "$dpid" 2>/dev/null || true
    echo "run-e2e: frame bench nnusd failed to bind $fb_sock" >&2
    exit 1
  fi

  # 1. Real PGTK/GUI frame (requires DISPLAY or WAYLAND_DISPLAY).
  if [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
    kill "$dpid" 2>/dev/null || true
    echo "run-e2e: Tier-2 requires DISPLAY or WAYLAND_DISPLAY" >&2
    exit 1
  fi
  echo "run-e2e: GUI frame render latency ($eb)"
  HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
    XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
    XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
    NNUS_FRAME_SOCK="$fb_sock" \
    NNUS_FRAME_BENCH_OUT="$fb_dir/gui.json" \
    "$eb" -Q -L "$SRC_ABS/lisp" -L "$tx" \
    -l "$SRC_ABS/build-aux/check-frame-latency.el"
  cat "$fb_dir/gui.json"

  # 2. Real TTY (-nw) frame inside a pseudo-terminal.
  if ! command -v script >/dev/null 2>&1; then
    kill "$dpid" 2>/dev/null || true
    echo "run-e2e: Tier-2 requires 'script' for TTY frame check" >&2
    exit 1
  fi
  echo "run-e2e: TTY (-nw) frame render latency ($eb)"
  tty_cmd="\"$eb\" -nw -Q -L \"$SRC_ABS/lisp\" -L \"$tx\""
  tty_cmd="$tty_cmd -l \"$SRC_ABS/build-aux/check-frame-latency.el\""
  HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
    XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
    XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
    TERM="xterm-256color" \
    NNUS_FRAME_SOCK="$fb_sock" \
    NNUS_FRAME_BENCH_OUT="$fb_dir/tty.json" \
    script -qec "$tty_cmd" /dev/null >/dev/null
  cat "$fb_dir/tty.json"

  kill "$dpid" 2>/dev/null || true
  wait "$dpid" 2>/dev/null || true
}

run_tier1() {
  t0="$(date +%s)"
  ensure_bins

  echo "run-e2e: [Tier-1] 1/4 Combinatorial config static & runtime matrix"
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-engine-tests --test config_combinatorial
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-ctl-tests --test cli_config_matrix
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-daemon-tests --test config_runtime_matrix

  echo "run-e2e: [Tier-1] 2/4 Daemon lifecycle, 4-protocol, search & crash E2E"
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-daemon-tests \
    --test ipc_runtime \
    --test maildir_e2e \
    --test feed_e2e \
    --test imap_e2e \
    --test writeback_e2e \
    --test search_tantivy

  echo "run-e2e: [Tier-1] 3/4 CLI offline & live-socket E2E"
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-ctl-tests \
    --test cli_env \
    --test cli_maildir \
    --test cli_feed \
    --test cli_imap \
    --test cli_writeback \
    --test cli_rpc

  echo "run-e2e: [Tier-1] 4/4 Isolated Emacs live-daemon E2E"
  run_emacs_ert "$EMACS_BIN"
  if [ -n "${EMACS_ALT:-}" ] && [ -x "$EMACS_ALT" ]; then
    run_emacs_ert "$EMACS_ALT"
  fi
  if [ -n "${NNUS_E2E_DIFF_CMD:-}" ]; then
    echo "run-e2e: [Tier-1] Behavioral differential hook"
    sh -c "$NNUS_E2E_DIFF_CMD"
  fi

  t1="$(date +%s)"
  elapsed=$((t1 - t0))
  echo "run-e2e: Tier-1 PASSED in ${elapsed}s (budget <= ${BUDGET_SECS}s)"
  if [ "$BUDGET_SECS" -gt 0 ] && [ "$elapsed" -gt "$BUDGET_SECS" ]; then
    echo "run-e2e: Tier-1 exceeded ${BUDGET_SECS}s budget (${elapsed}s)" >&2
    exit 1
  fi
}

run_tier2() {
  run_tier1

  echo "run-e2e: [Tier-2] 1/6 Full static, workspace, doc, and lint gates"
  sh "$SRC_ABS/build-aux/check-crate-dag.sh" "$SRC_ABS"
  sh "$SRC_ABS/build-aux/check-extra-dist.sh" "$SRC_ABS"
  sh "$SRC_ABS/build-aux/check-no-gnus.sh" \
    "$SRC_ABS/lisp" "$SRC_ABS/test/nnus" "$SRC_ABS/test/bench"
  tx="$(find_textui || true)"
  if [ -z "$tx" ]; then
    echo "run-e2e: Tier-2 requires TEXTUI_DIR (or /tmp/nnus-probe/textui)" >&2
    exit 1
  fi
  EMACS="$EMACS_BIN" TEXTUI_DIR="$tx" \
    sh "$SRC_ABS/build-aux/check-doc-sync.sh" "$SRC_ABS"
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    --workspace --exclude nnus-bench
  "$CARGO_BIN" clippy --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    --workspace --all-targets -- -D warnings
  CARGO="$CARGO_BIN" \
    sh "$SRC_ABS/build-aux/check-rustdoc.sh" "$SRC_ABS" "$TARGET_DIR"

  echo "run-e2e: [Tier-2] 2/6 Local read-only INN (127.0.0.1:1119) gate"
  probe_el='(delete-process (open-network-stream "p" nil "127.0.0.1" 1119))'
  if ! "$EMACS_BIN" --batch -Q --eval "$probe_el" >/dev/null 2>&1; then
    echo "run-e2e: Tier-2 FAILED: 127.0.0.1:1119 unreachable" >&2
    exit 1
  fi
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked --release \
    -p nnus-engine-tests --test nntp_overview --test nntp_bodies \
    -- --ignored --nocapture

  echo "run-e2e: [Tier-2] 3/6 Rootless Dovecot IMAP live gate"
  dovecot_imap="$(find_dovecot_imap || true)"
  if [ -z "$dovecot_imap" ]; then
    echo "run-e2e: Tier-2 FAILED: Dovecot imap binary not found" >&2
    exit 1
  fi
  echo "run-e2e: using Dovecot IMAP at $dovecot_imap"
  NNUS_DOVECOT_IMAP="$dovecot_imap" \
    "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked --release \
    -p nnus-engine-tests --test imap_dovecot_live \
    -- --ignored --nocapture

  echo "run-e2e: [Tier-2] 4/6 Real Emacs PGTK GUI & TTY frame render gate"
  run_frame_latency_for_emacs "$EMACS_BIN" "$tx"
  if [ -n "${EMACS_ALT:-}" ] && [ -x "$EMACS_ALT" ]; then
    run_frame_latency_for_emacs "$EMACS_ALT" "$tx"
  fi

  echo "run-e2e: [Tier-2] 5/6 Large-corpus benchmark ratchet gate"
  corpus_dir="${NNUS_BENCH_CORPUS:-/tmp/nnus-probe/data}"
  if [ ! -d "$corpus_dir" ]; then
    echo "run-e2e: Tier-2 FAILED: corpus '$corpus_dir' missing" >&2
    exit 1
  fi
  if [ -n "${NNUS_E2E_BENCH_CMD:-}" ]; then
    NNUS_BENCH_CORPUS="$corpus_dir" sh -c "$NNUS_E2E_BENCH_CMD"
  else
    mkdir -p "$BUILD_ABS/bench-results"
    NNUS_BENCH_CORPUS="$corpus_dir" \
      NNUS_BENCH_OUT="$BUILD_ABS/bench-results/rust-tier2.json" \
      "$CARGO_BIN" bench --manifest-path "$MANIFEST" \
      --target-dir "$TARGET_DIR" --locked -p nnus-bench --bench thread
    NNUS_BENCH_OUT="$BUILD_ABS/bench-results/elisp-tier2.json" \
      HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
      XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
      XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
      "$EMACS_BIN" --batch -Q -L "$SRC_ABS/lisp" -L "$tx" \
      -l "$SRC_ABS/test/bench/nnus-bench.el"
  fi

  echo "run-e2e: [Tier-2] 6/6 Out-of-tree VPATH distcheck"
  vbuild="$SANDBOX/vpath-build"
  mkdir -p "$vbuild"
  if [ ! -x "$SRC_ABS/configure" ]; then
    (cd "$SRC_ABS" && ./autogen.sh)
  fi
  cfg_args="--with-textui=$tx"
  # shellcheck disable=SC2086
  (cd "$vbuild" &&
    "$SRC_ABS/configure" $cfg_args &&
    make info html &&
    make distcheck DVIS= DISTCHECK_CONFIGURE_FLAGS="$cfg_args")

  echo "run-e2e: Tier-2 FULL RELEASE GATE PASSED"
}

case "$MODE" in
  tier1) run_tier1 ;;
  tier2) run_tier2 ;;
esac
