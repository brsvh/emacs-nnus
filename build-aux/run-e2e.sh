#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
#
# Run portable 100% offline isolated Tier-1 (<= 60s) or Tier-2 (full)
# E2E suites using strictly synthetic test/support fixtures and the
# caller-supplied EMACS binary.  Never reads or writes the caller's
# real $HOME, never writes plaintext/stage files to /tmp, and never
# depends on host-local services, /nix/store, or external corpora.
set -eu

MODE="tier1"
SRC_ROOT="."
BUILD_ROOT="."
STRICT=0
REQUIRE_GUI=0
BUDGET_SECS="${NNUS_E2E_TIER1_BUDGET_SECS:-60}"
CARGO_BIN="${CARGO:-cargo}"
EMACS_BIN="${EMACS:-emacs}"
TEXTUI_DIR="${TEXTUI_DIR:-}"

PASS_CNT=0
FAIL_CNT=0
UNSUP_CNT=0
RESULTS_LOG=""

usage() {
  cat <<'EOF'
Usage: run-e2e.sh [--tier1|--tier2] [--srcdir DIR] [--builddir DIR]
                  [--strict] [--require-gui]
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --tier1) MODE="tier1" ;;
    --tier2) MODE="tier2" ;;
    --strict) STRICT=1 ;;
    --require-gui) REQUIRE_GUI=1 ;;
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
REAL_HOME="${HOME:-}"

SANDBOX="$(mktemp -d "${TMPDIR:-/tmp}/ne2e.XXXXXX")"
ISO_RUN=""
UI_DPID=""

cleanup() {
  if [ -n "$UI_DPID" ]; then
    kill "$UI_DPID" 2>/dev/null || true
    wait "$UI_DPID" 2>/dev/null || true
  fi
  rm -rf "$SANDBOX"
  if [ -n "$ISO_RUN" ] && [ -d "$ISO_RUN" ]; then
    rm -rf "$ISO_RUN"
  fi
}
trap cleanup EXIT

ISO_HOME="$SANDBOX/home"
ISO_CFG="$SANDBOX/cfg"
ISO_DATA="$SANDBOX/data"
ISO_CACHE="$SANDBOX/cache"
ISO_STATE="$SANDBOX/state"
ISO_GNUPG="$SANDBOX/gnupg"
mkdir -p "$ISO_HOME" "$ISO_CFG" "$ISO_DATA" "$ISO_CACHE" "$ISO_STATE"
mkdir -p "$ISO_GNUPG"
chmod 700 "$ISO_GNUPG"

# Prefer tmpfs XDG_RUNTIME_DIR with short path (< 100 bytes for SUN_LEN).
if [ -n "${XDG_RUNTIME_DIR:-}" ] && [ -d "$XDG_RUNTIME_DIR" ]; then
  ISO_RUN="$(mktemp -d "$XDG_RUNTIME_DIR/ne2e.XXXXXX")"
else
  ISO_RUN="$(mktemp -d "/tmp/ne2e.XXXXXX")"
fi
chmod 700 "$ISO_RUN"

check_sun_len() {
  sock_p="$1"
  sock_len="${#sock_p}"
  if [ "$sock_len" -ge 100 ]; then
    echo "run-e2e: UDS path >= 100 bytes ($sock_len): $sock_p" >&2
    exit 1
  fi
}

record_step() {
  st_name="$1"
  st_code="$2"
  st_note="${3:-}"
  if [ "$st_code" = "UNSUPPORTED_ENV" ] && [ "$STRICT" -eq 1 ]; then
    st_code="FAIL"
    st_note="strict mode rejected UNSUPPORTED_ENV: $st_note"
  fi
  case "$st_code" in
    PASS) PASS_CNT=$((PASS_CNT + 1)) ;;
    FAIL) FAIL_CNT=$((FAIL_CNT + 1)) ;;
    UNSUPPORTED_ENV) UNSUP_CNT=$((UNSUP_CNT + 1)) ;;
  esac
  if [ -n "$st_note" ]; then
    line="run-e2e: [$st_code] $st_name ($st_note)"
  else
    line="run-e2e: [$st_code] $st_name"
  fi
  printf '%s\n' "$line"
  RESULTS_LOG="${RESULTS_LOG}${line}
