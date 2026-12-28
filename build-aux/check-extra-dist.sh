#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
# Verify that tracked files match Makefile.am distribution lists.
set -eu

SRC_ROOT="${1:-.}"
MAKEFILE_AM="$SRC_ROOT/Makefile.am"

if [ ! -f "$MAKEFILE_AM" ]; then
  echo "check-extra-dist: '$MAKEFILE_AM' not found" >&2
  exit 2
fi

# Skip inside unpacked release tarballs or sandboxes without .git.
if [ ! -e "$SRC_ROOT/.git" ] || ! command -v git >/dev/null 2>&1; then
  exit 0
fi

tmp_tracked="$(mktemp)"
tmp_dist="$(mktemp)"
trap 'rm -f "$tmp_tracked" "$tmp_dist"' EXIT

git -C "$SRC_ROOT" ls-files | awk '
  /^\.github\// { next }
  $0 == ".gitignore" { next }
  { print }
' | sort -u >"$tmp_tracked"

awk '
BEGIN {
  dist["configure.ac"] = 1
  dist["Makefile.am"] = 1
  in_list = 0
}
/^(EXTRA_DIST|dist_lisp_LISP|info_TEXINFOS)[[:space:]]*=/ ||
/^(doc_nnus_TEXINFOS|dist_man[157]_MANS)[[:space:]]*=/ {
  in_list = 1
  sub(/^[^=]*=/, "")
}
in_list {
  cont = ($0 ~ /\\[[:space:]]*$/)
  sub(/\\[[:space:]]*$/, "")
  n = split($0, parts, /[[:space:]]+/)
  for (i = 1; i <= n; i++) {
    if (parts[i] != "" && parts[i] !~ /^\$\(/) {
      dist[parts[i]] = 1
    }
  }
  if (!cont) {
    in_list = 0
  }
}
END {
  for (p in dist) {
    print p
  }
}
' "$MAKEFILE_AM" | sort -u >"$tmp_dist"

missing="$(comm -23 "$tmp_tracked" "$tmp_dist")"
stale="$(comm -13 "$tmp_tracked" "$tmp_dist")"
status=0

if [ -n "$missing" ]; then
  echo "check-extra-dist: tracked files missing from Makefile.am:" >&2
  printf '%s\n' "$missing" >&2
  status=1
fi

if [ -n "$stale" ]; then
  echo "check-extra-dist: Makefile.am lists untracked or missing files:" >&2
  printf '%s\n' "$stale" >&2
  status=1
fi

exit "$status"
