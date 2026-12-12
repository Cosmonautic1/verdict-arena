// arena_glass.rs — VERDICT ARENA glass v3, Rust port of glass/arena_glass.py
// MeTTa-max contract (Emil 2026-11-11 "vi kör"): ALL app logic lives in
// Omega's atoms. This file is TRANSPORT ONLY: static pane + two proxies.
// No scoring. No verdicts. No filtering. If judgment appears here, delete it.
//
// Parity notes (mirror py exactly even where "improvable"):
//  - banner.png serves as application/octet-stream (PNG absent from py MIME map)
//  - GET bodies are not drained (py leaves them; next read misparses -> close)
//  - log filter is TEXTUAL: skip rendered lines containing " 200 -" / " 304 -"
//  - POST rate-limit counts before route dispatch (404s consume rate too)
//  - lone-surrogate \uXXXX escapes degrade to U+FFFD (py would round-trip them)
//  - json re-dump uses py style: ensure_ascii, separators (", ", ": ")

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ------------------------- config -------------------------

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

#[derive(Clone)]
struct Cfg {
    port: u16,
    bind: String,
    pwa_dir: String,
    state_file: String,
    log_file: String,
    omega_container: String,
    mirror_dir: String,
    events_file: String,
    talk_url: String,
    talk_health_url: String,
}

fn load_cfg() -> Cfg {
    let talk_base = env_or("ARENA_TALK_BASE", "http://127.0.0.1:8127");
    Cfg {
        port: env_or("ARENA_PORT", "8100").trim().parse().unwrap_or(8100),
        bind: env_or("ARENA_BIND", "127.0.0.1"),
        pwa_dir: env_or("ARENA_PWA_DIR", "./web"),
        state_file: env_or("ARENA_STATE_FILE", "./glass_state.json"),
        log_file: env_or("ARENA_LOG_FILE", "./glass.log"),
        omega_container: env_or("ARENA_OMEGA_CONTAINER", "AION"),
        mirror_dir: env_or("ARENA_MIRROR_DIR", "/data/engine/memory"),
        events_file: env_or("ARENA_EVENTS_FILE", "arena_events.jsonl"),
        talk_url: format!("{}/talk", talk_base),
        talk_health_url: format!("{}/", talk_base),
    }
}

// ------------------------- constants -------------------------

const SEP: &[u8] = b"__ARENA_GLASS_SEP__";
const MISS: &[u8] = b"__ARENA_GLASS_MISS__";
const EXEC_TIMEOUT: Duration = Duration::from_secs(10);
const PAYLOAD_CAP: usize = 4000;
const BODY_CAP: usize = 65536;
const MAX_TAIL_BYTES: i64 = 300000;
const RATE_MAX: u32 = 60;
const RATE_WINDOW: f64 = 60.0;
const HEALTH_TTL: f64 = 6.0;
const MISSING_LIB: &[u8] =
    b"; library temporarily unreachable - honest empty, nothing faked\n";

const GUESS_PREFIX: &str = "ARENA-GUESS: ";
const CLAIM_PREFIX: &str = "ARENA-CLAIM: ";

const CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; \
style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; \
connect-src 'self'; font-src 'self' data:; object-src 'none'; \
base-uri 'self'; form-action 'self'";

// GET /guess fallback pane (bytes): standalone form for curl/simple browsers.
// The PWA's GUESS tab is the primary UI; this is the transport's own hop.
const GUESS_FORM_HTML: &[u8] = b"<!doctype html><html><head><meta charset='utf-8'>\
<title>arena guess</title></head><body style='background:#120b1f;\
color:#e8e0f5;font-family:monospace;max-width:560px;margin:48px auto'>\
<h2>public guess &middot; transport only</h2>\
<p>Your guess (0..1) is forwarded verbatim as\
 <code>ARENA-GUESS: agent=public pred=&lt;x&gt;</code> to omega-talk.\
 The glass judges nothing; her MeTTa atom scores it.</p>\
<form method='POST' action='/guess'>\
<input type='number' name='pred' min='0' max='1' step='0.0001' required> \
<button type='submit'>SEND GUESS</button></form>\
<p style='color:#8f7fb0'>same atoms score minds and public</p>\
</body></html>";

fn mime_for(ext: &str) -> &'static str {
    match ext {
        ".html" => "text/html; charset=utf-8",
        ".js" => "application/javascript; charset=utf-8",
        ".webmanifest" => "application/manifest+json",
        ".svg" => "image/svg+xml",
        ".css" => "text/css; charset=utf-8",
        ".json" => "application/json",
        ".ico" => "image/x-icon",
        _ => "application/octet-stream", // py: MIME.get(ext, default); no ".png" key
    }
}

const STATIC_FILES: [&str; 7] = [
    "index.html",
    "manifest.webmanifest",
    "sw.js",
    "icon.svg",
    "style.css",
    "app.js",
    "banner.png",
];

// ------------------------- small utils -------------------------

fn shlex_quote(s: &str) -> String {
    // mirror of python shlex.quote
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-')
    });
    if safe {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

// Howard Hinnant's civil_from_days: days since 1970-01-01 -> (y, m, d)
fn civil_from_days(z0: i64) -> (i64, u32, u32) {
    let z = z0 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

const WD: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MO: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn unix_now() -> (i64, u32) {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs() as i64, d.subsec_micros())
}

// email.utils.formatdate(usegmt=True) style
fn http_date_now() -> String {
    let (secs, _) = unix_now();
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    let wd = WD[((days % 7 + 7) % 7 + 4) as usize % 7]; // 1970-01-01 was Thursday
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        wd,
        d,
        MO[(mo - 1) as usize],
        y,
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

// datetime.now(timezone.utc).isoformat() -> "2026-12-19T21:04:56.123456+00:00"
fn iso_now() -> String {
    let (secs, micros) = unix_now();
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}+00:00",
        y,
        mo,
        d,
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60,
        micros
    )
}

// python repr(f64): shortest roundtrip digits, py fixed/exp thresholds
fn py_repr_f64(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x < 0.0 { "-inf".to_string() } else { "inf".to_string() };
    }
    let neg = x.is_sign_negative();
    let a = x.abs();
    if a == 0.0 {
        return if neg { "-0.0" } else { "0.0" }.to_string();
    }
    let es = format!("{:e}", a); // Rust LowerExp = shortest roundtrip, e.g. "5e-2"
    let (mant, exp) = match es.split_once('e') {
        Some(p) => p,
        None => return es, // unreachable for finite f64
    };
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let decpt = exp + 1;
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    // py repr: exponential iff decpt <= -4 || decpt > 16 (pystrtod.c mode 'r')
    if decpt <= -4 || decpt > 16 {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        let ev = decpt - 1;
        if ev < 0 {
            out.push_str(&format!("-{:02}", -ev));
        } else {
            out.push_str(&format!("+{:02}", ev));
        }
    } else if decpt <= 0 {
        out.push_str("0.");
        for _ in 0..(-decpt) {
            out.push('0');
        }
        out.push_str(digits);
    } else if (decpt as usize) >= digits.len() {
        out.push_str(digits);
        for _ in 0..(decpt as usize - digits.len()) {
            out.push('0');
        }
        out.push_str(".0");
    } else {
        out.push_str(&digits[..decpt as usize]);
        out.push('.');
        out.push_str(&digits[decpt as usize..]);
    }
    out
}

