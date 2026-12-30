// BIMCraft-Web service worker: cache the whole app shell + wasm after the first
// load so reopening on the iPad is instant and works offline. The cache name
// carries the build version (stamped by build.sh); a new deploy installs a new
// worker, drops the old cache on activation, and the page reloads once onto it.
const VERSION = "__VERSION__";
const CACHE = "bimcraft-web-" + VERSION;
const ASSETS = [
  "./",
  "./index.html",
  "./bimcraft_web.js",
  "./bimcraft_web_bg.wasm",
  "./manifest.webmanifest",
  "./icon-192.png",
  "./icon-512.png",
];

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches.open(CACHE).then((cache) => cache.addAll(ASSETS)).then(() => self.skipWaiting())
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim())
  );
});

self.addEventListener("fetch", (event) => {
  const url = new URL(event.request.url);
  if (event.request.method !== "GET" || url.origin !== self.location.origin) return;
  if (event.request.mode === "navigate") {
    // Page shell: network first so a new deploy is picked up, cache as offline fallback.
    event.respondWith(
      fetch(event.request).catch(() => caches.match("./index.html", { ignoreSearch: true }))
    );
    return;
  }
  // App assets: cache first (they are versioned by the cache name above).
  event.respondWith(
    caches.match(event.request, { ignoreSearch: true }).then(
      (hit) => hit || fetch(event.request)
    )
  );
});
