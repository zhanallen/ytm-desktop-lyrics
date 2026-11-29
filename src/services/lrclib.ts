import { getArtistAliases, parseArtistList, sanitizeTrackTitle, stripAllBrackets } from './lyricsMatching';
import { pickBestLyricsOffThread, simplifyTexts } from './lyricsTextClient';

export interface LrclibResponse {
  id?: number;
  trackName?: string;
  artistName?: string;
  albumName?: string;
  duration?: number;
  syncedLyrics?: string | null;
  plainLyrics?: string | null;
}

const MAX_CACHE_SIZE = 200;
const cache = new Map<string, LrclibResponse | null>();
let activeAbortController: AbortController | null = null;
let circuitBreakerUntil = 0;
let consecutiveThrottleErrors = 0;

function isCircuitOpen(): boolean {
  return Date.now() < circuitBreakerUntil;
}

function recordResponseStatus(status: number): void {
  if (status === 429 || status === 503) {
    consecutiveThrottleErrors++;
    if (consecutiveThrottleErrors >= 3) {
      circuitBreakerUntil = Date.now() + 5000;
    }
  } else if (status !== 404 && status >= 200 && status < 400) {
    consecutiveThrottleErrors = 0;
  }
}

async function fetchWithTimeout(
  url: string,
  options: RequestInit = {},
  timeoutMs: number = 6000,
  retryCount: number = 0
): Promise<Response> {
  const { signal: parentSignal, ...rest } = options;
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);

  let onParentAbort: (() => void) | undefined;
  if (parentSignal) {
    if (parentSignal.aborted) {
      clearTimeout(timer);
      controller.abort();
    } else {
      onParentAbort = () => {
        clearTimeout(timer);
        controller.abort();
      };
      parentSignal.addEventListener('abort', onParentAbort);
    }
  }

  try {
    const response = await fetch(url, { ...rest, signal: controller.signal });

    if (
      (response.status === 503 || response.status === 429) &&
      retryCount < 1 &&
      (!parentSignal || !parentSignal.aborted)
    ) {
      const retryAfterHeader = response.headers.get('retry-after');
      let retryAfterSec = 1.0;
      if (retryAfterHeader) {
        const parsed = parseFloat(retryAfterHeader);
        if (!isNaN(parsed) && parsed > 0) {
          retryAfterSec = Math.min(Math.max(parsed, 0.5), 2.5);
        }
      }

      const jitterMs = Math.floor(Math.random() * 100) + 50;
      const delayMs = Math.round(retryAfterSec * 1000) + jitterMs;

      await new Promise<void>((resolve, reject) => {
        let delayTimer: ReturnType<typeof setTimeout> | null = null;
        let onDelayAbort: (() => void) | undefined;

        const cleanup = () => {
          if (delayTimer !== null) {
            clearTimeout(delayTimer);
            delayTimer = null;
          }
          if (parentSignal && onDelayAbort) {
            parentSignal.removeEventListener('abort', onDelayAbort);
          }
        };

        if (parentSignal) {
          if (parentSignal.aborted) {
            return reject(new DOMException('Aborted', 'AbortError'));
          }
          onDelayAbort = () => {
            cleanup();
            reject(new DOMException('Aborted', 'AbortError'));
          };
          parentSignal.addEventListener('abort', onDelayAbort);
        }

        delayTimer = setTimeout(() => {
          cleanup();
          resolve();
        }, delayMs);
      });

      if (!parentSignal || !parentSignal.aborted) {
        return await fetchWithTimeout(url, options, timeoutMs, retryCount + 1);
      }
    }

    return response;
  } finally {
    clearTimeout(timer);
    if (parentSignal && onParentAbort) {
      parentSignal.removeEventListener('abort', onParentAbort);
    }
  }
}

function getCacheItem(key: string): { found: boolean; value: LrclibResponse | null } {
  if (!cache.has(key)) return { found: false, value: null };
  const val = cache.get(key) ?? null;
  cache.delete(key);
  cache.set(key, val);
  return { found: true, value: val };
}

function setCacheItem(key: string, value: LrclibResponse | null) {
  if (cache.has(key)) {
    cache.delete(key);
  } else if (cache.size >= MAX_CACHE_SIZE) {
    const firstKey = cache.keys().next().value;
    if (firstKey !== undefined) cache.delete(firstKey);
  }
  cache.set(key, value);
}


/**
 * Fetches lyrics from LRCLIB API with multi-query concurrent parallel requests
 */
