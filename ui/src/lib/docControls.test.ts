import { describe, expect, it } from 'vitest';
import { DocumentFullError, HttpError, RateLimitedError, StorageFullError } from './api';
import {
  SAVE_FAILED_OFFLINE,
  SAVE_FAILED_UNREACHABLE,
  blurShouldAutosave,
  saveFailure,
  EDIT_BLOCKED_REASON,
  EDIT_OFFLINE_REASON,
  SAVE_OFFLINE_REASON,
  editBlockedReason,
  isOffline,
  savedMessage,
  saveState,
  visibleControls,
} from './docControls';

describe('isOffline', () => {
  it('is true only once the connection has settled as offline', () => {
    expect(isOffline('disconnected')).toBe(true);
    expect(isOffline('reconnecting')).toBe(false);
    expect(isOffline('connecting')).toBe(false);
    expect(isOffline('connected')).toBe(false);
  });
});

describe('visibleControls', () => {
  it('hides edit, save, history, and review on a read-only document', () => {
    expect(visibleControls(true)).toEqual({ edit: false, save: false, history: false, review: false });
  });

  it('shows them all on a writable document', () => {
    expect(visibleControls(false)).toEqual({ edit: true, save: true, history: true, review: true });
  });
});

describe('editBlockedReason', () => {
  const base = { editMode: false, viewingFixedRevision: false, offline: false };

  it('allows editing when online and on the latest revision', () => {
    expect(editBlockedReason(base)).toBeNull();
  });

  it('blocks entering edit mode while one revision is shown', () => {
    expect(editBlockedReason({ ...base, viewingFixedRevision: true })).toBe(EDIT_BLOCKED_REASON);
  });

  it('blocks entering edit mode while offline', () => {
    expect(editBlockedReason({ ...base, offline: true })).toBe(EDIT_OFFLINE_REASON);
  });

  it('names the shown revision first when both apply', () => {
    expect(editBlockedReason({ ...base, offline: true, viewingFixedRevision: true })).toBe(EDIT_BLOCKED_REASON);
  });

  it('never blocks leaving edit mode', () => {
    expect(editBlockedReason({ editMode: true, viewingFixedRevision: true, offline: true })).toBeNull();
  });
});

describe('saveState', () => {
  const base = { editMode: true, saving: false, dirty: true, offline: false };

  it('is enabled with unsaved changes online', () => {
    expect(saveState(base)).toEqual({ disabled: false, title: 'Save (⌘S)' });
  });

  it('is disabled with a reason while offline', () => {
    expect(saveState({ ...base, offline: true })).toEqual({ disabled: true, title: SAVE_OFFLINE_REASON });
  });

  it('says there is nothing to save before mentioning offline', () => {
    expect(saveState({ ...base, dirty: false, offline: true }).title).toBe('No unsaved changes');
  });

  it('is disabled outside edit mode and while saving', () => {
    expect(saveState({ ...base, editMode: false }).disabled).toBe(true);
    expect(saveState({ ...base, saving: true })).toEqual({ disabled: true, title: 'Saving…' });
  });
});

describe('savedMessage', () => {
  it('names the new revision by its short ID', () => {
    expect(savedMessage('abc1234def567890')).toBe('Saved · revision abc1234d');
  });

  it('says so when there was nothing new to commit', () => {
    expect(savedMessage(null)).toBe('Saved · no changes');
  });

  it('says when changes made on disk were merged in', () => {
    expect(savedMessage('abc1234def567890', 'disk')).toBe('Saved · merged with changes on disk · revision abc1234d');
  });

  it('says when revisions committed meanwhile were merged in', () => {
    expect(savedMessage('abc1234def567890', 'revisions')).toBe('Saved · merged with newer changes · revision abc1234d');
  });
});

