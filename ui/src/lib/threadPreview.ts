import type { Comment } from './types';

/**
 * Cut `text` to at most `maxLen` code points, ending in an ellipsis when cut.
 * Counts code points rather than UTF-16 units so an emoji is never split.
 */
export function truncate(text: string, maxLen: number): string {
  const chars = Array.from(text);
  if (chars.length <= maxLen) return text;
  return chars.slice(0, maxLen - 1).join('') + '…';
}

/**
 * The one-line preview the review panel shows for a comment body: its first
 * non-blank line, trimmed. Empty for a blank body.
 */
export function bodyPreview(body: string): string {
  return truncate(body.split('\n').map(l => l.trim()).find(Boolean) ?? '', 80);
}

/**
 * How many replies a collapsed thread card previews; the popover shows them all.
 * The cap applies after previewReplies, so on an open thread the "+N earlier"
 * count leaves out resolved replies, which the popover still lists.
 */
export const MAX_PREVIEW_REPLIES = 3;

/**
 * The newest `max` replies to preview, and how many earlier ones are left out,
 * so a long thread doesn't outgrow the panel.
 */
export function capReplies<T>(replies: T[], max = MAX_PREVIEW_REPLIES): { shown: T[]; earlier: number } {
  const earlier = Math.max(0, replies.length - Math.max(0, max));
  return { shown: replies.slice(earlier), earlier };
}

/** Spoken and shown in place of the earlier replies a card leaves out. */
export function earlierRepliesLabel(n: number): string {
  return `+${n} earlier ${n === 1 ? 'reply' : 'replies'}`;
}

/**
 * The replies a collapsed thread card previews: active ones for an open
 * thread, every reply (active or resolved) for a resolved thread. The
 * resolved section shows the whole conversation, the same as its expanded
 * view; resolving a thread changes only the root, so its replies can still
 * be active.
 */
export function previewReplies(replies: Comment[], threadResolved: boolean): Comment[] {
  return threadResolved ? replies : replies.filter(r => r.status === 'active');
}
