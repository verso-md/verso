# reanchor-437-exemplar — synthetic repro fixture

A publicly-safe verso document that reproduces the re-anchoring hang that
step 2c (a Markdown-insensitive search) fixed. Use it to check re-anchoring
**locally — no server required**.

## Provenance

Synthetic, publicly-safe exemplar (no real or confidential content). The
document is a made-up field guide to tide pools; every link points at
`example.com` and the sole author identity is the fictional
`Sam Rivers <sam@example.com>`.

The two comments were captured the way a real client captures them — their
`exact` is the **rendered DOM plaintext** of a source span, while their
`start`/`end` are USV offsets into the raw Markdown source. Both are anchored to
this fixture's initial revision (`b02ded9f…`) so the document is self-consistent.

- `tide-pools.md` — the working copy (raw Markdown source, hard-wrapped ~80 cols).
- `.verso.tide-pools/` — the store (one committed revision + `comments.jsonl`).

## Why it hangs

The two active comments have `exact` lengths **629** and **610**, captured from
**rendered DOM text**: hard-wrapped source lines joined by single spaces, with
inline Markdown syntax stripped. Re-anchoring searches the **raw Markdown
source**, so on every commit these anchors:

1. miss step 1 (exact position — offsets shifted by the edit),
2. miss step 2 (byte-exact — source is hard-wrapped and still has `**`/`*`/`` ` ``/links),
3. miss step 2b (whitespace-insensitive — collapsing whitespace does not
   strip the surviving Markdown syntax),

and fall into step 4's bounded fuzzy search, which is the multi-second cost.

Concretely, the source diverges from `exact` by Markdown markers, e.g. the
source reads `**read the rock from the top\ndown**` and `*millions of years*`
where the rendered `exact` has `read the rock from the top down` and
`millions of years`; likewise `` `sit still` `` renders as `sit still` and
`**blennies**` as `blennies`.

## Measured timing (re-anchoring one commit, release build)

Measured before step 2c was added (bounded step 4) with a
frontmatter block prepended to shift all offsets:

| anchor | exact len | state | elapsed |
|---|---|---|---|
| `e1f2a3b4c5d60789` | 629 | Attached (via step 4) | ~2.8 s |
| `0f9e8d7c6b5a4231` | 610 | Attached (via step 4) | ~2.4 s |
| **total** | | | **~5 s** |

`state == Attached` with `exact` **rewritten** to the source span is the
signature of a step-4 fuzzy match (steps 1/2/2b/3 leave `exact` untouched). With
step 2c, both should resolve in
sub-millisecond time via step 2, leaving `exact` unchanged.

## How to verify

### Preferred — pure unit test (`reanchor()` is a public pure function; no I/O beyond reading these files)

1. Read `tide-pools.md` → `content`.
2. Read `.verso.tide-pools/comments.jsonl`; take the records with
   `status == "active"` and deserialize their `anchor` into
   `verso_core::objects::Anchor`.
3. Simulate the reported edit — prepend a frontmatter block so all offsets shift:
   `let new_content = format!("---\ntitle: T\n---\n\n{content}");`
4. For each active anchor, call
   `verso_core::reanchor::reanchor(&anchor, &new_content, "rev2")`.
5. Assert **total elapsed < 1 s** and each result is `Attached`.

Without step 2c, step 4 runs and this takes several seconds. With it, step 2
resolves both in sub-millisecond time. Pin the
test to step 2 by also asserting `result.anchor.exact` is **unchanged** (step 4
would rewrite it to the raw source span, which still contains the Markdown
markers).

### Independent client-side checks (Node)

Each active anchor also satisfies, against `tide-pools.md`:

- **(a) step 2 miss** — `exact` is not a byte-exact substring of the source.
- **(b) step 2b miss** — collapsing every whitespace run to one space in both
  `exact` and the source, `exact` is still not a substring (the Markdown syntax
  survives the collapse).
- **(c) fix-resolvable** — in the Markdown-rendered plaintext of the source,
  `exact` appears exactly once, so step 2c resolves it uniquely.
