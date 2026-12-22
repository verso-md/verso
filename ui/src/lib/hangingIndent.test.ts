import { describe, expect, it } from 'vitest';
import { hangingIndentColumns } from './hangingIndent';

describe('hangingIndentColumns', () => {
  it('hangs list items after their marker', () => {
    expect(hangingIndentColumns('- item text')).toBe(2);
    expect(hangingIndentColumns('* item')).toBe(2);
    expect(hangingIndentColumns('+   item')).toBe(4);
    expect(hangingIndentColumns('1. item')).toBe(3);
    expect(hangingIndentColumns('10) item')).toBe(4);
    expect(hangingIndentColumns('  - nested')).toBe(4);
    expect(hangingIndentColumns('- [ ] task')).toBe(6);
    expect(hangingIndentColumns('- [x] done')).toBe(6);
  });

  it('hangs quotes and indented continuation lines', () => {
    expect(hangingIndentColumns('> quote')).toBe(2);
    expect(hangingIndentColumns('> > - deep')).toBe(6);
    expect(hangingIndentColumns('>  > - item')).toBe(7);
    expect(hangingIndentColumns('>>quote')).toBe(2);
    expect(hangingIndentColumns('- - item')).toBe(4);
    expect(hangingIndentColumns('- > quote')).toBe(4);
    expect(hangingIndentColumns('> - > quote')).toBe(6);
    expect(hangingIndentColumns('1. - [ ] task')).toBe(9);
    expect(hangingIndentColumns('   continued paragraph')).toBe(3);
  });

  it('counts tabs to the next tab stop', () => {
    expect(hangingIndentColumns('\t- item')).toBe(6);
    expect(hangingIndentColumns('  \titem', 4)).toBe(4);
  });

  it('leaves other lines alone', () => {
    expect(hangingIndentColumns('plain paragraph')).toBe(0);
    expect(hangingIndentColumns('**bold** start')).toBe(0);
    expect(hangingIndentColumns('-not a list')).toBe(0);
    expect(hangingIndentColumns('1.5 million')).toBe(0);
    expect(hangingIndentColumns('# Heading')).toBe(0);
    expect(hangingIndentColumns('')).toBe(0);
    expect(hangingIndentColumns('- ')).toBe(0);
    expect(hangingIndentColumns('    ')).toBe(0);
  });
});
