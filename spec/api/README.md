# The document API (draft)

[`verso.graphqls`](verso.graphqls) describes the API for reading, editing and reviewing documents: what the web page needs from a server, and what a client or server in another language can build against.

**This is a draft.** No server has all of it yet. The web page still uses the REST routes listed below, and the local daemon has `capabilities` and `documentEvents` in a smaller form. The document format and the sync protocol don't depend on it.

## One schema in two files

`verso.graphqls` extends [`../sync.graphql`](../sync.graphql), the schema of the [sync protocol](../verso-protocol.md), and isn't valid without it. Tools that take several files, such as graphql-codegen and DGS, can load both.

- **Sync doesn't change.** Its operations keep their names and types, so clients that sync today keep working.
- **The operations are at `{url}/graphql`,** as for sync: `POST` for queries and mutations, and a WebSocket with the `graphql-transport-ws` subprotocol for subscriptions.

## Rules for servers

1. A server that has this API MUST have every type, field and argument in `verso.graphqls`, with the same types, including whether they can be null. What it doesn't support is null or empty, or fails with `NOT_SUPPORTED`, and `capabilities` says so.
2. `createDocument`, `push` and `pull` MAY be missing from a server that clients can't sync with (`capabilities.sync` is false). `documentSyncStates` MAY be missing from any server, as in the sync protocol.
3. A server MAY have more types and fields, as the daemon does. An argument or input field that it adds MUST be optional.
4. The names of the three root types aren't part of the API. All other names are.
5. Old or damaged records can lack fields that can't be null here. A server fills them in where that is safe: `threadId` with `id`, unless it is a reply, `lastModified` with `createdAt`, and a missing anchor state with `ATTACHED`, if there is an anchor. A record that still doesn't fit, for example without a status or with one that isn't in the schema, is left out of lists, and the server SHOULD log that. Otherwise one such record would make the whole answer null. It stays in the document, and sync still transfers it.
6. A mutation that fails MUST change nothing in the document.

## Documents

`docId` is the ID in the address of the document's page, `/d/<docId>`. On a hosted server it is the document's ID there. `verso serve` and the daemon use their local ID, so a document at a path in a workspace has an ID too, and no operation takes a path.

`head` is an empty string if the document has no revision yet, as in the sync protocol (Section 3.2). `saveDocument` and `applyEdits` fail with `INVALID_INPUT` then.

A server MUST take all the fields of a document that one operation selects from the same state of it, so that `content` and `head` fit together.

## Who a write is from

`author` says so in the request. The `X-Contributor-*` headers that REST accepts have no part in this API. This is a name for the history, and no proof of identity. How a server checks access is separate, as in the sync protocol (Section 6).

## Errors

A failure that a client may want to act on has a code in `extensions.code`, with extra fields next to it. A client MUST treat an error with an unknown code like one without a code. The message is for people, and says what to do if there is something to do.

From the sync protocol (Section 3.4), with the same meaning: `DOCUMENT_FULL`, `STORAGE_FULL` and `RATE_LIMITED`. In addition:

| Code | Meaning | Extra fields | REST today |
|---|---|---|---|
| `NOT_FOUND` | There is no such document, comment or suggestion | | 404 |
| `INVALID_INPUT` | An argument is malformed. For `saveDocument`, also if the document doesn't have `baseRev`, or it shares no history with the current revision | | 400 |
| `NOT_SUPPORTED` | This server doesn't have the feature (`capabilities`) | | 404 |
| `READ_ONLY` | The document accepts no writes | | 403 |
| `FORBIDDEN` | Not for this author: accepting someone else's rejected suggestion | | 403 |
| `HEAD_MOVED` | `fromRev` isn't the current revision | `head` | 409 `stale_revision` |
| `TEXT_MISMATCH` | A new suggestion's `exact` isn't the source text at its offsets. Only checked if the server has the revision | | 422 |
| `UNCOMMITTED_COPY` | The text to replace has a copy that isn't committed. Commit, then try again | | 409 `UNCOMMITTED_COPY` |
| `NOT_ACTIVE` | The comment is deleted | | 409 or 404 |
| `NOT_PENDING` | The suggestion was already accepted, rejected or superseded | `status`, a `SuggestionStatus` | 409 or 404 |
| `STALE_ANCHOR` | The text that the suggestion replaces, or the text around it, has changed | | 409 |
| `ORPHANED_ANCHOR` | The text that the suggestion replaces is gone, or can't be looked for, as its anchor is empty or for a revision that isn't there | | 409 or 422 |
| `AMBIGUOUS` | It isn't certain which text the suggestion replaces, or several revisions match a prefix | | 409, 400 |
| `WORKING_COPY_CONFLICT` | The file changed on disk and doesn't fit the save | `reason`, `head`, `content` | 409 `WORKING_COPY_CONFLICT` |
| `BUSY` | Others were writing at the same time. Try again | | 409 |
| `NO_REMOTE` | The document was never shared | `command`, which shares it | 409 `no_remote` |
| `REMOTE_FAILED` | The remote couldn't be reached, refused the push, or isn't set up properly | | 409 or 500 |

