import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import type { EffectiveIdentity } from '../lib/stores';
import IdentityNote from './IdentityNote.svelte';

let component: ReturnType<typeof mount> | null = null;

afterEach(() => {
  if (component) unmount(component);
  component = null;
  delete window.__VERSO_API__;
  document.body.innerHTML = '';
});

function show(identity: Partial<EffectiveIdentity>, onChange?: () => void) {
  const props = { identity: { name: 'Alice', email: 'alice@example.com', configured: false, ...identity }, verb: 'Saving as', onChange };
  component = mount(IdentityNote, { target: document.body, props });
  flushSync();
}

const text = () => document.querySelector('.identity-note-text')!.textContent!.replace(/\s+/g, ' ').trim();
const button = () => document.querySelector('button');
const configured = { configured: true, source: 'git config', howToChange: 'Edit the file.' };

describe('IdentityNote', () => {
  it('shows a configured author with its source, and how to change it on request', () => {
    const onChange = vi.fn();
    show(configured, onChange);
    expect(text()).toBe('Saving as Alice <alice@example.com> from git config');
    const hint = document.getElementById(button()!.getAttribute('aria-controls')!)!;
    expect(hint.hidden).toBe(true);
    button()!.click();
    flushSync();
    expect(hint.hidden).toBe(false);
    expect(hint.textContent).toBe('Edit the file.');
    expect(button()!.getAttribute('aria-expanded')).toBe('true');
    expect(onChange).not.toHaveBeenCalled();
  });

  it('shows the email for a blank name', () => {
    show({ ...configured, name: ' ' });
    expect(text()).toBe('Saving as alice@example.com from git config');
  });

  it('lets an identity entered in the browser be changed there', () => {
    const onChange = vi.fn();
    show({}, onChange);
    expect(text()).toBe('Saving as Alice <alice@example.com> from this browser');
    button()!.click();
    expect(onChange).toHaveBeenCalledOnce();
  });

  it('shows only the name on hosted pages', () => {
    window.__VERSO_API__ = '/d/x';
    show({}, () => {});
    expect(text()).toBe('Saving as Alice');
    expect(document.querySelector('.identity-note-text')!.getAttribute('title')).toBe('alice@example.com');
  });
});
