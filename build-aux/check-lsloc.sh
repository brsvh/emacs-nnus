#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
# Enforce parser-based Logical SLOC (LSLOC) budgets on Rust and
# Emacs Lisp production sources (excluding comments, docs, blanks,
# and Rust test modules).
set -eu

SRC_ROOT="${1:-.}"
EMACS_BIN="${EMACS:-emacs}"
MAX_RS_FILE="${MAX_RS_FILE:-1000}"
MAX_RS_FN="${MAX_RS_FN:-120}"
MAX_EL_FILE="${MAX_EL_FILE:-1200}"
MAX_EL_FN="${MAX_EL_FN:-100}"
WAIVER_FILE="${WAIVER_FILE:-$SRC_ROOT/build-aux/rust-fn-lsloc-waivers.txt}"

if [ ! -d "$SRC_ROOT/src" ] || [ ! -d "$SRC_ROOT/lisp" ]; then
  echo "check-lsloc: expected '$SRC_ROOT/src' and '$SRC_ROOT/lisp'" >&2
  exit 2
fi

# 1. Emacs Lisp parser-based LSLOC (native reader, zero waivers).
"$EMACS_BIN" --batch -Q \
  -l "$SRC_ROOT/build-aux/check-elisp-lsloc.el" \
  --max-file "$MAX_EL_FILE" --max-fn "$MAX_EL_FN" \
  "$SRC_ROOT/lisp"

# 2. Rust lexical/brace-aware LSLOC across production src/**/*.rs
#    (excludes inline #[cfg(test)] blocks and tests.rs submodules).
rs_files="$(find "$SRC_ROOT/src" -type f -name '*.rs' \
  ! -name 'tests.rs' ! -path '*/tests/*' | sort)"

