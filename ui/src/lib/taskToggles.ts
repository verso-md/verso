// Ticking task-list items in the reading view: collects toggles, sends them as one
// targeted-edits request, and says what each box should show meanwhile.
//
// Kept apart from the stores and the DOM (see taskSaving.ts and taskBoxes.ts) so it
// can be tested without them.
import { writable, type Readable } from 'svelte/store';
import { buildAnchorsFromUtf16 } from './anchor';
import { AuthorChangedError, DocumentFullError, HttpError, writeErrorMessage, type DocEdit, type DocEditsResult, type WriteIdentity } from './api';
import type { Doc } from './types';
import { changeMessage, isChecked, itemCount, markerMap, withChanges, type TaskChange } from './taskList';

/** Toggles are sent once this long has passed without another one. */
export const FLUSH_AFTER_MS = 10_000;
/** The server refuses larger batches (MAX_EDITS in verso-core's edit.rs). */
export const MAX_EDITS = 100;
/** How long to wait for the document when a save's outcome is unknown. */
export const REFRESH_TIMEOUT_MS = 10_000;

export interface TaskTogglesDeps {
  send(docId: string | null, baseRev: string, edits: DocEdit[], message: string, identity?: WriteIdentity): Promise<DocEditsResult>;
  /** Who to attribute a save to in a document whose configured author is `author`
   *  (see `setDoc`); null when nobody has said. */
  identity(author: Author | null): WriteIdentity | null;
  /** Called after a request the server answered, before its boxes stop being held. Should
   *  bring the open document up to date, and not reject. Resolves to the latest text now
   *  known, which may be newer than the result; null if there is none, or the reader
   *  opened another document. */
  applied(result: DocEditsResult): Promise<{ content: string; head: string } | null>;
  /** Fetch the document's latest text, showing it if the document is open. Resolves to
   *  null, or rejects, if that fails. */
  refresh(docId: string | null): Promise<{ content: string; head: string } | null>;
  /** A batch for the open document was committed as `revId`. */
  saved(revId: string): void;
  notify(message: string, retry?: () => void): void;
}

/**
 * Whether `shown`, the document on screen, already holds what a request committed.
 * The revision alone doesn't say: on `verso serve` a request that only undoes changes
 * made to the file since HEAD answers with HEAD itself, and the file is rewritten.
 */
export function resultShown(shown: { head: string | null; content: string } | null, result: DocEditsResult): boolean {
  return !!result.rev_id && shown?.head === result.rev_id && shown.content === result.content;
}

export interface TaskSaveState {
  /** Toggles are waiting or on their way to the server. */
  saving: boolean;
  /** A batch is waiting for the reader to say who they are. */
  needsIdentity: boolean;
}

/** A local server's configured author of a document. */
export type Author = NonNullable<Doc['author']>;

interface Batch {
  /** Order of sending within the session. */
  seq: number;
  items: SentItem[];
}

interface SentItem {
  /** Null once the item is gone, or a later batch's answer covers it. */
  offset: number | null;
  checked: boolean;
  /** A later batch with the same item was settled: what this one asked for is outdated. */
  superseded?: boolean;
}

/** What a Retry on screen would send. An offset is null once its item is gone. */
type Failed = { offset: number | null; checked: boolean }[];

/** The toggles of one visit to a document. It outlives the visit until they are saved. */
interface Session {
  docId: string | null;
  /** The document's configured author, if any. */
  author: Author | null;
  /** The latest document text and revision; offsets below refer to it. */
  base: { content: string; head: string } | null;
  /** What the base has been (see `baseKey`) since the oldest batch in flight was sent. */
  seen: Set<string>;
  /** The newest batch whose commit the base has reached. */
  reached: number;
  sent: number;
  /** Not sent yet: marker offset to wanted state. */
  pending: Map<number, boolean>;
  /** Sent and not settled, oldest first. */
  batches: Batch[];
  /** Offered for Retry. */
  failed: Set<Failed>;
  /** Retries looking up the document first. */
  retrying: number;
  timer: ReturnType<typeof setTimeout> | null;
  needsIdentity: boolean;
  /** A flush was asked for while a batch was on its way. */
  flushNext: boolean;
}

/** A revision and its text. A request that only undoes changes made to the file since
 *  HEAD answers with HEAD itself, on `verso serve`, with other text. */
function baseKey(head: string, content: string): string {
  return `${head}\n${content}`;
}

function newSession(docId: string | null): Session {
  return {
    docId, author: null, base: null, seen: new Set(), reached: 0, sent: 0,
    pending: new Map(), batches: [], failed: new Set(), retrying: 0,
    timer: null, needsIdentity: false, flushNext: false,
  };
}

