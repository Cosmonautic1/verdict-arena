#!/usr/bin/env python3
# arena_glass.py — VERDICT ARENA glass v3
# MeTTa-max contract (Emil 2026-11-11 "vi kör"): ALL app logic lives in
# Omega's atoms. This file is TRANSPORT ONLY: static pane + two proxies.
# No scoring. No verdicts. No filtering. If judgment appears here, delete it.
import hashlib
import json
import os
import shlex
import subprocess
import threading
import time
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse, parse_qs, unquote_plus
import urllib.request
import urllib.error
import urllib.parse
import re  # v2: form-fallback parsing in POST /guess

PORT = int(os.environ.get("ARENA_PORT", "8100"))
BIND = os.environ.get("ARENA_BIND", "127.0.0.1")
# v3: every operator-local value is env-parameterized so a second operator
# with their own Omega can run the same glass with zero code edits.
PWA_DIR = os.environ.get("ARENA_PWA_DIR", "./web")
STATE_FILE = os.environ.get("ARENA_STATE_FILE", "./glass_state.json")
LOG_FILE = os.environ.get("ARENA_LOG_FILE", "./glass.log")

OMEGA_CONTAINER = os.environ.get("ARENA_OMEGA_CONTAINER", "AION")     # docker container running Omega
MIRROR_DIR = os.environ.get("ARENA_MIRROR_DIR", "/data/engine/memory")  # ledger dir inside the engine container
EVENTS_FILE = os.environ.get("ARENA_EVENTS_FILE", "arena_events.jsonl")
_TALK_BASE = os.environ.get("ARENA_TALK_BASE", "http://127.0.0.1:8127")
TALK_URL = _TALK_BASE + "/talk"
TALK_HEALTH_URL = _TALK_BASE + "/"
CLAIM_PREFIX = "ARENA-CLAIM: "
GUESS_PREFIX = "ARENA-GUESS: "   # v2: guess transport, same one-hop pattern

PAYLOAD_CAP = 4000              # transport hygiene, not content judgment
BODY_CAP = 65536
MAX_TAIL_BYTES = 300000         # public hardening: cap any single events window
                                # (backfill/truncation resend) to this byte budget
RATE_MAX = 60                   # POST frames per IP per window (guess+claim);
                                # behind a proxy all clients share one IP, so
                                # this stays generous -- real global caps belong
                                # at the proxy (accepted GLM 5.4 review H2)
RATE_MAX_GET = 300              # GET budget for exec-heavy routes (/events,
                                # /agents, /arena/replay) - roomy enough for
                                # many viewers at 2s polls, tight enough to
                                # stop exec-storm floods (audit P1-2)
RATE_WINDOW = 60.0
# Omega's paranoid-pass hardening: if set, every glass-forwarded frame to the
# talk channel carries {"origin":"arena-glass-public","sig":hmac16} computed
# over (secret|frame) - her runtime can provenance-verify the glass as the
# true source and route public claims to an observation-only lane.
ORIGIN_SECRET = os.environ.get("ARENA_ORIGIN_SECRET", "")
EXEC_SEM = threading.BoundedSemaphore(4)  # cap concurrent docker execs (C1)
# Security headers applied to every response (public Funnel surface).
SEC_HEADERS = (
    ("X-Content-Type-Options", "nosniff"),
    ("Referrer-Policy", "no-referrer"),
    # shell is a same-origin PWA with inline scripts/canvas; assets stay local
    ("Content-Security-Policy",
     "default-src 'self'; script-src 'self' 'unsafe-inline'; "
     "style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; "
     "connect-src 'self'; font-src 'self' data:; object-src 'none'; "
     "base-uri 'self'; form-action 'self'"),
)

_RATE_LOCK = threading.Lock()
_RATE_HITS = {}       # ip -> [window_start_ts, count]  (POST bucket)
_RATE_HITS_GET = {}   # separate GET bucket for exec-heavy routes

def _prune(store, now):
    """Opportunistic GC shared by both rate buckets."""
    if len(store) > 4096:
        cutoff = now - RATE_WINDOW
        for k in [k for k, v in store.items() if v[0] < cutoff][:2048]:
            store.pop(k, None)
