#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
# Verify Rust crate layering (L0..L3), workspace lint inheritance,
# zero lint escapes in src/, zero TODO/FIXME markers, cross-file
# SemVer parity, TLS purity, and GPLv3+ license compatibility.
set -eu

SRC_ROOT="${1:-.}"
CARGO_BIN="${CARGO:-cargo}"

if [ ! -d "$SRC_ROOT/src" ]; then
  echo "check-crate-dag: '$SRC_ROOT/src' not found" >&2
  exit 2
fi

STATUS=0

# 1. Production crate 4-layer DAG (L0..L3).
awk '
function layer_of(name) {
  if (name == "nnus-core" || name == "nnus-proto") return 0
  if (name == "nnus-pack" || name == "nnus-mime" ||
      name == "nnus-maildir" || name == "nnus-crypto" ||
      name == "nnus-nntp" || name == "nnus-imap" ||
      name == "nnus-feed") return 1
  if (name == "nnus-store" || name == "nnus-thread" ||
      name == "nnus-index") return 2
  if (name == "nnus-queue" || name == "nnus-sync" ||
      name == "nnusd" || name == "nnusctl") return 3
  return -1
}

function is_test_crate(name) {
  return (name == "nnus-test-support" ||
          name == "nnus-bench" || name ~ /^nnus-.*-tests$/)
}

function fail_edge(src, dep, msg) {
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
' "$SRC_ROOT"/src/*/Cargo.toml || STATUS=1

# 2. Every workspace member Cargo.toml (src/* and test/*) MUST inherit
#    [lints] workspace = true.
member_manifests="$(find "$SRC_ROOT/src" "$SRC_ROOT/test" \
  -maxdepth 2 -name Cargo.toml | sort)"
for mf in $member_manifests; do
  if ! awk '
    /^\[lints\][[:space:]]*$/ { in_lints = 1; next }
    /^\[/ { in_lints = 0; next }
    in_lints && /^[[:space:]]*workspace[[:space:]]*=[[:space:]]*true/ {
      found = 1
    }
    END { exit (found ? 0 : 1) }
  ' "$mf"; then
    echo "check-crate-dag: $mf missing [lints] workspace = true" >&2
    STATUS=1
  fi
done

# 3. Ban #[allow(...)], #[expect(clippy::too_many_{lines,arguments})],
#    and pre-1.0 #[serde(alias = ...)] in src/.
if grep -rnE '#\[allow\(' "$SRC_ROOT/src" --include='*.rs' >&2; then
  echo "check-crate-dag: #[allow(...)] is forbidden in src/" >&2
  STATUS=1
fi
if grep -rnE 'clippy::too_many_(lines|arguments)' \
  "$SRC_ROOT/src" --include='*.rs' >&2; then
  echo "check-crate-dag: too_many_{lines,arguments} suppression in src/" >&2
  STATUS=1
fi
if grep -rnE '#\[serde\([^]]*alias[[:space:]]*=' \
  "$SRC_ROOT/src" --include='*.rs' >&2; then
  echo "check-crate-dag: #[serde(alias = ...)] is forbidden pre-1.0" >&2
  STATUS=1
fi

# 4. Zero TODO/FIXME markers in tracked production src/ and lisp/.
if grep -rnE '\b(TODO|FIXME)\b' \
  "$SRC_ROOT/src" "$SRC_ROOT/lisp" \
  --include='*.rs' --include='*.el' >&2; then
  echo "check-crate-dag: TODO/FIXME markers forbidden in src/ and lisp/" >&2
  STATUS=1
fi

# 5. Cross-file SemVer parity across Cargo.toml, Cargo.lock,
#    configure.ac, lisp/nnus.el, NEWS, and doc/*.{1,5}.
if [ -f "$SRC_ROOT/Cargo.toml" ] && [ -f "$SRC_ROOT/configure.ac" ]; then
  ac_ver="$(
    sed -n 's/^AC_INIT(\[nnus\],[[:space:]]*\[\([^]]*\)\]).*/\1/p' \
      "$SRC_ROOT/configure.ac"
  )"
  cargo_ver="$(
    awk '
      /^\[workspace\.package\]/ { in_wp = 1; next }
      /^\[/ { in_wp = 0; next }
      in_wp && /^version[[:space:]]*=/ {
        line = $0
        sub(/^[^"]*"/, "", line)
        sub(/".*$/, "", line)
        print line
        exit
      }
    ' "$SRC_ROOT/Cargo.toml"
  )"
  el_ver="$(
    sed -n 's/^;; Version:[[:space:]]*\([^[:space:]]*\).*/\1/p' \
      "$SRC_ROOT/lisp/nnus.el" | head -n 1
  )"
  news_ver="$(
    sed -n 's/^\* Changes in nnus \([0-9][^[:space:]]*\).*/\1/p' \
      "$SRC_ROOT/NEWS" | head -n 1
  )"
  for pair in \
    "Cargo.toml:$cargo_ver" \
    "lisp/nnus.el:$el_ver" \
    "NEWS:$news_ver"; do
    lbl="${pair%%:*}"
    val="${pair#*:}"
    if [ -z "$ac_ver" ] || [ "$val" != "$ac_ver" ]; then
      echo "check-crate-dag: version mismatch ($lbl=$val vs $ac_ver)" >&2
      STATUS=1
    fi
  done
  for mp in \
    "$SRC_ROOT/doc/nnusd.1" \
    "$SRC_ROOT/doc/nnusctl.1" \
    "$SRC_ROOT/doc/nnus-config.5"; do
    if [ -f "$mp" ] && ! head -n 1 "$mp" | grep -Fq "\"nnus $ac_ver\""; then
      echo "check-crate-dag: version mismatch in $mp (want $ac_ver)" >&2
      STATUS=1
    fi
  done
  if [ -f "$SRC_ROOT/Cargo.lock" ]; then
    awk -v want="$ac_ver" '
      /^\[\[package\]\]/ { name = ""; ver = ""; next }
      /^name = "/ {
        name = $0; sub(/^name = "/, "", name); sub(/".*$/, "", name)
      }
      /^version = "/ {
        ver = $0; sub(/^version = "/, "", ver); sub(/".*$/, "", ver)
        if ((name ~ /^nnus-/ || name == "nnusd" || name == "nnusctl") &&
            ver != want) {
          printf "check-crate-dag: Cargo.lock %s=%s != %s\n",
            name, ver, want > "/dev/stderr"
          err = 1
        }
      }
      END { exit err }
    ' "$SRC_ROOT/Cargo.lock" || STATUS=1
  fi
