import { flushSync, mount, unmount } from 'svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { hasImages, OLD_DIAGRAM_IMAGES_NOTICE, OLD_IMAGES_NOTICE } from '../lib/oldImages';
import { applyLatest, clearRevisionSelection, showLinkedRevision } from '../lib/revisionView';
import { doc, revisions } from '../lib/stores';
import type { Doc, Revision } from '../lib/types';
import RevisionStrip from './RevisionStrip.svelte';

vi.mock('../lib/oldImages', async original => {
  const actual = await original<typeof import('../lib/oldImages')>();
  return { ...actual, hasImages: vi.fn(actual.hasImages) };
});

const rev = (rev_id: string) => ({ rev_id, parents: [], contributor: 'c', message: 'm', created_at: '2026-08-21T12:00:00Z', content_hash: 'h' }) as Revision;

let strip: ReturnType<typeof mount> | null = null;

/** The strip for a link to `revId` with `content`, while the file holds `live` at `head`. */
function show(revId: string, content: string, live: string, head: string, assets_by_rev?: boolean): () => string {
  revisions.set([rev('head1'), rev('old1')]);
  showLinkedRevision({ content: live, head } as Doc, { ...rev(revId), content, assets_by_rev }, null, revId);
  strip = mount(RevisionStrip, { target: document.body });
  return () => { flushSync(); return document.body.textContent!; };
}

afterEach(() => {
  if (strip) void unmount(strip);
  clearRevisionSelection();
  doc.set(null);
  revisions.set([]);
});

describe('RevisionStrip', () => {
  it('says when a newer revision arrives after HEAD was opened', () => {
    const text = show('head1', 'one\n', 'one\n', 'head1');
    expect(text()).toContain('This is the latest revision.');
    applyLatest('two\n', 'head2');
    expect(text()).toContain('There is a newer revision.');
  });

  it('says when there is uncommitted text, but not for line endings', () => {
    const text = show('head1', 'one\n', 'one\r\n', 'head1');
    expect(text()).toContain('This is the latest revision.');
    applyLatest('one\nmore\n', 'head1');
    expect(text()).toContain('uncommitted changes');
  });

  it('looks for images once, not at every live update', () => {
    const text = show('old1', '![x](a.png)\n', 'x\n', 'head1');
    text();
    vi.mocked(hasImages).mockClear();
    applyLatest('y\n', 'head1');
    applyLatest('z\n', 'head2');
    expect(text()).toContain(OLD_IMAGES_NOTICE);
    expect(hasImages).not.toHaveBeenCalled();
  });

  it('notes that images may be newer on an old revision only', () => {
    expect(show('old1', '![x](a.png)\n', 'x\n', 'head1')()).toContain(OLD_IMAGES_NOTICE);
    void unmount(strip!);
    expect(show('head1', '![x](a.png)\n', 'x\n', 'head1')()).not.toContain(OLD_IMAGES_NOTICE);
  });

  it('says nothing about images where the server has the revision’s own, except in diagrams', () => {
    const text = show('old1', '![x](a.png)\n', 'x\n', 'head1', true);
    expect(text()).toContain('There is a newer revision.');
    expect(text()).not.toContain('Images');
    void unmount(strip!);
    const diagram = '```mermaid\nflowchart LR\n  A@{ img: "/assets/p.png" }\n```\n';
    expect(show('old1', diagram, 'x\n', 'head1', true)()).toContain(OLD_DIAGRAM_IMAGES_NOTICE);
    void unmount(strip!);
    // A diagram in HEAD loads the file on disk too, which can have uncommitted changes.
    expect(show('head1', diagram, diagram, 'head1', true)()).toContain(OLD_DIAGRAM_IMAGES_NOTICE);
    void unmount(strip!);
    expect(show('head1', '![x](a.png)\n', 'x\n', 'head1', true)()).not.toContain('Images');
  });
});
