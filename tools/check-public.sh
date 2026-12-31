#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Check the tracked working tree, or an unpacked source tree with --export DIR.
set -eu
cd "$(dirname "$0")/.."
exec python3 tools/release/check_public.py "$@"
