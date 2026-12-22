import { describe, expect, it } from 'vitest';
import { latestWins } from './latestWins';

describe('latestWins', () => {
  it('drops a write from a loader that began before one that already wrote', () => {
    const order = latestWins();
    const docLoad = order.begin();
    const refetch = order.begin();
    const writes: string[] = [];
    expect(order.apply(refetch, () => writes.push('refetch'))).toBe(true);
    expect(order.apply(docLoad, () => writes.push('docLoad'))).toBe(false);
    expect(writes).toEqual(['refetch']);
  });

  it('lets writes land in the order their loaders began', () => {
    const order = latestWins();
    const a = order.begin();
    const b = order.begin();
    const writes: string[] = [];
    order.apply(a, () => writes.push('a'));
    order.apply(b, () => writes.push('b'));
    expect(writes).toEqual(['a', 'b']);
  });

  it('lets one ticket write more than once', () => {
    const order = latestWins();
    const t = order.begin();
    expect(order.apply(t, () => {})).toBe(true);
    expect(order.apply(t, () => {})).toBe(true);
  });
});
