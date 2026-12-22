import { describe, expect, it, vi } from 'vitest';
import { coalescedRefetch } from './reviewRefetch';

/** A load whose calls resolve when the test says so. */
function controlledLoad() {
  const calls: { resolve: (applied: boolean) => void; reject: (e: unknown) => void }[] = [];
  const load = vi.fn(() => new Promise<boolean>((resolve, reject) => calls.push({ resolve, reject })));
  return { load, calls };
}

const flush = () => new Promise(r => setTimeout(r, 0));

describe('coalescedRefetch', () => {
  it('loads once when nothing else is requested', async () => {
    const { load, calls } = controlledLoad();
    const schedule = vi.fn();
    const refetch = coalescedRefetch(load, { schedule });
    const done = refetch();
    calls[0].resolve(true);
    await done;
    expect(load).toHaveBeenCalledTimes(1);
    expect(schedule).not.toHaveBeenCalled();
  });

  it('folds requests made during a load into one more load', async () => {
    const { load, calls } = controlledLoad();
    const schedule = vi.fn();
    const refetch = coalescedRefetch(load, { schedule });
    const done = refetch();
    await refetch();
    await refetch();
    expect(load).toHaveBeenCalledTimes(1);
    calls[0].resolve(true);
    await flush();
    expect(load).toHaveBeenCalledTimes(2);
    calls[1].resolve(true);
    await done;
    expect(load).toHaveBeenCalledTimes(2);
    expect(schedule).not.toHaveBeenCalled();
  });

  it('fetches a stale result again, then once more after a delay', async () => {
    const load = vi.fn(async () => false);
    const schedule = vi.fn();
    const refetch = coalescedRefetch(load, { schedule, maxAttempts: 3, retryDelayMs: 1000 });
    await refetch();
    expect(load).toHaveBeenCalledTimes(3);
    expect(schedule).toHaveBeenCalledTimes(1);
    expect(schedule).toHaveBeenCalledWith(refetch, 1000);
  });

  it('stops retrying once a stale load is followed by a fresh one', async () => {
    const results = [false, true];
    const load = vi.fn(async () => results.shift()!);
    const schedule = vi.fn();
    await coalescedRefetch(load, { schedule })();
    expect(load).toHaveBeenCalledTimes(2);
    expect(schedule).not.toHaveBeenCalled();
  });

  it('retries a failed load after a delay, a bounded number of times', async () => {
    const load = vi.fn(async () => { throw new Error('offline'); });
    const onError = vi.fn();
    const queued: (() => void)[] = [];
    const schedule = vi.fn((fn: () => void) => { queued.push(fn); });
    const refetch = coalescedRefetch(load, { schedule, onError, maxErrorRetries: 2 });
    await refetch();
    while (queued.length) {
      await queued.shift()!();
    }
    // The first failure plus two retries.
    expect(load).toHaveBeenCalledTimes(3);
    expect(onError).toHaveBeenCalledTimes(3);
    expect(schedule).toHaveBeenCalledTimes(2);
  });

  it('keeps a request made during a failed load by retrying', async () => {
    const { load, calls } = controlledLoad();
    const schedule = vi.fn();
    const refetch = coalescedRefetch(load, { schedule, onError: () => {} });
    const done = refetch();
    await refetch();
    calls[0].reject(new Error('blip'));
    await done;
    expect(schedule).toHaveBeenCalledTimes(1);
  });

  it('resets the error budget after a successful load', async () => {
    const results: (boolean | Error)[] = [new Error('a'), true, new Error('b')];
    const load = vi.fn(async () => {
      const r = results.shift()!;
      if (r instanceof Error) throw r;
      return r;
    });
    const schedule = vi.fn();
    const refetch = coalescedRefetch(load, { schedule, onError: () => {}, maxErrorRetries: 1 });
    await refetch(); // fails: retry scheduled (budget used)
    await refetch(); // succeeds: budget reset
    await refetch(); // fails again: retried again
    expect(schedule).toHaveBeenCalledTimes(2);
  });
});