EXEC_TIMEOUT = 10.0             # docker exec budget (mirror answers in 2-5s)
SEP = b"__ARENA_GLASS_SEP__"
MISS = b"__ARENA_GLASS_MISS__"

# GET /guess fallback pane (bytes): standalone form for curl/simple browsers.
# The PWA's GUESS tab is the primary UI; this is the transport's own hop.
GUESS_FORM_HTML = (b"<!doctype html><html><head><meta charset='utf-8'>"
                   b"<title>arena guess</title></head><body style='background:#120b1f;"
                   b"color:#e8e0f5;font-family:monospace;max-width:560px;margin:48px auto'>"
                   b"<h2>public guess &middot; transport only</h2>"
                   b"<p>Your guess (0..1) is forwarded verbatim as"
                   b" <code>ARENA-GUESS: agent=public pred=&lt;x&gt;</code> to omega-talk."
                   b" The glass judges nothing; her MeTTa atom scores it.</p>"
                   b"<form method='POST' action='/guess'>"
                   b"<input type='number' name='pred' min='0' max='1' step='0.0001' required> "
                   b"<button type='submit'>SEND GUESS</button></form>"
                   b"<p style='color:#8f7fb0'>same atoms score minds and public</p>"
                   b"</body></html>")

_HWM_LOCK = threading.Lock()
_HEALTH_LOCK = threading.Lock()
_HEALTH_TTL = 6.0              # seconds; the panel polls /health every few s
_HEALTH_CACHE = {"ts": 0.0, "up": None}


def _hwm_state():
    try:
        with open(STATE_FILE, "r", encoding="utf-8") as f:
            return json.load(f).get("files", {})
    except Exception:
        return {}


def _hwm_get(fname):
    return int(_hwm_state().get(fname, {}).get("hwm", 0))


def _hwm_set(fname, value):
    with _HWM_LOCK:
        try:
            with open(STATE_FILE, "r", encoding="utf-8") as f:
                state = json.load(f)
        except Exception:
            state = {"files": {}}
        state.setdefault("files", {})[fname] = {"hwm": int(value)}
        tmp = STATE_FILE + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(state, f)
        os.replace(tmp, STATE_FILE)


def _parse_lines(raw):
    """JSONL bytes -> (events, raw_lines). Only complete lines are consumed."""
    events, raws = [], []
    for line in raw.splitlines():
        sline = line.decode("utf-8", "replace").strip()
        if not sline:
            continue
        raws.append(sline)
        try:
            events.append(json.loads(sline))
        except Exception:
            events.append({"raw": sline})
    return events, raws


