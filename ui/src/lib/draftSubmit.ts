import { AuthorChangedError, DocumentFullError, HttpError, RateLimitedError, StaleRevisionError, UncommittedCopyError } from './api';

// Retry-safe submission of a comment/suggestion draft.
//
// The server hashes `created_at` into the item id. Sending the same
// client-chosen `created_at` on every resubmit of one draft lets the server
// recognise a retry (e.g. after a timeout whose request actually landed) and
// return the existing item instead of creating a duplicate.

export const SUBMIT_TIMEOUT_MS = 15_000;

/** Current time in the server's format: `YYYY-MM-DDTHH:MM:SS.mmmZ`. */
export function nowCreatedAt(): string {
  return new Date().toISOString();
}

export class TimeoutError extends Error {
  constructor(ms: number) {
    super(`request timed out after ${Math.round(ms / 1000)}s`);
    this.name = 'TimeoutError';
  }
}

/**
 * Holds the `created_at` for one draft. `get(key)` mints it on first use and
 * returns the same value until `reset()` or until called with a different
 * `key` (the draft's text). Edited text hashes to a new id anyway, so keeping
 * the old stamp would only suggest protection it no longer gives.
 */
export class DraftStamp {
  private value: string | null = null;
  private key: string | null = null;
  constructor(private readonly now: () => string = nowCreatedAt) {}

  get(key: string = ''): string {
    if (this.value === null || key !== this.key) {
      this.value = this.now();
      this.key = key;
    }
    return this.value;
  }

  /** True when a stamp exists but was minted for different draft text. */
  isStale(key: string): boolean {
    return this.value !== null && key !== this.key;
  }

  reset(): void {
    this.value = null;
    this.key = null;
  }
}

export interface SubmitOptions {
  createdAt: string;
  signal: AbortSignal;
}

/**
 * Run `send` with the `created_at` for draft text `key` and an abort signal
 * that fires after `timeoutMs`. On success the stamp is reset so the next draft gets a fresh
 * one; on failure it is kept so a retry is recognised as the same request.
 */
export async function submitDraft<T>(
  stamp: DraftStamp,
  key: string,
  send: (opts: SubmitOptions) => Promise<T>,
  timeoutMs: number = SUBMIT_TIMEOUT_MS,
): Promise<T> {
  const controller = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, timeoutMs);
  try {
    const result = await send({ createdAt: stamp.get(key), signal: controller.signal });
    stamp.reset();
    return result;
  } catch (e) {
    if (timedOut) throw new TimeoutError(timeoutMs);
    throw e;
  } finally {
    clearTimeout(timer);
  }
}

export interface SubmitErrorInfo {
  message: string;
  /** False when resending the same request cannot succeed (4xx other than 409). */
  retryable: boolean;
}

/** User-facing description of a submit failure. */
export function describeSubmitError(e: unknown): SubmitErrorInfo {
  // The anchor was computed against a revision that is no longer HEAD; resending
  // it can't succeed. Closing the form and selecting again uses the latest text.
  if (e instanceof StaleRevisionError) {
    return { message: 'The document changed since this text was selected (or you are viewing an older revision). Go to the latest revision, then select the text again.', retryable: false };
  }
  if (e instanceof TimeoutError) return { message: 'The server took too long to respond.', retryable: true };
  if (e instanceof DocumentFullError) return { message: e.message, retryable: false };
  // The message says to commit first; resending after that can succeed.
  if (e instanceof UncommittedCopyError) return { message: e.message, retryable: true };
  // The message says when; resending after that wait can succeed.
  if (e instanceof RateLimitedError) return { message: e.message, retryable: true };
  // The form shows the new author by now.
  if (e instanceof AuthorChangedError) return { message: e.message, retryable: true };
  // 409 is excluded: without `from_rev` it means concurrent writers exhausted
  // the server's CAS retries, which a resend can get past.
  if (e instanceof HttpError && e.status >= 400 && e.status < 500 && e.status !== 409) {
    return { message: `The server rejected this request (${e.status}).`, retryable: false };
  }
  if (e instanceof TypeError) return { message: 'Could not reach the server.', retryable: true };
  return { message: 'The server returned an error.', retryable: true };
}

/** Inline error for a failed submit, e.g. `submitFailureText('reply', e)`. */
export function submitFailureText(what: string, e: unknown): string {
  return `Couldn't post ${what}. ${describeSubmitError(e).message}`;
}
