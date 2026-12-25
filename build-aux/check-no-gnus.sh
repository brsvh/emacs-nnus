#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
# Verify that Emacs Lisp sources do not depend on legacy Gnus libraries.
set -eu

if [ "$#" -lt 1 ]; then
  echo "Usage: $0 DIR [DIR...]" >&2
  exit 2
fi

FORBIDDEN='gnus(-[^)[:space:]]*)?|message|mml(-[^)[:space:]]*)?'
FORBIDDEN="${FORBIDDEN}|mm-[^)[:space:]]*|nntp|nnimap|nnmail"
FORBIDDEN="${FORBIDDEN}|mail-source|pop3|smtpmail"
PATTERN="(\((require|autoload)[[:space:]]+'(${FORBIDDEN})\b)"

if grep -rnE "$PATTERN" "$@" --include='*.el'; then
  echo "check-no-gnus: forbidden legacy Gnus dependency detected" >&2
  exit 1
fi

exit 0
