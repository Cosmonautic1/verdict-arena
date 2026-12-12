#!/usr/bin/env bash
# Run VERDICT ARENA glass with repo-relative defaults.
# Override any ARENA_* env var before calling this script.
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
export ARENA_PORT="${ARENA_PORT:-8100}"
export ARENA_BIND="${ARENA_BIND:-127.0.0.1}"
export ARENA_PWA_DIR="${ARENA_PWA_DIR:-$DIR/web}"
export ARENA_STATE_FILE="${ARENA_STATE_FILE:-$DIR/glass_state.json}"
export ARENA_LOG_FILE="${ARENA_LOG_FILE:-$DIR/glass.log}"
export ARENA_MIRROR_DIR="${ARENA_MIRROR_DIR:?set ARENA_MIRROR_DIR to the dir holding the events file}"
export ARENA_EVENTS_FILE="${ARENA_EVENTS_FILE:-arena_events.jsonl}"
export ARENA_OMEGA_CONTAINER="${ARENA_OMEGA_CONTAINER:?set ARENA_OMEGA_CONTAINER to your engine container name}"
export ARENA_TALK_BASE="${ARENA_TALK_BASE:-http://127.0.0.1:8127}"
exec python3 "$DIR/glass/arena_glass.py"
