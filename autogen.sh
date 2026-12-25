#!/bin/sh
# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
# Generate GNU Autotools build files from a VCS checkout.
set -eu

exec autoreconf --install --force "$@"
