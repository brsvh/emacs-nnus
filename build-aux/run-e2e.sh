#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
#
# Run isolated Tier-1 (fast offline) or Tier-2 (full release) E2E suites.
# Never reads or modifies the caller's real $HOME or XDG directories.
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

run_tier1() {
  t0="$(date +%s)"
  ensure_bins

  echo "run-e2e: [Tier-1] 1/4 Combinatorial config matrix (67+ cases)"
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-engine-tests --test config_combinatorial
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-ctl-tests --test cli_config_matrix

  echo "run-e2e: [Tier-1] 2/4 Daemon lifecycle, 4-protocol & crash E2E"
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-daemon-tests \
    --test ipc_runtime \
    --test maildir_e2e \
    --test feed_e2e \
    --test imap_e2e \
    --test writeback_e2e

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

  echo "run-e2e: [Tier-2] 1/4 Full static, workspace, doc, and lint gates"
  sh "$SRC_ABS/build-aux/check-crate-dag.sh" "$SRC_ABS"
  sh "$SRC_ABS/build-aux/check-extra-dist.sh" "$SRC_ABS"
  sh "$SRC_ABS/build-aux/check-no-gnus.sh" \
    "$SRC_ABS/lisp" "$SRC_ABS/test/nnus" "$SRC_ABS/test/bench"
  tx="$(find_textui || true)"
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

  echo "run-e2e: [Tier-2] 2/4 Local read-only INN (127.0.0.1:1119) gate"
  if command -v python3 >/dev/null 2>&1 &&
    python3 -c '
import socket
s = socket.create_connection(("127.0.0.1", 1119), 1)
s.close()
' 2>/dev/null; then
    "$CARGO_BIN" test --manifest-path "$MANIFEST" \
      --target-dir "$TARGET_DIR" --locked --release \
      -p nnus-engine-tests --test nntp_overview --test nntp_bodies \
      -- --ignored
  else
    echo "run-e2e: [Tier-2] skipping 127.0.0.1:1119 (not listening)"
  fi

  echo "run-e2e: [Tier-2] 3/4 Rootless Dovecot IMAP live gate"
  if [ -n "${NNUS_DOVECOT_IMAP:-}" ] ||
    command -v doveadm >/dev/null 2>&1; then
    "$CARGO_BIN" test --manifest-path "$MANIFEST" \
      --target-dir "$TARGET_DIR" --locked --release \
      -p nnus-engine-tests --test imap_dovecot_live \
      -- --ignored --nocapture
  else
    echo "run-e2e: [Tier-2] skipping imap_dovecot_live (no doveadm)"
  fi

  echo "run-e2e: [Tier-2] 4/4 Out-of-tree VPATH distcheck"
  vbuild="$SANDBOX/vpath-build"
  mkdir -p "$vbuild"
  if [ ! -x "$SRC_ABS/configure" ]; then
    (cd "$SRC_ABS" && ./autogen.sh)
  fi
  cfg_args=""
  if [ -n "$tx" ]; then
    cfg_args="--with-textui=$tx"
  fi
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
