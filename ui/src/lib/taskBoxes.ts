// The rendered side of task lists: which checkbox stands for which marker in the
// source, and whether it can be clicked.
import { isChecked, sourceOffset, taskMarkerAt, taskText } from './taskList';

/** Marker offset of each clickable or recognized checkbox, from the last sync. */
const offsets = new WeakMap<HTMLInputElement, number>();

/** The marker `input` stands for, or null when it isn't a task item's own checkbox. */
function markerOf(input: HTMLInputElement, content: string): number | null {
  const item = input.closest('li');
  const start = item?.getAttribute('data-source-start');
  // An `<input>` written as HTML later in the item isn't its marker.
  if (!item || start == null || item.querySelector('input[type="checkbox"]') !== input) return null;
  return taskMarkerAt(content, sourceOffset(content, Number(start)));
}

export interface TaskBoxView {
  /** The text `root` was rendered from. */
  content: string;
  /** The same text with the reader's unsaved toggles made. */
  shown: string;
  /** Why the boxes can't be clicked, or null when they can. */
  blocked: string | null;
}

/** Set each task checkbox in `root` to what the reader ticked, and make it clickable or not. */
export function syncTaskBoxes(root: Element, { content, shown, blocked }: TaskBoxView) {
  for (const input of root.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')) {
    const offset = markerOf(input, content);
    if (offset === null) continue;
    offsets.set(input, offset);
    input.checked = isChecked(shown, offset);
    input.disabled = blocked !== null;
    if (!input.hasAttribute('aria-label')) {
      input.setAttribute('aria-label', taskText(content, offset) || 'Task');
    }
    // On the label: browsers differ on tooltips of disabled controls.
    const label = input.closest<HTMLElement>('.task-check');
    if (label) label.title = blocked ?? '';
  }
}

/** Marker offsets of the task items rendered in `root`, as of the last sync. */
export function renderedMarkers(root: Element): number[] {
  return [...root.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')]
    .map(input => offsets.get(input))
    .filter(offset => offset !== undefined);
}

/** The marker a clicked checkbox stands for, or null. */
export function clickedMarker(target: EventTarget | null): { input: HTMLInputElement; offset: number } | null {
  if (!(target instanceof HTMLInputElement)) return null;
  const offset = offsets.get(target);
  return offset === undefined ? null : { input: target, offset };
}

/** Whether an event landed on a task item's checkbox or the hit area around it. */
export function onTaskBox(target: EventTarget | null): boolean {
  const input = target instanceof Element ? target.closest('.task-check')?.querySelector('input') : null;
  return !!input && offsets.has(input);
}

/**
 * On touch screens each box has a 44px hit area (see prose.css), taller than a line, so
 * neighbouring areas overlap and the browser picks the later one. A tap there goes to
 * the box nearest to it instead. Call on click; does nothing for other clicks.
 */
export function retargetToNearestBox(e: MouseEvent, root: Element) {
  const label = e.target;
  // A tap on the box itself, or a keyboard click on it, has the input as its target.
  if (!(label instanceof HTMLElement) || !label.classList.contains('task-check')) return;
  // A box that can't be ticked has no hit area to share (a disabled box, or an
  // `<input>` written as HTML that is no item's marker).
  const own = label.querySelector('input');
  if (!own || own.disabled || !offsets.has(own)) return;
  // The area reaches over text: a parent item's above a nested box, or the start of
  // the next item's below one. A tap there is on the text: tick nothing. (Links and
  // highlights are above the area and get their own taps, see prose.css.)
  if (onItemText(e.clientX, e.clientY, root)) {
    e.preventDefault();
    return;
  }
  let nearest: HTMLInputElement | null = null;
  let best = Infinity;
  for (const input of root.querySelectorAll<HTMLInputElement>('.task-check > input:enabled')) {
    if (!offsets.has(input)) continue;
    const r = input.getBoundingClientRect();
    const distance = Math.hypot(e.clientX - (r.left + r.right) / 2, e.clientY - (r.top + r.bottom) / 2);
    if (distance < best) {
      best = distance;
      nearest = input;
    }
  }
  if (!nearest) return;
  // Nor is a tap a little past the box on the text's side, between the two.
  const r = nearest.getBoundingClientRect();
  const rtl = getComputedStyle(nearest).direction === 'rtl';
  if (rtl ? e.clientX < r.left - 2 : e.clientX > r.right + 2) {
    e.preventDefault();
    return;
  }
  if (label.contains(nearest)) return;
  e.preventDefault();
  nearest.click();
}

/** Whether (`x`, `y`) is on the text of a list item in `root`, under any hit area. */
function onItemText(x: number, y: number, root: Element): boolean {
  const range = document.createRange();
  for (const item of document.elementsFromPoint?.(x, y) ?? []) {
    if (!(item instanceof HTMLLIElement) || !root.contains(item)) continue;
    // The item's own text: not its box, nor its nested items' text.
    const walker = document.createTreeWalker(item, NodeFilter.SHOW_TEXT);
    for (let text = walker.nextNode(); text; text = walker.nextNode()) {
      const parent = text.parentElement!;
      if (parent.closest('li') !== item || parent.closest('.task-check')) continue;
      range.selectNodeContents(text);
      for (const r of range.getClientRects()) {
        if (x >= r.left && x <= r.right && y >= r.top && y <= r.bottom) return true;
      }
    }
  }
  return false;
}
