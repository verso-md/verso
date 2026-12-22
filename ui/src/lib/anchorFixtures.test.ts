import { describe, expect, it } from 'vitest';
import { buildAnchorUsv } from './anchor';
import fixtureRaw from '../../../spec/fixtures/anchors.json?raw';

// Shared with crates/verso-core/tests/anchor_fixtures.rs: both suites read this
// one file. The `*HexUtf8` fields are normative; readable fields must match.

interface Expected {
  rev: string;
  start: number;
  end: number;
  exact: string;
  prefix: string;
  suffix: string;
  [k: string]: string | number;
}
interface Case {
  id: string;
  content: string;
  contentHexUtf8: string;
  start: number;
  end: number;
  expected: Expected;
}

const fixture = JSON.parse(fixtureRaw) as { cases: Case[] };
const hexOf = (s: string) => Array.from(new TextEncoder().encode(s), b => b.toString(16).padStart(2, '0')).join('');

describe('shared anchor fixture (spec/fixtures/anchors.json)', () => {
  it('has cases with unique ids', () => {
    expect(fixture.cases.length).toBeGreaterThan(0);
    expect(new Set(fixture.cases.map(c => c.id)).size).toBe(fixture.cases.length);
  });

  it('readable fields match their normative UTF-8 hex', () => {
    for (const c of fixture.cases) {
      expect(hexOf(c.content), `${c.id}: content`).toBe(c.contentHexUtf8);
      for (const f of ['exact', 'prefix', 'suffix']) {
        expect(hexOf(c.expected[f] as string), `${c.id}: ${f}`).toBe(c.expected[`${f}HexUtf8`]);
      }
    }
  });

  for (const c of fixture.cases) {
    it(`buildAnchorUsv: ${c.id}`, () => {
      expect(buildAnchorUsv(c.content, c.expected.rev, c.start, c.end)).toEqual({
        rev: c.expected.rev,
        start: c.expected.start,
        end: c.expected.end,
        exact: c.expected.exact,
        prefix: c.expected.prefix,
        suffix: c.expected.suffix,
      });
    });
  }
});
