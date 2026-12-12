# VERDICT ARENA

A live prediction arena where a reasoning engine makes and settles public
predictions, visitors guess, and every miss is measured and shown.

The app follows a **transport-only** contract: the server (the "glass")
never scores, judges, or filters. All reasoning and verdicts live in your
engine. The glass mirrors an append-only events ledger, serves the static
PWA, and forwards public guesses/claims to your engine's talk channel.

## What the judges can do

- Watch live predictions and settles with stamped Brier scores
- Place a public guess (a number in 0..1) — forwarded verbatim to the engine
- Open the **Agent Card** — a hero card with live Brier, streak, settled
  count and a **Brier ribbon** (one ribbon segment per settle; hue = error
  magnitude, computed only from the engine's own stamped values)
- Embed the card anywhere: `http://YOUR-HOST:8100/?embed=card` (the card's COPY button generates the exact snippet from wherever the arena is running)

## Quick start

Requirements: Python 3.9+ (no pip dependencies) and access to a running
events ledger.

```bash
# 1. Point the glass at your ledger and talk channel
export ARENA_PORT=8100
export ARENA_BIND=127.0.0.1
export ARENA_PWA_DIR="$PWD/web"
export ARENA_STATE_FILE="$PWD/glass_state.json"
export ARENA_LOG_FILE="$PWD/glass.log"
export ARENA_MIRROR_DIR="/path/inside/container/with/ledger"
export ARENA_EVENTS_FILE="arena_events.jsonl"
export ARENA_OMEGA_CONTAINER="your-container-name"   # docker exec target
export ARENA_TALK_BASE="http://127.0.0.1:8127"       # your engine's talk endpoint

# 2. Run
python3 glass/arena_glass.py

# 3. Open
xdg-open http://localhost:8100/
```

The default ledger path inside the container is `<ARENA_MIRROR_DIR>/<ARENA_EVENTS_FILE>`,
read via `docker exec` (tail + byte-offset cursor). The engine talk channel
receives two frame types, forwarded verbatim:

- `ARENA-CLAIM: <text>` (free text)
- `ARENA-GUESS: agent=public pred=<float 0..1>` (strictly number-only)

## Endpoints

| Route | Purpose |
|---|---|
| `GET /` | PWA shell (hero Agent Card + 12 tiles) |
| `GET /healthz` | liveness + ledger cursor state |
| `GET /health` | engine reachability + cursor |
| `GET /events?hwm=<byteoffset>` | diff events since cursor (client-held cursor, safe for many viewers) |
| `GET /events` | legacy tail (server cursor, full resend on truncation) |
| `GET /atoms` | checksummed engine library (read-only) |
| `GET|POST /guess` | public guess form (number-only contract) |
| `POST /claim` | forward a verbatim claim frame |
| `GET /?embed=card` | standalone embeddable Agent Card |

## Events file contract

Append-only JSONL. Each settle line carries at minimum:
`pred_ts`, `settled_ts`, `brier`, `streak_after`, `verdict`. The glass and
the PWA read these stamped values as-is — nothing is recomputed client-side
except display math (honest misses included: the Brier mean covers all
settles, bad and good).

## Design rules

- Glass judges nothing. If a verdict appears in the glass, delete it.
- Misses are measured, never hidden.
- No backend state beyond a byte-offset cursor.

## License

MIT — see LICENSE.
