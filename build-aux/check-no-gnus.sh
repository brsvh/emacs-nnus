#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
# Verify that Emacs Lisp sources do not depend on legacy Gnus libraries.
set -eu

if [ "$#" -lt 1 ]; then
  echo "Usage: $0 DIR [DIR...]" >&2
  exit 2
fi

FORBIDDEN='gnus(-[^)"[:space:]]*)?|message'
FORBIDDEN="${FORBIDDEN}|mml([0-9]+|-[^)\"[:space:]]*)?"
FORBIDDEN="${FORBIDDEN}|mm-[^)\"[:space:]]*|nntp|nnimap|nnmail"
FORBIDDEN="${FORBIDDEN}|mail-source|pop3|smtpmail"
P_REQ="\((require|autoload)[[:space:]]+'(${FORBIDDEN})([)[:space:]]|\$)"
P_AUTO="\(autoload[[:space:]]+'[^)[:space:]]+[[:space:]]+"
P_AUTO="${P_AUTO}\"(${FORBIDDEN})(\.elc?)?\""
P_LOAD="\(load(-library)?[[:space:]]+\"(${FORBIDDEN})(\.elc?)?\""
PATTERN="${P_REQ}|${P_AUTO}|${P_LOAD}"

if grep -rnE "$PATTERN" "$@" --include='*.el'; then
  echo "check-no-gnus: forbidden legacy Gnus dependency detected" >&2
  exit 1
fi

exit 0
