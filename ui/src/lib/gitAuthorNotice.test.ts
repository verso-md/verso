import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { get } from 'svelte/store';
import { connectGitAuthorNotice } from './gitAuthorNotice';
import { doc, toasts } from './stores';
import type { DocAuthor } from './types';

let stop = () => {};
let hidden = false;

const open = (email: string, source: DocAuthor['source'] = 'git') => doc.set({
  content: '', head: null, filename: 'd.md', title: 'd',
  author: { id: email, name: 'Alice', email, source, source_name: 'git config', document_config: '.verso.d/config.toml' },
});
const messages = () => get(toasts).map(t => t.message);

beforeEach(() => {
  vi.useFakeTimers();
  vi.spyOn(document, 'hidden', 'get').mockImplementation(() => hidden);
});

afterEach(() => {
  stop();
  doc.set(null);
  toasts.set([]);
  localStorage.clear();
  hidden = false;
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe('connectGitAuthorNotice', () => {
  it('names an author from git config once for each email', () => {
    stop = connectGitAuthorNotice();
    expect(messages()).toEqual([]);
    open('one@example.com');
    expect(messages()).toHaveLength(1);
    expect(messages()[0]).toContain('recorded as Alice <one@example.com>, from git config');
    expect(messages()[0]).toContain('.verso.d/config.toml');
    open('one@example.com');
    expect(messages()).toHaveLength(1);
    open('two@example.com');
    expect(messages()).toHaveLength(2);
  });

  it('says nothing about an author configured for verso', () => {
    stop = connectGitAuthorNotice();
    open('three@example.com', 'user_config');
    expect(messages()).toEqual([]);
  });

  it('waits until the page is seen', () => {
    hidden = true;
    stop = connectGitAuthorNotice();
    open('four@example.com');
    expect(messages()).toEqual([]);
    hidden = false;
    document.dispatchEvent(new Event('visibilitychange'));
    expect(messages()).toHaveLength(1);
  });
});
