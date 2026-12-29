#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
# Verify zero drift between Rust/Elisp sources and published manuals.
set -eu

SRC_ROOT="${1:-.}"
EMACS_BIN="${EMACS:-emacs}"
MAKEINFO_BIN="${MAKEINFO:-makeinfo}"
TEXTUI_DIR="${TEXTUI_DIR:-}"

DOC_DIR="$SRC_ROOT/doc"
if [ ! -f "$DOC_DIR/nnus.texi" ]; then
  echo "check-doc-sync: '$DOC_DIR/nnus.texi' not found" >&2
  exit 2
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT
STATUS=0

fail() {
  echo "check-doc-sync: $*" >&2
  STATUS=1
}

check_items_in_texi() {
  label="$1"
  list_file="$2"
  texi_file="$3"
  awk -v label="$label" -v texi="$texi_file" '
    NR == FNR {
      if ($0 ~ /^@itemx?[[:space:]]+/) {
        line = $0
        sub(/^@itemx?[[:space:]]+/, "", line)
        sub(/[[:space:]].*$/, "", line)
        seen[line] = 1
      }
      next
    }
    $0 != "" && !seen[$0] {
      printf "check-doc-sync: missing %s in %s: %s\n",
        label, texi, $0 > "/dev/stderr"
      err = 1
    }
    END { exit err }
  ' "$texi_file" "$list_file" || STATUS=1
}

check_tokens_in_file() {
  label="$1"
  list_file="$2"
  target_file="$3"
  unescape_man="$4"
  awk -v label="$label" -v target="$target_file" \
    -v unesc="$unescape_man" '
    NR == FNR {
      line = $0
      if (unesc == "1") {
        gsub(/\\-/, "-", line)
      }
      body = body "\n" line
      next
    }
    $0 != "" && index(body, $0) == 0 {
      printf "check-doc-sync: missing %s in %s: %s\n",
        label, target, $0 > "/dev/stderr"
      err = 1
    }
    END { exit err }
  ' "$target_file" "$list_file" || STATUS=1
}