if [ -n "$rs_files" ]; then
  # shellcheck disable=SC2086
  awk -v root="$SRC_ROOT" \
    -v max_file="$MAX_RS_FILE" \
    -v max_fn="$MAX_RS_FN" \
    -v waiver_file="$WAIVER_FILE" '
  BEGIN {
    errors = 0
    if (waiver_file != "") {
      while ((getline wl < waiver_file) > 0) {
        sub(/#.*/, "", wl)
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", wl)
        if (wl == "") continue
        n = split(wl, parts, /[[:space:]]+/)
        if (n >= 3) {
          waiver[parts[1] ":" parts[2]] = parts[3] + 0
        }
      }
      close(waiver_file)
    }
  }

  function relpath(p,   r) {
    r = root
    sub(/\/+$/, "", r)
    if (r != "" && index(p, r "/") == 1) {
      return substr(p, length(r) + 2)
    }
    sub(/^\.\//, "", p)
    return p
  }

  function finalize_file(   i, k, loc, fn_loc, j, d, st, decl,
                            ch, line, m, fname, key, cap, t_end) {
    if (cur_file == "") return
    rp = relpath(cur_file)

    # Mark #[cfg(test)] ranges (either inline block or next item).
    for (i = 1; i <= nlines; i++) {
      in_test[i] = 0
    }
    for (i = 1; i <= nlines; i++) {
      cfg_re = "#[[:space:]]*\\[[[:space:]]*cfg[[:space:]]*"
      cfg_re = cfg_re "\\([[:space:]]*test[[:space:]]*\\)[[:space:]]*\\]"
      if (stripped[i] ~ cfg_re) {
        d = 0
        st = 0
        t_end = nlines
        for (j = i; j <= nlines; j++) {
          line = stripped[j]
          for (k = 1; k <= length(line); k++) {
            ch = substr(line, k, 1)
            if (ch == "{") { d++; st = 1 }
            else if (ch == "}") { d-- }
            else if (!st && ch == ";") { t_end = j; st = -1; break }
          }
          if (st == -1 || (st == 1 && d == 0)) {
            t_end = j
            break
          }
        }
        for (j = i; j <= t_end; j++) in_test[j] = 1
        i = t_end
      }
    }

    # Count file LSLOC excluding blanks and #[cfg(test)].
    loc = 0
    for (i = 1; i <= nlines; i++) {
      if (!in_test[i] && stripped[i] ~ /[^[:space:]]/) {
        loc++
      }
    }
    if (loc > max_file) {
      printf "check-lsloc: %s: %d LSLOC exceeds file budget %d\n",
        rp, loc, max_file > "/dev/stderr"
      errors++
    }

    # Measure production function bodies by brace matching.
    i = 1
    while (i <= nlines) {
      if (in_test[i]) { i++; continue }
      line = stripped[i]
      fn_re = "(^|[^A-Za-z0-9_])fn[[:space:]]+[A-Za-z_][A-Za-z0-9_]*"
      if (match(line, fn_re)) {
        fname = substr(line, RSTART, RLENGTH)
        sub(/^.*fn[[:space:]]+/, "", fname)
        d = 0
        st = 0
        decl = 0
        j = i
        while (j <= nlines) {
          l2 = stripped[j]
          for (k = 1; k <= length(l2); k++) {
            ch = substr(l2, k, 1)
            if (!st) {
              if (ch == "{") { d = 1; st = 1 }
              else if (ch == ";") { decl = 1; break }
            } else {
              if (ch == "{") d++
              else if (ch == "}") {
                d--
                if (d == 0) break
              }
            }
          }
          if (decl || (st && d == 0)) break
          j++
        }
        if (st && d == 0) {
          fn_loc = 0
          for (k = i; k <= j; k++) {
            if (!in_test[k] && stripped[k] ~ /[^[:space:]]/) fn_loc++
          }
          if (fn_loc > max_fn) {
            key = rp ":" fname
            if (key in waiver) {
              cap = waiver[key]
              if (fn_loc > cap) {
                fmt = "check-lsloc: %s:%d: (%s): %d LSLOC > ratchet %d\n"
                printf fmt, rp, i, fname, fn_loc, cap > "/dev/stderr"
                errors++
              }
            } else {
              fmt = "check-lsloc: %s:%d: (%s): %d LSLOC > budget %d\n"
              printf fmt, rp, i, fname, fn_loc, max_fn > "/dev/stderr"
              errors++
            }
          }
          i = j + 1
          continue
        }
      }
      i++
    }
  }

  FNR == 1 {
    finalize_file()
    cur_file = FILENAME
    nlines = 0
    blk_depth = 0
    in_str = 0
    in_raw = 0
    raw_hashes = 0
  }

  {
    src = $0
    out = ""
    i = 1
    len = length(src)
    while (i <= len) {
      c = substr(src, i, 1)
      c2 = (i < len) ? substr(src, i, 2) : ""

      if (blk_depth > 0) {
        if (c2 == "/*") { blk_depth++; i += 2; continue }
        if (c2 == "*/") { blk_depth--; i += 2; continue }
        i++
        continue
      }
      if (in_raw) {
        if (c == "\"") {
          ok = 1
          for (h = 1; h <= raw_hashes; h++) {
            if (substr(src, i + h, 1) != "#") { ok = 0; break }
          }
          if (ok) {
            in_raw = 0
            i += 1 + raw_hashes
            continue
          }
        }
        i++
        continue
      }
      if (in_str) {
        if (c == "\\") { i += 2; continue }
        if (c == "\"") { in_str = 0; i++; continue }
        i++
        continue
      }
      if (c2 == "//") {
        break
      }
      if (c2 == "/*") {
        blk_depth = 1
        i += 2
        continue
      }
      if ((c == "r" || c == "b") && i < len) {
        # Detect raw string r#"..."# or br#"..."#
        p = (c == "b" && substr(src, i + 1, 1) == "r") ? i + 2 :
            (c == "r" ? i + 1 : 0)
        if (p > 0) {
          h = 0
          while (p <= len && substr(src, p, 1) == "#") { h++; p++ }
          if (p <= len && substr(src, p, 1) == "\"") {
            out = out "\"\""
            in_raw = 1
            raw_hashes = h
            i = p + 1
            continue
          }
        }
      }
      if (c == "\"") {
        out = out "\"\""
        in_str = 1
        i++
        continue
      }
      if (c == "\x27") {
        if (i + 2 <= len && substr(src, i + 1, 1) == "\\") {
          p = i + 2
          while (p <= len && substr(src, p, 1) != "\x27") p++
          if (p <= len && substr(src, p, 1) == "\x27") {
            out = out "x"
            i = p + 1
            continue
          }
        } else if (i + 2 <= len && substr(src, i + 2, 1) == "\x27") {
          out = out "x"
          i += 3
          continue
        }
      }
      out = out c
      i++
    }
    nlines++
    stripped[nlines] = out
  }

  END {
    finalize_file()
    if (errors > 0) exit 1
  }
  ' $rs_files
fi