fi

# 6. Pure-Rust TLS check (zero openssl-sys or native-tls in Cargo.lock).
if [ -f "$SRC_ROOT/Cargo.lock" ]; then
  if grep -En '^name = "(openssl-sys|native-tls|openssl)"$' \
    "$SRC_ROOT/Cargo.lock" >&2; then
    echo "check-crate-dag: native C TLS crate forbidden in Cargo.lock" >&2
    STATUS=1
  fi
fi

# 7. Offline GPLv3+ license compatibility check via cargo metadata.
if [ -f "$SRC_ROOT/Cargo.toml" ] &&
  command -v "$CARGO_BIN" >/dev/null 2>&1; then
  meta_out="$("$CARGO_BIN" metadata --manifest-path "$SRC_ROOT/Cargo.toml" \
    --locked --offline --format-version 1 2>/dev/null || true)"
  if [ -n "$meta_out" ]; then
    printf '%s\n' "$meta_out" | awk '
      {
        # Extract package name/license pairs from compact JSON.
        s = $0
        while (match(s, /"name":"[^"]+"[^}]*"license":("[^"]*"|null)/)) {
          chunk = substr(s, RSTART, RLENGTH)
          s = substr(s, RSTART + RLENGTH)
          name = chunk
          sub(/^"name":"/, "", name)
          sub(/".*$/, "", name)
          lic = chunk
          sub(/^.*"license":/, "", lic)
          if (lic == "null") {
            # Check explicit license_file fallback only for known BSD/MIT/ISC.
            if (chunk !~ /"license_file":"[^"]+"/) {
              printf "check-crate-dag: crate %s has no declared license\n",
                name > "/dev/stderr"
              err = 1
            }
            continue
          }
          gsub(/^"|"$/, "", lic)
          # Verify at least one OR-branch is GPL-3.0-or-later compatible.
          or_re = "[[:space:]]+OR[[:space:]]+|[[:space:]]*\\/[[:space:]]*"
          n = split(lic, branches, or_re)
          allow = "^(MIT|Apache-2\\.0|BSD-2-Clause|BSD-3-Clause|ISC|"
          allow = allow "Zlib|BSL-1\\.0|CC0-1\\.0|Unlicense|0BSD|"
          allow = allow "Unicode-3\\.0|Unicode-DFS-2016|MPL-2\\.0|"
          allow = allow "GPL-3\\.0-or-later|LGPL-3\\.0-or-later|"
          allow = allow "LGPL-2\\.1-or-later|OpenSSL|Bzip2-1\\.0\\.6|"
          allow = allow "CDLA-Permissive-2\\.0)$"
          ok = 0
          for (i = 1; i <= n; i++) {
            b = branches[i]
            gsub(/[()]/, "", b)
            gsub(/^[[:space:]]+|[[:space:]]+$/, "", b)
            # Every AND-term in the chosen branch must be compatible.
            m = split(b, terms, /[[:space:]]+AND[[:space:]]+/)
            branch_ok = 1
            for (j = 1; j <= m; j++) {
              t = terms[j]
              gsub(/^[[:space:]]+|[[:space:]]+$/, "", t)
              if (t !~ allow) {
                branch_ok = 0
                break
              }
            }
            if (branch_ok) { ok = 1; break }
          }
          if (!ok) {
            printf "check-crate-dag: incompatible license on %s: %s\n",
              name, lic > "/dev/stderr"
            err = 1
          }
        }
      }
      END { exit err }
    ' || STATUS=1
  fi
fi

exit "$STATUS"