`reason` of a `WORKING_COPY_CONFLICT` is one of:

- `OVERLAP`: the change on disk and the save are in the same place.
- `WHOLE_DOCUMENT`: too many lines changed to merge them.
- `UNCOMMITTED`: a revision was made since the text was loaded, and the file has uncommitted text as well.
- `CHANGING`: the file kept changing during the save.

A document that doesn't exist is null in the `document` query, and `NOT_FOUND` in the mutations and the subscription of `verso.graphqls`. The errors of the sync operations don't change.

## From REST to GraphQL

These are all the API routes of `verso serve`. They are below the address of a document, `/d/<docId>`, except for `/api/workspace`.

| REST | GraphQL |
|---|---|
| `GET /api/doc` | `document`: `content`, `head`, `title`, `filename`, `path`, `readOnly`, `configuredAuthor` |
| `POST /api/doc` | `saveDocument` |
| `POST /api/doc/edits` | `applyEdits` |
| `GET /api/revisions` | `document.revisions` |
| `GET /api/revisions/{id}` | `document.revision`, and `capabilities.assetsByRevision` |
| `GET /api/contributors` | `document.contributors` |
| `GET /api/comments` | `document.comments` |
| `POST /api/comments` | `addComment` |
| `POST /api/comments/{id}/resolve` | `resolveComment` |
| `GET /api/suggestions` | `document.suggestions` |
| `POST /api/suggestions` | `addSuggestion` |
| `POST /api/suggestions/{id}/accept` | `acceptSuggestion` |
| `POST /api/suggestions/{id}/reject` | `rejectSuggestion` |
| `GET /api/share` | `document.share` |
| `POST /api/push` | `pushToRemote` |
| `GET /api/sync-status` | `document.syncStatus` |
| `GET /api/workspace` | `workspaceDocuments`, and `defaultDocument` |
| `GET /api/ws` | `documentEvents` |

Not in the API: `/health`, which says which kind of server it is before a client has access, and images and other assets, which stay at their own addresses. The REST routes for agents and `curl` stay as well.

### What is different

- **Accepting a rejected suggestion** works on hosted servers. `verso serve` still refuses it, which is a bug (#96).
- **Resolving a comment twice** gives the comment, as `verso serve` does. On a hosted server, REST can answer 404.
- **Nothing to save isn't an error.** REST answers 400 `no changes`. Here, `committed` is false.
- **A repeated save** isn't an error. `clientRev` is the revision that has it, or null if that is `head`. `verso serve` gives the ID in both cases. On a hosted server, REST can answer 400 `no changes`.
- **A document without a revision** can't be saved. REST answers 500 then, and here it is `INVALID_INPUT`.
- **Edits that can't be placed aren't an error,** even if that is all of them. REST answers 409 then.
- **`baseRev` is required** when saving. REST overwrites newer revisions without it, which is deprecated.
- **A revision's prefix needs 8 characters,** as in links (protocol §3.5). REST takes shorter ones.
- **An attached comment always says so.** REST leaves out `anchor_state` for one that was never re-anchored.
- **Comments and suggestions are separate.** `verso serve` returns both from `GET /api/comments`.
- **Events don't carry the text.** They have `document`, so a client selects what it needs, and `EVENTS_MISSED` tells it to read again.

## Example

```graphql
query Page($docId: ID!) {
  document(id: $docId) {
    head
    title
    content
    comments {
      id
      threadId
      body
      status
      anchorState
      anchor { start end exact }
    }
  }
}
```

```graphql
mutation Suggest($docId: ID!, $input: AddSuggestionInput!) {
  addSuggestion(docId: $docId, input: $input) { id status }
}
```

```graphql
subscription Follow($docId: ID!) {
  documentEvents(docId: $docId) {
    type
    document { head content }
    comment { id status }
    suggestion { id status }
  }
}
```

## Versions

The schema has no version number. It changes only by additions: new types, fields, enum values and optional arguments. Something that has to go is marked `@deprecated` first. So a client MUST accept enum values it doesn't know, and can ask for a newer field in a query of its own, since a server refuses a whole query that names a field it doesn't have.

While this is a draft, anything can still change.
