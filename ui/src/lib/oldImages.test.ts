import { describe, expect, it } from 'vitest';
import { hasImages } from './oldImages';

describe('hasImages', () => {
  it('finds Markdown, reference and HTML images', () => {
    expect(hasImages('a ![x](assets/a.png)')).toBe(true);
    expect(hasImages('![x][r]\n\n[r]: a.png')).toBe(true);
    expect(hasImages('- <img src="a.png">')).toBe(true);
  });

  it('is not misled by code or links', () => {
    expect(hasImages('`![x](a.png)` [x](a.png)\n\n```\n<img src="a.png">\n```\n')).toBe(false);
  });
});
