import { get } from 'svelte/store';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { currentDocId, workspaceDocs } from './stores';
import type { WorkspaceDoc } from './types';
import { handleWorkspaceLinkClick, resolveDocLink, resolvePath } from './workspaceLinks';

describe('resolvePath', () => {
  it('resolves relative paths against the workspace document path', () => {
    expect(resolvePath('designs/spec', '../other')).toBe('designs/other');
    expect(resolvePath('designs/spec', 'child')).toBe('designs/spec/child');
    expect(resolvePath('.', 'notes/')).toBe('notes');
    expect(resolvePath('a', '..')).toBe('.');
  });
});

describe('resolveDocLink', () => {
  it('resolves against the directory holding the current document', () => {
    expect(resolveDocLink('designs/spec', 'other')).toBe('designs/other'); // sibling
    expect(resolveDocLink('designs/spec', 'sub/child')).toBe('designs/sub/child'); // child
    expect(resolveDocLink('designs/spec', '../alpha')).toBe('alpha'); // parent
    expect(resolveDocLink('alpha', 'designs/spec')).toBe('designs/spec'); // root doc
  });

  it('accepts an optional .md suffix', () => {
    expect(resolveDocLink('alpha', 'beta.md')).toBe('beta');
    expect(resolveDocLink('alpha', 'designs/spec.md')).toBe('designs/spec');
    expect(resolveDocLink('designs/spec', '../alpha.md')).toBe('alpha');
    expect(resolveDocLink('designs/spec', './other.md')).toBe('designs/other');
  });

  it('treats a dotted name as a document only when it is one', () => {
    expect(resolveDocLink('alpha', 'spec.v2', ['alpha', 'spec.v2'])).toBe('spec.v2');
    expect(resolveDocLink('designs/a', '../spec.v2', ['spec.v2'])).toBe('spec.v2');
    expect(resolveDocLink('alpha', 'spec.v2.md', [])).toBe('spec.v2');
    expect(resolveDocLink('alpha', 'guide.pdf', ['alpha', 'spec.v2'])).toBeNull();
  });

  it('returns null for links to other files', () => {
    expect(resolveDocLink('alpha', 'assets/guide.pdf')).toBeNull();
    expect(resolveDocLink('designs/spec', '../assets/x.png')).toBeNull();
  });
});

