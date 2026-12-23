# Suggestions UI Spec

> **Implemented.** This is the plan as written before the work, kept for its reasoning. Where it differs from the code or `spec/`, those are right.

## Background

The verso core and spec fully support suggestions (§4.3, §4.4, §16). The CLI can create them (`verso suggest`). The serve layer has no suggestion endpoints yet, and the UI has no suggestion support at all. This spec describes what needs to be added across all three layers.

---

## What a suggestion is

A suggestion is a proposed text replacement anchored to a range in the document. Unlike comments, suggestions are standalone objects — no threads, no replies. They have a state machine:

| State | Meaning |
|-------|---------|
| `pending` | Awaiting accept/reject |
| `accepted` | Applied to document (requires a commit) |
| `rejected` | Declined |
| `not_applicable` | Anchor became stale or conflicted with another accepted suggestion |

---

## Scope

**In scope:**
- Displaying pending suggestions inline in the document (highlighted range + proposed replacement visible on hover/click)
- Creating suggestions via text selection (parallel to how comments work today)
- Accepting/rejecting suggestions from the UI
- Non-pending suggestions hidden by default, visible via a toolbar toggle

**Out of scope:**
- Suggestions on the diff view
- Suggestion list panel / sidebar
- Batch accept/reject
- Per-user access control (see note below)

### Note on access control

The verso spec (§21) defines Write access as required to accept/apply suggestions. The current `verso serve` is a local single-user server with no auth — everyone is effectively the editor. For MVP, Accept/Reject buttons are always enabled.

However, the hosted collaboration server will eventually need to gate these actions by access level. The `SuggestionPopover` component must accept a `canEdit: boolean` prop (defaulting to `true`) that controls whether Accept/Reject buttons are shown as enabled. This makes it easy to wire up permission-based rendering later without redesigning the component.

---

## API changes (serve.rs)

Four new endpoints, mirroring the comments pattern:

```
GET  /api/suggestions              → list all suggestions (JSON array)
POST /api/suggestions              → create a suggestion
POST /api/suggestions/:id/accept   → accept (applies replacement to working copy, does NOT commit)
POST /api/suggestions/:id/reject   → reject
```

### GET /api/suggestions

Returns all suggestions from `comments.jsonl` where `type == "suggestion"`, in creation order (same compaction/last-record-wins semantics as comments).

Response shape (matches spec §4.3):
```json
[
  {
    "id": "...",
    "type": "suggestion",
    "contributor": "...",
    "created_at": "...",
    "last_modified": "...",
    "anchor": { "rev": "...", "start": 0, "end": 5, "exact": "hello", "prefix": "", "suffix": " " },
    "replacement": "Hi",
    "status": "pending",
    "applied_in_rev": null
  }
]
```

### POST /api/suggestions

Request body:
```json
{
  "replacement": "proposed new text",
  "anchor": { "rev": "...", "start": 0, "end": 5, "exact": "hello", "prefix": "", "suffix": " " }
}
```

Server computes the suggestion ID using `compute_suggestion_id()`. Returns the created suggestion object. Broadcasts a `suggestion` WS event.

### POST /api/suggestions/:id/accept

- Finds the suggestion by ID; errors if not found or not `pending`.
- Locates the text to replace by **searching for `anchor.exact` near the `anchor.start` position** in the current working copy, using prefix/suffix for disambiguation. Does NOT trust raw offsets directly — the working copy may have changed since the anchor was created.
- Splices the replacement into the working copy at the found range.
- Writes the updated working copy to disk.
- Marks the suggestion `accepted` (appends to `comments.jsonl`; `applied_in_rev` stays `null` until the user commits — updating it at commit time is future work).
- Marks any other pending suggestions whose anchors **overlap** with the accepted range as `not_applicable`. Overlap is detected against the original anchor ranges, not re-searched positions. This logic lives in the `accept` handler in serve.rs (not in verso-core), as it is specific to the REST API's single-session context.
- Broadcasts a `suggestion` WS event for each changed suggestion.
- Returns the updated suggestion object.

**Note on undo**: There is no server-side undo for accept. The working copy is a plain file; the user can edit it manually or run `verso diff` to inspect changes. This is acceptable for MVP.

### POST /api/suggestions/:id/reject

- Marks the suggestion `rejected`, appends to `comments.jsonl`.
- Broadcasts a `suggestion` WS event.
- Returns the updated suggestion object.

### WebSocket

The `WsEvent` union gains a `suggestion` variant. The server broadcasts this event on every create, accept, and reject:

```json
{ "type": "suggestion", "suggestion": { ...SuggestionObject } }
```

**Note on consistency**: Comments are not currently broadcast via WS — clients fetch them on mount only. Suggestions will be broadcast immediately. This intentional asymmetry should be documented as tech debt; ideally comments will be brought in line with the same broadcast pattern in a follow-up.

---

## Type changes (types.ts)

```ts
export interface Suggestion {
  id: string;
  contributor: string;
  created_at: string;
  last_modified: string;
  anchor: Anchor;
  replacement: string;
  status: 'pending' | 'accepted' | 'rejected' | 'not_applicable';
  applied_in_rev: string | null;
}
```

Add to `WsEvent`:
```ts
| { type: 'suggestion'; suggestion: Suggestion }
```

---

## Store changes (stores.ts)

Add a `suggestions` writable store (parallel to `comments`):

```ts
export const suggestions = writable<Suggestion[]>([]);
```

Populated on mount (same pattern as `comments`), updated live via WS `suggestion` events (replace-or-append by ID, same as comment updates).

---

## API client changes (api.ts)

```ts
export async function getSuggestions(): Promise<Suggestion[]>
export async function postSuggestion(replacement: string, anchor: Anchor): Promise<Suggestion>
export async function acceptSuggestion(id: string): Promise<Suggestion>
export async function rejectSuggestion(id: string): Promise<Suggestion>
```

