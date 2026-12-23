import { describe, expect, it } from 'vitest';
import { hasImages } from './oldImages';

describe('hasImages', () => {
  it('finds Markdown, reference and HTML images', () => {
    expect(hasImages('a ![x](assets/a.png)')).toBe(true);
    expect(hasImages('![x][r]\n\n[r]: a.png')).toBe(true);
    expect(hasImages('- <img src="a.png">')).toBe(true);
  });

  it('finds images in Mermaid diagrams', () => {
    const diagram = (source: string) => hasImages(`\`\`\`mermaid\n${source}\n\`\`\`\n`);
    expect(diagram('flowchart LR\n  A@{ label: "x", img: "/assets/p.png" }')).toBe(true);
    expect(diagram('flowchart LR\n  A@{\n    "img": "/assets/p.png"\n  }')).toBe(true);
    expect(diagram('sequenceDiagram\n  participant A\n  properties A: {"icon": "/assets/i.png"}')).toBe(true);
    expect(diagram('sequenceDiagram\n  participant A\n  properties A: {"icon": "@sprite"}')).toBe(false);
    expect(diagram('flowchart LR\n  A@{ img: "data:image/png;base64,AAAA" }')).toBe(false);
    expect(diagram('flowchart LR\n  A[Pick an icon] --> B[Save img]')).toBe(false);
    expect(hasImages('```yaml\nA@{ img: "/assets/p.png" }\n```\n')).toBe(false);
  });

  it('can look in diagrams only', () => {
    expect(hasImages('![x](a.png) <img src="a.png">', 'inDiagrams')).toBe(false);
    expect(hasImages('```mermaid\nflowchart LR\n  A@{ img: "/a.png" }\n```\n', 'inDiagrams')).toBe(true);
  });

  it('is not misled by code or links', () => {
    expect(hasImages('`![x](a.png)` [x](a.png)\n\n```\n<img src="a.png">\n```\n')).toBe(false);
  });
});
