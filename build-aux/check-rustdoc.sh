#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
# Verify Rustdoc builds cleanly, doctests pass, and binary crates
# document modules and pub(crate)/pub(super) functions.
set -eu

SRC_ROOT="${1:-.}"
TARGET_DIR="${2:-}"
CARGO_BIN="${CARGO:-cargo}"
MANIFEST="${SRC_ROOT}/Cargo.toml"

if [ ! -f "$MANIFEST" ]; then
  echo "check-rustdoc: '$MANIFEST' not found" >&2
  exit 2
fi

# 1. Verify binary crates (`nnusd`, `nnusctl`) have module `//!` docs
#    and `///` docs on all `pub(crate)` / `pub(super)` functions.
bin_files="$(find "$SRC_ROOT/src/daemon/src" "$SRC_ROOT/src/ctl/src" \
  -name '*.rs' ! -name 'tests.rs' | sort)"

if [ -n "$bin_files" ]; then
  # shellcheck disable=SC2086
  awk '
  function check_prev_file() {
    if (cur_file != "" && !has_inner_doc) {
      printf "check-rustdoc: %s: missing module //! doc\n",
        cur_file > "/dev/stderr"
      errors++
    }
  }
  FNR == 1 {
    check_prev_file()
    cur_file = FILENAME
    has_inner_doc = 0
    in_tests = 0
    saw_doc = 0
    in_attr = 0
  }
  {
    line = $0
    trimmed = line
    sub(/^[[:space:]]+/, "", trimmed)
    sub(/[[:space:]]+$/, "", trimmed)

    if (trimmed == "#[cfg(test)]") {
      in_tests = 1
      next
    }
    if (in_tests) {
      if (trimmed ~ /^mod[[:space:]]+tests;$/) {
        in_tests = 0
      }
      next
    }

    if (trimmed ~ /^\/\/!/) {
      has_inner_doc = 1
      saw_doc = 0
      in_attr = 0
      next
    }
    if (trimmed ~ /^\/\/\//) {
      saw_doc = 1
      in_attr = 0
      next
    }
    if (trimmed ~ /^#\[/) {
      if (trimmed !~ /\]$/) {
        in_attr = 1
      }
      next
    }
    if (in_attr) {
      if (trimmed ~ /\]$/) {
        in_attr = 0
      }
      next
    }
    if (trimmed == "") {
      next
    }

    is_pub_fn = (trimmed ~ /^pub\((crate|super)\)[[:space:]]+/) &&
      (trimmed ~ /[[:space:]]fn[[:space:]]+[A-Za-z0-9_]+/)
    if (is_pub_fn) {
      if (!saw_doc) {
        printf "check-rustdoc: %s:%d: missing /// doc on %s\n",
          FILENAME, FNR, trimmed > "/dev/stderr"
        errors++
      }
    }
    saw_doc = 0
  }
  END {
    check_prev_file()
    if (errors > 0) {
      exit 1
    }
  }
  ' $bin_files
fi

# 2. Verify zero rustdoc warnings across all production crates.
if [ -n "$TARGET_DIR" ]; then
  RUSTDOCFLAGS="-D warnings" "$CARGO_BIN" doc \
    --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" \
    --locked --no-deps
  "$CARGO_BIN" test \
    --manifest-path "$MANIFEST" \
    --target-dir "$TARGET_DIR" \
    --locked --doc
else
  RUSTDOCFLAGS="-D warnings" "$CARGO_BIN" doc \
    --manifest-path "$MANIFEST" \
    --locked --no-deps
  "$CARGO_BIN" test \
    --manifest-path "$MANIFEST" \
    --locked --doc
fi