// ------------------------- JSON (py-parity parse + dump) -------------------------

// Order-preserving object (py dict semantics), py-number fidelity:
//  - digit-only tokens -> I64, else verbatim Raw (py ints are arbitrary precision)
//  - tokens with . e E -> F; inf results dump as Infinity/-Infinity (py json)
#[derive(Clone, Debug, PartialEq)]
enum J {
    Null,
    Bool(bool),
    I64(i64),
    Raw(String), // big int, decimal digits verbatim
    F(f64),
    S(String),
    A(Vec<J>),
    O(Vec<(String, J)>),
}

impl J {
    fn get(&self, key: &str) -> Option<&J> {
        match self {
            J::O(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn set(&mut self, key: &str, val: J) {
        if let J::O(pairs) = self {
            match pairs.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1 = val,
                None => pairs.push((key.to_string(), val)),
            }
        }
    }
}

fn escape_json_string(s: &str) -> String {
    // py json.dumps ensure_ascii=True: ESCAPE_ASCII = ([\\"]|[^\ -~])
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        let cp = c as u32;
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            _ => {
                if cp < 0x20 || cp > 0x7e {
                    if cp <= 0xffff {
                        out.push_str(&format!("\\u{:04x}", cp));
                    } else {
                        let n = cp - 0x10000;
                        let hi = 0xd800 + (n >> 10);
                        let lo = 0xdc00 + (n & 0x3ff);
                        out.push_str(&format!("\\u{:04x}\\u{:04x}", hi, lo));
                    }
                } else {
                    out.push(c);
                }
            }
        }
    }
    out.push('"');
    out
}

// json.dumps float: float.__repr__ with Infinity/NaN literals
fn json_float(f: f64) -> String {
    if f.is_nan() {
        "NaN".to_string()
    } else if f.is_infinite() {
        if f > 0.0 { "Infinity".to_string() } else { "-Infinity".to_string() }
    } else {
        py_repr_f64(f)
    }
}

