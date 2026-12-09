import assert from "node:assert/strict";
import test from "node:test";

const swUrl = new URL("../public/sw.js", import.meta.url).href;
type Pin = { generation: string; demoPrefix?: string };
const worker = (await import(swUrl)) as {
  isCacheable: (url: string, pin: Pin | undefined) => boolean;
  cacheNameFor: (generation: string) => string;
  isStale: (cachedGeneration: string | undefined, latestGeneration: string) => boolean;
  pinFromManifest: (manifest: unknown) => Pin | undefined;
};
const { isCacheable, cacheNameFor, isStale, pinFromManifest } = worker;

// The shape actually served at /wasm/latest.json: the build short at the top
// level and the Demo object nested under multiplayerContent.
const manifest = {
  short: "95ab7b9dbdf2",
  commit: "95ab7b9dbdf2cccccccccccccccccccccccc",
  multiplayerContent: {
    demo: {
      url: "https://robin.jautis.lt/datadirs/demo-leicester/v23/v23-web-opus-q80.rhdata.zst",
    },
  },
};
const pin = pinFromManifest(manifest);

test("the pin keys the cache generation off the build short and the Demo directory from the manifest", () => {
  assert.ok(pin);
  assert.equal(pin.generation, "95ab7b9dbdf2");
  assert.equal(pin.demoPrefix, "/datadirs/demo-leicester/v23/");
});

test("a manifest without a build short has no pin", () => {
  assert.equal(pinFromManifest(undefined), undefined);
  assert.equal(pinFromManifest({}), undefined);
});

test("the service worker caches the shell, latest manifest and icons", () => {
  assert.equal(isCacheable("/", pin), true);
  assert.equal(isCacheable("/manifest.webmanifest", pin), true);
  assert.equal(isCacheable("/icons/icon-192.png", pin), true);
  assert.equal(isCacheable("/wasm/latest.json", pin), true);
});

test("the service worker caches only the pinned Demo generation", () => {
  assert.equal(isCacheable("/datadirs/demo-leicester/v23/v23-web-opus-q80.rhdata.zst", pin), true);
  assert.equal(isCacheable("/datadirs/demo-leicester/v22/v22-web-opus-q80.rhdata.zst", pin), false);
});

test("the service worker refuses full content, foreign origins and unpinned datadirs", () => {
  assert.equal(isCacheable("/datadirs/full/abc/datadir.bin", pin), false);
  assert.equal(isCacheable("https://other.example/x", pin), false);
  assert.equal(
    isCacheable("/datadirs/demo-leicester/v23/v23-web-opus-q80.rhdata.zst", undefined),
    false,
  );
});

test("cache generations are versioned and a missing or old generation is stale", () => {
  assert.equal(cacheNameFor("95ab7b9dbdf2"), "robin-shell-95ab7b9dbdf2");
  assert.equal(isStale(undefined, "95ab7b9dbdf2"), true);
  assert.equal(isStale("v22", "95ab7b9dbdf2"), true);
  assert.equal(isStale("95ab7b9dbdf2", "95ab7b9dbdf2"), false);
});
