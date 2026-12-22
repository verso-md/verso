// Task-list items (`- [ ] item`) in Markdown source: where their markers are, how
// they move when the document changes, and how toggling them is described.
import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkFrontmatter from 'remark-frontmatter';
import remarkGfm from 'remark-gfm';
import { markdownToPlainText } from './anchor';
import { diffSequences } from './diff';
import { nestingTooDeep } from './proseDiff';

/** A change to one task item: make it ticked or not. */
export interface TaskChange {
  /** UTF-16 offset of the character between the marker's brackets. */
  offset: number;
  checked: boolean;
}

/**
 * List marker, then the checkbox, at the start of a list item: the rule
 * `strip_list_marker` in crates/verso-core/src/anchor.rs uses.
 */
const TASK_MARKER = /(?:[-+*]|\d{1,9}[.)])[ \t]+\[[ xX]\](?=\s|$)/y;

/**
 * Offset of the character between the brackets of the task item starting at
 * `itemStart` (its list marker), or null when the source there isn't one.
 */
export function taskMarkerAt(content: string, itemStart: number): number | null {
  TASK_MARKER.lastIndex = itemStart;
  const match = TASK_MARKER.exec(content);
  return match ? itemStart + match[0].length - 2 : null;
}

/**
 * Offset into `content` of a source position the Markdown parser reported. It
 * drops one leading byte-order mark and counts from after it.
 */
export function sourceOffset(content: string, parsed: number): number {
  return content.startsWith('\uFEFF') ? parsed + 1 : parsed;
}

export function isChecked(content: string, offset: number): boolean {
  return content[offset] === 'x' || content[offset] === 'X';
}

const parser = unified().use(remarkParse).use(remarkFrontmatter, ['yaml', 'toml']).use(remarkGfm);

/** Marker offsets of every task item in `content`, in document order. */
export function taskMarkers(content: string): number[] {
  // Shown as source, with no checkboxes (see renderDocument).
  if (nestingTooDeep(content)) return [];
  const found: number[] = [];
  const visit = (node: any) => {
    if (node.type === 'listItem' && typeof node.checked === 'boolean') {
      const at = taskMarkerAt(content, sourceOffset(content, node.position?.start?.offset ?? -1));
      if (at !== null) found.push(at);
    }
    node.children?.forEach(visit);
  };
  visit(parser.parse(content));
  return found;
}

/** `content` with each change made. Toggling never changes the length. */
export function withChanges(content: string, changes: Iterable<TaskChange>): string {
  const sorted = [...changes].sort((a, b) => a.offset - b.offset);
  let out = '';
  let copied = 0;
  for (const { offset, checked } of sorted) {
    out += content.slice(copied, offset) + (checked ? 'x' : ' ');
    copied = offset + 1;
  }
  return out + content.slice(copied);
}

/** `content` with every task item unticked, so ticks don't count as differences. */
function masked(content: string, markers: number[]): string {
  return withChanges(content, markers.map(offset => ({ offset, checked: false })));
}

/** Whether `a` and `b` differ at most in which of the items at `markers` are ticked. */
export function sameExceptTicks(a: string, b: string, markers: number[]): boolean {
  if (a === b) return true;
  if (a.length !== b.length || markers.some(m => !/[ xX]/.test(b[m]))) return false;
  return masked(a, markers) === masked(b, markers);
}

/**
 * A line as the server stores it (see crates/verso-core/src/canon.rs): no BOM, no
 * CR, NFC. Trailing whitespace is dropped too, which is looser than the server's
 * rule (it keeps two spaces for a hard break) but never matters for a task item.
 */
function canonicalLine(line: string, first: boolean): string {
  return (first ? line.replace(/^\uFEFF+/, '') : line).replace(/\r$/, '').trimEnd().normalize('NFC');
}

/**
 * A function from marker offsets in `from` to the same items' offsets in `to`, or
 * null for an item whose line was changed or deleted. Lines are compared as the
 * server stores them, so a file that wasn't stored that way (CRLF, a trailing space)
 * still lines up with the text a save gives back. One of several identical lines
 * maps to null once there are more or fewer of them: which one was added or removed
 * can't be told.
 */
/**
 * `content`'s lines. A bare CR ends a line too, for Markdown and for the server, which
 * stores it as LF; both are one code unit, so offsets stay the same.
 */
function lines(content: string): string[] {
  return content.replace(/\r(?!\n)/g, '\n').split('\n');
}

export function markerMap(from: string, to: string): (offset: number) => number | null {
  if (from === to) return offset => offset;
  const fromMarkers = taskMarkers(from);
  const toMarkers = taskMarkers(to);
  const aRaw = lines(masked(from, fromMarkers));
  const bRaw = lines(masked(to, toMarkers));
  const a = aRaw.map((l, i) => canonicalLine(l, i === 0));
  const b = bRaw.map((l, i) => canonicalLine(l, i === 0));
  const starts = (lines: string[]) => {
    let at = 0;
    return lines.map(l => { const s = at; at += l.length + 1; return s; });
  };
  const aStarts = starts(aRaw);
  const bStarts = starts(bRaw);
  const moved = new Map<number, number>();
  for (const op of diffSequences(a, b)) if (op.type === 'equal') moved.set(op.a!, op.b!);
  const count = (lines: string[], line: string) => lines.reduce((n, l) => n + (l === line ? 1 : 0), 0);

  return offset => {
    let line = aStarts.length - 1;
    while (line > 0 && aStarts[line] > offset) line--;
    const target = moved.get(line);
    if (target === undefined) return null;
    if (count(b, a[line]) !== count(a, a[line])) return null;
    // A line has at most one task marker: the item it starts.
    const end = bStarts[target] + bRaw[target].length;
    return toMarkers.find(m => m >= bStarts[target] && m < end) ?? null;
  };
}

/** The item's first line as plain text. */
export function taskText(content: string, offset: number): string {
  const end = content.slice(offset).search(/[\r\n]/);
  return markdownToPlainText(content.slice(offset + 2, end === -1 ? undefined : offset + end).trim()).replace(/\s+/g, ' ').trim();
}

const MAX_MESSAGE_TEXT = 40;

function truncated(text: string): string {
  const chars = [...text];
  return chars.length > MAX_MESSAGE_TEXT ? `${chars.slice(0, MAX_MESSAGE_TEXT).join('').trimEnd()}…` : text;
}

export function itemCount(n: number): string {
  return `${n} ${n === 1 ? 'item' : 'items'}`;
}

/** Revision message: `Check "passport"`, `Uncheck 3 items`, `Check 2 items, uncheck 1`. */
export function changeMessage(content: string, changes: TaskChange[]): string {
  const checks = changes.filter(c => c.checked).length;
  const unchecks = changes.length - checks;
  if (changes.length === 1) {
    const text = truncated(taskText(content, changes[0].offset));
    return `${checks ? 'Check' : 'Uncheck'} ${text ? `"${text}"` : itemCount(1)}`;
  }
  if (!unchecks) return `Check ${itemCount(checks)}`;
  if (!checks) return `Uncheck ${itemCount(unchecks)}`;
  return `Check ${itemCount(checks)}, uncheck ${unchecks}`;
}
