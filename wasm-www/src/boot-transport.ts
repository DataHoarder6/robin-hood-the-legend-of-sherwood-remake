import { withAbort } from "./cancellation.ts";

export async function fetchWithProgress(
  url: string,
  cache: RequestCache,
  contentType: string,
  onProgress: (loaded: number, total: number) => void,
  signal: AbortSignal,
  fetcher: typeof fetch = fetch,
): Promise<Response> {
  const resp = await withAbort(signal, () => fetcher(url, { cache, signal }));
  return responseWithProgress(resp, url, contentType, onProgress, signal);
}

// A protected origin answers with an empty 401 rather than an artifact. Name
// that case before any body handling: otherwise the missing/empty stream turns
// a missing credential into a confusing ReadableStream or decode failure.
function requireSuccessfulResponse(resp: Response, url: string): void {
  if (resp.status === 401)
    throw new Error(`fetch ${url}: origin requires authentication (HTTP 401)`);
  if (!resp.ok) throw new Error(`fetch ${url}: HTTP ${resp.status}`);
}

function responseWithProgress(
  resp: Response,
  url: string,
  contentType: string,
  onProgress: (loaded: number, total: number) => void,
  signal: AbortSignal,
): Response {
  requireSuccessfulResponse(resp, url);
  if (resp.body === null) throw new Error(`fetch ${url}: response has no body`);
  // Fetch exposes decoded bytes after native HTTP decompression.
  const encoded = resp.headers.has("Content-Encoding");
  const total = encoded ? 0 : Number(resp.headers.get("Content-Length") ?? 0);
  let loaded = 0;
  const counted = resp.body.pipeThrough(
    new TransformStream<Uint8Array, Uint8Array>({
      transform(chunk, controller): void {
        loaded += chunk.byteLength;
        onProgress(loaded, total);
        controller.enqueue(chunk);
      },
      flush(): void {
        onProgress(loaded, loaded);
      },
    }),
    { signal },
  );
  return new Response(counted, { headers: { "Content-Type": contentType } });
}

/** Prefer smaller offline Brotli when supported, otherwise native HTTP encoding.
 * Uncompressed static hosts retain the historical explicit gzip fallback.
 */
export async function fetchRuntimeWasm(
  url: string,
  preferCompressed: boolean,
  cache: RequestCache,
  onProgress: (loaded: number, total: number) => void,
  signal: AbortSignal,
  fetcher: typeof fetch = fetch,
): Promise<Response> {
  if (!preferCompressed)
    return fetchWithProgress(url, cache, "application/wasm", onProgress, signal, fetcher);
  const brotli = await fetchPrecompressedWasm(
    `${url}.br`,
    cache,
    onProgress,
    signal,
    fetcher,
    "brotli",
  );
  if (brotli !== undefined) return brotli;
  // Cloudflare serves application/wasm with negotiated HTTP compression.
  // This lets Chrome use Brotli without a JS Brotli DecompressionStream.
  const response = await withAbort(signal, () => fetcher(url, { cache, signal }));
  const encoding = response.headers.get("Content-Encoding")?.trim().toLowerCase();
  if (
    response.status !== 404 &&
    (!response.ok || (encoding !== undefined && encoding !== "identity" && encoding !== ""))
  ) {
    return responseWithProgress(response, url, "application/wasm", onProgress, signal);
  }
  // Retain the identity response until a gzip sibling is confirmed. Raw-only
  // static hosts can then consume that same response after the gzip 404.
  if (typeof DecompressionStream === "undefined") {
    return responseWithProgress(response, url, "application/wasm", onProgress, signal);
  }
  let gzip: Response | undefined;
  try {
    gzip = await fetchPrecompressedWasm(`${url}.gz`, cache, onProgress, signal, fetcher);
  } catch (error) {
    discardResponse(response);
    throw error;
  }
  if (gzip === undefined)
    return responseWithProgress(response, url, "application/wasm", onProgress, signal);
  discardResponse(response);
  return gzip;
}

// A network-layer failure (offline, DNS, reset) arrives as a bare TypeError
// with no HTTP status. One short retry rides out a transient blip; a second
// failure is named so boot reports the unreachable server, not "Failed to fetch".
const JSON_RETRY_DELAY_MS = 250;

