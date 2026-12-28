# The document API (draft)

[`verso.graphqls`](verso.graphqls) describes the API for reading, editing and reviewing documents: what the web page needs from a server, and what a client or server in another language can build against.

**This is a draft.** No server has all of it yet. The web page still uses the REST routes listed below, and the local daemon has `capabilities` and `documentEvents` in a smaller form. The document format and the sync protocol don't depend on it.

## One schema in two files

`verso.graphqls` extends [`../sync.graphql`](../sync.graphql), the schema of the [sync protocol](../verso-protocol.md), and isn't valid without it. Those two are the source.

[`schema.graphql`](schema.graphql) is generated from them, for tools: the whole schema in one file, with the root types named `Query`, `Mutation` and `Subscription`. Some code generators need that (see [Generating code](#generating-code)). After a change to the other two, update it with `UPDATE_API_SCHEMA=1 cargo nextest run -p verso-cli remote_api`.

- **Sync doesn't change.** Its operations keep their names and types, so clients that sync today keep working.
- **It has an endpoint of its own.** Names such as `Document` and `Comment` would clash in a larger graph, so this schema isn't meant to be merged into one.
- **The operations are at `{url}/graphql`,** as for sync: `POST` for queries and mutations, and a WebSocket with the `graphql-transport-ws` subprotocol for subscriptions.

## Rules for servers

1. A server that has this API MUST have every type, field and argument in `verso.graphqls`, with the same types, including whether they can be null. What it doesn't support is null or empty, or fails with `NOT_SUPPORTED`, and `capabilities` says so. `capabilities.features` MUST list the names of the capabilities that are true, and nothing that the server doesn't have.
2. `createDocument`, `push` and `pull` MAY be missing from a server that clients can't sync with (`capabilities.sync` is false). `documentSyncStates` MAY be missing from any server, as in the sync protocol.
3. A server MAY have more types and fields, as the daemon does. An argument or input field that it adds MUST be optional.
4. The names of the three root types aren't part of the API. All other names are.
5. Old or damaged records can lack fields that can't be null here. A server fills them in where that is safe: `threadId` with `id`, unless it is a reply, `lastModified` with `createdAt`, and a missing anchor state with `ATTACHED`, if there is an anchor. A record that still doesn't fit, for example without a status or with one that isn't in the schema, is left out of lists, and the server SHOULD log that. Otherwise one such record would take the whole list with it. It stays in the document, and sync still transfers it. In the same way, a document that can't be read is left out of `workspaceDocuments`.
6. A mutation that fails MUST change nothing in the document. One that made its change MUST NOT fail because the `document` in its result can't be read: that is null then, with an error. So if the result isn't null, the mutation didn't fail, even if there are errors. Whether `saveDocument` and `applyEdits` changed anything is in `outcome` and `committed`.
7. A response MUST follow GraphQL's rules for null: if a field that can't be null fails, the closest parent that can be null becomes null. Not every library does this. async-graphql 7, for one, leaves out the field that failed and keeps the parent, and leaves out a parent whose own resolver returns an error. With it, before returning an object, load those of its selected fields that can't be null (`ctx.look_ahead()` tells which). If one fails, call `ctx.add_error` and return `None` for the closest parent that can be null.
8. A server MAY refuse a query that is too expensive, such as the `content` of every revision, with `QUERY_TOO_COMPLEX`. It MUST NOT shorten a list instead. It MUST accept the `content` of a single revision.

## Documents

`docId` is the ID in the address of the document's page, `/d/<docId>`. On a hosted server it is the document's ID there. `verso serve` and the daemon use their local ID, so a document at a path in a workspace has an ID too, and no operation takes a path.

`head` is an empty string if the document has no revision yet, as in the sync protocol (Section 3.2). `saveDocument` and `applyEdits` fail with `INVALID_INPUT` then.

All the fields of one `Document` value in a response MUST be from the same state of the document, so that `content` and `head` fit together. Two such values can be from different states, for example those of two mutations in one request.

**Caching.** The ID of a comment or suggestion is only unique within its document, because a copy of the document has the same ones. A contributor has the same ID everywhere, but maybe not the same name. A client that caches records by ID has to use `docId` and `id` together. In Apollo Client:

```js
const byDocument = { keyFields: ["docId", "id"] };
new InMemoryCache({
  typePolicies: { Comment: byDocument, Suggestion: byDocument, Contributor: byDocument },
});
```

This needs `docId` in every selection of these types, and `id` in every selection of a document, or a change isn't seen as one to the document on the page. Also set `errorPolicy: "all"`. By default, Apollo Client drops the whole answer if one part of it failed, and reports a write that was made as failed. With this setting, a mutation that failed doesn't throw, so check whether its result is null.

Relay always uses `id` alone, so it needs a `getDataID` that does the same.

## Who a write is from

`author` says so in the request. The `X-Contributor-*` headers that REST accepts have no part in this API. How a server checks access is separate, as in the sync protocol (Section 6).

- **A server where users log in** MUST attribute a write to the user who is logged in, and ignore the name and email in `author`. Otherwise anyone could write as somebody else. It keeps `agent`, which only says how the user made the change. For `acceptSuggestion`, that user is `acceptedById`: the contributor of the new revision is still whoever made the suggestion.
- **A local server with a configured author** does the same with that author.
- **In both cases,** `Document.writesAs` is the person that writes are attributed to.
- **On any other server,** `author` is a name for the history, and no proof of identity. A rule such as "only its author can accept a rejected suggestion" then prevents mistakes, not abuse.

## Sending a request again

If the answer to a write is lost, a client can't tell whether it was made.

| Mutation | Sending it again |
|---|---|
| `saveDocument` | Safe with the same input. The outcome is `ALREADY_SAVED`, or `UNCHANGED` if there was nothing to save the first time. **Send it again before any newer text,** and take the next `baseRev` from its result. Newer text with the old `baseRev` is merged with the first save as if somebody else had made that, which can leave both versions in the document |
| `applyEdits` | Safe if the first one had `expectedHead`, and the repeat has the same. Without it, an edit can be applied twice, so a client MUST NOT send it again by itself |
| `addComment`, `addSuggestion` | Safe with the same input, if that has `createdAt`. Without it, it adds another one |
| `resolveComment` | Safe |
| `acceptSuggestion`, `rejectSuggestion` | Changes nothing if the first one was made: it fails with `NOT_PENDING`, and `status` says what happened. Accepting may fail with `NOT_AUTHOR` instead if the suggestion was rejected meanwhile |
| `pushToRemote` | Safe |

**If `applyEdits` fails with `HEAD_MOVED`** when it is sent again, the first one was made, or somebody else changed the document. Ask for `revisions(since: <expectedHead>)`, and look for a revision that has `expectedHead` as its only parent. Its contributor and text show whether it is this edit. A client MUST NOT make new anchors and send the edit again before it has checked that.

A server doesn't have to remember requests for this. It MUST do the following, each in one step with making the new revision, also if several machines serve the document. If the current revision changed meanwhile, it starts over.

- **For `expectedHead`:** compare it with the current revision. A change then always makes a new revision: if the edits would only make the file on disk the same as the current revision, fail with `UNCOMMITTED_CHANGES` and change nothing.
- **For `saveDocument`:** before anything else, look in the history since `baseRev` for a revision that has `baseRev` as its only parent, the same contributor and message, and the text that was sent. If there is one, this is a repeat. If `baseContent` isn't the text of `baseRev`, look also for the text that was sent with the changes between those two merged in, as that is what the first save would have made.

A server compares `createdAt` with its clock only if there is no such comment or suggestion yet, so a late repeat works. It looks for that one before all other checks, such as `HEAD_MOVED`.

## Errors

A failure that a client may want to act on has a code in `extensions.code`, with extra fields next to it. A client MUST treat an error with an unknown code like one without a code. The message is for people, and says what to do if there is something to do.

From the sync protocol (Section 3.4), with the same meaning: `DOCUMENT_FULL`, `STORAGE_FULL` and `RATE_LIMITED`. In addition:

| Code | Meaning | Extra fields | REST today |
|---|---|---|---|
| `NOT_FOUND` | There is no such document, comment or suggestion | | 404 |
| `INVALID_INPUT` | An argument is malformed. For `saveDocument`, also if the document doesn't have `baseRev`, or it shares no history with the current revision | | 400 |
| `UNAUTHENTICATED` | The server needs to know who this is | | |
| `FORBIDDEN` | This user has no access to do this | | |
| `NOT_SUPPORTED` | This server doesn't have the feature (`capabilities`) | | 404 |
| `READ_ONLY` | The document accepts no writes | | 403 |
| `NOT_AUTHOR` | Only its author can do this: accepting someone else's rejected suggestion | | 403 |
| `CLOCK_SKEW` | `createdAt` is more than 10 minutes off. Send it with the server's time | `serverTime`, in the form of `createdAt` | |
| `QUERY_TOO_COMPLEX` | The query asks for too much at once. Ask for less | | |
| `HEAD_MOVED` | `expectedHead` isn't the current revision | `head` | 409 `stale_revision` |
| `TEXT_MISMATCH` | A new suggestion's `exact` isn't the source text at its offsets. Only checked if the server has the revision | | 422 |
| `UNCOMMITTED_CHANGES` | The file on disk has changes that would be committed with the suggestion, or edits with `expectedHead` would only undo such changes. Commit, then try again | | 409, for a rejected one |
| `UNCOMMITTED_COPY` | The text to replace has a copy that isn't committed. Commit, then try again | | 409 `UNCOMMITTED_COPY` |
| `NOT_ACTIVE` | The comment is deleted | | 409 or 404 |
| `NOT_PENDING` | The suggestion was already accepted, rejected or superseded | `status`, a `SuggestionStatus` | 409 or 404 |
| `STALE_ANCHOR` | The text that the suggestion replaces, or the text around it, has changed | | 409 |
| `ORPHANED_ANCHOR` | The text that the suggestion replaces is gone, or can't be looked for, as its anchor is empty or for a revision that isn't there | | 409 or 422 |
| `AMBIGUOUS` | It isn't certain which text the suggestion replaces, or several revisions match a prefix | | 409, 400 |
| `BUSY` | Others were writing at the same time. Try again | | 409 |
| `NO_REMOTE` | The document was never shared | `command`, which shares it | 409 `no_remote` |
| `REMOTE_FAILED` | The remote couldn't be reached, refused the push, or isn't set up properly | | 409 or 500 |

A document that doesn't exist is null in the `document` query, and `NOT_FOUND` in the mutations and the subscription of `verso.graphqls`. The errors of the sync operations don't change.

A server can also refuse access before it gets to GraphQL, with HTTP 401 or 403. It MAY say `NOT_FOUND` for a document that a user has no access to.

**Subscriptions.** One that can't start is reported in different ways, depending on the server's library: with an `error` message, or with a `next` that has `errors`, and then `complete`. A client MUST handle both. After it reconnects, the `document` in the `SUBSCRIBED` event has what it missed.

## From REST to GraphQL

These are all the API routes of `verso serve`. They are below the address of a document, `/d/<docId>`, except for `/api/workspace`.

| REST | GraphQL |
|---|---|
| `GET /api/doc` | `document`: `content`, `head`, `title`, `filename`, `path`, `readOnly`, `writesAs` |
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

Also not in the API yet, as no server can do it: opening a resolved comment again, and editing or deleting one. `DELETED` is for comments deleted by other tools.

### What is different

- **Every write returns the document,** next to its own result. Accepting a suggestion, for example, changes the text and other suggestions too.
- **Accepting a suggestion never commits anything else.** REST commits other changes in the file along with a pending suggestion.
- **A file that changed on disk isn't an error.** REST answers 409 `WORKING_COPY_CONFLICT`. Here, `outcome` is `DISK_CONFLICT`.
- **A save without `baseContent`** doesn't overwrite uncommitted changes in the file. REST does.
- **A reply names one comment,** `replyTo`. REST takes `thread_id` and `parent_comment_id`, and doesn't check that they fit.
- **A wrong `createdAt` is an error.** REST takes its own time instead, so that a repeat can add a second comment.
- **Resolving a comment twice** gives the comment, as `verso serve` does. On a hosted server, REST can answer 404.
- **Nothing to save isn't an error.** REST answers 400 `no changes`. Here, `outcome` is `UNCHANGED`.
- **A repeated save** isn't an error. `outcome` is `ALREADY_SAVED`, and `clientRev` is the revision that has it, or null if that is `head`. `verso serve` gives the ID in both cases. On a hosted server, REST can answer 400 `no changes`.
- **A document without a revision** can't be saved. REST answers 500 then, and here it is `INVALID_INPUT`.
- **Edits that can't be placed aren't an error,** even if that is all of them. REST answers 409 then.
- **`baseRev` is required** when saving. REST overwrites newer revisions without it, which is deprecated.
- **A revision's prefix needs 8 characters,** as in links (protocol §3.5). REST takes shorter ones.
- **An attached comment always says so.** REST leaves out `anchor_state` for one that was never re-anchored.
- **A document that can't be read** is not in `workspaceDocuments`. The daemon lists it by its file name in REST.
- **Comments and suggestions are separate.** `verso serve` returns both from `GET /api/comments`.
- **Events don't carry the text.** They have `document`, so a client selects what it needs, and `EVENTS_MISSED` has the current one.

## Example

```graphql
query Page($docId: ID!) {
  document(id: $docId) {
    id
    head
    title
    content
    comments {
      docId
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
  addSuggestion(docId: $docId, input: $input) {
    suggestion { docId id status }
    document { id head }
  }
}
```

```graphql
subscription Follow($docId: ID!) {
  documentEvents(docId: $docId) {
    type
    document { id head content }
    comment { docId id status }
    suggestion { docId id status }
  }
}
```

## Generating code

Use [`schema.graphql`](schema.graphql).

- **`JSON`,** which only the sync operations use, needs a type. With DGS codegen, for example: `typeMapping = ["JSON": "Object"]`.
- **Unknown enum values** must not break a client. TypeScript doesn't check them, so give each `switch` a default. On the JVM, Jackson fails on them unless `READ_UNKNOWN_ENUM_VALUES_AS_NULL` is on. Then check for null before a `switch`, which fails on null even with a default. An `outcome` that is null means not saved.
- **Times are strings,** not a scalar of their own. `createdAt` is part of the ID of a comment, so it must stay exactly as it is.

## Versions

The schema has no version number. It changes only by additions: new types, fields, enum values and optional arguments. Something that has to go is marked `@deprecated` first.

- **A client MUST accept enum values that it doesn't know.**
- **Before it uses a newer feature,** a client looks for its name in `capabilities.features`. A server refuses a whole query that names a field it doesn't have.
- **A new type of event** is only sent to clients that ask for it.

While this is a draft, anything can still change.