export async function fetchLyrics(trackName: string, artistName: string, duration?: number): Promise<LrclibResponse | null> {
  if (!trackName || typeof trackName !== 'string') return null;
  if (isCircuitOpen()) return null;

  // Sanitize control characters and clamp max string length to prevent forged query attacks
  const rawTrack = trackName.replace(/[\u0000-\u001F]/g, '').trim().slice(0, 200);
  const rawArtist = (artistName || '').replace(/[\u0000-\u001F]/g, '').trim().slice(0, 200);
  if (!rawTrack) return null;

  const cleanTrack = sanitizeTrackTitle(rawTrack);
  const pureTrack = stripAllBrackets(cleanTrack);

  const artistList = parseArtistList(rawArtist);
  const primaryArtist = artistList[0] || '';
  const collabArtists = artistList.slice(1);
  const primaryAliases = getArtistAliases(primaryArtist);

  const roundedDuration = typeof duration === 'number' && Number.isFinite(duration) && duration > 0 ? Math.round(duration) : 0;
  const targetArtistListStr = artistList.length > 0 ? artistList.join(',').toLowerCase() : rawArtist.toLowerCase();
  const cacheKey = `${cleanTrack.toLowerCase()}__${targetArtistListStr}__${roundedDuration}`;
  
  const cached = getCacheItem(cacheKey);
  if (cached.found) {
    return cached.value;
  }

  // Cancel in-flight request when tracks change rapidly
  if (activeAbortController) {
    activeAbortController.abort();
  }
  const currentController = new AbortController();
  activeAbortController = currentController;
  const signal = currentController.signal;

  let hasThrottleOrNetworkError = false;
  let allCompletedNormally = true;

  try {
    const searchUrls: string[] = [];

    // 1. Primary artist search
    if (primaryArtist) {
      searchUrls.push(`https://lrclib.net/api/search?q=${encodeURIComponent(`${cleanTrack} ${primaryArtist}`.trim())}`);
    }

    // 2. Primary alias search
    if (primaryAliases.length > 0) {
      searchUrls.push(`https://lrclib.net/api/search?q=${encodeURIComponent(`${cleanTrack} ${primaryAliases[0]}`.trim())}`);
    }

    // 3. Collab artist search
    if (collabArtists.length > 0) {
      searchUrls.push(`https://lrclib.net/api/search?q=${encodeURIComponent(`${cleanTrack} ${collabArtists[0]}`.trim())}`);
    }

    // 4. Primary alias + Collab artist search
    if (primaryAliases.length > 0 && collabArtists.length > 0) {
      searchUrls.push(`https://lrclib.net/api/search?q=${encodeURIComponent(`${cleanTrack} ${primaryAliases[0]} ${collabArtists[0]}`.trim())}`);
    }

    // 5. Pure track without brackets with primary artist/alias
    if (pureTrack && pureTrack !== cleanTrack) {
      if (primaryArtist) {
        searchUrls.push(`https://lrclib.net/api/search?q=${encodeURIComponent(`${pureTrack} ${primaryArtist}`.trim())}`);
      }
      if (primaryAliases.length > 0) {
        searchUrls.push(`https://lrclib.net/api/search?q=${encodeURIComponent(`${pureTrack} ${primaryAliases[0]}`.trim())}`);
      }
    }

    // 6. Simplified Chinese query only when CJK characters are present, avoiding eager OpenCC worker boot on non-Chinese tracks
    if (/[\u4e00-\u9fa5]/.test(cleanTrack) || /[\u4e00-\u9fa5]/.test(primaryArtist)) {
      const [simpTrack, simpPrimary] = await simplifyTexts([cleanTrack, primaryArtist]);
      if (signal.aborted) {
        return null;
      }
      searchUrls.push(`https://lrclib.net/api/search?q=${encodeURIComponent(`${simpTrack} ${simpPrimary}`.trim())}`);
    }

    // 7. Track title only fallback
    searchUrls.push(`https://lrclib.net/api/search?q=${encodeURIComponent(cleanTrack)}`);

    // Deduplicate candidate URLs and limit max parallel requests to top 5
    const uniqueSearchUrls = Array.from(new Set(searchUrls.filter(Boolean))).slice(0, 5);

    // Fire deduplicated search endpoints concurrently for maximum speed and recall
    const results = await Promise.allSettled(uniqueSearchUrls.map(url => fetchWithTimeout(url, { signal }, 6000)));

    if (signal.aborted) {
      return null;
    }

    const candidatePool: LrclibResponse[] = [];
    const seenIds = new Set<number>();

    for (const res of results) {
      if (candidatePool.length >= 30) break;
      if (res.status === 'fulfilled') {
        const response = res.value;
        recordResponseStatus(response.status);

        if (response.ok) {
          const contentLength = response.headers.get('content-length');
          if (contentLength && parseInt(contentLength, 10) > 256 * 1024) {
            continue;
          }

          try {
            const json = await response.json();
            if (Array.isArray(json)) {
              for (const item of json) {
                if (candidatePool.length >= 30) break;
                if (item && item.id && !seenIds.has(item.id)) {
                  seenIds.add(item.id);
                  candidatePool.push(item);
                }
              }
            } else if (json && (json.syncedLyrics || json.plainLyrics)) {
              if (json.id && !seenIds.has(json.id)) {
                seenIds.add(json.id);
                candidatePool.push(json);
              } else if (!json.id && candidatePool.length < 30) {
                candidatePool.push(json);
              }
            }
          } catch (e) {}
        } else {
          allCompletedNormally = false;
          if (response.status === 429 || response.status === 503) {
            hasThrottleOrNetworkError = true;
          }
        }
      } else {
        allCompletedNormally = false;
        hasThrottleOrNetworkError = true;
      }
    }

    if (signal.aborted) {
      return null;
    }

    if (candidatePool.length > 0) {
      // Scoring and Traditional Chinese (Taiwan standard) conversion run in the lyrics text worker.
      const convertedBest = await pickBestLyricsOffThread(candidatePool, cleanTrack, artistList, roundedDuration);
      // Scoring is async now, so the track may have changed meanwhile; keep the old "aborted => null" contract.
      if (signal.aborted) {
        return null;
      }
      if (convertedBest) {
        setCacheItem(cacheKey, convertedBest);
        return convertedBest;
      }
    }

    // Only cache null if all queries completed normally with 200 and candidate pool yielded no match
    if (allCompletedNormally && !hasThrottleOrNetworkError && !signal.aborted) {
      setCacheItem(cacheKey, null);
    }
  } catch (err: any) {
    if (err?.name === 'AbortError' || signal.aborted) {
      return null;
    }
    console.error('[LRCLIB] Fetch lyrics error:', err);
  } finally {
    if (activeAbortController === currentController) {
      activeAbortController = null;
    }
  }

  return null;
}
