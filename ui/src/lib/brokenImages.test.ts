import { describe, expect, it } from 'vitest';
import { brokenImagePlaceholders, missingImageLabel } from './brokenImages';

describe('missingImageLabel', () => {
  it('names the file, without the document base path', () => {
    expect(missingImageLabel('/d/abc123/mark.svg')).toBe('image not found: mark.svg');
    expect(missingImageLabel('mark.svg')).toBe('image not found: mark.svg');
  });

  it('drops the query and fragment, and decodes the name', () => {
    expect(missingImageLabel('/d/x/my%20logo.png?v=2#top')).toBe('image not found: my logo.png');
  });

  it('says when it is a revision’s image that is missing', () => {
    expect(missingImageLabel('/d/x/a%20b.png?v=2&rev=0123abcd')).toBe('image not available for this revision: a b.png');
    expect(missingImageLabel('https://cdn.example/a.png?rev=12')).toBe('image not found: a.png');
  });

  it('keeps a name that is not valid percent-encoding', () => {
    expect(missingImageLabel('/d/x/100%.png')).toBe('image not found: 100%.png');
  });

  it('falls back to a bare note with no file name', () => {
    expect(missingImageLabel('')).toBe('image not found');
    expect(missingImageLabel('/d/x/')).toBe('image not found');
  });
});

describe('brokenImagePlaceholders', () => {
  it('hides a failed image behind a note that adds no text', () => {
    const root = document.createElement('article');
    root.innerHTML = '<p>Before <img src="/d/x/mark.svg" alt="mark"> after</p>';
    const action = brokenImagePlaceholders(root);
    const img = root.querySelector('img')!;
    img.dispatchEvent(new Event('error'));
    img.dispatchEvent(new Event('error'));

    const notes = root.querySelectorAll('.img-missing');
    expect(notes).toHaveLength(1);
    expect(img.hidden).toBe(true);
    expect(img.nextElementSibling).toBe(notes[0]);
    expect((notes[0] as HTMLElement).dataset.label).toBe('image not found: mark.svg');
    expect(notes[0].getAttribute('aria-label')).toBe('image not found: mark.svg (mark)');
    expect(root.textContent).toBe('Before  after');

    // Inside a paragraph, so only the removed listener keeps it unmarked
    // (a top-level image is skipped anyway).
    const p = document.createElement('p');
    p.innerHTML = '<img src="/d/x/other.png">';
    root.appendChild(p);
    const other = p.querySelector('img')!;
    action.destroy();
    other.dispatchEvent(new Event('error'));
    expect(root.querySelectorAll('.img-missing')).toHaveLength(1);
    expect(other.hidden).toBe(false);
  });

  it('leaves a top-level image alone', () => {
    const root = document.createElement('article');
    root.innerHTML = '<img src="/d/x/mark.svg">';
    brokenImagePlaceholders(root);
    const img = root.querySelector('img')!;
    img.dispatchEvent(new Event('error'));
    expect(root.querySelector('.img-missing')).toBeNull();
    expect(img.hidden).toBe(false);
  });
});