---

## UI components

### Selection tooltip changes (CommentTooltip.svelte)

The selection tooltip currently shows two buttons: `+ Comment` and `Copy link`. It gains a third: `+ Suggest`.

To avoid cramping three equal-weight buttons together, the button hierarchy should be clear:
- `+ Comment` — primary (solid accent background, as today)
- `+ Suggest` — secondary (outline style, same accent color)
- `Copy link` — tertiary (muted, as today)

Clicking `+ Suggest` switches the form to suggest mode. The form shows:
- The selected text as "current" — dimmed, struck-through, labeled "Current:"
- A textarea labeled **"Replace with:"** pre-filled with the selected text, editable as the proposed replacement
- Submit as `Suggest` (Cmd/Ctrl+Enter) / `Cancel`

The form mode is tracked as `'comment' | 'suggest'` inside `CommentTooltip.svelte`. Extract to `SelectionTooltip.svelte` if the component becomes too large.

### SuggestionHighlight (new)

Wraps the anchored text range in a `<mark class="suggestion-hl">`. Visual treatment distinct from comments:

- **Pending**: amber underline + background, pencil icon in the margin
- **Accepted / rejected / not_applicable**: not shown by default (hidden unless the history toggle is on — see DocumentView)

The **pencil icon** is used (not ±). Pencil is universally understood for "proposed edit" (Google Docs, Figma).

On click → opens `SuggestionPopover`.

### SuggestionPopover (new)

Shown when a suggestion highlight is clicked. Positioned identically to `CommentPopover` (right of the mark, fixed).

Props:
```ts
{
  suggestion: Suggestion;
  canEdit: boolean;  // false → Accept/Reject buttons disabled; defaults true
  onClose: () => void;
}
```

Contents:
1. Contributor name + relative timestamp
2. Diff display:
   - "Current:" — the original text, with a **left colored border** (red) rather than a red background. Background + strikethrough blur together at small sizes; border is cleaner.
   - "Replace with:" — the proposed replacement, green-tinted background
   - If either string exceeds 60 chars, truncate with a "Show full" toggle
3. For `pending` suggestions: Accept / Reject buttons (disabled when `canEdit` is false)
4. For non-pending: read-only status badge (`accepted`, `rejected`, `not_applicable`)

Accept calls `acceptSuggestion(id)`, then the WS event will update the doc and suggestions store automatically (no manual refresh needed — the accept handler broadcasts a `doc` event for the working copy change plus `suggestion` events for status changes).

### DocumentView changes

A `highlightSuggestions()` function parallel to `highlightComments()`:
- Reads `$suggestions`
- By default filters to `status === 'pending'` only
- When a "Show suggestion history" toggle is on (toolbar, see below), also renders accepted/rejected/not_applicable with muted styling
- Groups by anchor disambiguation key (exact + prefix + suffix)
- Injects `<mark class="suggestion-hl">` via `Range.surroundContents`
- Cleans up old `mark.suggestion-hl` marks before re-injecting (same pattern as `mark.comment-hl`)

Called on doc update and on suggestions store update.

The `handleMouseUp` tooltip path adds `+ Suggest` after `+ Comment` in the button row.

**Toolbar toggle**: Add a "Show suggestion history" button/toggle to the top bar (or document toolbar if one exists) that sets a `showSuggestionHistory` store. `highlightSuggestions()` reads this to decide which statuses to render. Default: off.

---

## Visual design

### Color tokens

Concrete values must be defined in `app.css` for both light and dark modes. Suggested starting values:

```css
/* Light mode */
--suggestion-bg: oklch(97% 0.04 80);          /* warm amber tint */
--suggestion-border: oklch(75% 0.12 80);       /* amber underline */
--suggestion-active-bg: oklch(94% 0.07 80);    /* hover */

/* Diff display */
--diff-del-border: oklch(65% 0.18 25);         /* red left border for deleted text */
--diff-ins-bg: oklch(96% 0.06 145);            /* green tint for replacement */
--diff-ins-text: oklch(40% 0.14 145);

/* Dark mode — in @media (prefers-color-scheme: dark) */
--suggestion-bg: oklch(25% 0.05 80);
--suggestion-border: oklch(65% 0.12 80);
--suggestion-active-bg: oklch(30% 0.07 80);
--diff-del-border: oklch(55% 0.18 25);
--diff-ins-bg: oklch(22% 0.06 145);
--diff-ins-text: oklch(70% 0.14 145);
```

These are intentionally distinct from the comment tokens (which are blue-tinted). Adjust during implementation based on how they look against the existing palette.

Non-pending suggestion marks use `--bg-sunken` with reduced opacity. If they visually disappear into body text when the history toggle is on, add a subtle left border using `--suggestion-border` at 40% opacity.

---

## Implementation order

1. **serve.rs** — add all four endpoints + WS broadcast; implement anchor search (not raw offset splice) in the accept handler; implement overlap detection for `not_applicable`
2. **types.ts + stores.ts** — `Suggestion` type, `suggestions` store, `WsEvent` variant
3. **api.ts** — four client functions
4. **App.svelte** — `getSuggestions()` on mount; handle WS `suggestion` events (replace-or-append by ID in the suggestions store)
5. **app.css** — define suggestion + diff color tokens (light + dark)
6. **SuggestionPopover.svelte** — diff display + accept/reject buttons + `canEdit` prop
7. **DocumentView.svelte** — `highlightSuggestions()`, `showSuggestionHistory` toggle wiring, `+ Suggest` in tooltip
8. **CommentTooltip.svelte** — add suggest mode with "Replace with:" label, button hierarchy