describe('handleWorkspaceLinkClick', () => {
  const id = (path: string) => `id-${path.replace(/\W/g, '-')}`;
  const d = (path: string, isDefault = false): WorkspaceDoc =>
    ({ local_id: id(path), path, title: path, filename: `${path.split('/').pop()}.md`, default: isDefault });

  afterEach(() => {
    document.body.innerHTML = '';
    workspaceDocs.set([]);
    document.querySelector('.verso-link-hint')?.remove();
    vi.unstubAllGlobals();
  });

  /** Answer `GET /api/workspace` with `docs`. */
  function serveDocs(docs: WorkspaceDoc[]) {
    const fetchMock = vi.fn(async () => new Response(JSON.stringify(docs)));
    vi.stubGlobal('fetch', fetchMock);
    return fetchMock;
  }

  function click(href: string) {
    const article = document.createElement('article');
    article.innerHTML = `<a href="${href}">link</a>`;
    article.addEventListener('click', handleWorkspaceLinkClick);
    document.body.appendChild(article);
    // Record whether the handler cancelled the click, then cancel it anyway so jsdom
    // doesn't attempt a real navigation.
    let prevented = false;
    const record = (e: Event) => {
      prevented = e.defaultPrevented;
      e.preventDefault();
    };
    document.addEventListener('click', record);
    article.querySelector('a')!.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0 }));
    document.removeEventListener('click', record);
    return { defaultPrevented: prevented };
  }

  it('navigates within the SPA to a workspace document resolved from the current path', () => {
    currentDocId.set(id('designs/spec'));
    workspaceDocs.set([d('designs/spec'), d('designs/other')]);
    const listener = vi.fn();
    window.addEventListener('verso:navigate', listener);
    const event = click('other#intro'); // a sibling of designs/spec.md
    window.removeEventListener('verso:navigate', listener);
    expect(event.defaultPrevented).toBe(true);
    expect((listener.mock.calls[0][0] as CustomEvent).detail).toEqual({ docId: id('designs/other'), suffix: '#intro' });
  });

  it('keeps the revision a link names, and no other query', () => {
    currentDocId.set(id('designs/spec'));
    workspaceDocs.set([d('designs/spec'), d('designs/other')]);
    const listener = vi.fn();
    window.addEventListener('verso:navigate', listener);
    click('other.md?a=1&amp;rev=abcdef12#intro');
    window.removeEventListener('verso:navigate', listener);
    expect((listener.mock.calls[0][0] as CustomEvent).detail).toEqual({ docId: id('designs/other'), suffix: '?rev=abcdef12#intro' });
  });

  it('resolves .md links from the default document, which has no currentDocId', () => {
    currentDocId.set(null);
    workspaceDocs.set([d('designs/spec', true), d('designs/other')]);
    const listener = vi.fn();
    window.addEventListener('verso:navigate', listener);
    const event = click('other.md');
    window.removeEventListener('verso:navigate', listener);
    expect(event.defaultPrevented).toBe(true);
    expect((listener.mock.calls[0][0] as CustomEvent).detail).toEqual({ docId: id('designs/other'), suffix: '' });
  });

  it('reads a link as written when rendering gave it the document prefix', () => {
    currentDocId.set(id('designs/spec'));
    workspaceDocs.set([d('designs/spec'), d('designs/other'), d('alpha')]);
    const listener = vi.fn();
    window.addEventListener('verso:navigate', listener);
    click('/d/id-designs-spec/other.md#intro');
    click('/d/alpha.md'); // `../alpha.md`
    const asset = click('/d/id-designs-spec/assets/guide.pdf');
    window.removeEventListener('verso:navigate', listener);
    expect(listener.mock.calls.map(c => (c[0] as CustomEvent).detail)).toEqual([
      { docId: id('designs/other'), suffix: '#intro' },
      { docId: id('alpha'), suffix: '' },
    ]);
    expect(asset.defaultPrevented).toBe(false);
  });

  it('leaves asset links to the browser', () => {
    currentDocId.set(null);
    workspaceDocs.set([d('demo', true), d('spec')]);
    expect(click('assets/guide.pdf').defaultPrevented).toBe(false);
  });

  it('cancels a link to a document that does not exist', async () => {
    currentDocId.set(id('spec'));
    workspaceDocs.set([d('spec')]);
    serveDocs([d('spec')]);
    expect(click('missing.md').defaultPrevented).toBe(true);
    await vi.waitFor(() =>
      expect(document.querySelector('.verso-link-hint')?.textContent).toBe('Document not found: missing'));
  });

  it('says so too when the list cannot be refreshed', async () => {
    currentDocId.set(id('spec'));
    workspaceDocs.set([d('spec')]);
    vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('offline'); }));
    click('missing.md');
    await vi.waitFor(() => expect(document.querySelector('.verso-link-hint')).not.toBeNull());
  });

  it('finds a document added since the list was loaded', async () => {
    currentDocId.set(id('notes/a'));
    workspaceDocs.set([d('notes/a'), d('other')]);
    serveDocs([d('notes/a'), d('notes/b'), d('other')]);
    const listener = vi.fn();
    window.addEventListener('verso:navigate', listener);
    expect(click('b.md#top').defaultPrevented).toBe(true);
    await vi.waitFor(() => expect(listener).toHaveBeenCalledOnce());
    window.removeEventListener('verso:navigate', listener);
    expect((listener.mock.calls[0][0] as CustomEvent).detail).toEqual({ docId: id('notes/b'), suffix: '#top' });
    expect(document.querySelector('.verso-link-hint')).toBeNull();
  });

  it('does not navigate if the reader opened another document meanwhile', async () => {
    currentDocId.set(id('notes/a'));
    workspaceDocs.set([d('notes/a')]);
    const fetchMock = serveDocs([d('notes/a'), d('notes/b')]);
    const listener = vi.fn();
    window.addEventListener('verso:navigate', listener);
    click('b.md');
    currentDocId.set(id('other'));
    await fetchMock.mock.results[0].value;
    await new Promise(r => setTimeout(r));
    window.removeEventListener('verso:navigate', listener);
    expect(listener).not.toHaveBeenCalled();
    expect(document.querySelector('.verso-link-hint')).toBeNull();
  });

  describe('with a second link clicked before the list is refreshed', () => {
    const navigated: unknown[] = [];
    // Navigate as App.svelte does: the open document changes.
    const onNavigate = (e: Event) => {
      const { detail } = e as CustomEvent;
      navigated.push(detail);
      currentDocId.set(detail.docId);
    };
    let answers: ((docs: WorkspaceDoc[]) => void)[];

    beforeEach(() => {
      navigated.length = 0;
      answers = [];
      window.addEventListener('verso:navigate', onNavigate);
      currentDocId.set(id('a'));
      workspaceDocs.set([d('a')]);
      vi.stubGlobal('fetch', vi.fn(() => new Promise<Response>(resolve => {
        answers.push(docs => resolve(new Response(JSON.stringify(docs))));
      })));
    });
    afterEach(() => window.removeEventListener('verso:navigate', onNavigate));

    /** Answer the `n`th refetch and let its retry finish. */
    async function answer(n: number, docs: WorkspaceDoc[]) {
      answers[n](docs);
      await new Promise(r => setTimeout(r));
    }

    const fresh = [d('a'), d('b'), d('c')];
    const hint = () => document.querySelector('.verso-link-hint');

    it.each([[[0, 1]], [[1, 0]]])('opens the second one when the refetches finish in order %j', async order => {
      click('b.md');
      click('c.md#top');
      expect(answers).toHaveLength(2);
      for (const n of order) await answer(n, fresh);
      expect(navigated).toEqual([{ docId: id('c'), suffix: '#top' }]);
      expect(hint()).toBeNull();
    });

    it.each([[[0, 1]], [[1, 0]]])('never reports the first one missing, in order %j', async order => {
      click('missing.md');
      click('c.md');
      for (const n of order) {
        await answer(n, fresh);
        expect(hint()).toBeNull();
      }
      expect(navigated).toEqual([{ docId: id('c'), suffix: '' }]);
    });

    it('reports the second one missing rather than opening the first', async () => {
      click('b.md');
      click('missing.md');
      await answer(0, fresh);
      await answer(1, fresh);
      expect(navigated).toEqual([]);
      expect(hint()?.textContent).toBe('Document not found: missing');
    });

    it('keeps the list from the later refetch', async () => {
      click('b.md');
      click('missing.md');
      await answer(1, fresh);
      await answer(0, [d('a')]);
      expect(get(workspaceDocs)).toEqual(fresh);
    });

    it('drops the retry when the second link is already in the list', async () => {
      click('b.md');
      click('a.md#top'); // the open document, so currentDocId stays the same
      await answer(0, fresh);
      expect(navigated).toEqual([{ docId: id('a'), suffix: '#top' }]);
    });
  });

  it('leaves root-absolute and protocol-relative links to the browser', () => {
    currentDocId.set(id('spec'));
    workspaceDocs.set([d('spec')]);
    expect(click('/d/other').defaultPrevented).toBe(false);
    expect(click('//cdn.example/x').defaultPrevented).toBe(false);
  });

  it('decodes escapes and drops the query before matching', () => {
    currentDocId.set(id('notes/a'));
    workspaceDocs.set([d('notes/a'), d('notes/my doc')]);
    const listener = vi.fn();
    window.addEventListener('verso:navigate', listener);
    click('my%20doc.md?x=1#top');
    window.removeEventListener('verso:navigate', listener);
    expect((listener.mock.calls[0][0] as CustomEvent).detail).toEqual({ docId: id('notes/my doc'), suffix: '#top' });
  });

  it('leaves external links to the browser', () => {
    workspaceDocs.set([d('x')]);
    expect(click('https://example.com').defaultPrevented).toBe(false);
  });
});
