#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
# Verify Rust workspace crate layering (L0..L3) and dependency bounds.
set -eu

SRC_ROOT="${1:-.}"

if [ ! -d "$SRC_ROOT/src" ]; then
  echo "check-crate-dag: '$SRC_ROOT/src' not found" >&2
  exit 2
fi

awk '
function layer_of(name) {
  if (name == "nnus-core" || name == "nnus-proto") return 0
  if (name == "nnus-pack" || name == "nnus-mime" ||
      name == "nnus-crypto" || name == "nnus-nntp" ||
      name == "nnus-imap" || name == "nnus-feed") return 1
  if (name == "nnus-store" || name == "nnus-thread" ||
      name == "nnus-index") return 2
  if (name == "nnus-queue" || name == "nnus-sync" ||
      name == "nnusd" || name == "nnusctl") return 3
  return -1
}

function is_test_crate(name) {
  return (name == "nnus-testkit" || name == "nnus-test-support" ||
          name == "nnus-bench" || name ~ /^nnus-.*-tests$/)
}

function is_baseline_allowed(src, dep) {
  # Temporary baseline edges removed during architecture cleanup.
  if (src == "nnus-store" && dep == "nnus-pack") return 1
  if (src == "nnus-thread" && dep == "rusqlite") return 1
  if (src == "nnusctl" && dep == "rusqlite") return 1
  if (src == "nnusd" && dep == "roaring") return 1
  return 0
}

function fail_edge(src, dep, msg) {
  if (is_baseline_allowed(src, dep)) return
  printf "check-crate-dag: %s -> %s: %s\n", src, dep, msg > "/dev/stderr"
  errors++
}

FNR == 1 {
  pkg = ""
  section = ""
}

/^\[/ {
  section = $0
  sub(/[[:space:]]*#.*/, "", section)
  next
}

section == "[package]" && $0 ~ /^[[:space:]]*name[[:space:]]*=/ {
  line = $0
  sub(/.*=[[:space:]]*"/, "", line)
  sub(/".*/, "", line)
  pkg = line
  seen[pkg] = 1
  if (layer_of(pkg) < 0) {
    printf "check-crate-dag: unknown production crate %s\n", pkg > "/dev/stderr"
    errors++
  }
  next
}

(section == "[dependencies]" || section ~ /^\[target\..*\.dependencies\]$/) {
  line = $0
  sub(/[[:space:]]*#.*/, "", line)
  if (line ~ /^[[:space:]]*$/) next
  dep = line
  sub(/^[[:space:]]*/, "", dep)
  sub(/[[:space:].=].*/, "", dep)
  if (dep == "" || pkg == "") next

  if (is_test_crate(dep)) {
    fail_edge(pkg, dep, "production crate must not depend on test crate")
    next
  }

  sl = layer_of(pkg)
  dl = layer_of(dep)

  # L0 purity: zero I/O, DB, async runtime, or libc.
  if (sl == 0) {
    if (dep == "tokio" || dep == "rusqlite" || dep == "libc" ||
        dep == "tantivy" || dep == "roaring") {
      fail_edge(pkg, dep, "L0 crate must remain pure without I/O or DB deps")
    }
    if (pkg == "nnus-core" && dl >= 0) {
      fail_edge(pkg, dep, "nnus-core must have zero internal crate deps")
    }
    if (pkg == "nnus-proto" && dl >= 0 && dep != "nnus-core") {
      fail_edge(pkg, dep, "nnus-proto may depend only on nnus-core")
    }
  }

  # L1 protocol/engine crates: only L0 internal deps, no DB/index.
  if (sl == 1) {
    if (dl >= 1) {
      fail_edge(pkg, dep, "L1 crate may depend only on L0 crates")
    }
    if (dep == "rusqlite" || dep == "tantivy") {
      fail_edge(pkg, dep, "L1 crate must not depend on DB or search")
    }
  }

  # L2 storage, threading, and indexing boundaries.
  if (sl == 2) {
    if (dl >= 3) {
      fail_edge(pkg, dep, "L2 crate must not depend on L3 crate")
    }
    if (pkg == "nnus-store" && dl >= 1) {
      fail_edge(pkg, dep, "nnus-store must depend only on L0 crates")
    }
    if (pkg == "nnus-thread") {
      if (dl >= 1 && dep != "nnus-store") {
        fail_edge(pkg, dep, "nnus-thread may depend only on L0 and nnus-store")
      }
      if (dep == "rusqlite") {
        fail_edge(pkg, dep, "nnus-thread must use nnus-store, not rusqlite")
      }
    }
    if (pkg == "nnus-index" && dl >= 1 &&
        dep != "nnus-store" && dep != "nnus-pack" && dep != "nnus-mime") {
      fail_edge(pkg, dep, "nnus-index may depend only on store, pack, and mime")
    }
  }

  # L3 binaries: forbid leaked low-level storage implementation crates.
  if (pkg == "nnusctl" && dep == "rusqlite") {
    fail_edge(pkg, dep, "nnusctl must query SQLite metadata via nnus-store")
  }
  if (pkg == "nnusd" && dep == "roaring") {
    fail_edge(pkg, dep, "nnusd must use opaque filter types instead of roaring")
  }
}

END {
  if (errors > 0) {
    exit 1
  }
}
' "$SRC_ROOT"/src/*/Cargo.toml
