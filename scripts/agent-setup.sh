#!/usr/bin/env bash
# Gets a fresh checkout or worktree ready for an agent. Safe to run again.
# It installs nothing on the system; it lists what is missing.
set -euo pipefail
cd "$(dirname "$0")/.."

missing=()
for tool in cargo node npm; do
  command -v "$tool" >/dev/null || missing+=("$tool")
done
if ((${#missing[@]})); then
  echo "Needed first: ${missing[*]} (see docs/developing.md)" >&2
  exit 1
fi

# The page goes into the binary, so it is built before any cargo build.
(cd ui && npm ci --no-audit --no-fund && npm run build)
cargo fetch --locked

optional=()
for tool in docker lftp ssh ssh-keygen tar python3; do
  command -v "$tool" >/dev/null || optional+=("$tool")
done
command -v 7z >/dev/null || command -v 7zz >/dev/null || optional+=("7zip")
if ((${#optional[@]})); then
  echo "Missing, so some tests will be skipped: ${optional[*]}"
elif ! docker info >/dev/null 2>&1; then
  echo "Docker is installed but not running, so the SSH tests will be skipped."
fi
echo "Ready."
