/**
 * Coalesce requests to refetch a document's comments and suggestions.
 *
 * `load` fetches and applies the lists, returning false when it dropped a
 * stale result (a live update or a navigation landed mid-fetch). A request
 * made while a load is in flight runs one more load after it, since the one
 * in flight may have started before the change landed. A stale result is
 * fetched again, up to `maxAttempts` times, then once more after
 * `retryDelayMs` so a busy document can't keep this looping. A failed load is
 * retried after `retryDelayMs` too, at most `maxErrorRetries` times in a row,
 * so one transient failure doesn't leave the lists stale until the next
 * message.
 */
export function coalescedRefetch(
  load: () => Promise<boolean>,
  {
    maxAttempts = 3,
    retryDelayMs = 1000,
    maxErrorRetries = 3,
    onError = (e: unknown) => console.error('Failed to refetch comments/suggestions:', e),
    schedule = (fn: () => void, ms: number) => { setTimeout(fn, ms); },
  }: {
    maxAttempts?: number;
    retryDelayMs?: number;
    maxErrorRetries?: number;
    onError?: (e: unknown) => void;
    schedule?: (fn: () => void, ms: number) => void;
  } = {},
): () => Promise<void> {
  let inFlight = false;
  let pending = false;
  let errorRetries = 0;

  async function refetch(): Promise<void> {
    if (inFlight) {
      pending = true;
      return;
    }
    inFlight = true;
    // Whether the lists are up to date with every request so far.
    let settled = false;
    let failed = false;
    try {
      for (let attempt = 0; attempt < maxAttempts; attempt++) {
        pending = false;
        if (!(await load())) continue;
        errorRetries = 0;
        if (!pending) {
          settled = true;
          break;
        }
      }
    } catch (e) {
      failed = true;
      onError(e);
    } finally {
      inFlight = false;
      pending = false;
    }
    if (failed) {
      if (errorRetries < maxErrorRetries) {
        errorRetries++;
        schedule(refetch, retryDelayMs);
      }
    } else if (!settled) {
      schedule(refetch, retryDelayMs);
    }
  }

  return refetch;
}