# 1. All RPC methods registered in src/daemon/src/rpc.rs -> doc/ipc-ref.texi
awk '
  /register_rpc!\(/ { in_reg = 1 }
  in_reg {
    line = $0
    while (match(line, /"[a-z][a-z0-9._-]*"[[:space:]]*=>/)) {
      tok = substr(line, RSTART + 1, RLENGTH - 1)
      sub(/".*$/, "", tok)
      print tok
      line = substr(line, RSTART + RLENGTH)
    }
    if ($0 ~ /\);/) {
      in_reg = 0
    }
  }
' "$SRC_ROOT/src/daemon/src/rpc.rs" | sort -u >"$TMP_DIR/rpcs.txt"
check_items_in_texi "RPC method" "$TMP_DIR/rpcs.txt" "$DOC_DIR/ipc-ref.texi"

# 2. All server events emitted in src/daemon/src/events.rs -> doc/ipc-ref.texi
awk '
  /self\.emit\(/ { in_emit = 1 }
  in_emit {
    line = $0
    while (match(line, /"[a-z][a-z0-9._-]*"/)) {
      tok = substr(line, RSTART + 1, RLENGTH - 2)
      print tok
      in_emit = 0
      break
    }
    if ($0 ~ /\);/) {
      in_emit = 0
    }
  }
' "$SRC_ROOT/src/daemon/src/events.rs" | sort -u >"$TMP_DIR/events.txt"
check_items_in_texi "server event" "$TMP_DIR/events.txt" "$DOC_DIR/ipc-ref.texi"

# 3. All RpcErrorCode snake_case strings -> doc/ipc-ref.texi
awk '
  /Self::[A-Za-z0-9_]+[[:space:]]*=>[[:space:]]*"[a-z0-9_]+"/ {
    line = $0
    match(line, /"[a-z0-9_]+"/)
    print substr(line, RSTART + 1, RLENGTH - 2)
  }
' "$SRC_ROOT/src/proto/src/msg/common.rs" | sort -u >"$TMP_DIR/errors.txt"
check_items_in_texi "error code" "$TMP_DIR/errors.txt" "$DOC_DIR/ipc-ref.texi"

# 4. All SQLite STRICT tables in schema.sql -> doc/formats-ref.texi
awk '
  /^CREATE TABLE IF NOT EXISTS / {
    line = $0
    sub(/^CREATE TABLE IF NOT EXISTS[[:space:]]+/, "", line)
    sub(/\(.*/, "", line)
    print line
  }
' "$SRC_ROOT/src/store/src/schema.sql" | sort -u >"$TMP_DIR/tables.txt"
check_items_in_texi "SQLite table" "$TMP_DIR/tables.txt" \
  "$DOC_DIR/formats-ref.texi"

# 5. All config.toml fields -> doc/config-ref.texi, nnus-config.5, example
awk '
  /pub struct (GeneralConfig|ServerConfig|FeedConfig)[[:space:]]*\{/ ||
  /pub struct (AgentConfig|AgentCategoryConfig)[[:space:]]*\{/ {
    in_st = 1
    next
  }
  in_st && /^\}/ {
    in_st = 0
    next
  }
  in_st && /^[[:space:]]*pub[[:space:]]+[a-z_][a-z0-9_]*[[:space:]]*:/ {
    line = $0
    sub(/^[[:space:]]*pub[[:space:]]+/, "", line)
    sub(/[[:space:]]*:.*$/, "", line)
    print line
  }
' "$SRC_ROOT/src/core/src/config/general.rs" \
  "$SRC_ROOT/src/core/src/config/server.rs" \
  "$SRC_ROOT/src/core/src/config/feed.rs" \
  "$SRC_ROOT/src/core/src/config/agent.rs" >"$TMP_DIR/cfg_raw.txt"
awk '
  /pub enum AuthConfig[[:space:]]*\{/ {
    in_auth = 1
    next
  }
  in_auth && /^\}/ {
    in_auth = 0
    next
  }
  in_auth && /^[[:space:]]*[a-z_][a-z0-9_]*[[:space:]]*:/ {
    line = $0
    sub(/^[[:space:]]*/, "", line)
    sub(/[[:space:]]*:.*$/, "", line)
    print line
  }
' "$SRC_ROOT/src/core/src/config/auth.rs" >>"$TMP_DIR/cfg_raw.txt"
echo "provider" >>"$TMP_DIR/cfg_raw.txt"
sort -u "$TMP_DIR/cfg_raw.txt" >"$TMP_DIR/cfg.txt"
check_tokens_in_file "config field" "$TMP_DIR/cfg.txt" \
  "$DOC_DIR/config-ref.texi" 0
check_tokens_in_file "config field" "$TMP_DIR/cfg.txt" \
  "$DOC_DIR/nnus-config.5" 1
check_tokens_in_file "config field" "$TMP_DIR/cfg.txt" \
  "$SRC_ROOT/etc/config.toml.example" 0

# 6. All nnusd CLI flags (excluding #[cfg(test)]) -> daemon-ctl.texi & nnusd.1
awk '
  /#\[cfg\(test\)\]/ { exit }
  /^[[:space:]]*\/\// { next }
  {
    line = $0
    while (match(line, /"(-[A-Za-z]|--[a-z][a-z0-9-]*)"/)) {
      tok = substr(line, RSTART + 1, RLENGTH - 2)
      print tok
      line = substr(line, RSTART + RLENGTH)
    }
  }
' "$SRC_ROOT/src/daemon/src/main.rs" | sort -u >"$TMP_DIR/nnusd_flags.txt"
check_tokens_in_file "nnusd flag" "$TMP_DIR/nnusd_flags.txt" \
  "$DOC_DIR/daemon-ctl.texi" 0
check_tokens_in_file "nnusd flag" "$TMP_DIR/nnusd_flags.txt" \
  "$DOC_DIR/nnusd.1" 1

# 7. All nnusctl CLI flags (excluding #[cfg(test)]) -> daemon-ctl.texi & man
ctl_files="$(find "$SRC_ROOT/src/ctl/src" -name '*.rs' | sort)"
# shellcheck disable=SC2086
awk '
  FNR == 1 { in_test = 0 }
  /^[[:space:]]*#\[cfg\(test\)\]/ { in_test = 1; next }
  in_test { next }
  /^[[:space:]]*\/\// { next }
  {
    line = $0
    while (match(line, /"--[a-z0-9][a-z0-9-]*"/)) {
      tok = substr(line, RSTART + 1, RLENGTH - 2)
      print tok
      line = substr(line, RSTART + RLENGTH)
    }
  }
' $ctl_files | sort -u >"$TMP_DIR/ctl_flags.txt"
check_tokens_in_file "nnusctl flag" "$TMP_DIR/ctl_flags.txt" \
  "$DOC_DIR/daemon-ctl.texi" 0
check_tokens_in_file "nnusctl flag" "$TMP_DIR/ctl_flags.txt" \
  "$DOC_DIR/nnusctl.1" 1

# 8. Emacs frontend live introspection -> doc/*.texi
if [ -n "$TEXTUI_DIR" ]; then
  "$EMACS_BIN" --batch -Q -L "$SRC_ROOT/lisp" -L "$TEXTUI_DIR" \
    -l "$SRC_ROOT/build-aux/check-doc-sync.el" \
    "$SRC_ROOT/lisp" "$DOC_DIR" || STATUS=1
else
  "$EMACS_BIN" --batch -Q -L "$SRC_ROOT/lisp" \
    -l "$SRC_ROOT/build-aux/check-doc-sync.el" \
    "$SRC_ROOT/lisp" "$DOC_DIR" || STATUS=1
fi

# 9. Texinfo zero-warning build, 4 printed indexes, and public doc hygiene
pkg_ver="$(
  sed -n 's/^AC_INIT(\[nnus\],[[:space:]]*\[\([^]]*\)\]).*/\1/p' \
    "$SRC_ROOT/configure.ac"
)"
pkg_ver="${pkg_ver:-0.0.0}"
cat >"$TMP_DIR/version.texi" <<EOF
@set EDITION $pkg_ver
@set VERSION $pkg_ver
EOF
"$MAKEINFO_BIN" -I "$DOC_DIR" -I "$TMP_DIR" --no-split --error-limit=0 \
  -o "$TMP_DIR/nnus.info" "$DOC_DIR/nnus.texi" || STATUS=1

for idx in ky fn vr cp; do
  if ! grep -q "^@printindex $idx$" "$DOC_DIR/nnus.texi"; then
    fail "doc/nnus.texi missing @printindex $idx"
  fi
done

doc_files="$(find "$DOC_DIR" -maxdepth 1 \
  \( -name '*.texi' ! -name 'fdl.texi' -o -name '*.1' -o -name '*.5' \) |
  sort)"
hygiene_re='(^|[^A-Za-z0-9_])(M[0-9]+|P[123])([^A-Za-z0-9_]|$)'
hygiene_re="${hygiene_re}|Audit Cycle|\\.agents/|AGENTS\\.md|§[0-9]"
# shellcheck disable=SC2086
if grep -En "$hygiene_re" $doc_files >&2; then
  fail "internal planning label or agent path leaked into doc/"
fi

if [ "$STATUS" -ne 0 ]; then
  exit 1
fi

n_rpcs="$(wc -l <"$TMP_DIR/rpcs.txt" | tr -d ' ')"
n_ev="$(wc -l <"$TMP_DIR/events.txt" | tr -d ' ')"
n_err="$(wc -l <"$TMP_DIR/errors.txt" | tr -d ' ')"
n_tbl="$(wc -l <"$TMP_DIR/tables.txt" | tr -d ' ')"
n_cfg="$(wc -l <"$TMP_DIR/cfg.txt" | tr -d ' ')"
n_ctl="$(wc -l <"$TMP_DIR/ctl_flags.txt" | tr -d ' ')"
printf 'check-doc-sync: OK (rpcs=%s events=%s errors=%s ' \
  "$n_rpcs" "$n_ev" "$n_err"
printf 'tables=%s cfg=%s ctl_flags=%s)\n' \
  "$n_tbl" "$n_cfg" "$n_ctl"
