#!/usr/bin/env bash
# live glass launcher with the arena origin secret (0600 file)
set -euo pipefail
export ARENA_PWA_DIR=/home/cosmonautic1/aion_workspace/arena_pwa
export ARENA_STATE_FILE=/home/cosmonautic1/aion_workspace/arena_glass_state.json
export ARENA_LOG_FILE=/home/cosmonautic1/aion_workspace/arena_glass.log
export ARENA_MIRROR_DIR=/PeTTa/repos/Omega/memory
export ARENA_OMEGA_CONTAINER=AION
export ARENA_ORIGIN_SECRET="$(cat /home/cosmonautic1/.aion_arena_origin_secret)"
cd /home/cosmonautic1
exec python3 arena_glass.py
