import { describe, it, expect } from 'vitest';
import { stepHeading } from './headingNav';

const ids = ['a', 'b', 'c', 'd'];

describe('stepHeading', () => {
  it('steps from the last navigated heading, ignoring the active one', () => {
    expect(stepHeading(ids, 'b', 'c', 1)).toBe('c');
    expect(stepHeading(ids, 'd', 'd', -1)).toBe('c');
    expect(stepHeading(ids, 'c', 'a', -1)).toBe('b');
  });
  it('reaches the last heading even when the active one stops changing', () => {
    expect(stepHeading(ids, 'c', 'c', 1)).toBe('d');
    expect(stepHeading(ids, 'd', 'c', 1)).toBeNull();
  });
  it('falls back to the active heading without an anchor', () => {
    expect(stepHeading(ids, null, 'b', 1)).toBe('c');
    expect(stepHeading(ids, null, 'b', -1)).toBe('a');
    expect(stepHeading(ids, 'gone', 'b', 1)).toBe('c');
  });
  it('starts at the first heading when nothing is active', () => {
    expect(stepHeading(ids, null, null, 1)).toBe('a');
    expect(stepHeading(ids, null, null, -1)).toBeNull();
  });
  it('stops at the ends', () => {
    expect(stepHeading(ids, 'a', null, -1)).toBeNull();
  });
});