fn dumps(v: &J) -> String {
    match v {
        J::Null => "null".to_string(),
        J::Bool(b) => (if *b { "true" } else { "false" }).to_string(),
        J::I64(n) => n.to_string(),
        J::Raw(s) => s.clone(),
        J::F(f) => json_float(*f),
        J::S(s) => escape_json_string(s),
        J::A(items) => {
            let parts: Vec<String> = items.iter().map(dumps).collect();
            format!("[{}]", parts.join(", "))
        }
        J::O(pairs) => {
            let parts: Vec<String> = pairs
                .iter()
                .map(|(k, v)| format!("{}: {}", escape_json_string(k), dumps(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

struct P<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> P<'a> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }
    fn lit(&mut self, word: &str) -> bool {
        if self.s.len() - self.i >= word.len() && &self.s[self.i..self.i + word.len()] == word.as_bytes()
        {
            self.i += word.len();
            true
        } else {
            false
        }
    }
    fn value(&mut self, depth: u32) -> Option<J> {
        if depth > 64 {
            return None; // recursion guard (py json also recurses, limits are similar)
        }
        self.ws();
        match self.peek()? {
            b'{' => {
                self.i += 1;
                let mut pairs = Vec::new();
                self.ws();
                if self.peek() == Some(b'}') {
                    self.i += 1;
                    return Some(J::O(pairs));
                }
                loop {
                    self.ws();
                    let key = match self.value(depth + 1)? {
                        J::S(k) => k,
                        _ => return None,
                    };
                    self.ws();
                    (self.peek() == Some(b':')).then(|| self.i += 1);
                    let v = self.value(depth + 1)?;
                    pairs.push((key, v));
                    self.ws();
                    match self.peek()? {
                        b',' => {
                            self.i += 1;
                            // py allows trailing whitespace, not trailing comma
                        }
                        b'}' => {
                            self.i += 1;
                            return Some(J::O(pairs));
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.peek() == Some(b']') {
                    self.i += 1;
                    return Some(J::A(items));
                }
                loop {
                    let v = self.value(depth + 1)?;
                    items.push(v);
                    self.ws();
                    match self.peek()? {
                        b',' => {
                            self.i += 1;
                        }
                        b']' => {
                            self.i += 1;
                            return Some(J::A(items));
                        }
                        _ => return None,
                    }
                }
            }
            b'"' => {
                self.i += 1;
                self.string()
            }
            b't' => self.lit("true").then_some(J::Bool(true)),
            b'f' => self.lit("false").then_some(J::Bool(false)),
            b'n' => self.lit("null").then_some(J::Null),
            b'N' => self.lit("NaN").then_some(J::F(f64::NAN)),
            b'I' => self.lit("Infinity").then_some(J::F(f64::INFINITY)),
            b'-' if self.lit("-Infinity") => Some(J::F(f64::NEG_INFINITY)),
            _ => self.number(),
        }
    }

    fn string(&mut self) -> Option<J> {
        let mut out = String::new();
        loop {
            let b = self.peek()?;
            self.i += 1;
            match b {
                b'"' => return Some(J::S(out)),
                b'\\' => {
                    let e = self.peek()?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let cp = self.hex4()?;
                            let ch = if (0xd800..=0xdbff).contains(&cp) {
                                // surrogate: py combines a following low surrogate
                                if self.peek() == Some(b'\\') && self.s.get(self.i + 1) == Some(&b'u')
                                {
                                    let save = self.i;
                                    self.i += 2;
                                    let lo = self.hex4()?;
                                    if (0xdc00..=0xdfff).contains(&lo) {
                                        let n = 0x10000
                                            + ((cp - 0xd800) << 10)
                                            + (lo - 0xdc00);
                                        char::from_u32(n).unwrap_or('\u{fffd}')
                                    } else {
                                        self.i = save;
                                        '\u{fffd}' // py keeps lone surrogates; we cannot
                                    }
                                } else {
                                    '\u{fffd}'
                                }
                            } else if (0xdc00..=0xdfff).contains(&cp) {
                                '\u{fffd}'
                            } else {
                                char::from_u32(cp).unwrap_or('\u{fffd}')
                            };
                            out.push(ch);
                        }
                        _ => return None,
                    }
                }
                _ => {
                    // copy raw utf-8 bytes through (valid input assumed; we run lossy upstream)
                    let start = self.i - 1;
                    let len = utf8_len(b);
                    if len == 0 || start + len > self.s.len() {
                        out.push('\u{fffd}');
                        continue;
                    }
                    self.i = start + len;
                    match std::str::from_utf8(&self.s[start..self.i]) {
                        Ok(st) => out.push_str(st),
                        Err(_) => out.push('\u{fffd}'),
                    }
                }
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        if self.i + 4 > self.s.len() {
            return None;
        }
        let mut v = 0u32;
        for k in 0..4 {
            let c = self.s[self.i + k];
            let d = match c {
                b'0'..=b'9' => (c - b'0') as u32,
                b'a'..=b'f' => (c - b'a' + 10) as u32,
                b'A'..=b'F' => (c - b'A' + 10) as u32,
                _ => return None,
            };
            v = v * 16 + d;
        }
        self.i += 4;
        Some(v)
    }

    fn number(&mut self) -> Option<J> {
        let start = self.i;
        let mut has_fp = false;
        while self.i < self.s.len() {
            match self.s[self.i] {
                b'0'..=b'9' | b'-' | b'+' => self.i += 1,
                b'.' | b'e' | b'E' => {
                    has_fp = true;
                    self.i += 1;
                }
                _ => break,
            }
        }
        if self.i == start {
            return None;
        }
        let tok = std::str::from_utf8(&self.s[start..self.i]).ok()?;
        if has_fp {
            let f: f64 = tok.parse().ok()?;
            Some(J::F(f))
        } else {
            match tok.parse::<i64>() {
                Ok(n) => Some(J::I64(n)),
                Err(_) => Some(J::Raw(tok.to_string())), // py big-int fidelity
            }
        }
    }
}

fn utf8_len(b: u8) -> usize {
    match b {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 0,
    }
}

fn parse_json(s: &[u8]) -> Option<J> {
    let mut p = P { s, i: 0 };
    let v = p.value(0)?;
    p.ws();
    if p.i == p.s.len() {
        Some(v)
    } else {
        None
    }
}

// bytes.splitlines(): splits on \n, \r, \r\n only (bytes semantics, not str)
fn byte_splitlines(raw: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < raw.len() {
        match raw[i] {
            b'\n' => {
                lines.push(&raw[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(&raw[start..i]);
                i += if raw.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < raw.len() {
        lines.push(&raw[start..]);
    }
    lines
}

// _parse_lines: decode utf-8 replace, strip, skip empty; JSON or {"raw": sline}
fn parse_lines(raw: &[u8]) -> (Vec<J>, Vec<String>) {
    let mut events = Vec::new();
    let mut raws = Vec::new();
    for line in byte_splitlines(raw) {
        let sline = String::from_utf8_lossy(line).trim().to_string();
        if sline.is_empty() {
            continue;
        }
        match parse_json(sline.as_bytes()) {
            Some(v) => events.push(v),
            None => events.push(J::O(vec![("raw".to_string(), J::S(sline.clone()))])),
        }
        raws.push(sline);
    }
    (events, raws)
}

// urllib.parse.unquote_plus on the pred/text form fallback group
fn unquote_plus(s: &str) -> String {
    let cs: Vec<char> = s.chars().collect();
    let mut bytes = Vec::with_capacity(cs.len());
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        if c == '+' {
            bytes.push(b' ');
            i += 1;
        } else if c == '%' {
            let h = |c: char| c.to_digit(16);
            if i + 2 < cs.len() && h(cs[i + 1]).is_some() && h(cs[i + 2]).is_some() {
                bytes.push((h(cs[i + 1]).unwrap() * 16 + h(cs[i + 2]).unwrap()) as u8);
                i += 3;
            } else {
                let mut b = [0u8; 4];
                bytes.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
                i += 1;
            }
        } else {
            let mut b = [0u8; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
            i += 1;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

// parse_qs(query, keep_blank_values=False): fields without '=' or with empty
// value are dropped; values are unquote_plus-decoded.
fn parse_qs(query: &str) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.find('=') {
            Some(pos) => (&part[..pos], &part[pos + 1..]),
            None => continue, // no '=' -> dropped by py parse_qs defaults
        };
        if v.is_empty() {
            continue; // blank values dropped
        }
        let key = unquote_plus(k);
        let val = unquote_plus(v);
        match out.iter_mut().find(|(k2, _)| *k2 == key) {
            Some((_, vals)) => vals.push(val),
            None => out.push((key, vec![val])),
        }
    }
    out
}

// ------------------------- shared state -------------------------

struct RateLimiter {
    hits: Mutex<HashMap<String, (Instant, u32)>>,
}

impl RateLimiter {
    fn new() -> Self {
        RateLimiter { hits: Mutex::new(HashMap::new()) }
    }
    fn ok(&self, ip: &str) -> bool {
        let now = Instant::now();
        let mut m = self.hits.lock().unwrap();
        let allow = match m.get_mut(ip) {
            None => {
                m.insert(ip.to_string(), (now, 1));
                true
            }
            Some((t0, c)) if now.duration_since(*t0).as_secs_f64() >= RATE_WINDOW => {
                *t0 = now;
                *c = 1;
                true
            }
            Some((_, c)) => {
                *c += 1;
                *c <= RATE_MAX
            }
        };
        // opportunistic GC so the map cannot grow unbounded (py: >4096, cut 2048)
        if m.len() > 4096 {
            let cutoff = now - Duration::from_secs_f64(RATE_WINDOW);
            let stale: Vec<String> = m
                .iter()
                .filter(|(_, (t0, _))| *t0 < cutoff)
                .map(|(k, _)| k.clone())
                .take(2048)
                .collect();
            for k in stale {
                m.remove(&k);
            }
        }
        allow
    }
}

// py EXEC_SEM = BoundedSemaphore(4): cap concurrent docker execs
struct ExecSem {
    n: Mutex<u32>,
    cv: Condvar,
}

struct SemGuard<'a>(&'a ExecSem);

impl<'a> SemGuard<'a> {
    fn acquire(sem: &'a ExecSem) -> SemGuard<'a> {
        let mut n = sem.n.lock().unwrap();
        while *n >= 4 {
            n = sem.cv.wait(n).unwrap();
        }
        *n += 1;
        SemGuard(sem)
    }
}

impl Drop for SemGuard<'_> {
    fn drop(&mut self) {
        let mut n = self.0.n.lock().unwrap();
        *n -= 1;
        self.0.cv.notify_one();
    }
}

// docker exec outcome; Ok only when rc == 0 (stdout may legitimately be empty)
enum ExecOut {
    Ok(Vec<u8>, Vec<u8>),      // stdout, stderr
    Failed(i32, Vec<u8>),      // returncode-ish, stderr
    Timeout,
    SpawnError(String),
}

fn docker_exec(cfg: &Cfg, sem: &ExecSem, cmd: &str) -> ExecOut {
    // _guard holds the semaphore across the whole exec (py: `with EXEC_SEM:`)
    let _guard = SemGuard::acquire(sem);
    let child = Command::new("docker")
        .args(["exec", &cfg.omega_container, "sh", "-c", cmd])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child: Child = match child {
        Ok(c) => c,
        Err(e) => return ExecOut::SpawnError(format!("upstream error: {:?}", e)),
    };
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    // reader threads prevent pipe-full deadlock on 300KB tails
    let th_out = thread::spawn(move || {
        let mut v = Vec::new();
        let _ = so.read_to_end(&mut v);
        v
    });
    let th_err = thread::spawn(move || {
        let mut v = Vec::new();
        let _ = se.read_to_end(&mut v);
        v
    });
    let t0 = Instant::now();
    let mut st: Option<std::process::ExitStatus> = None;
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => {
                st = Some(s);
                break;
            }
            Ok(None) => {
                if t0.elapsed() >= EXEC_TIMEOUT {
                    timed_out = true;
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return ExecOut::SpawnError(format!("upstream error: {:?}", e)),
        }
    }
    if timed_out {
        let _ = child.kill();
        let _ = child.wait();
        return ExecOut::Timeout;
    }
    let stdout = th_out.join().unwrap_or_default();
    let stderr = th_err.join().unwrap_or_default();
    let st = st.unwrap();
    match st.code() {
        Some(0) => ExecOut::Ok(stdout, stderr),
        Some(c) => ExecOut::Failed(c, stderr),
        None => ExecOut::Failed(-st.into_raw_unix(), stderr), // signal -> negative (py style)
    }
}

trait IntoRawUnix { fn into_raw_unix(&self) -> i32; }
#[cfg(unix)]
impl IntoRawUnix for std::process::ExitStatus {
    fn into_raw_unix(&self) -> i32 {
        use std::os::unix::process::ExitStatusExt;
        self.into_raw()
    }
}
#[cfg(not(unix))]
impl IntoRawUnix for std::process::ExitStatus {
    fn into_raw_unix(&self) -> i32 { 255 }
}

fn tail200(v: &[u8]) -> String {
    let start = v.len().saturating_sub(200);
    String::from_utf8_lossy(&v[start..]).into_owned()
}

// ------------------------- hwm state file -------------------------

// reads {"files": {fname: {"hwm": N}}} -> the files map (order preserved)
fn hwm_state_files(cfg: &Cfg) -> Option<J> {
    let data = std::fs::read(&cfg.state_file).ok()?;
    parse_json(&data).and_then(|v| v.get("files").cloned())
}

// int(files.get(fname, {}).get("hwm", 0)) — py would crash handler on garbage;
// we choose a safe 0 (deviation noted in report, only reachable with corrupt state)
fn hwm_num_to_i64(v: Option<&J>) -> i64 {
    match v {
        Some(J::I64(n)) => *n,
        Some(J::F(f)) => *f as i64,
        Some(J::Raw(s)) => s.trim().parse().unwrap_or(0),
        Some(J::S(s)) => s
            .trim()
            .parse::<i64>()
            .or_else(|_| s.trim().parse::<f64>().map(|f| f as i64))
            .unwrap_or(0),
        _ => 0,
    }
}

fn hwm_get(cfg: &Cfg) -> i64 {
    match hwm_state_files(cfg) {
        Some(J::O(pairs)) => pairs
            .iter()
            .find(|(k, _)| k == &cfg.events_file)
            .and_then(|(_, v)| hwm_num_to_i64(v.get("hwm")).into())
            .unwrap_or(0),
        _ => 0,
    }
}

fn hwm_get_wrap(cfg: &Cfg, files: Option<J>) -> i64 {
    match files {
        Some(J::O(pairs)) => pairs
            .iter()
            .find(|(k, _)| k == &cfg.events_file)
            .map(|(_, v)| hwm_num_to_i64(v.get("hwm")))
            .unwrap_or(0),
        _ => 0,
    }
}

// _hwm_set: read-modify-write via STATE_FILE + ".tmp" then os.replace (atomic)
fn hwm_set(cfg: &Cfg, value: i64) {
    let _guard = HWM_LOCK.lock().unwrap();
    let mut root = match std::fs::read(&cfg.state_file) {
        Ok(data) => parse_json(&data).unwrap_or_else(|| J::O(vec![])),
        Err(_) => J::O(vec![]),
    };
    if !matches!(root, J::O(_)) {
        root = J::O(vec![]);
    }
    if root.get("files").is_none() || !matches!(root.get("files"), Some(J::O(_))) {
        root.set("files", J::O(vec![]));
    }
    root.set("files", {
        let mut files = match root.get("files") {
            Some(f @ J::O(_)) => f.clone(),
            _ => J::O(vec![]),
        };
        files.set(&cfg.events_file, J::O(vec![("hwm".to_string(), J::I64(value))]));
        files
    });
    let tmp = format!("{}.tmp", cfg.state_file);
    if let Ok(mut f) = std::fs::File::create(&tmp) {
        if f.write_all(dumps(&root).as_bytes()).is_ok() {
            let _ = std::fs::rename(&tmp, &cfg.state_file);
        }
    }
}

static HWM_LOCK: Mutex<()> = Mutex::new(());

// ------------------------- mirror (docker execs) -------------------------

struct Tail {
    ev: Option<(Vec<J>, Vec<String>)>,
    new_off: i64,
    note: Option<String>,
}

// _read_mirror_tail: one docker exec per poll: size probe + byte-tail from start
fn read_mirror_tail(cfg: &Cfg, sem: &ExecSem, start: i64) -> Tail {
    let path = format!("{}/{}", cfg.mirror_dir, cfg.events_file);
    let p = shlex_quote(&path);
    let cmd = format!(
        r#"if [ -f {p} ]; then sz=$(wc -c < {p}); lim=$((sz > {m} ? sz - {m} : 0)); st={n0}; [ "$st" -lt "$lim" ] && st=$lim; [ "$st" -gt "$sz" ] && st=$sz; if [ "$st" -gt 0 ]; then echo "$sz TRIM=$st"; else echo "$sz"; fi; echo {s}; tail -c +$((st + 1)) {p}; else echo {m2}; fi"#,
        p = p,
        m = MAX_TAIL_BYTES,
        n0 = start,
        s = String::from_utf8_lossy(SEP),
        m2 = String::from_utf8_lossy(MISS),
    );
    let out = match docker_exec(cfg, sem, &cmd) {
        ExecOut::Ok(o, _) => o,
        ExecOut::Failed(rc, stderr) => {
            return Tail {
                ev: None,
                new_off: start,
                note: Some(format!("upstream rc={} err={}", rc, tail200(&stderr))),
            }
        }
        ExecOut::Timeout => {
            return Tail { ev: None, new_off: start, note: Some("upstream timeout".into()) }
        }
        ExecOut::SpawnError(msg) => {
            return Tail { ev: None, new_off: start, note: Some(msg) }
        }
    };
    // py: if SEP not in out -> MISS ? awaiting : malformed
    let sep_pos = find_sub(&out, SEP);
    if sep_pos.is_none() {
        if find_sub(&out, MISS).is_some() {
            return Tail {
                ev: Some((vec![], vec![])),
                new_off: 0,
                note: Some("awaiting first event".into()),
            };
        }
        return Tail {
            ev: None,
            new_off: start,
            note: Some("malformed upstream reply".into()),
        };
    }
    let sp = sep_pos.unwrap();
    let (head, raw) = (&out[..sp], &out[sp + SEP.len()..]);
    // py: if head.strip() == MISS.strip() -> awaiting first event
    if head.trim_ascii() == MISS {
        return Tail {
            ev: Some((vec![], vec![])),
            new_off: 0,
            note: Some("awaiting first event".into()),
        };
    }
    let toks: Vec<&[u8]> = head
        .split(|b: &u8| b.is_ascii_whitespace())
        .filter(|t| !t.is_empty())
        .collect();
    if toks.is_empty() {
        return Tail {
            ev: None,
            new_off: start,
            note: Some("malformed upstream reply".into()),
        };
    }
    let size = match std::str::from_utf8(toks[0]) {
        Ok(s) => match s.trim().parse::<i64>() {
            Ok(n) => n,
            Err(_) => {
                return Tail {
                    ev: None,
                    new_off: start,
                    note: Some("malformed upstream reply".into()),
                }
            }
        },
        Err(_) => {
            return Tail {
                ev: None,
                new_off: start,
                note: Some("malformed upstream reply".into()),
            }
        }
    };
    let mut trim_start = start;
    if toks.len() > 1 {
        if let Some(rest) = toks[1].strip_prefix(b"TRIM=".to_vec().as_slice()) {
            if let Ok(s) = std::str::from_utf8(rest) {
                if let Ok(n) = s.trim().parse::<i64>() {
                    trim_start = n;
                }
            }
        }
    }
    // py note precedence: trim > past-eof > none
    let note = if trim_start > start {
        Some(format!(
            "events window trimmed to last {} bytes (public cap)",
            MAX_TAIL_BYTES
        ))
    } else if start > size {
        Some("file replaced or truncated; cursor clamped to new end".to_string())
    } else {
        None
    };
    // only complete lines are consumed (bytes past last \n stay for next poll)
    let last_nl = raw.iter().rposition(|b| *b == b'\n');
    let new_off = match last_nl {
        None => trim_start,
        Some(pos) => trim_start + pos as i64 + 1,
    };
    let window: &[u8] = match last_nl {
        Some(pos) => &raw[..pos + 1],
        None => &[],
    };
    let (ev, raws) = parse_lines(window);
    Tail { ev: Some((ev, raws)), new_off, note }
}

fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

// _total_lines: transport telemetry only
fn total_lines(cfg: &Cfg, sem: &ExecSem) -> i64 {
    let p = shlex_quote(&format!("{}/{}", cfg.mirror_dir, cfg.events_file));
    let cmd = format!("if [ -f {p} ]; then wc -l < {p}; else echo 0; fi", p = p);
    match docker_exec(cfg, sem, &cmd) {
        ExecOut::Ok(o, _) => {
            let s = String::from_utf8_lossy(&o).trim().to_string();
            if s.is_empty() {
                0
            } else {
                s.parse::<i64>().unwrap_or(-1)
            }
        }
        ExecOut::Failed(..) => -1, // stdout discarded by Failed; telemetry -1
        ExecOut::Timeout => -1,
        ExecOut::SpawnError(_) => -1,
    }
}

// _atoms body: cat the checksummed arena-core library
fn atoms_body(cfg: &Cfg, sem: &ExecSem) -> Vec<u8> {
    let p = shlex_quote(&format!("{}/{}", cfg.mirror_dir, "arena_core_v06.metta"));
    match docker_exec(cfg, sem, &format!("cat {}", p)) {
        ExecOut::Ok(o, _) => o, // py: rc==0 stdout, even if empty
        _ => MISSING_LIB.to_vec(),
    }
}

// ------------------------- omega-talk channel -------------------------

fn parse_http_url(url: &str) -> Option<(String, u16, String)> {
    // (host, port, request-path) for http:// urls only
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match hostport.rfind(':') {
        Some(i) if !hostport[i + 1..].is_empty()
            && hostport[i + 1..].chars().all(|c| c.is_ascii_digit())
            && i > hostport.rfind(']').unwrap_or(0) =>
        {
            (hostport[..i].to_string(), hostport[i + 1..].parse().ok()?)
        }
        _ => (hostport.to_string(), 80),
    };
    Some((host, port, path))
}

fn connect_host(host: &str, port: u16, timeout: Duration) -> Option<TcpStream> {
    let addrs = (host, port).to_socket_addrs().ok()?.next()?;
    TcpStream::connect_timeout(&addrs, timeout).ok()
}

// _omega_talk_up: GET TALK_HEALTH_URL, status < 500 means ALIVE (3s budget)
fn talk_up(cfg: &Cfg, cache: &Mutex<Option<(Instant, bool)>>) -> bool {
    let now = Instant::now();
    {
        let c = cache.lock().unwrap();
        if let Some((t0, up)) = *c {
            if now.duration_since(t0).as_secs_f64() < HEALTH_TTL {
                return up;
            }
        }
    }
    let up = probe_talk(cfg);
    let mut c = cache.lock().unwrap();
    *c = Some((now, up));
    up
}

fn probe_talk(cfg: &Cfg) -> bool {
    let (host, port, path) = match parse_http_url(&cfg.talk_health_url) {
        Some(p) => p,
        None => return false,
    };
    let mut stream = match connect_host(&host, port, Duration::from_secs(3)) {
        Some(s) => s,
        None => return false,
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\n\r\n",
        if path.is_empty() { "/" } else { &path },
        host,
        port
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 65536 {
                    break;
                }
                // status line is enough
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.windows(2).any(|w| w == b"\n\n") {
                    break;
                }
            }
            Err(_) => return false,
        }
    }
    let line = String::from_utf8_lossy(&buf);
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<i32>().ok())
        .unwrap_or(999); // unparseable -> not <500 -> down
    // py: status < 500 (or 0 < HTTPError.code < 500) => up
    status < 500 && status >= 100
}

// forward ONE verbatim frame through omega-talk; Ok(body bytes) on 2xx/3xx
// (py urllib raises HTTPError on >=400 which its `except Exception` maps to 502)
fn talk_post(cfg: &Cfg, frame: &str) -> Result<Vec<u8>, String> {
    let (host, port, path) = match parse_http_url(&cfg.talk_url) {
        Some(p) => p,
        None => return Err("bad talk url".to_string()),
    };
    let data = dumps(&J::O(vec![("text".to_string(), J::S(frame.to_string()))])).into_bytes();
    let mut stream = match connect_host(&host, port, EXEC_TIMEOUT) {
        Some(s) => s,
        None => return Err("connect failed".to_string()),
    };
    let _ = stream.set_read_timeout(Some(EXEC_TIMEOUT));
    let _ = stream.set_write_timeout(Some(EXEC_TIMEOUT));
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        path,
        host,
        port,
        data.len()
    );
    let mut full = req.into_bytes();
    full.extend_from_slice(&data);
    if stream.write_all(&full).is_err() {
        return Err("write failed".to_string());
    }
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > BODY_CAP * 4 {
                    break;
                }
            }
            Err(_) => return Err("read failed".to_string()),
        }
    }
    // split status/headers/body
    let hdr_end = find_sub(&buf, b"\r\n\r\n").unwrap_or(buf.len());
    let head = String::from_utf8_lossy(&buf[..hdr_end]).into_owned();
    let body = if hdr_end < buf.len() { buf[hdr_end + 4..].to_vec() } else { Vec::new() };
    let code = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<i32>().ok())
        .unwrap_or(0);
    if code >= 400 || code == 0 {
        return Err(format!("talk http status {}", code));
    }
    Ok(body)
}


use std::io::Read as _;
use std::io::Write as _;
// ------------------------- HTTP server -------------------------
// Port of py GlassHandler(BaseHTTPRequestHandler, HTTP/1.1, timeout=30)
// + ThreadingHTTPServer main(). std-only; thread per connection.

const SERVER_ID: &str = "ArenaGlass/3.0";
const HEAD_CAP: usize = 65536;

struct Ctx {
    cfg: Cfg,
    sem: ExecSem,
    rate: RateLimiter,
    health_cache: Mutex<Option<(Instant, bool)>>,
}

struct Req {
    method: String,
    path: String,
    query: String,
    version: String,
    headers: Vec<(String, String)>, // names lowercased, values trimmed
}

enum HeadParse {
    Ok(Req),
    Bad, // malformed/oversized head -> 400 + close (py send_error)
    Eof, // idle timeout / closed -> silent close (py handler timeout=30)
}

fn hget<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
        .collect()
}

fn read_head(stream: &mut TcpStream, buf: &mut Vec<u8>) -> HeadParse {
    loop {
        if let Some(pos) = find_sub(buf, b"\r\n\r\n") {
            let head = buf[..pos].to_vec();
            let rest = buf[pos + 4..].to_vec();
            *buf = rest;
            return parse_head(head);
        }
        if buf.len() > HEAD_CAP {
            return HeadParse::Bad;
        }
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) => return HeadParse::Eof,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return HeadParse::Eof,
        }
    }
}

fn parse_head(head: Vec<u8>) -> HeadParse {
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut it = text.split('\n').map(|l| l.trim_end_matches('\r'));
    let first = match it.next() {
        Some(l) if !l.is_empty() => l,
        _ => return HeadParse::Eof, // py: blank request line -> silent close
    };
    let parts: Vec<&str> = first.split_whitespace().collect();
    if parts.len() != 3 || !parts[2].starts_with("HTTP/") {
        return HeadParse::Bad; // py: 400 Bad request syntax
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in it {
        if line.is_empty() {
            continue;
        }
        if let Some(col) = line.find(':') {
            // py parse_headers is lenient with malformed lines -> skip
            headers.push((
                line[..col].trim().to_ascii_lowercase(),
                line[col + 1..].trim().to_string(),
            ));
        }
    }
    let target = parts[1];
    let (path, query) = match target.find('?') {
        Some(q) => (target[..q].to_string(), target[q + 1..].to_string()),
        None => (target.to_string(), String::new()),
    };
    let path = match path.find('#') {
        Some(f) => path[..f].to_string(),
        None => path,
    };
    HeadParse::Ok(Req {
        method: parts[0].to_string(),
        path,
        query,
        version: parts[2].to_string(),
        headers,
    })
}

fn body_read(stream: &mut TcpStream, buf: &mut Vec<u8>, n: usize) -> Option<Vec<u8>> {
    let take = n.min(buf.len());
    let mut body: Vec<u8> = buf.drain(..take).collect();
    while body.len() < n {
        let mut chunk = [0u8; 8192];
        match stream.read(&mut chunk) {
            Ok(0) => return None, // premature EOF: stream unusable
            Ok(m) => body.extend_from_slice(&chunk[..m]),
            Err(_) => return None,
        }
    }
    Some(body)
}

struct Resp {
    code: u16,
    reason: &'static str,
    ctype: &'static str,
    cache: &'static str,
    acao: bool,
    body: Vec<u8>,
    close: bool,
}

fn reason_of(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Request Entity Too Large", // py http.server phrase
        429 => "Too Many Requests",
        501 => "Unsupported Method",
        502 => "Bad Gateway",
        _ => "Internal Server Error",
    }
}

fn rjson(code: u16, v: &J) -> Resp {
    Resp {
        code,
        reason: reason_of(code),
        ctype: "application/json; charset=utf-8",
        cache: "no-store",
        acao: false,
        body: dumps(v).into_bytes(),
        close: false,
    }
}

fn jerr(code: u16, msg: &str, close: bool) -> Resp {
    let v = J::O(vec![
        ("ok".to_string(), J::Bool(false)),
        ("error".to_string(), J::S(msg.to_string())),
    ]);
    let mut r = rjson(code, &v);
    r.close = close;
    r
}

fn write_resp(stream: &mut TcpStream, r: &Resp, keep_alive_ok: bool) -> std::io::Result<()> {
    // SEC_HEADERS on every response (py _send_sec_headers)
    let mut h = format!(
        "HTTP/1.1 {} {}\r\nServer: {}\r\nDate: {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: {}\r\nCache-Control: {}\r\n",
        r.code,
        r.reason,
        SERVER_ID,
        http_date_now(),
        r.ctype,
        r.body.len(),
        CSP,
        r.cache
    );
    if r.acao {
        h.push_str("Access-Control-Allow-Origin: *\r\n");
    }
    if r.close || !keep_alive_ok {
        h.push_str("Connection: close\r\n");
    }
    h.push_str("\r\n");
    stream.write_all(h.as_bytes())?;
    stream.write_all(&r.body)?;
    stream.flush()
}

fn parse_py_float(s: &str) -> Option<f64> {
    // py float(): surrounding whitespace tolerated
    s.trim().parse::<f64>().ok()
}

fn pred_to_text(x: f64) -> Option<String> {
    if (0.0..=1.0).contains(&x) {
        Some(format!("agent=public pred={}", py_repr_f64(x)))
    } else {
        None
    }
}

fn write_log(cfg: &Cfg, line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&cfg.log_file)
    {
        let _ = f.write_all(format!("{} {}\n", iso_now(), line).as_bytes());
    }
}

fn health_json(ctx: &Ctx, with_engine: bool) -> J {
    let mut p: Vec<(String, J)> = vec![
        ("ok".to_string(), J::Bool(true)),
        ("service".to_string(), J::S("arena-glass".to_string())),
        ("version".to_string(), J::S("v3".to_string())),
    ];
    if with_engine {
        p.push((
            "engine".to_string(),
            J::S(if talk_up(&ctx.cfg, &ctx.health_cache) {
                "up".to_string()
            } else {
                "down".to_string()
            }),
        ));
        p.push(("contract".to_string(), J::S("transport-only".to_string())));
    }
    p.push((
        "hwm".to_string(),
        hwm_state_files(&ctx.cfg).unwrap_or(J::O(vec![])),
    ));
    p.push(("now".to_string(), J::S(iso_now())));
    J::O(p)
}

fn events_route(ctx: &Ctx, req: &Req) -> Resp {
    let qs = parse_qs(&req.query);
    let bare = qs.iter().find(|(k, _)| k == "hwm").is_none();
    let start: i64 = if bare {
        hwm_get(&ctx.cfg)
    } else {
        let vals = &qs.iter().find(|(k, _)| k == "hwm").unwrap().1;
        let v0 = &vals[0];
        if v0.chars().count() > 24 {
            return jerr(400, "bad hwm", false);
        }
        match v0.trim().parse::<i64>() {
            Ok(n) => {
                if n < 0 {
                    return jerr(400, "bad hwm", false);
                }
                n
            }
            Err(_) => return jerr(400, "bad hwm", false),
        }
    };
    let t0 = Instant::now();
    let t = read_mirror_tail(&ctx.cfg, &ctx.sem, start);
    let elapsed_ms = t0.elapsed().as_millis() as i64;
    let (events, raws, new_off, note) = match t.ev {
        Some((ev, raws)) => (ev, raws, t.new_off, t.note),
        None => {
            let err = t.note.unwrap_or_else(|| "mirror unreachable".to_string());
            let v = J::O(vec![
                ("ok".to_string(), J::Bool(false)),
                ("error".to_string(), J::S(err)),
                ("file".to_string(), J::S(ctx.cfg.events_file.clone())),
            ]);
            return rjson(502, &v);
        }
    };
    if bare {
        hwm_set(&ctx.cfg, new_off);
    }
    let total = total_lines(&ctx.cfg, &ctx.sem);
    let count = events.len() as i64;
    let mut pairs: Vec<(String, J)> = vec![
        ("ok".to_string(), J::Bool(true)),
        ("file".to_string(), J::S(ctx.cfg.events_file.clone())),
        ("events".to_string(), J::A(events)),
        (
            "delivered".to_string(),
            J::A(raws.into_iter().map(J::S).collect()),
        ),
        ("start".to_string(), J::I64(start)),
        ("hwm".to_string(), J::I64(new_off)),
        ("count".to_string(), J::I64(count)),
        ("total_lines".to_string(), J::I64(total)),
        ("elapsed_ms".to_string(), J::I64(elapsed_ms)),
    ];
    if let Some(n) = note {
        pairs.push(("note".to_string(), J::S(n)));
    }
    rjson(200, &J::O(pairs))
}

fn static_route(ctx: &Ctx, route: &str) -> Resp {
    let fname = if route.is_empty() || route == "/" || route == "/index.html" {
        "index.html"
    } else {
        route.trim_start_matches('/')
    };
    if !STATIC_FILES.contains(&fname) {
        return jerr(404, "not found", false);
    }
    let body = match std::fs::read(format!("{}/{}", ctx.cfg.pwa_dir, fname)) {
        Ok(b) => b,
        Err(_) => return jerr(404, "pane file missing", false),
    };
    let ext = match fname.rfind('.') {
        Some(i) => &fname[i..],
        None => "",
    };
    let cache: &'static str = if ext == ".html" || ext == ".js" {
        "no-cache"
    } else {
        "max-age=300"
    };
    Resp {
        code: 200,
        reason: "OK",
        ctype: mime_for(ext),
        cache,
        acao: false,
        body,
        close: false,
    }
}

