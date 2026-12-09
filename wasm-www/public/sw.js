// Service worker for the browser client. It caches the shell and the Demo
// generation only. Full content is private, digest-pinned and never cached.
// The pure predicates are exported so the Node test runner can verify them.

const ORIGIN =
  typeof self !== "undefined" && self.location ? self.location.origin : "https://robin.invalid";
const ISOLATION_HEADERS = [
  "cross-origin-opener-policy",
  "cross-origin-embedder-policy",
  "cross-origin-resource-policy",
];
const SHELL_PATHS = new Set(["/", "/index.html", "/manifest.webmanifest", "/wasm/latest.json"]);
const SHELL_PREFIXES = ["/assets/", "/icons/"];

export function cacheNameFor(generation) {
  return `robin-shell-${generation}`;
}

export function isStale(cachedGeneration, latestGeneration) {
  return cachedGeneration !== latestGeneration;
}

export function isCacheable(url, pin) {
  let parsed;
  try {
    parsed = new URL(url, ORIGIN);
  } catch {
    return false;
  }
  if (parsed.origin !== ORIGIN) return false;
  const path = parsed.pathname;
  if (path.startsWith("/datadirs/full/")) return false;
  if (path.startsWith("/datadirs/")) {
    return pin?.demoPrefix !== undefined && path.startsWith(pin.demoPrefix);
  }
  return SHELL_PATHS.has(path) || SHELL_PREFIXES.some((prefix) => path.startsWith(prefix));
}

// /wasm/latest.json names the build short and the current Demo object. The
// short rotates the shell cache; the Demo object's directory is the only
// datadir path this service worker may cache (its vNN generation is not the
// build short, so the two must be read separately).
export function pinFromManifest(manifest) {
  const generation = manifest?.short;
  if (typeof generation !== "string") return undefined;
  const url = manifest?.multiplayerContent?.demo?.url;
  if (typeof url !== "string") return { generation };
  const path = new URL(url, ORIGIN).pathname;
  return { generation, demoPrefix: path.slice(0, path.lastIndexOf("/") + 1) };
}

async function pinnedGeneration() {
  try {
    const response = await fetch("/wasm/latest.json", { cache: "no-store" });
    if (!response.ok) return undefined;
    return pinFromManifest(await response.json());
  } catch {
    return undefined;
  }
}

const IN_SERVICE_WORKER = typeof self !== "undefined" && typeof self.skipWaiting === "function";

if (IN_SERVICE_WORKER) {
  self.addEventListener("install", () => {
    self.skipWaiting();
  });

  self.addEventListener("activate", (event) => {
    event.waitUntil(
      (async () => {
        const pin = await pinnedGeneration();
        const keep = pin === undefined ? null : cacheNameFor(pin.generation);
        const names = await caches.keys();
        await Promise.all(names.filter((name) => name !== keep).map((name) => caches.delete(name)));
        await self.clients.claim();
      })(),
    );
  });

  self.addEventListener("message", (event) => {
    if (event.data?.type === "generation-changed") {
      event.waitUntil(
        (async () => {
          const names = await caches.keys();
          await Promise.all(names.map((name) => caches.delete(name)));
        })(),
      );
    }
  });

  self.addEventListener("fetch", (event) => {
    if (event.request.method !== "GET") return;
    const requestUrl = new URL(event.request.url);
    if (requestUrl.origin !== self.location.origin) return;
    event.respondWith(
      (async () => {
        try {
          const response = await fetch(event.request);
          if (
            !response.ok ||
            response.type === "opaque" ||
            !ISOLATION_HEADERS.every((header) => response.headers.has(header))
          ) {
            return response;
          }
          const pin = await pinnedGeneration();
          if (pin !== undefined && isCacheable(requestUrl.pathname, pin)) {
            const cache = await caches.open(cacheNameFor(pin.generation));
            await cache.put(event.request, response.clone());
          }
          return response;
        } catch (error) {
          const cached = await caches.match(event.request);
          if (cached !== undefined) return cached;
          throw error;
        }
      })(),
    );
  });
}
