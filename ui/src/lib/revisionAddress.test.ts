import { afterEach, describe, expect, it } from 'vitest';
import { addressOfLatest, addressOfRevision, dropRevisionFromAddress, revisionQuery, revisionsInAddress, withoutRevision } from './revisionAddress';

const at = (url: string) => window.history.replaceState(null, '', url);
const address = () => window.location.pathname + window.location.search + window.location.hash;

afterEach(() => at('/'));

describe('withoutRevision', () => {
  it('leaves everything else as written', () => {
    expect(withoutRevision('')).toBe('');
    expect(withoutRevision('?rev=abc')).toBe('');
    expect(withoutRevision('?a=%20b+c&rev=abc&d&rev=x')).toBe('?a=%20b+c&d');
    expect(withoutRevision('?%72ev=abc&revision=1')).toBe('?revision=1');
  });
});

describe('revisionQuery', () => {
  it('is the rev parameters alone', () => {
    expect(revisionQuery('?a=1&rev=abc&rev')).toBe('rev=abc&rev');
    expect(revisionQuery('?revision=1')).toBe('');
  });
});

describe('revisionsInAddress', () => {
  it('lists every rev, also an empty one', () => {
    at('/d/x');
    expect(revisionsInAddress()).toEqual([]);
    at('/d/x?rev=');
    expect(revisionsInAddress()).toEqual(['']);
    at('/d/x?rev=a&rev=b#heading');
    expect(revisionsInAddress()).toEqual(['a', 'b']);
  });

  it('finds none in the fragment', () => {
    at('/d/x#rev=abcdef12');
    expect(revisionsInAddress()).toEqual([]);
  });

  it('keeps rev with a text anchor, and drops it for a comment or suggestion', () => {
    at('/d/x?rev=abc#anchor=some%20text');
    expect(revisionsInAddress()).toEqual(['abc']);
    for (const link of ['#comment=c1', '#suggestion=s1']) {
      at(`/d/x?rev=abc${link}`);
      expect(revisionsInAddress()).toEqual([]);
      expect(address()).toBe(`/d/x${link}`);
    }
  });
});

describe('the address to share', () => {
  it('has no rev', () => {
    at('/d/x/name?rev=abc&a=1#intro');
    expect(addressOfLatest()).toBe(`${window.location.origin}/d/x/name?a=1#intro`);
  });

  it('dropping rev adds no history entry if there is none', () => {
    at('/d/x?a=1');
    const entries = window.history.length;
    dropRevisionFromAddress('push');
    expect(window.history.length).toBe(entries);
  });
});

describe('the address of one revision', () => {
  const id = 'ab'.repeat(32);
  const link = (address: string) => {
    at(address);
    return addressOfRevision('/d/x', id).replace(window.location.origin, '');
  };

  it('has the name that the page has', () => {
    expect(link('/d/x')).toBe(`/d/x?rev=${id}`);
    expect(link('/d/x/')).toBe(`/d/x?rev=${id}`);
    expect(link('/d/x/my%20plan')).toBe(`/d/x/my%20plan?rev=${id}`);
    expect(link('/d/x/plan/')).toBe(`/d/x/plan?rev=${id}`);
  });

  it('has nothing else of the address', () => {
    expect(link('/d/x/plan?rev=abcdef12&a=1#comment=c1')).toBe(`/d/x/plan?rev=${id}`);
  });

  it('names the document also where the page has another address', () => {
    expect(link('/about/plan')).toBe(`/d/x?rev=${id}`);
    expect(link('/d/xyz/plan')).toBe(`/d/x?rev=${id}`);
  });
});