export function createTaskToggles(deps: TaskTogglesDeps) {
  let current = newSession(null);
  const sessions = new Set<Session>([current]);
  // Dismissing the identity prompt answers it for this page: asking again with every
  // batch would nag.
  let anonymous = false;
  const state = writable<TaskSaveState>({ saving: false, needsIdentity: false });
  /** Called whenever the sessions change; see `saveOpen`. */
  const watchers = new Set<() => void>();

  function changed() {
    for (const watch of [...watchers]) watch();
    for (const s of sessions) {
      if (s !== current && !s.pending.size && !s.batches.length && !s.failed.size) sessions.delete(s);
    }
    const all = [...sessions];
    state.set({
      saving: all.some(s => s.pending.size > 0 || s.batches.length > 0 || s.retrying > 0),
      needsIdentity: all.some(s => s.needsIdentity),
    });
  }

  /** What the server should hold once everything sent (but `except`) has landed. */
  function sentContent(s: Session, except?: Batch): string {
    const sent = new Map<number, boolean>();
    for (const batch of s.batches) {
      if (batch === except) continue;
      for (const { offset, checked } of batch.items) if (offset !== null) sent.set(offset, checked);
    }
    return withChanges(s.base!.content, [...sent].map(([offset, checked]) => ({ offset, checked })));
  }

  /** Forget toggles that ask for what is already there. */
  function dropSettled(s: Session) {
    if (s.base && s.pending.size) {
      const content = sentContent(s);
      for (const [offset, checked] of s.pending) if (isChecked(content, offset) === checked) s.pending.delete(offset);
    }
    if (s.pending.size) return;
    s.needsIdentity = false;
    s.flushNext = false;
    if (s.timer !== null) clearTimeout(s.timer);
    s.timer = null;
  }

  function notifyChangedElsewhere(n: number) {
    if (n) deps.notify(`${itemCount(n)} ${n === 1 ? 'was' : 'were'} changed by someone else`);
  }

  /** The open document's text or revision, whenever either changes, and its
   *  configured author. */
  function setDoc(content: string, head: string, author: Author | null = null) {
    current.author = author;
    moveBase(current, content, head);
  }

  /** Move a session on to newer text, keeping its toggles on their items. */
  function moveBase(s: Session, content: string, head: string) {
    const old = s.base;
    s.base = { content, head };
    if (s.batches.length) s.seen.add(baseKey(head, content));
    if (!old || old.content === content || (!s.pending.size && !s.batches.length && !s.failed.size)) return;
    const move = markerMap(old.content, content);
    for (const batch of s.batches) {
      for (const t of batch.items) if (t.offset !== null) t.offset = move(t.offset);
    }
    for (const failed of s.failed) {
      for (const t of failed) if (t.offset !== null) t.offset = move(t.offset);
    }
    const pending = [...s.pending];
    s.pending.clear();
    let lost = 0;
    for (const [offset, checked] of pending) {
      const to = move(offset);
      if (to === null) lost++;
      else s.pending.set(to, checked);
    }
    dropSettled(s);
    notifyChangedElsewhere(lost);
    changed();
  }

  /** The reader opened another document: save what they ticked in this one. */
  function switchDoc(docId: string | null) {
    const old = current;
    if (docId === old.docId) return;
    // Back to a document whose toggles aren't saved yet: they are still the reader's.
    current = [...sessions].find(s => s.docId === docId) ?? newSession(docId);
    sessions.add(current);
    flushSession(old, true, false);
    changed();
  }

  /**
   * Tick or untick the item at `offset` of `content`, the text on screen. False if
   * that isn't the latest text, so there is nothing to tick.
   */
  function toggle(content: string, offset: number, checked: boolean): boolean {
    const s = current;
    if (!s.base || s.base.content !== content) return false;
    s.pending.set(offset, checked);
    // A Retry still on screen mustn't bring back what it was before.
    for (const failed of s.failed) {
      const i = failed.findIndex(t => t.offset === offset);
      if (i >= 0) failed.splice(i, 1);
      if (!failed.length) s.failed.delete(failed);
    }
    dropSettled(s);
    if (s.pending.size) {
      if (s.timer !== null) clearTimeout(s.timer);
      s.timer = setTimeout(() => { s.timer = null; flushSession(s, false, false); }, FLUSH_AFTER_MS);
    }
    changed();
    return true;
  }

  /** `content` as it should look with the toggles not yet in it. */
  function shown(content: string): string {
    const s = current;
    if (!s.base || s.base.content !== content) return content;
    return withChanges(sentContent(s), [...s.pending].map(([offset, checked]) => ({ offset, checked })));
  }

  /**
   * Send what is waiting. A batch normally waits for the one before it, so they are
   * committed in order; `urgent` doesn't, for when the page may not get another chance.
   * `leaving`: nobody will be there to answer the identity prompt, so save without it.
   */
  function flush({ urgent = false, leaving = false } = {}) {
    for (const s of [...sessions]) flushSession(s, urgent, leaving);
  }

  function flushSession(s: Session, urgent: boolean, leaving: boolean) {
    if (!s.pending.size || !s.base) return;
    const identity = deps.identity(s.author);
    if (!identity && !anonymous && !leaving) {
      s.needsIdentity = true;
      changed();
      return;
    }
    s.needsIdentity = false;
    if (s.batches.length && !urgent) {
      s.flushNext = true;
      changed();
      return;
    }
    if (s.timer !== null) clearTimeout(s.timer);
    s.timer = null;
    s.flushNext = false;
    do sendBatch(s, identity); while (urgent && s.pending.size);
    if (s.pending.size) s.flushNext = true;
    changed();
  }

  function sendBatch(s: Session, identity: WriteIdentity | null) {
    const { head } = s.base!;
    const changes: TaskChange[] = [...s.pending]
      .map(([offset, checked]) => ({ offset, checked }))
      .sort((a, b) => a.offset - b.offset)
      .slice(0, MAX_EDITS);
    // Anchored in the text the server will hold once earlier batches have landed.
    const content = sentContent(s);
    const anchors = buildAnchorsFromUtf16(content, head, changes.map(({ offset }) => [offset, offset + 1]));
    const edits = changes.map(({ checked }, i) => ({ anchor: anchors[i], replacement: checked ? 'x' : ' ' }));
    for (const { offset } of changes) s.pending.delete(offset);
    if (!s.batches.length) s.seen = new Set([baseKey(head, s.base!.content)]);
    const batch: Batch = { seq: ++s.sent, items: changes.map(c => ({ ...c })) };
    s.batches.push(batch);
    void deps.send(s.docId, head, edits, changeMessage(content, changes), identity ?? undefined)
      .then(
        result => settle(s, batch, content, changes, result),
        e => fail(s, batch, e),
      )
      .finally(() => {
        s.batches = s.batches.filter(b => b !== batch);
        dropSettled(s);
        if (s.flushNext && !s.batches.length) flushSession(s, false, false);
        changed();
      });
  }

  /** `item` of `batch` was settled: earlier batches still in flight no longer speak for it. */
  function supersede(s: Session, batch: Batch, item: SentItem, answered: boolean) {
    if (item.offset === null) return;
    for (const earlier of s.batches) {
      if (earlier.seq >= batch.seq) continue;
      for (const t of earlier.items) {
        if (t.offset !== item.offset) continue;
        t.superseded = true;
        // After a failure the earlier toggle is still what the server may end up with.
        if (answered) t.offset = null;
      }
    }
  }

  async function settle(s: Session, batch: Batch, sent: string, changes: TaskChange[], result: DocEditsResult) {
    if (result.rejected.length) {
      // Not a conflict if the item is already as wanted: someone else made the same
      // change, or an earlier try landed and only its answer was lost.
      const move = result.content === null ? null : markerMap(sent, result.content);
      let lost = 0;
      for (const { index } of result.rejected) {
        const item = batch.items[index];
        const at = move?.(changes[index].offset) ?? null;
        if (!item.superseded && (at === null || isChecked(result.content!, at) !== changes[index].checked)) lost++;
        supersede(s, batch, item, true);
        item.offset = null;
      }
      changed();
      notifyChangedElsewhere(lost);
    }
    // The open document is brought up to date first: until then the batch stays in
    // flight, so its boxes keep showing what was sent and the text on screen is
    // still the one toggles are taken against.
    const open = s === current;
    const latest = open ? await deps.applied(result) : null;
    // Then the session moves on. Doing so here, rather than waiting for the live
    // update, matters when that update doesn't reach the session: an older revision is
    // on screen, the editor holds unsaved text, or the reader opened another document.
    // Later toggles are then anchored in, and compared against, the right text.
    // A later batch's commit is newer, so an earlier one's answer doesn't undo it.
    if (batch.seq > s.reached) {
      if (latest) {
        moveBase(s, latest.content, latest.head);
        s.reached = batch.seq;
      } else if (result.rev_id && result.content !== null) {
        // To the commit, unless the session already reached it: live updates come in
        // commit order, so any after the commit's own are newer.
        if (!s.seen.has(baseKey(result.rev_id, result.content))) moveBase(s, result.content, result.rev_id);
        s.reached = batch.seq;
      }
    }
    for (const item of batch.items) supersede(s, batch, item, true);
    if (open && s === current && result.rev_id) deps.saved(result.rev_id);
  }

  /** Move `s` on to what the server holds now. False if that can't be found out. */
  async function refresh(s: Session): Promise<boolean> {
    const before = s.base;
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      const latest = await Promise.race([
        deps.refresh(s.docId),
        new Promise<null>(resolve => { timer = setTimeout(() => resolve(null), REFRESH_TIMEOUT_MS); }),
      ]);
      if (!latest) return false;
      // Moved on meanwhile: by the document being shown, or by a later batch's answer.
      if (s.base === before) moveBase(s, latest.content, latest.head);
      return true;
    } catch {
      return false;
    } finally {
      clearTimeout(timer);
    }
  }

  async function fail(s: Session, batch: Batch, e: unknown) {
    console.error('[verso] Saving ticked items failed', e);
    // Retry is as the author the message names, also if the document isn't open any more.
    if (e instanceof AuthorChangedError) s.author = e.author;
    // Unless the server refused it, the batch may have landed with only its answer lost.
    // Newer toggles of the same items can't be compared with the old text then: an
    // untick would look done while the server has the item ticked. The batch stays in
    // flight until this is known.
    const refused = e instanceof HttpError && (e.status < 500 || e instanceof DocumentFullError);
    const known = refused || await refresh(s);
    // As if this batch hadn't been sent.
    const content = sentContent(s, batch);
    const later = new Set(s.batches.filter(b => b.seq > batch.seq).flatMap(b => b.items.map(t => t.offset)));
    const lost: Failed = [];
    for (const { offset, checked, superseded } of batch.items) {
      // Boxes toggled again since aren't reverted by this: the newer toggle stands.
      if (offset === null || superseded || later.has(offset)) continue;
      const newer = s.pending.get(offset);
      if (newer === undefined) {
        // Nothing is lost if the document already shows the item as wanted.
        if (isChecked(content, offset) !== checked) lost.push({ offset, checked });
      } else if (!known && isChecked(content, offset) === newer) {
        // It would be dropped as already done, which isn't known. Leave it to Retry.
        s.pending.delete(offset);
        lost.push({ offset, checked: newer });
      }
    }
    for (const item of batch.items) supersede(s, batch, item, false);
    if (lost.length) offerRetry(s, lost, e);
  }

  function offerRetry(s: Session, lost: Failed, e: unknown) {
    // No answer: the network failed, or the server took too long.
    const unreachable = e instanceof TypeError || (e instanceof DOMException && e.name === 'TimeoutError');
    const fallback = unreachable
      ? `Couldn’t reach the server. ${itemCount(lost.length)} not saved.`
      : `Couldn’t save ${itemCount(lost.length)}.`;
    // A full document won't take a retry.
    if (e instanceof DocumentFullError) {
      deps.notify(writeErrorMessage(e, fallback));
      return;
    }
    s.failed.add(lost);
    deps.notify(writeErrorMessage(e, fallback), () => void retry(s, lost, e));
  }

  async function retry(s: Session, failed: Failed, e: unknown) {
    if (!s.failed.has(failed) || !failed.length) return;
    s.retrying++;
    changed();
    // The failed request may have landed after all: compare with what is there now.
    const known = await refresh(s);
    s.retrying--;
    s.failed.delete(failed);
    if (!known) {
      if (failed.length) offerRetry(s, failed, e);
      changed();
      return;
    }
    let lost = 0;
    for (const { offset, checked } of failed) {
      if (offset === null) lost++;
      else s.pending.set(offset, checked);
    }
    dropSettled(s);
    notifyChangedElsewhere(lost);
    flushSession(s, false, false);
    changed();
  }

  /**
   * Send the open document's toggles now, and wait until they are saved and on screen,
   * or wait for the reader to say who they are, or `timeoutMs` has passed.
   */
  function saveOpen(timeoutMs: number): Promise<void> {
    const s = current;
    flush();
    return new Promise(resolve => {
      const timer = setTimeout(done, timeoutMs);
      function done() {
        clearTimeout(timer);
        watchers.delete(check);
        resolve();
      }
      function check() {
        if (s !== current || (!s.batches.length && (!s.pending.size || s.needsIdentity))) done();
      }
      watchers.add(check);
      check();
    });
  }

  /** The identity prompt was answered, or (`dismissed`) closed: save what waited for it. */
  function identityAnswered(dismissed = false) {
    if (dismissed) anonymous = true;
    for (const s of [...sessions]) if (s.needsIdentity) flushSession(s, false, false);
  }

  return {
    state: { subscribe: state.subscribe } as Readable<TaskSaveState>,
    setDoc, switchDoc, toggle, shown, flush, saveOpen, identityAnswered,
  };
}
