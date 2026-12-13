/* arena sw v35, cache arena-shell-v35-cosmetic20261213, transport only */
const CACHE = "arena-shell-v35-cosmetic20261213"; /* v32 one-data-path: boot backfill feeds S.history AND the agent-card digest AND per-agent data from the same /events rows (cardBoot's private fetch removed); VERIFY deck body live from the same rows */ /* v28 multi-omega: /agents census sidecar + per-agent cards, h2h, leaderboard, held-out replay - all scoring stays in each Omega's atoms */ /* v27 bughunt pass: copy/share wiring, inline deck buttons on every deck, honest deck loading. */ /* v27: per-asset install, offline navigation fallback, brier ribbon shell */

const SHELL = ["./", "./index.html", "./manifest.webmanifest", "./icon.svg", "./banner.png"];
const LIVE = ["/events", "/healthz", "/health", "/claim", "/guess"];

self.addEventListener("install", function (e) {
  /* per-asset: one missing asset must never fail the whole shell install */
  e.waitUntil(
    caches.open(CACHE).then(function (c) {
      return Promise.all(SHELL.map(function (u) {
        return c.add(new Request(u, { cache: "reload" })).catch(function (err) {
          /* asset absent on this deployment: keep installing the rest of the shell */
          console.warn("shell asset skipped:", u, String(err));
        });
      }));
    }).then(function () { return self.skipWaiting(); })
  );
});

self.addEventListener("activate", function (e) {
  e.waitUntil(caches.keys().then(function (keys) {
    return Promise.all(keys.filter(function (k) { return k !== CACHE; }).map(function (k) { return caches.delete(k); }));
  }).then(function () { return self.clients.claim(); }));
});

self.addEventListener("fetch", function (e) {
  if (e.request.method !== "GET") { return; }
  const u = new URL(e.request.url);
  if (LIVE.indexOf(u.pathname) !== -1) { return; }
  if (u.href.indexOf("8127") !== -1) { return; }
  if (e.request.mode === "navigate") {
    /* offline: fall back to the cached shell instead of a browser error page */
    e.respondWith(
      fetch(e.request).catch(function () {
        return caches.open(CACHE).then(function (c) {
          return c.match("./index.html", { ignoreSearch: true }).then(function (hit) {
            return hit || c.match("./", { ignoreSearch: true }).then(function (h2) { return h2 || Response.error(); });
          });
        });
      })
    );
    return;
  }
  e.respondWith(
    caches.open(CACHE).then(function (c) {
      return c.match(e.request, { ignoreSearch: true }).then(function (hit) {
        const net = fetch(e.request).then(function (r) {
          if (r && r.ok) { c.put(e.request, r.clone()); }
          return r;
        }).catch(function () { return hit; });
        return hit || net;
      });
    }).catch(function () { return new Response("offline, no shell", { status: 504 }); })
  );
});
