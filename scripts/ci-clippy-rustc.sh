#!/usr/bin/env bash
set -euo pipefail

for arg in "$@"; do
  case "$arg" in
    -vV|--version|--print|--print=*) exec "${CLIPPY_DRIVER:-clippy-driver}" "$@" ;;
  esac
done
exec "${CLIPPY_DRIVER:-clippy-driver}" "$@" -D warnings
