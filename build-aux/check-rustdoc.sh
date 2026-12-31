#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
# Verify Rustdoc builds cleanly, doctests pass, binary crates
# document modules and all pub(crate)/pub(super) items, fallible
# pub functions document `# Errors`, and pub async functions
# document `# Cancellation`.
set -eu

SRC_ROOT="${1:-.}"
TARGET_DIR="${2:-}"
CARGO_BIN="${CARGO:-cargo}"
MANIFEST="${SRC_ROOT}/Cargo.toml"

if [ ! -f "$MANIFEST" ]; then
  echo "check-rustdoc: '$MANIFEST' not found" >&2
  exit 2
fi

STATUS=0

# 1. Dynamically discover all binary crates under src/ (any crate
#    containing src/main.rs) and verify module `//!` docs plus `///`
#    docs on all pub(crate)/pub(super) items.
bin_dirs="$(find "$SRC_ROOT/src" -maxdepth 3 -path '*/src/main.rs' |
  sed 's|/main\.rs$||' | sort)"
bin_files=""
for bd in $bin_dirs; do
  found="$(find "$bd" -name '*.rs' ! -name 'tests.rs' \
    ! -path '*/tests/*' | sort)"
  if [ -n "$found" ]; then
    bin_files="${bin_files} ${found}"
  fi
done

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
    trimmed = $0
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
    if (trimmed == "" || trimmed ~ /^\/\//) {
      next
    }

    item_re = "(^|[[:space:]])(fn|struct|enum|trait|type|const|static)"
    item_re = item_re "[[:space:]]+[A-Za-z0-9_]+"
    is_pub_item = (trimmed ~ /^pub\((crate|super)\)[[:space:]]+/) &&
      (trimmed !~ /^pub\((crate|super)\)[[:space:]]+(use|mod)[[:space:]]/) &&
      (trimmed ~ item_re)
    if (is_pub_item) {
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
  ' $bin_files || STATUS=1
fi

# 2. Verify every fallible `pub fn -> Result` documents `# Errors` and
#    every `pub async fn` documents `# Cancellation` across src/.
prod_files="$(find "$SRC_ROOT/src" -type f -name '*.rs' \
  ! -name 'tests.rs' ! -path '*/tests/*' | sort)"
if [ -n "$prod_files" ]; then
  # shellcheck disable=SC2086
  awk '
  function flush_sig() {
    if (!collecting_sig) return
    if (sig_is_async && index(sig_doc, "# Cancellation") == 0) {
      printf "check-rustdoc: %s:%d: pub async fn missing # Cancellation\n",
        sig_file, sig_line > "/dev/stderr"
      errors++
    }
    if (sig_buf ~ /->[[:space:]]*(std::result::)?Result[^A-Za-z0-9_]/ &&
        index(sig_doc, "# Errors") == 0) {
      printf "check-rustdoc: %s:%d: fallible pub fn missing # Errors\n",
        sig_file, sig_line > "/dev/stderr"
      errors++
    }
    collecting_sig = 0
    sig_buf = ""
    sig_doc = ""
    sig_is_async = 0
  }
  FNR == 1 {
    flush_sig()
    in_tests = 0
    cur_doc = ""
    in_attr = 0
  }
  {
    trimmed = $0
    sub(/^[[:space:]]+/, "", trimmed)
    sub(/[[:space:]]+$/, "", trimmed)

    if (trimmed == "#[cfg(test)]") {
      flush_sig()
      in_tests = 1
      next
    }
    if (in_tests) {
      if (trimmed ~ /^mod[[:space:]]+tests;$/) {
        in_tests = 0
      }
      next
    }

    if (collecting_sig) {
      sig_buf = sig_buf " " trimmed
      if (index(trimmed, "{") > 0 || index(trimmed, ";") > 0) {
        flush_sig()
      }
      next
    }

    if (trimmed ~ /^\/\/\//) {
      cur_doc = cur_doc "\n" trimmed
      next
    }
    if (trimmed ~ /^#\[/) {
      if (trimmed !~ /\]$/) in_attr = 1
      next
    }
    if (in_attr) {
      if (trimmed ~ /\]$/) in_attr = 0
      next
    }
    if (trimmed == "") {
      next
    }

    pub_fn_re = "^pub[[:space:]]+((async|const|unsafe)[[:space:]]+)*"
    pub_fn_re = pub_fn_re "fn[[:space:]]+[A-Za-z0-9_]+"
    if (trimmed ~ pub_fn_re) {
      collecting_sig = 1
      sig_file = FILENAME
      sig_line = FNR
      sig_doc = cur_doc
      sig_is_async = (trimmed ~ /^pub[[:space:]]+async[[:space:]]+/)
      sig_buf = trimmed
      cur_doc = ""
      if (index(trimmed, "{") > 0 || index(trimmed, ";") > 0) {
        flush_sig()
      }
      next
    }
    cur_doc = ""
  }
  END {
    flush_sig()
    if (errors > 0) exit 1
  }
  ' $prod_files || STATUS=1
fi

if [ "$STATUS" -ne 0 ]; then
  exit 1
fi

# 3. Verify zero rustdoc warnings and passing doctests across crates.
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