def _read_mirror_tail(start):
    """One docker exec per poll: size probe + byte-tail from `start`.

    Returns (events, raw_lines, new_offset, note). Bytes past the last
    complete line stay unread until the next poll: every reader advances a
    BYTE offset, so no event is ever duplicated or dropped — no dedup
    needed (pure transport semantics, no content judgment).
    """
    path = "{}/{}".format(MIRROR_DIR, EVENTS_FILE)
    # defense-in-depth (GLM 5.4 L5): env-configured paths get shell-quoted
    q = shlex.quote(path)
    cmd = ("if [ -f {p} ]; then sz=$(wc -c < {p}); "
           "lim=$((sz > {m} ? sz - {m} : 0)); st={n0}; "
           "[ \"$st\" -lt \"$lim\" ] && st=$lim; [ \"$st\" -gt \"$sz\" ] && st=$sz; "
           "if [ \"$st\" -gt 0 ]; then echo \"$sz TRIM=$st\"; else echo \"$sz\"; fi; "
           "echo {s}; tail -c +$((st + 1)) {p}; "
           "else echo {m2}; fi"
           ).format(p=q, n0=start, s=SEP.decode(), m=MAX_TAIL_BYTES, m2=MISS.decode())
    try:
        with EXEC_SEM:
            proc = subprocess.run(["docker", "exec", OMEGA_CONTAINER, "sh", "-c", cmd],
                                  capture_output=True, timeout=EXEC_TIMEOUT)
    except subprocess.TimeoutExpired:
        return None, None, start, "upstream timeout"
    except Exception as exc:  # docker down, no perms, ...
        return None, None, start, "upstream error: {!r}".format(exc)
    out = proc.stdout
    if proc.returncode != 0 or not out:
        return None, None, start, "upstream rc={} err={}".format(
            proc.returncode, proc.stderr[-200:].decode("utf-8", "replace"))
    if SEP not in out:
        if MISS in out:  # mirror exists, file does not yet: empty feed, honest note
            return [], [], 0, "awaiting first event"
        return None, None, start, "malformed upstream reply"
    head, raw = out.split(SEP, 1)
    if head.strip() == MISS.strip():
        return [], [], 0, "awaiting first event"
    toks = head.split()
    size = int(toks[0])
    trim_start = start
    if len(toks) > 1 and toks[1].startswith(b"TRIM="):
        trim_start = int(toks[1].split(b"=", 1)[1])
    if trim_start > start:
        # public cap: requested window larger than allowed -> delivered the
        # newest MAX_TAIL_BYTES only; cursor resumes contiguously from here
        note = "events window trimmed to last {} bytes (public cap)".format(
            MAX_TAIL_BYTES)
    elif start > size:
        # client cursor beyond file size (file rotated/replaced): honest note
        note = "file replaced or truncated; cursor clamped to new end"
    else:
        note = None
    last_nl = raw.rfind(b"\n")
    if last_nl == -1:
        new_off = trim_start
    else:
        new_off = trim_start + last_nl + 1
    ev, raws = _parse_lines(raw[: max(last_nl + 1, 0)])
    return ev, raws, new_off, note


def _total_lines():
    """Transport telemetry only: total line count of the mirror file."""
    q = shlex.quote("{}/{}".format(MIRROR_DIR, EVENTS_FILE))
    cmd = "if [ -f {p} ]; then wc -l < {p}; else echo 0; fi".format(p=q)
    try:
        with EXEC_SEM:
            proc = subprocess.run(["docker", "exec", OMEGA_CONTAINER, "sh", "-c", cmd],
                                  capture_output=True, timeout=EXEC_TIMEOUT)
        return int(proc.stdout.strip() or 0)
    except Exception:
        return -1


def _omega_talk_up():
    """Reachability probe of the omega-talk channel (transport health only).
    Cached for _HEALTH_TTL seconds so panel polls stay cheap."""
    now = time.monotonic()
    with _HEALTH_LOCK:
        if now - _HEALTH_CACHE["ts"] < _HEALTH_TTL and _HEALTH_CACHE["up"] is not None:
            return _HEALTH_CACHE["up"]
    up = False
    try:
        with urllib.request.urlopen(TALK_HEALTH_URL, timeout=3.0) as resp:
            up = resp.status < 500
    except urllib.error.HTTPError as he:
        up = 0 < he.code < 500      # an answered error status still means ALIVE
    except Exception:
        up = False
    with _HEALTH_LOCK:
        _HEALTH_CACHE["ts"] = now
        _HEALTH_CACHE["up"] = up
    return up


MIME = {
    ".html": "text/html; charset=utf-8",
    ".js": "application/javascript; charset=utf-8",
    ".webmanifest": "application/manifest+json",
    ".svg": "image/svg+xml",
    ".css": "text/css; charset=utf-8",
    ".json": "application/json",
    ".ico": "image/x-icon",
}
STATIC_FILES = ("index.html", "manifest.webmanifest", "sw.js", "icon.svg",
                "style.css", "app.js", "banner.png")


class GlassHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    # v3: never let half-open keep-alive connections hold threads forever
    timeout = 30
    server_version = "ArenaGlass/3.0"

    def _json(self, code, obj):
        body = json.dumps(obj).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self._send_sec_headers()
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def _send_sec_headers(self):
        """Hardening for the public Funnel surface: applied to every response.

        Frame policy is embed-aware (audit P1-4): ?embed=card is DESIGNED to
        be framed by other pages, so those responses allow framing; the main
        dashboard is locked to same-origin to defeat clickjacking.
        """
        try:
            embed = "embed=card" in (self.path or "")
            for k, v in SEC_HEADERS:
                if k == "Content-Security-Policy":
                    v = v + ("; frame-ancestors *" if embed
                             else "; frame-ancestors 'self'")
                self.send_header(k, v)
            if not embed:
                self.send_header("X-Frame-Options", "SAMEORIGIN")
        except Exception:
            pass

    @staticmethod
    def _rate_ok(ip, bucket="post"):
        """Simple per-IP token window for POST frames (guess+claim combined)
        and for the exec-heavy GET routes (separate, larger budget).

        Returns True to allow. Purely in-memory, best-effort hygiene against
        funnel abuse; never a content judgment.
        """
        now = time.monotonic()
        cap = RATE_MAX if bucket == "post" else RATE_MAX_GET
        store = _RATE_HITS if bucket == "post" else _RATE_HITS_GET
        with _RATE_LOCK:
            ent = store.get(ip)
            if ent is None or now - ent[0] >= RATE_WINDOW:
                store[ip] = [now, 1]
                # opportunistic GC so the dicts cannot grow unbounded
                _prune(store, now)
                return True
            ent[1] += 1
            return ent[1] <= cap

    def _static(self, name):
        fname = "index.html" if name in ("", "/", "/index.html") else name.lstrip("/")
        if fname not in STATIC_FILES:
            return self._json(404, {"ok": False, "error": "not found"})
        path = os.path.join(PWA_DIR, fname)
        try:
            with open(path, "rb") as f:
                body = f.read()
        except Exception:
            return self._json(404, {"ok": False, "error": "pane file missing"})
        ext = os.path.splitext(fname)[1]
        self.send_response(200)
        self.send_header("Content-Type", MIME.get(ext, "application/octet-stream"))
        self._send_sec_headers()
        self.send_header("Content-Length", str(len(body)))
        # no-cache for shell files so visitors always get the current pane
        self.send_header("Cache-Control", "no-cache" if ext in (".html", ".js") else "max-age=300")
        self.end_headers()
        self.wfile.write(body)

    # ---------- MULTI-OMEGA competition endpoints (v28) ----------

    # Transport-only: relay + count + raw relay. The glass computes NO verdicts;

    # all scoring lives in each agent's own atoms (MeTTa-max).

    def _mo_send_json(self, payload, code=200):

        import json as _js

        try:

            body = _js.dumps(payload, ensure_ascii=False).encode('utf-8', 'replace')

        except Exception:

            body = b'{"ok": false, "error": "json encode failed"}'

        self.send_response(code)

        self.send_header('Content-Type', 'application/json; charset=utf-8')

        self.send_header('Content-Length', str(len(body)))

        self.send_header('Cache-Control', 'no-store')

        self.end_headers()

        try:

            self.wfile.write(body)

        except Exception:

            pass

        return

    def _mo_ledger_path(self):

        import os as _os

        cands = []

        mdir = _os.environ.get('ARENA_MIRROR_DIR', '')

        efile = _os.environ.get('ARENA_EVENTS_FILE', 'arena_events.jsonl')

        if mdir:

            cands.append(_os.path.join(mdir, efile))

        # optional host-side ledger copy (generic env; no hardcoded op paths)
        _local = _os.environ.get('ARENA_LOCAL_LEDGER', '')

        if _local:

            cands.append(_local)

        for c in cands:

            try:

                if c and _os.path.isfile(c):

                    return c

            except Exception:

                pass

        return None

    def _mo_read_agents(self):

        import re as _re, json as _js, os as _os

        ledger = self._mo_ledger_path()

        if not ledger:

            return None

        try:

            size = _os.path.getsize(ledger)

        except Exception:

            size = -1

        raws = []

        try:

            with open(ledger, 'r', encoding='utf-8', errors='replace') as f:

                for ln in f:

                    ln = ln.rstrip('\n')

                    if ln.strip():

                        raws.append(ln)

                    if len(raws) >= 20000:

                        break

        except Exception:

            return None

        tag_re = _re.compile(r'agent=([A-Za-z0-9_.:\-]{1,64})')

        tag_ok = _re.compile(r'^[A-Za-z0-9_.:\-]{1,64}$')

        tags = {}

        order = []

        n = 0

        for raw in raws:

            n += 1

            tag = None

            m2 = tag_re.search(raw)

            if m2:

                tag = m2.group(1)

            else:

                try:

                    j = _js.loads(raw)

                    if isinstance(j, dict):

                        a = j.get('agent')

                        if isinstance(a, str) and tag_ok.match(a):

                            tag = a

                except Exception:

                    pass

            if tag:

                if tag not in tags:

                    tags[tag] = []

                    order.append(tag)

                tags[tag].append(raw)

        self._mo_read_agents_last_raws = raws

        return {'ledger': ledger, 'size': size, 'total_lines': n,

                'tags': tags, 'order': order}

    def _mo_line_ts(self, raw):

        import json as _js, re as _re

        try:

            j = _js.loads(raw)

            if isinstance(j, dict):

                for k in ('ts', 'pred_ts', 'settled_ts', 'created_at', 't'):

                    v = j.get(k)

                    if isinstance(v, str):

                        return v

        except Exception:

            pass

        m3 = _re.search(r'\d{4}-\d{2}-\d{2}T[0-9:.+\-Z]+', raw)

        return m3.group(0) if m3 else None

    def _agents_endpoint(self, upath, query):

        from urllib.parse import parse_qs as _mopq

        q = _mopq(query or '')

        data = self._mo_read_agents()

        if data is None:

            return self._mo_send_json({'ok': False, 'error': 'ledger not readable',

                'hint': 'ARENA_MIRROR_DIR/ARENA_EVENTS_FILE', 'transport_only': True,

                'all_scoring_stays_in_each_agents_atoms': True})

        if upath == '/agents':

            agents = []

            for t in data['order']:

                rows = data['tags'][t]

                tss = [self._mo_line_ts(r) for r in rows]

                tss = [x for x in tss if x]

                agents.append({'tag': t, 'count': len(rows),

                    'first_ts': tss[0] if tss else None,

                    'last_ts': tss[-1] if tss else None})

            return self._mo_send_json({'ok': True,

                'glass': 'transport-only telemetry: counting is not judgment',

                'all_scoring_stays_in_each_agents_atoms': True,

                'tag_rule': 'legacy agent= tag wins over JSON agent field',

                'ledger_bytes': data['size'],
                # public-surface rule: no host/mirror paths in client responses

                'total_lines': data['total_lines'], 'agents': agents,

                'agent_count': len(agents)})

        if upath == '/agents/raw':

            agent = (q.get('agent') or [''])[0]

            try:

                limit = int((q.get('limit') or ['200'])[0])

            except Exception:

                limit = 200

            limit = max(1, min(limit, 1000))

            if agent not in data['tags']:

                return self._mo_send_json({'ok': False, 'agent': agent,

                    'error': 'unknown or untagged agent',

                    'known_tags': data['order']})

            rows = data['tags'][agent]

            sel = rows[-limit:]

            return self._mo_send_json({'ok': True, 'agent': agent,

                'count_returned': len(sel),

                'count_total_for_agent': len(rows),

                'limit': limit,

                'window_rule': 'last N tagged lines, oldest first',

                'lines': sel,

                'note': 'raw ledger lines verbatim; no interpretation added'})

        if upath == '/arena/replay':

            try:

                window = int((q.get('window') or ['20'])[0])

            except Exception:

                window = 20

            window = max(1, min(window, 100))

            settle_rows = []

            for raw in self._mo_read_agents_last_raws:

                is_settle = False

                try:

                    j = _js.loads(raw)

                    if isinstance(j, dict):

                        is_settle = str(j.get('type', '')).upper() == 'SETTLE'

                except Exception:

                    is_settle = 'SETTLE' in raw

                if is_settle:

                    settle_rows.append(raw)

            sel = settle_rows[-window:]

            return self._mo_send_json({'ok': True,

                'mode': 'held-out replay transport',

                'fixed_window': 'last K settled lines, oldest first',

                'window_size': len(sel),

                'total_settled_hits_in_ledger': len(settle_rows),

                'lines': sel,

                'note': 'stamped values relayed verbatim; realized outcome shown as stamped or unresolved; glass judges nothing'})

        return self._mo_send_json({'ok': False, 'error': 'unknown agents route'})


    def do_GET(self):

        # ---- MULTI-OMEGA (v28) transport-only competition routes ----

        from urllib.parse import urlparse as _moup

        _mo_u = _moup(self.path)

        if _mo_u.path in ('/agents', '/agents/raw', '/arena/replay'):
            # exec-heavy GET routes share the larger GET budget (P1-2)
            if not self._rate_ok(self.client_address[0], bucket="get"):
                return self._mo_send_json({'ok': False,
                                           'error': 'too many requests'})
            return self._agents_endpoint(_mo_u.path, _mo_u.query)
        parsed = urlparse(self.path)
        route = parsed.path
        if route == "/healthz":
            return self._json(200, {
                "ok": True, "service": "arena-glass", "version": "v4-hiomega",
                "hwm": _hwm_state(),
                "now": datetime.now(timezone.utc).isoformat(),
            })
        if route == "/health":
            return self._json(200, {
                "ok": True, "service": "arena-glass",
                "engine": "up" if _omega_talk_up() else "down",
                "contract": "transport-only",
                "hwm": _hwm_state(),
                "now": datetime.now(timezone.utc).isoformat(),
            })
        if route == "/events":
            # exec-heavy GET: shared GET budget (audit P1-2)
            if not self._rate_ok(self.client_address[0], bucket="get"):
                return self._json(429, {"ok": False,
                                        "error": "too many requests, slow down"})
            return self._events(parsed)
        if route == "/atoms":
            return self._atoms()
        if route == "/guess":
            return self._guess_form()
        if route == "/version":
            return self._json(200, {"service": "arena-glass", "version": "v3",
                                    "contract": "MeTTa-max: transport only"})
        return self._static(route)

    def _atoms(self):
        """Serve the checksummed arena-core library, same-origin, read-only."""
        q = shlex.quote("{}/{}".format(MIRROR_DIR, "arena_core_v06.metta"))
        body = b""
        try:
            with EXEC_SEM:
                proc = subprocess.run(["docker", "exec", OMEGA_CONTAINER, "sh", "-c",
                                       "cat %s" % q],
                                      capture_output=True, timeout=EXEC_TIMEOUT)
            body = proc.stdout if proc.returncode == 0 else \
                b"; library temporarily unreachable - honest empty, nothing faked\n"
        except Exception:
            # v3 fix (GLM 5.4 audit): docker down must not kill the connection
            body = b"; library temporarily unreachable - honest empty, nothing faked\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Access-Control-Allow-Origin", "*")
        self._send_sec_headers()
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def _guess_form(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(GUESS_FORM_HTML)))
        self._send_sec_headers()
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(GUESS_FORM_HTML)

    def _events(self, parsed):
        qs = parse_qs(parsed.query)
        bare = "hwm" not in qs
        if bare:
            start = _hwm_get(EVENTS_FILE)
        else:
            try:
                if len(qs["hwm"][0]) > 24:  # GLM 5.4 L2: huge digit strings
                    return self._json(400, {"ok": False, "error": "bad hwm"})
                start = int(qs["hwm"][0])
            except Exception:
                return self._json(400, {"ok": False, "error": "bad hwm"})
            if start < 0:
                return self._json(400, {"ok": False, "error": "bad hwm"})
        t0 = time.monotonic()
        events, raws, new_off, note = _read_mirror_tail(start)
        elapsed_ms = int((time.monotonic() - t0) * 1000)
        if events is None:
            return self._json(502, {"ok": False, "error": note or "mirror unreachable",
                                    "file": EVENTS_FILE})
        if bare:
            _hwm_set(EVENTS_FILE, new_off)
        total = _total_lines()
        # Superset body: serves BOTH pane contracts seen in the wild —
        #   {events: [...]}  (parsed objects) and {delivered: [raw strings]}
        #   + telemetry {total_lines, elapsed_ms}. No interpretation added.
        body = {"ok": True, "file": EVENTS_FILE, "events": events,
                "delivered": raws, "start": start, "hwm": new_off,
                "count": len(events), "total_lines": total,
                "elapsed_ms": elapsed_ms}
        if note:
            body["note"] = note
        self._json(200, body)

    def do_POST(self):
        route = urlparse(self.path).path
        # GLM 5.4 H1: HTTP desync guards -- reject chunked/duplicate length,
        # and always drop the connection on early error replies.
        te = (self.headers.get("Transfer-Encoding") or "").strip()
        if te:
            self.close_connection = True
            return self._json(400, {"ok": False,
                                    "error": "transfer-encoding not accepted"})
        cls = self.headers.get_all("Content-Length") or []
        if len(cls) > 1:
            self.close_connection = True
            return self._json(400, {"ok": False,
                                    "error": "conflicting content-length"})
        if not self._rate_ok(self.client_address[0]):
            self.close_connection = True
            return self._json(429, {"ok": False,
                                    "error": "too many submissions, slow down"})
        if route == "/guess":
            # v2: number-only contract — a guess IS a number in 0..1
            return self._forward_talk(GUESS_PREFIX, "empty guess",
                                      "guess payload over {} chars",
                                      number_only=True)
        if route != "/claim":
            return self._json(404, {"ok": False, "error": "not found"})
        return self._forward_talk(CLAIM_PREFIX, "empty claim",
                                  "claim payload over {} chars")

    def _forward_talk(self, prefix, empty_err, cap_err_fmt, number_only=False):
        try:
            length = int(self.headers.get("Content-Length", 0) or 0)
        except Exception:
            return self._json(400, {"ok": False, "error": "bad length"})
        if length <= 0:
            # audit P1-1: negative/zero length would block read(-1) forever
            self.close_connection = True
            return self._json(400, {"ok": False, "error": "bad length"})
        if length > BODY_CAP:
            self.close_connection = True
            return self._json(413, {"ok": False, "error": "body too large"})
        body = self.rfile.read(length)

        text = None
        bad_pred = False
        obj = None
        try:
            obj = json.loads(body.decode("utf-8"))
        except Exception:
            obj = None
        try:
            if isinstance(obj, dict):
                # v3 fix: when number_only, free-text keys MUST NOT bypass the
                # number contract (GLM 5.4 audit P1 — /guess "text" key leak).
                if not number_only:
                    for key in ("text", "claim", "message"):
                        if isinstance(obj.get(key), str) and obj[key].strip():
                            text = obj[key]
                            break
                # v2 guess: boolean/None pred is not a number.
                if text is None and "pred" in obj:
                    if isinstance(obj["pred"], bool) or obj["pred"] is None:
                        bad_pred = True
                    else:
                        try:
                            x = float(obj["pred"])
                            if 0.0 <= x <= 1.0:
                                text = "agent=public pred=" + repr(x)
                            else:
                                bad_pred = True
                        except (TypeError, ValueError):
                            bad_pred = True
        except Exception:
            pass
        if text is None:
            raw_text = body.decode("utf-8", "replace")
            # form fallback (GET /guess pane / curl AC4): pred=0.42
            # v2: /guess accepts ONLY a pred=; /claim keeps pred|text fallback
            pat = (r"(?:^|&)pred=" if number_only
                   else r"(?:^|&)(?:pred|text)=")
            m = re.search(pat + r"([^&]*)", raw_text)
            if m:
                try:
                    x = float(unquote_plus(m.group(1)))
                    if 0.0 <= x <= 1.0:
                        text = "agent=public pred=" + repr(x)
                    else:
                        bad_pred = True
                except (TypeError, ValueError):
                    bad_pred = True
        if text is None:
            if bad_pred or number_only:
                # v2: a guess IS a number in 0..1 — reject everything else
                # instead of leaking raw junk frames to Omega's atom feed
                return self._json(400, {"ok": False,
                                        "error": "guess must be a number in 0..1"})
            text = raw_text
        payload = text.strip()
        if not payload:
            return self._json(400, {"ok": False, "error": empty_err})
        # GLM 5.4 M1 + Omega parity verdict (#4 verbatim): frames with control
        # chars are REJECTED outright -- anything that passes stays byte-exact.
        # (Stripping would normalize an accepted frame, which the contract
        # forbids; rejection preserves verbatim end-to-end.)
        if any(1 <= ord(ch) < 32 for ch in payload if ch != "\t"):
            return self._json(400, {"ok": False,
                                    "error": "control characters not accepted"})
        if len(payload) > PAYLOAD_CAP:
            self.close_connection = True
            return self._json(413, {"ok": False, "error": cap_err_fmt.format(PAYLOAD_CAP)})
        # forward VERBATIM through the omega-talk channel. One attempt.
        frame = prefix + payload
        # Omega's queued hardening (paranoid pass 2026-12-12): frames forwarded
        # by the glass carry an UNFORGEABLE origin signature so her runtime can
        # provenance-verify them and route public claims to an observation-only
        # lane. The frame TEXT stays byte-verbatim (contract); the tag rides in
        # the JSON envelope next to it.
        data_obj = {"text": frame}
        if ORIGIN_SECRET:
            sig = hashlib.sha256(
                (ORIGIN_SECRET + "|" + frame).encode("utf-8")).hexdigest()[:16]
            data_obj["origin"] = "arena-glass-public"
            data_obj["sig"] = sig
        data = json.dumps(data_obj).encode("utf-8")
        req = urllib.request.Request(TALK_URL, data=data,
                                     headers={"Content-Type": "application/json"},
                                     method="POST")
        try:
            with urllib.request.urlopen(req, timeout=EXEC_TIMEOUT) as resp:
                upstream = resp.read()
        except Exception as exc:
            # GLM 5.4 M2: generic client error; upstream detail stays server-side
            try:
                log_line = "forward_talk failure: {!r}".format(exc)
                with open(LOG_FILE, "a", encoding="utf-8") as f:
                    f.write("{} {}\n".format(
                        datetime.now(timezone.utc).isoformat(), log_line))
            except Exception:
                pass
            return self._json(502, {"ok": False, "error": "omega-talk unreachable"})
        try:
            reply = json.loads(upstream.decode("utf-8", "replace"))
        except Exception:
            reply = {"raw": upstream.decode("utf-8", "replace")[:2000]}
        out = dict(reply) if isinstance(reply, dict) else {"reply": reply}
        out["claim"] = payload                              # verbatim echo
        out["transport"] = "glass passthrough (no interpretation)"
        self.close_connection = True  # audit P2-2: no pipelined POST desync
        self._json(200, out)

    def log_message(self, fmt, *args):  # quiet, journal-readable
        # v3 hardening (WSL2 disk-I/O waves): per-request disk writes stall the
        # accept loop under I/O bursts. Only errors and POSTs hit the disk.
        s = fmt % args
        if " 200 -" in s or " 304 -" in s:
            return
        # v36 attribution fields (audit follow-up): peer + forwarding header +
        # short UA so future hostile traffic can be characterized. Tailscale's
        # edge may not forward the real client IP (privacy by design) - when
        # X-Forwarded-For is absent the peer is the edge relay itself.
        peer = "-"
        xff = "-"
        ua = "-"
        try:
            peer = "{}:{}".format(self.client_address[0],
                                  self.client_address[1])
            xff = (self.headers.get("X-Forwarded-For") or "-")[:80]
            ua = (self.headers.get("User-Agent") or "-")[:100]
        except Exception:
            pass
        try:
            with open(LOG_FILE, "a", encoding="utf-8") as f:
                f.write("{} {} | peer={} xff={} ua=\"{}\"\n".format(
                    datetime.now(timezone.utc).isoformat(), s, peer, xff, ua))
        except Exception:
            pass


def main():
    server = ThreadingHTTPServer((BIND, PORT), GlassHandler)
    server.daemon_threads = True
    print("arena-glass v3 on {}:{}  contract=MeTTa-max (transport only)".format(BIND, PORT),
          flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
