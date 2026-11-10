/// <reference lib="webworker" />
// Runs Simplified/Traditional Chinese conversion and lyrics candidate scoring off the main thread.
// Why a worker: opencc-js dictionaries hold ~22 MB of V8 heap. On the main thread, the glass WebSocket frames
// (one ~0.5 MB ArrayBuffer each) trigger a full GC about twice a second, and each GC re-marked those
// dictionaries. A worker has its own heap, so the main thread's GCs no longer pay for them.
import { loadChineseConverters } from '../utils/chineseConverter';
import { pickBestLyrics } from '../services/lyricsMatching';
import type { LyricsTextRequest, LyricsTextResponse } from '../services/lyricsTextClient';

const scope = self as unknown as DedicatedWorkerGlobalScope;

scope.onmessage = async (event: MessageEvent<LyricsTextRequest>) => {
  const req = event.data;
  let response: LyricsTextResponse;
  try {
    const conv = await loadChineseConverters();
    if (req.type === 'simplify') {
      response = { id: req.id, ok: true, result: req.texts.map((t) => conv.toSimplified(t)) };
    } else {
      response = {
        id: req.id,
        ok: true,
        result: pickBestLyrics(req.results, req.cleanTrack, req.artistList, req.duration, conv),
      };
    }
    scope.postMessage(response);
  } catch (err) {
    scope.postMessage({ id: req.id, ok: false, error: String(err) } satisfies LyricsTextResponse);
  }
};
