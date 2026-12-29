# The document API (draft)

[`verso.graphqls`](verso.graphqls) describes the API for reading, editing and reviewing documents: what the web page needs from a server, and what a client or server in another language can build against.

**This is a draft.** No server has all of it yet. `verso serve` and the local daemon have the queries, except those for syncing, and the daemon has `documentEvents` in a smaller form. They have no mutations of this API yet. The web page still uses the REST routes listed below. The document format and the sync protocol don't depend on it.

## One schema in two files

`verso.graphqls` extends [`../sync.graphql`](../sync.graphql), the schema of the [sync protocol](../verso-protocol.md), and isn't valid without it. Those two are the source.

[`schema.graphql`](schema.graphql) is generated from them, for tools: the whole schema in one file, with the root types named `Query`, `Mutation` and `Subscription`. Some code generators need that (see [Generating code](#generating-code)). After a change to the other two, update it with `UPDATE_API_SCHEMA=1 cargo nextest run -p verso-cli remote_api`.

- **Sync doesn't change.** Its operations keep their names and types, so clients that sync today keep working.
- **It has an endpoint of its own.** Names such as `Document` and `Comment` would clash in a larger graph, so this schema isn't meant to be merged into one.
- **The operations are at `{url}/graphql`,** as for sync: `POST` for queries and mutations, and a WebSocket with the `graphql-transport-ws` subprotocol for subscriptions.

## In Rust

The crate [`verso-api`](../../crates/verso-api) has resolvers for this schema. A server brings its storage, as a `DocumentBackend`. `verso serve` and the daemon use the crate, and tests check that what they serve is the same as in `verso.graphqls`. For now it can only read documents.

With the feature `testing`, the crate has behavior tests that any server can run against itself, also one that doesn't use the crate otherwise.

## Rules for servers

1. A server that has this API MUST have `capabilities`, and every type, field and argument in `verso.graphqls`, with the same types, including whether they can be null. What it doesn't support is null or empty, or fails with `NOT_SUPPORTED`, and `capabilities` says so. `capabilities.features` MUST list the names of the capabilities that are true, and nothing that the server doesn't have.
2. `createDocument`, `push` and `pull` MAY be missing from a server that clients can't sync with (`capabilities.sync` is false). `documentSyncStates`, `documentByOwnerKey`, `deleteDocument` and `CreateDocumentInput.ownerKey` MAY be missing from any server, as in the sync protocol.
3. A server MAY have more types and fields, as the daemon does. An argument or input field that it adds MUST be optional.
4. The names of the three root types aren't part of the API. All other names are.
5. Old or damaged records can lack fields that can't be null here. A server fills them in where that is safe: `threadId` with `id`, unless it is a reply, `lastModified` with `createdAt`, and a missing anchor state with `ATTACHED`, if there is an anchor. A record that still doesn't fit, for example without a status or with one that isn't in the schema, is left out of lists, and the server SHOULD log that. Otherwise one such record would take the whole list with it. It stays in the document, and sync still transfers it. In the same way, a document that can't be read is left out of `workspaceDocuments`. Mutations fail with `NOT_FOUND` for a record that is left out.
6. A mutation that fails MUST change nothing in the document. One that made its change MUST NOT fail because the `document` in its result can't be read: that is null then, with an error. Everything else in the result MUST be ready before the change is made, or come from what was written, so that it can't fail afterwards: a client takes a result that is null to mean that nothing changed. So if the result isn't null, the mutation didn't fail, even if there are errors. Whether anything was changed is in `outcome`.
7. A response MUST follow GraphQL's rules for null: if a field that can't be null fails, the closest parent that can be null becomes null. Not every library does this. async-graphql 7, for one, leaves out the field that failed and keeps the parent, and leaves out a parent whose own resolver returns an error. With it, before returning an object, load those of its selected fields that can't be null (`ctx.look_ahead()` misses some if a query selects the same field in several places, for example through a fragment, so collect them from all of these). If one fails, call `ctx.add_error` and return `None` for the closest parent that can be null.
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

This needs `docId` in every selection of these types, and `id` in every selection of a document, or a change isn't seen as one to the document on the page. Also set `errorPolicy: "all"`. By default, Apollo Client drops the whole answer if one part of it failed, and reports a write that was made as failed. With this setting, a mutation that failed doesn't throw, so check whether its result is null, and then its `outcome`.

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
| `saveDocument` | Safe with the same input and author. The outcome is `ALREADY_SAVED`, or `UNCHANGED` if there was nothing to save the first time. **Send it again before any newer text,** and take the next `baseRev` from its result. Newer text with the old `baseRev` is merged with the first save as if somebody else had made that, which can leave both versions in the document |
| `applyEdits` | Safe if the first one had `expectedHead`, and the repeat has the same. Without it, an edit can be applied twice, so a client MUST NOT send it again by itself |
| `addComment`, `addSuggestion` | Safe with the same input and author, if that has `createdAt`: the outcome is `ALREADY_ADDED` if the first one was made. Without it, it adds another one |
| `resolveComment` | Safe |
| `acceptSuggestion`, `rejectSuggestion` | Safe: the outcome is `ALREADY_ACCEPTED` or `ALREADY_REJECTED` if the first one was made, or somebody else did the same. For accepting, it can be `NOT_AUTHOR` if the suggestion was rejected meanwhile |
| `pushToRemote` | Safe |

**If the outcome of `applyEdits` is `HEAD_MOVED`** when it is sent again, the first one was made, or somebody else changed the document. Ask for `revisions(since: <expectedHead>)`, and look for a revision that has `expectedHead` as its only parent. Its contributor and text show whether it is this edit. A client MUST NOT make new anchors and send the edit again before it has checked that.

A server doesn't have to remember requests for this. It MUST do the following, each in one step with making the new revision, also if several machines serve the document. If the current revision changed meanwhile, it starts over.

- **For `expectedHead`:** compare it with the current revision. A change then always makes a new revision: if the edits would only make the file on disk the same as the current revision, change nothing, and return `UNCOMMITTED_CHANGES`.
- **For `saveDocument`:** before anything else, look in the history since `baseRev` for a revision that has `baseRev` as its only parent, the same contributor and message, and the text that was sent. If there is one, this is a repeat. If `baseContent` isn't the text of `baseRev`, look also for the text that was sent with the changes between those two merged in, as that is what the first save would have made.

A server compares `createdAt` with its clock only if there is no such comment or suggestion yet, so a late repeat works. It looks for that one before all other checks, such as `HEAD_MOVED`.

## Results and errors

**What a client may have to act on is in the result of the mutation, not in an error:** the document has moved on, a suggestion doesn't fit the text any more, or the clock is wrong. `outcome` says what happened, and `problem` says it for people, with what to do about it. `problem` MUST be null if the change was made, now or before, or if there was nothing to change, and MUST be set otherwise. The schema lists the outcomes for each. A client that gets an `outcome` that it doesn't know treats the change as not made, and shows `problem`.

**Anchors have one rule.** One that can't be right for any text is an error, `INVALID_INPUT`. One that doesn't fit the text is a result: an entry in `rejected`, or `TEXT_MISMATCH`. A comment is added even then, and its `anchorState` says so once a later revision is made.

In REST, most of these are errors:

| Outcome | Of | REST today |
|---|---|---|
| `HEAD_MOVED` | `applyEdits`, `addComment`, `addSuggestion` | 409 `stale_revision`. Not for edits, which have no `expectedHead` |
| `DISK_CONFLICT` | `saveDocument` | 409 `WORKING_COPY_CONFLICT` |
| `UNCHANGED` | `saveDocument`, `applyEdits` | 400 `no changes` |
| `NOT_PLACED` | `applyEdits` | 409 |
| `FILE_RESTORED` | `applyEdits` | None: 200, like a commit |
| `TEXT_MISMATCH` | `addSuggestion` | 422 |
| `UNCOMMITTED_COPY` | `addSuggestion` | 409 `UNCOMMITTED_COPY` |
| `CLOCK_SKEW` | `addComment`, `addSuggestion` | None: it takes its own time |
| `DELETED` | `resolveComment` | 409 or 404 |
| `NOT_PENDING`, `ALREADY_ACCEPTED`, `ALREADY_REJECTED` | `acceptSuggestion`, `rejectSuggestion` | 409 or 404 |
| `NOT_AUTHOR` | `acceptSuggestion` | 403 |
| `STALE`, `ORPHANED`, `AMBIGUOUS` | `acceptSuggestion` | 409 or 422 |
| `UNCOMMITTED_CHANGES` | `acceptSuggestion`, `applyEdits` | 409, for a rejected suggestion |

### Errors

An error means that the request can't be done as it is. It has a code in `extensions.code`, as in the sync protocol (Section 3.4), and a message for people, which says what to do if there is something to do. **A client shows the message.** Only these need more:

- `UNAUTHENTICATED`: log in.
- `RATE_LIMITED` and `BUSY`: wait, and try again. `RATE_LIMITED` can have `retryAfter`, in seconds.

All other codes are for logs and metrics. A client MUST treat an error with an unknown code like one without a code.

| Code | Meaning | REST today | `errorType` | `errorDetail` |
|---|---|---|---|---|
| `NOT_FOUND` | There is no such document, comment or suggestion | 404 | `NOT_FOUND` | |
| `INVALID_INPUT` | An argument is malformed. For `saveDocument`, also if the document doesn't have `baseRev`, or it shares no history with the current revision | 400 | `BAD_REQUEST` | `INVALID_ARGUMENT` |
| `AMBIGUOUS_REVISION` | Several revisions match a prefix | 400 | `BAD_REQUEST` | `AMBIGUOUS_REVISION` |
| `QUERY_TOO_COMPLEX` | The query asks for too much at once. Ask for less | | `BAD_REQUEST` | `QUERY_TOO_COMPLEX` |
| `NOT_SUPPORTED` | This server doesn't have the feature (`capabilities`) | 404 | `BAD_REQUEST` | `UNIMPLEMENTED` |
| `UNAUTHENTICATED` | The server needs to know who this is | | `UNAUTHENTICATED` | |
| `FORBIDDEN` | This user has no access to do this | | `PERMISSION_DENIED` | |
| `READ_ONLY` | The document accepts no writes | 403 | `PERMISSION_DENIED` | `READ_ONLY` |
| `BUSY` | Others were writing at the same time, or the file on disk kept changing. For `saveDocument`, the latter is `DISK_CONFLICT`. Try again | 409 | `UNAVAILABLE` | `BUSY` |
| `NO_REMOTE` | The document was never shared. `Document.share` has the command that shares it | 409 `no_remote` | `FAILED_PRECONDITION` | `NO_REMOTE` |
| `REMOTE_FAILED` | The remote couldn't be reached, refused the push, or isn't set up properly | 409 or 500 | `FAILED_PRECONDITION` | `REMOTE_FAILED` |
| `DOCUMENT_FULL` | As in the sync protocol | | `FAILED_PRECONDITION` | `DOCUMENT_FULL` |
| `STORAGE_FULL` | As in the sync protocol | | `FAILED_PRECONDITION` | `STORAGE_FULL` |
| `RATE_LIMITED` | As in the sync protocol | | `UNAVAILABLE` | `TOO_MANY_REQUESTS` |

A document that doesn't exist is null in the `document` query, and `NOT_FOUND` in the mutations and the subscription of `verso.graphqls`. The errors of the sync operations don't change.

A server can also refuse access before it gets to GraphQL, with HTTP 401 or 403. It MAY say `NOT_FOUND` for a document that a user has no access to.

**`errorType` and `errorDetail`** are how [DGS](https://netflix.github.io/dgs/error-handling/) classifies errors, and some gateways and clients rely on them. A server MAY add them to `extensions`, next to `code`, and then MUST use the values in the table. Details that DGS doesn't have are named like the code. For an error without a code, it uses `BAD_REQUEST` if the query isn't valid, and otherwise `INTERNAL`. A client for any server goes by `code`, as the other two can be missing.

An error that isn't from the server itself, such as `UNAVAILABLE` from a gateway after a timeout, doesn't say whether a write was made. A client MUST only send that again as described in [Sending a request again](#sending-a-request-again).

### When a subscription ends

Only `complete`, an `error` message or a closed connection ends a subscription. **A `next` with errors doesn't, even if it has no event:** a client that subscribed again then could get every event twice. If `complete` follows such a `next`, its errors are the reason.

| It ended with | Subscribe again |
|---|---|
| `NOT_FOUND`, `FORBIDDEN`, `INVALID_INPUT`, `NOT_SUPPORTED`, `QUERY_TOO_COMPLEX`, or close code 4403 | No. Show the message |
| `UNAUTHENTICATED`, or close code 4401 | After logging in |
| `RATE_LIMITED` | After `retryAfter` |
| `BUSY`, `errorType` `UNAVAILABLE` without a code, a lost connection, or `complete` without an error | Yes, with a delay that grows each time |
| An error with another code or none | Yes, in the same way, if this query has had an event from this server before, also in an earlier subscription. Otherwise no: show the message, as the server may not know a field, for example |

By `errorType`, that is: again for `UNAVAILABLE`, and for `INTERNAL` and `UNKNOWN` if the query has had an event before. After logging in for `UNAUTHENTICATED`. Not for the others.

- **A server that ends a subscription for good MUST say so with an error,** not only with `complete`: for example, when the document is deleted or the user loses access. A client that can't keep up gets `EVENTS_MISSED` and stays subscribed.
- **It MUST also end it then.** In some libraries an error doesn't: async-graphql 7 sends an `Err` in the stream as a `next`, and goes on.
- **One that can't start** is reported in different ways, depending on the server's library: with an `error` message, or with a `next` that has `errors`, and then `complete`. A client MUST handle both.
- **After it subscribes again,** the `document` in the `SUBSCRIBED` event has what it missed.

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

Also not in the API yet:

- Opening a resolved comment again, and editing or deleting one, as no server can do it. `DELETED` is for comments deleted by other tools.
- Where a configured author comes from, and refusing a write if that author isn't the one that the page shows. In REST, these are `author` in `GET /api/doc`, and 409 `AUTHOR_CHANGED` with the `X-Verso-Shown-Author` header.

### What is different

- **Every write returns the document,** next to its own result. Accepting a suggestion, for example, changes the text and other suggestions too.
- **Accepting a suggestion never commits anything else.** REST commits other changes in the file along with a pending suggestion.
- **What a client may have to act on isn't an error,** but an `outcome`. See the [table](#results-and-errors).
- **An empty anchor** is always `INVALID_INPUT`, as it is for a suggestion in REST. There, an edit with one is listed as one that couldn't be placed, and a comment only needs offsets that aren't empty.
- **A save without `baseContent`** doesn't overwrite uncommitted changes in the file. REST does.
- **A reply names one comment,** `replyTo`. REST takes `thread_id` and `parent_comment_id`, and doesn't check that they fit.
- **A wrong `createdAt` is refused.** REST takes its own time instead, so that a repeat can add a second comment.
- **Resolving a comment twice** gives the comment, as `verso serve` does. On a hosted server, REST can answer 404.
- **A repeated save** isn't an error. `outcome` is `ALREADY_SAVED`, and `clientRev` is the revision that has it, or null if that is `head`. `verso serve` gives the ID in both cases. On a hosted server, REST can answer 400 `no changes`.
- **A document without a revision** can't be saved. REST answers 500 then, and here it is `INVALID_INPUT`.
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
    outcome
    problem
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
- **Unknown enum values** must not break a client. TypeScript doesn't check them, so give each `switch` a default. On the JVM, Jackson fails on them unless `READ_UNKNOWN_ENUM_VALUES_AS_NULL` is on. Then check for null before a `switch`, which fails on null even with a default. An `outcome` that is null means that the change wasn't made.
- **Times are strings,** not a scalar of their own. `createdAt` is part of the ID of a comment, so it must stay exactly as it is.

## Versions

The schema has no version number. It changes only by additions: new types, fields, enum values and optional arguments. Something that has to go is marked `@deprecated` first.

- **A client MUST accept enum values that it doesn't know.**
- **A new `outcome` MUST mean that the change wasn't made,** as that is what older clients take it for. One that means anything else is only sent to clients that ask for it, with a new input field.
- **Before it uses a newer feature,** a client looks for its name in `capabilities.features`. A server refuses a whole query that names a field it doesn't have.
- **A new type of event** is only sent to clients that ask for it.

While this is a draft, anything can still change.
