import { beforeEach, describe, expect, it, vi } from 'vitest';
import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkGfm from 'remark-gfm';
import remarkRehype from 'remark-rehype';
import rehypeRaw from 'rehype-raw';
import rehypeSanitize from 'rehype-sanitize';
import rehypeStringify from 'rehype-stringify';
import { addSourcePositions, sanitizeSchema, wrapTaskCheckboxes } from './markdown';
import { clickedMarker, onTaskBox, renderedMarkers, retargetToNearestBox, syncTaskBoxes } from './taskBoxes';
import { withChanges } from './taskList';

// As in DocumentView, minus what doesn't touch task lists.
const processor = unified()
  .use(remarkParse).use(remarkGfm).use(remarkRehype, { allowDangerousHtml: true }).use(rehypeRaw)
  .use(addSourcePositions).use(rehypeSanitize, sanitizeSchema).use(wrapTaskCheckboxes).use(rehypeStringify);

let root: HTMLElement;
beforeEach(() => {
  document.body.innerHTML = '<article></article>';
  root = document.querySelector('article')!;
});

function render(content: string, opts: { shown?: string; blocked?: string | null } = {}) {
  root.innerHTML = String(processor.processSync(content));
  syncTaskBoxes(root, { content, shown: opts.shown ?? content, blocked: opts.blocked ?? null });
  return [...root.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')];
}

describe('syncTaskBoxes', () => {
  it.each([
    ['every marker', '- [ ] a\n\n* [ ] a\n\n+ [ ] a\n\n1. [ ] a\n'],
    ['nested lists', '- [ ] a\n  - [ ] a\n    - [ ] a\n- [ ] a\n'],
    ['loose lists', '- [ ] a\n\n  text\n\n- [ ] a\n'],
    ['blockquotes', '> - [ ] a\n> - [ ] a\n>\n> > 1. [ ] a\n'],
    ['multi-byte text', '🧳🧳 旅\n\n- [ ] 靴下🧦\n- [ ] é\n'],
    ['a byte-order mark', '\uFEFF- [ ] a\n- [ ] b\n'],
  ])('maps each clicked box to its own marker: %s', (_name, md) => {
    const starts = [...md.matchAll(/\[ \]/g)].map(m => m.index + 1);
    const boxes = render(md);
    expect(boxes.map(b => clickedMarker(b)?.offset)).toEqual(starts);
    expect(boxes.every(b => !b.disabled)).toBe(true);
    expect(renderedMarkers(root)).toEqual(starts);
  });

  it('shows unsaved ticks over the rendered ones', () => {
    const md = '- [X] a\n- [ ] b\n';
    expect(render(md).map(b => b.checked)).toEqual([true, false]);
    const shown = withChanges(md, [{ offset: 3, checked: false }, { offset: 11, checked: true }]);
    expect(render(md, { shown }).map(b => b.checked)).toEqual([false, true]);
  });

  it('keeps boxes disabled, and says why, when they cannot be ticked', () => {
    const [box] = render('- [ ] a\n', { blocked: 'Read-only document' });
    expect(box.disabled).toBe(true);
    expect(box.closest('label')!.title).toBe('Read-only document');
  });

  it('names each box after its item', () => {
    expect(render('- [ ] the **blue** passport\n')[0].getAttribute('aria-label')).toBe('the blue passport');
  });

  it('leaves checkboxes written as HTML alone', () => {
    const boxes = render('- [ ] a <input type="checkbox">\n- b <input type="checkbox">\n\n<ul><li><input type="checkbox"> c</li></ul>\n');
    expect(boxes.map(b => b.disabled)).toEqual([false, true, true, true]);
    expect(boxes.map(b => clickedMarker(b) !== null)).toEqual([true, false, false, false]);
    // Only the task item's own box is wrapped, and only it counts as one.
    expect(boxes.map(b => b.parentElement!.classList.contains('task-check'))).toEqual([true, false, false, false]);
    expect(boxes.map(b => onTaskBox(b))).toEqual([true, false, false, false]);
  });
});

describe('clicks', () => {
  it('tells a box and its hit area from the item text', () => {
    const [box] = render('- [ ] **a**\n');
    expect(onTaskBox(box)).toBe(true);
    expect(onTaskBox(box.parentElement)).toBe(true);
    expect(onTaskBox(root.querySelector('strong'))).toBe(false);
  });

  it('gives a tap between two boxes to the nearer one', () => {
    const boxes = render('- [ ] a\n- [ ] b\n');
    boxes.forEach((b, i) => {
      vi.spyOn(b, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, i * 30, 20, 20));
    });
    root.addEventListener('click', e => retargetToNearestBox(e, root));
    const tapSecond = (clientY: number) => boxes[1].parentElement!
      .dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, clientX: 10, clientY }));
    tapSecond(22);
    expect(boxes.map(b => b.checked)).toEqual([true, false]);
    tapSecond(28);
    expect(boxes.map(b => b.checked)).toEqual([true, true]);
    // Past the box, over the item's text.
    boxes[1].parentElement!.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, clientX: 30, clientY: 40 }));
    expect(boxes.map(b => b.checked)).toEqual([true, true]);
  });

  it('gives nothing to a tap around a box that is no item\'s marker', () => {
    const boxes = render('- [ ] a\n\n<ul><li class="task-list-item"><input type="checkbox"> c</li></ul>\n');
    const label = boxes[1].parentElement!;
    expect(label.classList.contains('task-check')).toBe(true);
    expect(clickedMarker(boxes[1])).toBeNull();
    boxes.forEach((b, i) => {
      vi.spyOn(b, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, i * 30, 20, 20));
    });
    root.addEventListener('click', e => retargetToNearestBox(e, root));
    label.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, clientX: 10, clientY: 5 }));
    expect(boxes[0].checked).toBe(false);
  });
});