"
  if [ "$st_code" = "FAIL" ]; then
    exit 1
  fi
}

snapshot_tmp_nnus_stage() {
  find /tmp -maxdepth 2 -name '*nnus*stage*' 2>/dev/null | sort || true
}

TMP_STAGE_BEFORE="$(snapshot_tmp_nnus_stage)"
HOME_STAT_BEFORE=""
if [ -n "$REAL_HOME" ] && [ -d "$REAL_HOME" ]; then
  HOME_STAT_BEFORE="$(
    find "$REAL_HOME" -maxdepth 1 -mindepth 1 2>/dev/null | sort || true
  )"
fi

verify_isolation() {
  tmp_after="$(snapshot_tmp_nnus_stage)"
  if [ "$TMP_STAGE_BEFORE" != "$tmp_after" ]; then
    record_step "isolation: /tmp zero nnus stage" FAIL \
      "unexpected /tmp stage files detected"
  fi
  if [ -n "$REAL_HOME" ] && [ -d "$REAL_HOME" ]; then
    home_after="$(
      find "$REAL_HOME" -maxdepth 1 -mindepth 1 2>/dev/null | sort || true
    )"
    if [ "$HOME_STAT_BEFORE" != "$home_after" ]; then
      record_step "isolation: real HOME zero writes" FAIL \
        "top-level entries in $REAL_HOME changed"
    fi
  fi
  record_step "isolation: zero real HOME & /tmp stage writes" PASS
}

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

emacs_load_flags() {
  bflag=""
  if [ "$BUILD_ABS" != "$SRC_ABS" ] && [ -d "$BUILD_ABS/lisp" ]; then
    bflag="-L $BUILD_ABS/lisp "
  fi
  if [ -n "$TEXTUI_DIR" ] && [ -d "$TEXTUI_DIR" ]; then
    printf '%s\n' "${bflag}-L $SRC_ABS/lisp -L $TEXTUI_DIR"
  else
    printf '%s\n' "${bflag}-L $SRC_ABS/lisp"
  fi
}

run_in_pty() {
  pty_rows="$1"
  pty_cols="$2"
  shift 2
  python3 - "$pty_rows" "$pty_cols" "$@" <<'PY'
import errno, fcntl, os, pty, select, signal, struct, subprocess, sys, termios

rows = int(sys.argv[1])
cols = int(sys.argv[2])
cmd = sys.argv[3:]
master, slave = pty.openpty()
winsz = struct.pack("HHHH", rows, cols, 0, 0)
fcntl.ioctl(slave, termios.TIOCSWINSZ, winsz)

def child_setup():
    os.setsid()
    fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

proc = subprocess.Popen(
    cmd,
    stdin=slave,
    stdout=slave,
    stderr=slave,
    preexec_fn=child_setup,
    close_fds=True,
)
os.close(slave)
buf = bytearray()
try:
    while True:
        r, _, _ = select.select([master], [], [], 0.05)
        if master in r:
            try:
                chunk = os.read(master, 4096)
                if not chunk:
                    break
                buf.extend(chunk)
            except OSError as e:
                if e.errno == errno.EIO:
                    break
                raise
        if proc.poll() is not None:
            break
finally:
    os.close(master)

rc = proc.wait()
if rc != 0:
    sys.stderr.write(buf.decode("utf-8", errors="replace")[-2000:] + "\n")
sys.exit(rc)
PY
}

