import { describe, expect, it } from 'vitest';
import { noteAnnotationAction, takeAnnotationAction } from './annotationAction';

describe('annotationAction', () => {
  it('answers for the ids acted on, once', () => {
    noteAnnotationAction(['s1'], 1000);
    expect(takeAnnotationAction(['other'], 3000, 1500)).toBe(false);
    expect(takeAnnotationAction(['c1', 's1'], 3000, 1500)).toBe(true);
    expect(takeAnnotationAction(['s1'], 3000, 1600)).toBe(false);
  });

  it('expires after the window', () => {
    noteAnnotationAction(['s2'], 1000);
    expect(takeAnnotationAction(['s2'], 3000, 4500)).toBe(false);
  });

  it('is false with no action recorded for those ids', () => {
    expect(takeAnnotationAction(['never'])).toBe(false);
  });
});