function delay(ms: number, signal: AbortSignal): Promise<void> {
  signal.throwIfAborted();
  return new Promise((resolve, reject) => {
    const onAbort = (): void => {
      clearTimeout(timer);
      reject(signal.reason);
    };
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    signal.addEventListener("abort", onAbort, { once: true });
  });
}

function buildServerOrigin(url: string): string {
  try {
    return new URL(url).origin;
  } catch {
    return url;
  }
}

async function fetchJsonResponse(
  url: string,
  signal: AbortSignal,
  fetcher: typeof fetch,
): Promise<Response> {
  const request = (): Promise<Response> =>
    withAbort(signal, () => fetcher(url, { cache: "no-cache", signal }));
  try {
    return await request();
  } catch (error) {
    if (!(error instanceof TypeError) || signal.aborted) throw error;
  }
  await delay(JSON_RETRY_DELAY_MS, signal);
  try {
    return await request();
  } catch (error) {
    if (error instanceof TypeError && !signal.aborted) {
      throw new Error(`cannot reach the build server at ${buildServerOrigin(url)}`, {
        cause: error,
      });
    }
    throw error;
  }
}

export async function fetchJson<T>(
  url: string,
  signal: AbortSignal,
  fetcher: typeof fetch = fetch,
): Promise<T> {
  const resp = await fetchJsonResponse(url, signal, fetcher);
  requireSuccessfulResponse(resp, url);
  return (await withAbort(signal, () => resp.json())) as T;
}

export async function fetchPrecompressedWasm(
  url: string,
  cache: RequestCache,
  onProgress: (loaded: number, total: number) => void,
  signal: AbortSignal,
  fetcher: typeof fetch = fetch,
  format: "gzip" | "brotli" = "gzip",
): Promise<Response | undefined> {
  if (typeof DecompressionStream === "undefined") return undefined;
  let decoder: DecompressionStream;
  try {
    // TypeScript's DOM union predates the optional Brotli extension.
    decoder = new DecompressionStream(format as CompressionFormat);
  } catch (error) {
    if (format !== "brotli" || !(error instanceof TypeError)) throw error;
    return undefined;
  }
  const resp = await withAbort(signal, () => fetcher(url, { cache, signal }));
  if (resp.status === 404) {
    discardResponse(resp);
    return undefined;
  }
  requireSuccessfulResponse(resp, url);
  if (resp.body === null) {
    throw new Error(`fetch ${url}: response has no body`);
  }
  const httpEncoding = format === "brotli" ? "br" : "gzip";
  const browserDecoded =
    resp.headers
      .get("Content-Encoding")
      ?.toLowerCase()
      .split(",")
      .map((value) => value.trim())
      .includes(httpEncoding) === true;
  // HTTP decoding hides compressed byte progress from Fetch. Report decoded
  // bytes with an unknown total until EOF rather than divide by the smaller
  // compressed Content-Length and claim completion early.
  const total = browserDecoded ? 0 : Number(resp.headers.get("Content-Length") ?? 0);
  let loaded = 0;
  const countedBody = resp.body.pipeThrough(
    new TransformStream<Uint8Array<ArrayBuffer>, Uint8Array<ArrayBuffer>>({
      transform(chunk, controller): void {
        loaded += chunk.byteLength;
        onProgress(loaded, total);
        controller.enqueue(chunk);
      },
      flush(): void {
        if (browserDecoded) onProgress(loaded, loaded);
      },
    }),
    { signal },
  );
  const body = browserDecoded ? countedBody : countedBody.pipeThrough(decoder, { signal });
  // A Response lets wasm-bindgen retain instantiateStreaming. Static hosts
  // generally label `.wasm.gz` as generic binary data, so provide the MIME
  // type WebAssembly.instantiateStreaming requires.
  return new Response(body, {
    headers: { "Content-Type": "application/wasm" },
  });
}

function discardResponse(response: Response): void {
  // Cleanup must neither replace the selected result/error nor delay fallback
  // when a stream provider rejects cancellation or never finishes it.
  void response.body?.cancel().catch(() => {});
}