seed_ui_sandbox() {
  if [ -n "$UI_DPID" ] && kill -0 "$UI_DPID" 2>/dev/null; then
    return 0
  fi
  UI_DIR="$SANDBOX/ui"
  UI_MD="$UI_DIR/maildir"
  UI_DB="$UI_DIR/meta.sqlite"
  UI_CFG="$UI_DIR/config.toml"
  UI_SOCK="$ISO_RUN/ui.sock"
  check_sun_len "$UI_SOCK"
  mkdir -p "$UI_MD/INBOX/cur" "$UI_MD/INBOX/new" "$UI_MD/INBOX/tmp"

  # Seed 120 heterogeneous CJK + Latin + threaded + rich HTML messages.
  python3 - "$UI_MD/INBOX/cur" <<'PY'
import os, sys

cur = sys.argv[1]

def write_msg(idx, subj, sender, mid, ref, content_type, body):
    fn = f"176700{idx:04d}.M{idx}P1.host,U={idx}:2,"
    hh = (idx // 60) % 24
    mm = idx % 60
    hdrs = [
        f"From: {sender}",
        "To: Dev List <dev@ui.test>",
        f"Subject: {subj}",
        f"Date: Thu, 01 Jan 2026 {hh:02d}:{mm:02d}:00 +0000",
        f"Message-ID: {mid}",
        "MIME-Version: 1.0",
        f"Content-Type: {content_type}",
    ]
    if ref:
        hdrs.append(f"References: {ref}")
        hdrs.append(f"In-Reply-To: {ref}")
    raw = "\r\n".join(hdrs) + "\r\n\r\n" + body
    with open(os.path.join(cur, fn), "wb") as f:
        f.write(raw.encode("utf-8"))

# 1. Rich HTML article with remote tracking image and external link.
html_body = (
    "<!doctype html><html><body>"
    "<h1>HTML Rich Notice: 中文排版与表格</h1>"
    "<p>Article paragraph with <a href='https://external.invalid/doc'>"
    "External Link</a> and layout table.</p>"
    "<table><tr><th>Item</th><th>Status</th></tr>"
    "<tr><td>Privacy</td><td>Blocked</td></tr></table>"
    "<img src='https://tracker.invalid/px.png' width='1' height='1'/>"
    "<img src='https://cdn.invalid/hero.png'/>"
    "</body></html>\r\n"
)
write_msg(
    1,
    "HTML Rich Notice #1: 中文表格与隐私测试",
    "Alice Dev <alice@ui.test>",
    "<html-ui-1@ui.test>",
    "",
    "text/html; charset=UTF-8",
    html_body,
)
write_msg(
    2,
    "Plain Security Audit Summary",
    "Bob Maintainer <bob@ui.test>",
    "<plain-ui-1@ui.test>",
    "",
    "text/plain; charset=UTF-8",
    "Plain text security notice.\r\n\r\nLine 2 for SPC/DEL paging.\r\n"
    + ("Filler line for article scrolling.\r\n" * 40),
)
authors = [
    "Alice Dev <alice@ui.test>",
    "张明 <zm@ui.test>",
    "山田太郎 <taro@ui.test>",
    "Carol Kernel <carol@ui.test>",
]
subjects = [
    "【内核讨论】Linux 7.3 scheduler regression #{i}",
    "Re: 【内核讨论】Linux 7.3 scheduler regression #{i}",
    "日本語スレッドテスト CJK alignment #{i}",
    "Patch: Emacs TextUI zero-pixel-width bench #{i}",
]
for i in range(3, 121):
    ref = f"<ui-{i-1}@ui.test>" if (i > 3 and i % 6 != 0) else ""
    write_msg(
        i,
        subjects[i % len(subjects)].format(i=i),
        authors[i % len(authors)],
        f"<ui-{i}@ui.test>",
        ref,
        "text/plain; charset=UTF-8",
        f"Body {i}: scheduler bench 中文内容 and English prose.\r\n"
        + ("Scroll body line for viewport test.\r\n" * 6),
    )
PY

  cat >"$UI_CFG" <<EOF
[servers.ui-mail]
kind = "maildir"
path = "$UI_MD"
body_storage = "maildir"
EOF

  HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
    XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
    XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
    "$NNUSD_BIN" --foreground --socket "$UI_SOCK" \
    --db "$UI_DB" --config "$UI_CFG" >/dev/null 2>&1 &
  UI_DPID=$!

  waited=0
  while [ ! -S "$UI_SOCK" ] && [ "$waited" -lt 200 ]; do
    sleep 0.02
    waited=$((waited + 1))
  done
  if [ ! -S "$UI_SOCK" ]; then
    record_step "ui-sandbox: start nnusd" FAIL "socket $UI_SOCK not ready"
  fi

  # Subscribe INBOX and wait until all 120 articles are synced.
  # shellcheck disable=SC2046
  HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
    XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
    XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
    "$EMACS_BIN" --batch -Q $(emacs_load_flags) \
    --eval "(progn
      (require 'nnus-ipc)
      (let* ((nnus-ipc-socket-file \"$UI_SOCK\")
            (nnus-ipc-auto-start nil)
            (sub (car (nnus-ipc-call \"group.subscribe\"
                      '(:server \"ui-mail\" :names [\"INBOX\"] :level 3))))
            (gid (aref (aref (plist-get sub :rows) 0) 0))
            (deadline (+ (float-time) 10.0))
            (tot 0))
        (nnus-ipc-call \"sync.now\" (list :groups (vector gid)))
        (while (and (< tot 120) (< (float-time) deadline))
          (let ((v (car (nnus-ipc-call \"view.open\" (list :group_id gid)))))
            (setq tot (or (plist-get v :total) 0))
            (when (plist-get v :view)
              (nnus-ipc-call \"view.close\" (list :view (plist-get v :view)))))
          (when (< tot 120) (sleep-for 0.05)))
        (nnus-ipc-close-connection)
        (unless (>= tot 120)
          (error \"UI sandbox sync reached only %d articles\" tot))))"
}

run_emacs_ert() {
  # shellcheck disable=SC2046
  HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
    XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
    XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
    GNUPGHOME="$ISO_GNUPG" \
    "$EMACS_BIN" --batch -Q $(emacs_load_flags) \
    -l "$SRC_ABS/test/nnus/run-tests.el"
}

run_tty_ui_e2e() {
  if ! command -v python3 >/dev/null 2>&1; then
    record_step "ui-e2e: TTY (-nw) PTY 80x24 & 120x36" \
      UNSUPPORTED_ENV "python3 not found for stdlib pty"
    return 0
  fi
  seed_ui_sandbox
  for sz in "24 80" "36 120"; do
    rows="$(printf '%s' "$sz" | awk '{print $1}')"
    cols="$(printf '%s' "$sz" | awk '{print $2}')"
    out_j="$SANDBOX/tty-ui-${cols}x${rows}.json"
    # shellcheck disable=SC2046
    HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
      XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
      XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
      TERM="xterm-256color" \
      NNUS_UI_E2E_MODE="tty" \
      NNUS_UI_E2E_SOCK="$UI_SOCK" \
      NNUS_UI_E2E_STAGE_DIR="$ISO_RUN/nnus/stage" \
      NNUS_UI_E2E_OUT="$out_j" \
      run_in_pty "$rows" "$cols" \
      timeout 45 "$EMACS_BIN" -nw -Q $(emacs_load_flags) \
      -l "$SRC_ABS/build-aux/check-ui-e2e.el"
    cat "$out_j"
  done
  record_step "ui-e2e: real TTY (-nw) PTY 80x24 & 120x36" PASS
}

run_gui_ui_and_latency() {
  seed_ui_sandbox
  gui_prefix=""
  gui_mode="active-display"
  if [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
    if command -v xvfb-run >/dev/null 2>&1; then
      gui_prefix="xvfb-run -a -s \"-screen 0 1600x1000x24\""
      gui_mode="headless-xvfb"
    else
      if [ "$REQUIRE_GUI" -eq 1 ]; then
        record_step "ui-e2e: real GUI" FAIL \
          "--require-gui set but no DISPLAY/WAYLAND_DISPLAY/xvfb-run"
      fi
      record_step "ui-e2e: real GUI & frame latency" \
        UNSUPPORTED_ENV "no DISPLAY, WAYLAND_DISPLAY, or xvfb-run"
      return 0
    fi
  fi

  gui_out="$SANDBOX/gui-ui.json"
  lat_gui_out="$SANDBOX/lat-gui.json"
  lat_tty_out="$SANDBOX/lat-tty.json"
  if [ -n "$gui_prefix" ]; then
    # shellcheck disable=SC2046
    HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
      XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
      XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
      NNUS_UI_E2E_MODE="gui" \
      NNUS_UI_E2E_SOCK="$UI_SOCK" \
      NNUS_UI_E2E_STAGE_DIR="$ISO_RUN/nnus/stage" \
      NNUS_UI_E2E_OUT="$gui_out" \
      xvfb-run -a -s "-screen 0 1600x1000x24" \
      timeout 45 "$EMACS_BIN" -Q $(emacs_load_flags) \
      -l "$SRC_ABS/build-aux/check-ui-e2e.el"
  else
    # shellcheck disable=SC2046
    HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
      XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
      XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
      NNUS_UI_E2E_MODE="gui" \
      NNUS_UI_E2E_SOCK="$UI_SOCK" \
      NNUS_UI_E2E_STAGE_DIR="$ISO_RUN/nnus/stage" \
      NNUS_UI_E2E_OUT="$gui_out" \
      timeout 45 "$EMACS_BIN" -Q $(emacs_load_flags) \
      -l "$SRC_ABS/build-aux/check-ui-e2e.el"
  fi
  cat "$gui_out"
  record_step "ui-e2e: real GUI ($gui_mode)" PASS

  # Real GUI frame latency (70-row scroll P95 <= 16ms, cmd <= 40ms).
  if [ -n "$gui_prefix" ]; then
    # shellcheck disable=SC2046
    HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
      XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
      XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
      NNUS_FRAME_SOCK="$UI_SOCK" \
      NNUS_FRAME_BENCH_OUT="$lat_gui_out" \
      NNUS_FRAME_CMD_MAX_MS="40.0" \
      xvfb-run -a -s "-screen 0 1600x1000x24" \
      timeout 45 "$EMACS_BIN" -Q $(emacs_load_flags) \
      -l "$SRC_ABS/build-aux/check-frame-latency.el"
  else
    # shellcheck disable=SC2046
    HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
      XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
      XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
      NNUS_FRAME_SOCK="$UI_SOCK" \
      NNUS_FRAME_BENCH_OUT="$lat_gui_out" \
      NNUS_FRAME_CMD_MAX_MS="40.0" \
      timeout 45 "$EMACS_BIN" -Q $(emacs_load_flags) \
      -l "$SRC_ABS/build-aux/check-frame-latency.el"
  fi
  cat "$lat_gui_out"
  record_step "frame-latency: real GUI ($gui_mode)" PASS

  # Real TTY (-nw) frame latency via Python stdlib pty.
  if command -v python3 >/dev/null 2>&1; then
    # shellcheck disable=SC2046
    HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
      XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
      XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
      TERM="xterm-256color" \
      NNUS_FRAME_SOCK="$UI_SOCK" \
      NNUS_FRAME_BENCH_OUT="$lat_tty_out" \
      NNUS_FRAME_CMD_MAX_MS="40.0" \
      run_in_pty 36 120 \
      timeout 45 "$EMACS_BIN" -nw -Q $(emacs_load_flags) \
      -l "$SRC_ABS/build-aux/check-frame-latency.el"
    cat "$lat_tty_out"
    record_step "frame-latency: real TTY (-nw) PTY" PASS
  else
    record_step "frame-latency: real TTY (-nw) PTY" \
      UNSUPPORTED_ENV "python3 not found for stdlib pty"
  fi
}

run_tier1() {
  t0="$(date +%s)"
  ensure_bins

  echo "run-e2e: [Tier-1] 1/5 Config example & 67-case matrix"
  HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
    "$NNUSCTL_BIN" config check \
    --config "$SRC_ABS/etc/config.toml.example" --json >/dev/null
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-engine-tests --test config_combinatorial
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-ctl-tests --test cli_config_matrix
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-daemon-tests --test config_runtime_matrix
  record_step "tier1: config example & 67-case matrix" PASS

  echo "run-e2e: [Tier-1] 2/5 4-protocol, MIME/CJK, search & lifecycle"
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-daemon-tests \
    --test ipc_runtime \
    --test maildir_e2e \
    --test feed_e2e \
    --test imap_e2e \
    --test writeback_e2e \
    --test search_tantivy \
    --test article_wash_mime \
    --test persist_agent_expire
  record_step "tier1: daemon 4-protocol, MIME, search & lifecycle" PASS

  echo "run-e2e: [Tier-1] 3/5 CLI offline & live-socket E2E"
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-ctl-tests \
    --test cli_env \
    --test cli_maildir \
    --test cli_feed \
    --test cli_imap \
    --test cli_writeback \
    --test cli_rpc
  record_step "tier1: nnusctl offline & live-socket E2E" PASS

  echo "run-e2e: [Tier-1] 4/5 Isolated Emacs ERT ($EMACS_BIN)"
  run_emacs_ert
  record_step "tier1: isolated Emacs ERT ($EMACS_BIN)" PASS

  echo "run-e2e: [Tier-1] 5/5 Real PTY TTY UI E2E & batch frame bench"
  run_tty_ui_e2e
  seed_ui_sandbox
  batch_lat="$SANDBOX/lat-batch.json"
  # shellcheck disable=SC2046
  HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
    XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
    XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
    NNUS_FRAME_SOCK="$UI_SOCK" \
    NNUS_FRAME_BENCH_OUT="$batch_lat" \
    NNUS_FRAME_CMD_MAX_MS="30.0" \
    "$EMACS_BIN" --batch -Q $(emacs_load_flags) \
    -l "$SRC_ABS/build-aux/check-frame-latency.el"
  cat "$batch_lat"
  record_step "tier1: batch heterogeneous frame-latency" PASS

  verify_isolation

  t1="$(date +%s)"
  elapsed=$((t1 - t0))
  echo "run-e2e: Tier-1 PASSED in ${elapsed}s (budget <= ${BUDGET_SECS}s)"
  if [ "$BUDGET_SECS" -gt 0 ] && [ "$elapsed" -gt "$BUDGET_SECS" ]; then
    record_step "tier1: time budget" FAIL \
      "${elapsed}s exceeded ${BUDGET_SECS}s"
  fi
}

run_tier2() {
  run_tier1

  echo "run-e2e: [Tier-2] 1/5 Full static, workspace, doc & style gates"
  sh "$SRC_ABS/build-aux/check-crate-dag.sh" "$SRC_ABS"
  sh "$SRC_ABS/build-aux/check-extra-dist.sh" "$SRC_ABS"
  sh "$SRC_ABS/build-aux/check-no-gnus.sh" \
    "$SRC_ABS/lisp" "$SRC_ABS/test/nnus" "$SRC_ABS/test/bench"
  EMACS="$EMACS_BIN" \
    sh "$SRC_ABS/build-aux/check-lsloc.sh" "$SRC_ABS"
  "$EMACS_BIN" --batch -Q \
    -l "$SRC_ABS/build-aux/check-elisp-privacy.el" \
    -- --max-cross-pairs 0 --max-cycles 0 --max-peer-handoffs 3 \
    "$SRC_ABS/lisp"
  "$EMACS_BIN" --batch -Q \
    -l "$SRC_ABS/build-aux/check-elisp-style.el" "$SRC_ABS/lisp"
  EMACS="$EMACS_BIN" TEXTUI_DIR="$TEXTUI_DIR" \
    sh "$SRC_ABS/build-aux/check-doc-sync.sh" "$SRC_ABS"
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    --workspace --exclude nnus-bench
  "$CARGO_BIN" clippy --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    --workspace --all-targets -- -D warnings
  CARGO="$CARGO_BIN" \
    sh "$SRC_ABS/build-aux/check-rustdoc.sh" "$SRC_ABS" "$TARGET_DIR"
  record_step "tier2: static, workspace, doc & clippy gates" PASS

  echo "run-e2e: [Tier-2] 2/5 Chaos, HOL, fuzz, trace-redact & RSS/FD"
  "$CARGO_BIN" test --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" --locked \
    -p nnus-daemon-tests \
    --test chaos_security_e2e \
    --test article_fetch_stage
  record_step "tier2: chaos, HOL, fuzz, redaction & RSS/FD" PASS

  echo "run-e2e: [Tier-2] 3/5 Real GUI UI E2E & GUI/TTY frame latency"
  run_gui_ui_and_latency

  echo "run-e2e: [Tier-2] 4/5 Synthetic offline Elisp bench smoke"
  mkdir -p "$BUILD_ABS/bench-results"
  # shellcheck disable=SC2046
  NNUS_BENCH_OUT="$BUILD_ABS/bench-results/elisp-tier2.json" \
    HOME="$ISO_HOME" XDG_CONFIG_HOME="$ISO_CFG" \
    XDG_DATA_HOME="$ISO_DATA" XDG_CACHE_HOME="$ISO_CACHE" \
    XDG_STATE_HOME="$ISO_STATE" XDG_RUNTIME_DIR="$ISO_RUN" \
    "$EMACS_BIN" --batch -Q $(emacs_load_flags) \
    -l "$SRC_ABS/test/bench/nnus-bench.el"
  record_step "tier2: offline Elisp benchmark smoke" PASS

  echo "run-e2e: [Tier-2] 5/5 Out-of-tree VPATH distcheck & DESTDIR"
  vbuild="$SANDBOX/vbuild"
  vstage="$SANDBOX/vstage"
  mkdir -p "$vbuild" "$vstage"
  if [ ! -x "$SRC_ABS/configure" ]; then
    (cd "$SRC_ABS" && ./autogen.sh)
  fi
  cfg_args="EMACS=$EMACS_BIN"
  if [ -n "$TEXTUI_DIR" ] && [ -d "$TEXTUI_DIR" ]; then
    cfg_args="$cfg_args --with-textui=$TEXTUI_DIR"
  fi
  # shellcheck disable=SC2086
  (cd "$vbuild" &&
    "$SRC_ABS/configure" $cfg_args &&
    make info html &&
    make install DESTDIR="$vstage" &&
    make uninstall DESTDIR="$vstage" &&
    make distcheck DVIS= DISTCHECK_CONFIGURE_FLAGS="$cfg_args")
  leftover="$(find "$vstage" -type f ! -name dir)"
  if [ -n "$leftover" ]; then
    record_step "tier2: VPATH DESTDIR uninstall" FAIL \
      "orphaned files: $leftover"
  fi
  record_step "tier2: VPATH info/html, DESTDIR & distcheck" PASS

  verify_isolation
  echo "run-e2e: Tier-2 SUMMARY pass=$PASS_CNT unsup=$UNSUP_CNT fail=$FAIL_CNT"
}

case "$MODE" in
  tier1) run_tier1 ;;
  tier2) run_tier2 ;;
esac
