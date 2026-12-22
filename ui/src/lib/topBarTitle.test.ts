import { describe, it, expect } from 'vitest';
import { MIN_TITLE_WIDTH, titleSqueezed, topBarTitleParts, type TopBarTitleInput } from './topBarTitle';

const base: TopBarTitleInput = {
  title: 'Storage model',
  filename: 'storage.md',
  hosted: false,
  hostedDocId: null,
  titleHeadingInView: true,
  reading: true,
};

describe('topBarTitleParts', () => {
  it('local, H1 visible: filename only', () => {
    expect(topBarTitleParts(base)).toEqual({ showTitle: false, showFilename: true });
  });

  it('local, H1 scrolled away: title and filename', () => {
    expect(topBarTitleParts({ ...base, titleHeadingInView: false })).toEqual({ showTitle: true, showFilename: true });
  });

  it('local without a heading: title falls back to the filename, shown once', () => {
    const r = topBarTitleParts({ ...base, title: 'storage.md', titleHeadingInView: false });
    expect(r).toEqual({ showTitle: true, showFilename: false });
  });

  it('local H1 matching the filename, H1 visible: filename still shows', () => {
    const r = topBarTitleParts({ ...base, title: 'README.md', filename: 'README.md' });
    expect(r).toEqual({ showTitle: false, showFilename: true });
  });

  it('hosted never shows the filename', () => {
    const h = { ...base, hosted: true, hostedDocId: 'dFTGtWA1nsGb', filename: 'dFTGtWA1nsGb.md' };
    expect(topBarTitleParts(h)).toEqual({ showTitle: false, showFilename: false });
    expect(topBarTitleParts({ ...h, titleHeadingInView: false })).toEqual({ showTitle: true, showFilename: false });
  });

  it('hosted without a heading: the doc-ID fallback title is hidden', () => {
    const r = topBarTitleParts({
      ...base,
      hosted: true,
      hostedDocId: 'dFTGtWA1nsGb',
      title: 'dFTGtWA1nsGb',
      filename: 'dFTGtWA1nsGb.md',
      titleHeadingInView: false,
    });
    expect(r).toEqual({ showTitle: false, showFilename: false });
  });

  it('editor or diff view shows the title regardless of the H1 state', () => {
    expect(topBarTitleParts({ ...base, reading: false }).showTitle).toBe(true);
  });
});

describe('titleSqueezed', () => {
  it('is squeezed when cut narrower than the minimum', () => {
    expect(titleSqueezed(31, 200)).toBe(true);
    expect(titleSqueezed(MIN_TITLE_WIDTH - 1, 200)).toBe(true);
  });

  it('is not squeezed with room for a readable stretch of it', () => {
    expect(titleSqueezed(MIN_TITLE_WIDTH, 200)).toBe(false);
    expect(titleSqueezed(77, 200)).toBe(false);
  });

  it('never hides a short title that fits', () => {
    expect(titleSqueezed(30, 30)).toBe(false);
    expect(titleSqueezed(0, 0)).toBe(false);
  });
});
