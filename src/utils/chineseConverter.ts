import type { ChineseConverters } from '../services/lyricsMatching';

// Loads opencc-js and wraps its converters with small LRU caches. The app normally runs this inside the lyrics
// text worker (src/workers/lyricsText.worker.ts): the two converters keep ~22 MB of dictionaries alive, and on
// the main thread every full GC (triggered ~2x/s by glass frame buffers) had to re-mark them.

type ConverterFn = (text: string) => string;

const MAX_CACHE_SIZE = 50;

let loadPromise: Promise<ChineseConverters> | null = null;

function getFromLru(cache: Map<string, string>, key: string): string | undefined {
  if (!cache.has(key)) return undefined;
  const val = cache.get(key)!;
  cache.delete(key);
  cache.set(key, val);
  return val;
}

function setToLru(cache: Map<string, string>, key: string, value: string, maxSize: number): void {
  if (cache.has(key)) {
    cache.delete(key);
  } else if (cache.size >= maxSize) {
    const firstKey = cache.keys().next().value;
    if (firstKey !== undefined) cache.delete(firstKey);
  }
  cache.set(key, value);
}

/** Wraps a converter with an LRU cache; a missing converter (load failure) returns the text unchanged. */
function cached(converter: ConverterFn | null): ConverterFn {
  const cache = new Map<string, string>();
  return (text: string) => {
    if (!text) return '';
    const hit = getFromLru(cache, text);
    if (hit !== undefined) return hit;

    let result = text;
    if (converter) {
      try {
        result = converter(text);
      } catch (e) {
        result = text;
      }
    }

    setToLru(cache, text, result, MAX_CACHE_SIZE);
    return result;
  };
}

/**
 * Lazily loads the opencc-js bundle on first use (keeps it out of the initial bundle) and returns
 * Simplified -> Traditional (Taiwan) and Traditional -> Simplified converters.
 */
export function loadChineseConverters(): Promise<ChineseConverters> {
  if (!loadPromise) {
    loadPromise = import('opencc-js')
      .then((OpenCC) => ({
        toTraditional: cached(OpenCC.Converter({ from: 'cn', to: 'tw' })),
        toSimplified: cached(OpenCC.Converter({ from: 'tw', to: 'cn' })),
      }))
      .catch((err) => {
        console.warn('[OpenCC] Failed to dynamically load opencc-js:', err);
        return { toTraditional: cached(null), toSimplified: cached(null) };
      });
  }
  return loadPromise;
}