fn post_route(ctx: &Ctx, ip: &str, req: &Req, stream: &mut TcpStream, buf: &mut Vec<u8>) -> Resp {
    // GLM 5.4 H1 desync guards, py order
    if hget(&req.headers, "transfer-encoding")
        .iter()
        .any(|v| !v.trim().is_empty())
    {
        return jerr(400, "transfer-encoding not accepted", true);
    }
    let cls = hget(&req.headers, "content-length");
    if cls.len() > 1 {
        return jerr(400, "conflicting content-length", true);
    }
    if !ctx.rate.ok(ip) {
        return jerr(429, "too many submissions, slow down", true);
    }
    if req.path == "/guess" {
        return forward_talk(ctx, req, stream, buf, GUESS_PREFIX, "empty guess", "guess", true);
    }
    if req.path != "/claim" {
        return jerr(404, "not found", false);
    }
    forward_talk(ctx, req, stream, buf, CLAIM_PREFIX, "empty claim", "claim", false)
}

fn forward_talk(
    ctx: &Ctx,
    req: &Req,
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    prefix: &str,
    empty_err: &str,
    label: &str,
    number_only: bool,
) -> Resp {
    let cls = hget(&req.headers, "content-length");
    let length: usize = match cls.first() {
        None => 0,
        Some(s) => match s.trim().parse::<usize>() {
            Ok(n) => n,
            Err(_) => return jerr(400, "bad length", false),
        },
    };
    if length > BODY_CAP {
        return jerr(413, "body too large", false); // body left unread (py parity)
    }
    let body = match body_read(stream, buf, length) {
        Some(b) => b,
        None => return jerr(400, "bad length", true), // premature EOF
    };
    let mut text: Option<String> = None;
    let mut bad_pred = false;
    let obj = parse_json(&body);
    if let Some(J::O(pairs)) = obj.as_ref() {
        if !number_only {
            for key in ["text", "claim", "message"] {
                if let Some(J::S(sv)) = pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v) {
                    if !sv.trim().is_empty() {
                        text = Some(sv.clone());
                        break;
                    }
                }
            }
        }
        if text.is_none() {
            if let Some(pv) = obj.as_ref().unwrap().get("pred") {
                let hit: Option<String> = match pv {
                    J::Bool(_) | J::Null => None,
                    J::I64(i) => pred_to_text(*i as f64),
                    J::F(f) => pred_to_text(*f),
                    J::Raw(s) | J::S(s) => parse_py_float(s).and_then(pred_to_text),
                    _ => None,
                };
                match hit {
                    Some(t) => text = Some(t),
                    None => bad_pred = true,
                }
            }
        }
    }
    if text.is_none() {
        let raw_text = String::from_utf8_lossy(&body).into_owned();
        let mut pat_hit: Option<&str> = None;
        for seg in raw_text.split('&') {
            let hit = if number_only {
                seg.strip_prefix("pred=")
            } else {
                seg.strip_prefix("pred=").or_else(|| seg.strip_prefix("text="))
            };
            if let Some(rest) = hit {
                pat_hit = Some(rest);
                break;
            }
        }
        if let Some(r) = pat_hit {
            // py form fallback: float(unquote_plus(group)); non-numbers -> bad_pred
            match parse_py_float(&unquote_plus(r)).and_then(pred_to_text) {
                Some(t) => text = Some(t),
                None => bad_pred = true,
            }
        }
        if text.is_none() {
            if bad_pred || number_only {
                return jerr(400, "guess must be a number in 0..1", false);
            }
            text = Some(raw_text);
        }
    }
    let payload = text.unwrap().trim().to_string();
    if payload.is_empty() {
        return jerr(400, empty_err, false);
    }
    // control chars rejected outright (GLM 5.4 M1); accepted frames stay byte-exact
    if payload
        .chars()
        .any(|c| c != '\t' && (1..32).contains(&(c as u32)))
    {
        return jerr(400, "control characters not accepted", false);
    }
    if payload.chars().count() > PAYLOAD_CAP {
        return jerr(
            413,
            &format!("{} payload over {} chars", label, PAYLOAD_CAP),
            true,
        );
    }
    let frame = format!("{}{}", prefix, payload);
    let upstream = match talk_post(&ctx.cfg, &frame) {
        Ok(b) => b,
        Err(e) => {
            write_log(&ctx.cfg, &format!("forward_talk failure: {}", e));
            return jerr(502, "omega-talk unreachable", false);
        }
    };
    let reply_pairs: Vec<(String, J)> = match parse_json(&upstream) {
        Some(J::O(p)) => p,
        Some(other) => vec![("reply".to_string(), other)],
        None => {
            let truncated: String = String::from_utf8_lossy(&upstream)
                .chars()
                .take(2000)
                .collect();
            vec![("raw".to_string(), J::S(truncated))]
        }
    };
    let mut out = J::O(reply_pairs);
    out.set("claim", J::S(payload));
    out.set(
        "transport",
        J::S("glass passthrough (no interpretation)".to_string()),
    );
    rjson(200, &out)
}

