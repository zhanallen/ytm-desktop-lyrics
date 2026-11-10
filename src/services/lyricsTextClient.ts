// Main-thread client for the lyrics text worker. Keeps opencc-js out of the main thread's heap (see
// src/workers/lyricsText.worker.ts for why). If the worker cannot start or stops answering, it falls back to
// running the same code on the main thread so lyrics conversion never silently disappears.
import type { LrclibResponse } from './lrclib';
import { pickBestLyrics } from './lyricsMatching';
import { loadChineseConverters } from '../utils/chineseConverter';

export type LyricsTextRequest =
  | { id: number; type: 'simplify'; texts: string[] }
  | {
      id: number;
      type: 'pickBest';
      results: LrclibResponse[];
      cleanTrack: string;
      artistList: string[];
      duration: number | undefined;
    };

// Distributive Omit, so each request variant keeps its own fields.
type RequestBody = LyricsTextRequest extends infer R ? (R extends LyricsTextRequest ? Omit<R, 'id'> : never) : never;

export type LyricsTextResponse =
  | { id: number; ok: true; result: unknown }
  | { id: number; ok: false; error: string };

// Generous: the first request also loads and builds the OpenCC dictionaries inside the worker.
const REQUEST_TIMEOUT_MS = 10000;

type Pending = { resolve: (value: unknown) => void; reject: (err: Error) => void; timer: ReturnType<typeof setTimeout> };

/** An exception thrown by the request's own code inside the worker (not a worker start/timeout failure). */
class WorkerReportedError extends Error {}

let worker: Worker | null = null;
let workerBroken = false;
let nextId = 1;
const pending = new Map<number, Pending>();

function failAll(reason: string): void {
  workerBroken = true;
  worker?.terminate();
  worker = null;
  for (const [id, p] of pending) {
    clearTimeout(p.timer);
    p.reject(new Error(reason));
    pending.delete(id);
  }
}

function getWorker(): Worker | null {
  if (workerBroken) return null;
  if (worker) return worker;
  try {
    worker = new Worker(new URL('../workers/lyricsText.worker.ts', import.meta.url), { type: 'module' });
  } catch (err) {
    console.warn('[LyricsText] Worker unavailable, using main thread:', err);
    workerBroken = true;
    return null;
  }
  worker.onmessage = (event: MessageEvent<LyricsTextResponse>) => {
    const res = event.data;
    const p = pending.get(res.id);
    if (!p) return; // Already timed out and handled by the fallback.
    pending.delete(res.id);
    clearTimeout(p.timer);
    if (res.ok) p.resolve(res.result);
    else p.reject(new WorkerReportedError(res.error));
  };
  worker.onerror = (event) => {
    console.warn('[LyricsText] Worker failed, using main thread:', event.message);
    failAll('worker error');
  };
  return worker;
}

function callWorker(w: Worker, req: RequestBody): Promise<unknown> {
  const id = nextId++;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      console.warn('[LyricsText] Worker timed out, using main thread');
      failAll('worker timeout');
    }, REQUEST_TIMEOUT_MS);
    pending.set(id, { resolve, reject, timer });
    w.postMessage({ ...req, id } as LyricsTextRequest);
  });
}

/** Run a request in the worker; on any worker failure, run `local` on the main thread instead. */
async function run<T>(req: RequestBody, local: () => Promise<T>): Promise<T> {
  const w = getWorker();
  if (w) {
    try {
      return (await callWorker(w, req)) as T;
    } catch (err) {
      // The worker ran the code and it threw: the same code would throw on the main thread too, so don't
      // load OpenCC into the main heap just to fail again. Only worker infrastructure failures fall back.
      if (err instanceof WorkerReportedError) throw err;
    }
  }
  return local();
}

/** Converts each text from Traditional to Simplified Chinese. */
export function simplifyTexts(texts: string[]): Promise<string[]> {
  return run({ type: 'simplify', texts }, async () => {
    const conv = await loadChineseConverters();
    return texts.map((t) => conv.toSimplified(t));
  });
}

/** Scores candidates and returns the best one with lyrics converted to Traditional Chinese, or null. */
export function pickBestLyricsOffThread(
  results: LrclibResponse[],
  cleanTrack: string,
  artistList: string[],
  duration: number | undefined
): Promise<LrclibResponse | null> {
  return run({ type: 'pickBest', results, cleanTrack, artistList, duration }, async () => {
    const conv = await loadChineseConverters();
    return pickBestLyrics(results, cleanTrack, artistList, duration, conv);
  });
}
