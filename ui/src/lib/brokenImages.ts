// A quiet "image not found" note in place of the browser's broken-image icon
//, for images whose file isn't served (outside the assets directory,
// misspelled, or never uploaded).
import { isRemote } from './markdown';

/**
 * The note shown for a missing image: its file name, decoded, e.g.
 * `image not found: mark.svg`. The rendered `src` carries the document's
 * base path (`/d/<id>/mark.svg`), which means nothing to the author, so only
 * the last path segment is kept. An image asked for as one revision had it (`rev`, see
 * `imageParameter`) may well be there now: the note says that it is the revision's that isn't.
 */
export function missingImageLabel(src: string): string {
  const path = src.split(/[?#]/)[0];
  const name = path.slice(path.lastIndexOf('/') + 1);
  let decoded = name;
  try {
    decoded = decodeURIComponent(name);
  } catch {
    // Not valid percent-encoding: show it as written.
  }
  const note = /[?&]rev=/.test(src) && !isRemote(src) ? 'image not available for this revision' : 'image not found';
  return decoded ? `${note}: ${decoded}` : note;
}

/**
 * Svelte action for a rendered-Markdown container: replace each image that
 * fails to load with a placeholder. The image stays in the DOM, hidden, and
 * the note is a CSS `::before` on an empty span, so the container's text (what
 * comment and suggestion anchors are matched against) doesn't change.
 */
export function brokenImagePlaceholders(node: HTMLElement) {
  function mark(img: HTMLImageElement) {
    if (img.dataset.missing !== undefined) return;
    // A top-level image (raw HTML): a sibling note would sit outside the
    // nodes Svelte's {@html} block tracks and outlive the next render.
    // Markdown images are always inside a paragraph, so this is rare.
    if (img.parentNode === node) return;
    const label = missingImageLabel(img.getAttribute('src') ?? '');
    const note = document.createElement('span');
    note.className = 'img-missing';
    note.dataset.label = label;
    note.setAttribute('role', 'img');
    note.setAttribute('aria-label', img.alt ? `${label} (${img.alt})` : label);
    img.dataset.missing = '';
    img.hidden = true;
    img.after(note);
  }

  // `error` doesn't bubble, so listen in the capture phase.
  function onError(e: Event) {
    if (e.target instanceof HTMLImageElement && node.contains(e.target)) mark(e.target);
  }
  node.addEventListener('error', onError, true);
  return {
    destroy() {
      node.removeEventListener('error', onError, true);
    },
  };
}