describe('saveFailure', () => {
  const online = { online: true, connection: 'connected' as const };

  it('says offline, with Retry and a save once back, when fetch fails and the browser is offline', () => {
    expect(saveFailure(new TypeError('Failed to fetch'), { online: false, connection: 'reconnecting' }))
      .toEqual({ message: SAVE_FAILED_OFFLINE, retry: true, retryOnReconnect: true });
  });

  it('says offline when the live connection has settled as down', () => {
    expect(saveFailure(new TypeError('Load failed'), { online: true, connection: 'disconnected' }).message)
      .toBe(SAVE_FAILED_OFFLINE);
  });

  it("says the server couldn't be reached when fetch fails but the browser is online", () => {
    expect(saveFailure(new TypeError('Failed to fetch'), online))
      .toEqual({ message: SAVE_FAILED_UNREACHABLE, retry: true, retryOnReconnect: false });
  });

  it('never shows the raw fetch error', () => {
    for (const opts of [online, { online: false, connection: 'connected' as const }]) {
      expect(saveFailure(new TypeError('Failed to fetch'), opts).message).not.toContain('Failed to fetch');
    }
  });

  it("gives a response that isn't OK its own message, with the server's reason", () => {
    const f = saveFailure(new HttpError(500, 'x', 'failed to read asset: assets/small.png'), online);
    expect(f.message).toBe("The server couldn't save your edits: failed to read asset: assets/small.png. They're kept here. Try again.");
    expect(f.retry).toBe(true);
    expect(f.retryOnReconnect).toBe(false);
    expect(f.message).not.toBe(SAVE_FAILED_UNREACHABLE);
  });

  it('names the status when the server gave no reason', () => {
    expect(saveFailure(new HttpError(502, 'POST /api/doc failed: 502'), online).message)
      .toBe("The server couldn't save your edits (error 502). They're kept here. Try again.");
  });

  it("shows a full document's message as is, without Retry", () => {
    expect(saveFailure(new DocumentFullError('This document is full.'), online))
      .toEqual({ message: 'This document is full.', retry: false, retryOnReconnect: false });
    expect(saveFailure(new StorageFullError('Out of space.'), online).retry).toBe(false);
  });

  it("shows a rate limit's message as is, with Retry", () => {
    expect(saveFailure(new RateLimitedError('Try again in a minute.'), online))
      .toEqual({ message: 'Try again in a minute.', retry: true, retryOnReconnect: false });
  });

  it('falls back to a plain message for anything else', () => {
    expect(saveFailure(new Error('boom'), online).message).toBe("Couldn't save your edits. They're kept here. Try again.");
  });
});

describe('blurShouldAutosave', () => {
  function el(html: string, selector: string): Element {
    const root = document.createElement('div');
    root.innerHTML = html;
    return root.querySelector(selector)!;
  }
  const none = { relatedTarget: null, pointerTarget: null, backdropPresent: false };

  it('saves when focus just leaves the editor', () => {
    expect(blurShouldAutosave(none)).toBe(true);
    expect(blurShouldAutosave({ ...none, pointerTarget: el('<button class="x">read</button>', '.x') })).toBe(true);
  });

  it('does not save when a link is clicked, so navigating away never commits', () => {
    const link = el('<a href="/home"><span class="label">3 docs</span></a>', '.label');
    // Browsers that focus a clicked link report it as the related target too.
    expect(blurShouldAutosave({ ...none, relatedTarget: link.closest('a'), pointerTarget: link })).toBe(false);
    // Safari doesn't: only the pointer press says where the click went.
    expect(blurShouldAutosave({ ...none, pointerTarget: link })).toBe(false);
  });

  it('does not save when the keyboard moves focus onto a link', () => {
    const link = el('<a href="/home">3 docs</a>', 'a');
    expect(blurShouldAutosave({ ...none, relatedTarget: link })).toBe(false);
  });

  it('does not save when focus moves to Save or a save popover, or a backdrop is up', () => {
    expect(blurShouldAutosave({ ...none, relatedTarget: el('<div class="save-wrapper"><button class="b">save</button></div>', '.b') })).toBe(false);
    expect(blurShouldAutosave({ ...none, relatedTarget: el('<div class="error-popover"><button class="b">Retry</button></div>', '.b') })).toBe(false);
    expect(blurShouldAutosave({ ...none, backdropPresent: true })).toBe(false);
    // Safari: a clicked button isn't focused either.
    expect(blurShouldAutosave({ ...none, pointerTarget: el('<div class="save-wrapper"><button class="b">save</button></div>', '.b') })).toBe(false);
  });
});