fn dispatch(ctx: &Ctx, ip: &str, req: &Req, stream: &mut TcpStream, buf: &mut Vec<u8>) -> Resp {
    if req.method == "GET" {
        match req.path.as_str() {
            "/healthz" => rjson(200, &health_json(ctx, false)),
            "/health" => rjson(200, &health_json(ctx, true)),
            "/events" => events_route(ctx, req),
            "/atoms" => Resp {
                code: 200,
                reason: "OK",
                ctype: "text/plain; charset=utf-8",
                cache: "no-store",
                acao: true,
                body: atoms_body(&ctx.cfg, &ctx.sem),
                close: false,
            },
            "/guess" => Resp {
                code: 200,
                reason: "OK",
                ctype: "text/html; charset=utf-8",
                cache: "no-store",
                acao: false,
                body: GUESS_FORM_HTML.to_vec(),
                close: false,
            },
            "/version" => rjson(
                200,
                &J::O(vec![
                    ("service".to_string(), J::S("arena-glass".to_string())),
                    ("version".to_string(), J::S("v3".to_string())),
                    (
                        "contract".to_string(),
                        J::S("MeTTa-max: transport only".to_string()),
                    ),
                ]),
            ),
            _ => static_route(ctx, &req.path),
        }
    } else if req.method == "POST" {
        post_route(ctx, ip, req, stream, buf)
    } else {
        jerr(501, &format!("Unsupported method ('{}')", req.method), true)
    }
}

fn handle_conn(ctx: &std::sync::Arc<Ctx>, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(30)));
    let ip = stream
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match read_head(&mut stream, &mut buf) {
            HeadParse::Eof => break,
            HeadParse::Bad => {
                // py: send_error(400) + close
                let r = jerr(400, "Bad request syntax", true);
                let _ = write_resp(&mut stream, &r, false);
                break;
            }
            HeadParse::Ok(req) => {
                let keep_alive_ok = req.version != "HTTP/1.0"
                    || hget(&req.headers, "connection")
                        .iter()
                        .any(|v| v.eq_ignore_ascii_case("keep-alive"));
                let mut resp = dispatch(ctx, &ip, &req, &mut stream, &mut buf);
                if hget(&req.headers, "connection")
                    .iter()
                    .any(|v| v.eq_ignore_ascii_case("close"))
                {
                    resp.close = true;
                }
                let _ = write_resp(&mut stream, &resp, keep_alive_ok);
                if resp.code != 200 {
                    write_log(
                        &ctx.cfg,
                        &format!("\"{} {}\" {}", req.method, req.path, resp.code),
                    );
                }
                if resp.close || !keep_alive_ok {
                    break;
                }
            }
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

fn main() {
    let cfg = load_cfg();
    let bind = format!("{}:{}", cfg.bind, cfg.port);
    let listener = match std::net::TcpListener::bind(&bind) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("arena-glass bind {} failed: {:?}", bind, e);
            std::process::exit(1);
        }
    };
    println!(
        "arena-glass v3 on {}:{}  contract=MeTTa-max (transport only)",
        cfg.bind, cfg.port
    );
    let ctx = std::sync::Arc::new(Ctx {
        cfg,
        sem: ExecSem {
            n: Mutex::new(0),
            cv: Condvar::new(),
        },
        rate: RateLimiter::new(),
        health_cache: Mutex::new(None),
    });
    for incoming in listener.incoming() {
        match incoming {
            Ok(s) => {
                let ctx = std::sync::Arc::clone(&ctx);
                std::thread::spawn(move || handle_conn(&ctx, s));
            }
            Err(_) => continue,
        }
    }
}
