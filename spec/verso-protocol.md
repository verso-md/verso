# verso Sync Protocol v1.0 (draft)

> How verso replicas exchange revisions, comments, suggestions, and asset blobs with a collaboration server.

**Status:** 1.0 draft. It may change until the first release of the reference implementation, v0.1.0.

## Known gaps

This draft is enough to build a server for the `verso` CLI only together with these notes:

- **What a server needs.** `createDocument`, `document`, `push` and `pull`. Owner keys are optional (Section 3.6). The local daemon also calls `documentSyncStates`. Without it, the daemon syncs only recently used documents in the background, and asks for each of them in full. It recognizes such a server by an error that names `documentSyncStates`, or a response without that field. It asks about up to 100 documents at a time, and does not yet handle a lower limit.
- **Change notifications.** The daemon opens a WebSocket at `{url}/d/{doc_id}/api/ws` for each recently used document. It takes any text message to mean that the document may have changed, and ignores the content. It reconnects after 100 seconds without any message, so a server should send pings more often than that. The endpoint is optional and not otherwise specified: without it, the daemon asks for changes about once a minute.
- **Sign-in.** Section 6 is not implemented. The CLI sends no `Authorization` header, so a server for it has to accept requests without one.
- **Revision links.** The reference implementation's own web pages show an old revision (Section 3.5) with the document's current images, not the ones it had, and say so.
- **Comment IDs.** Whether a server should recompute the IDs of comments and suggestions is not specified. Re-anchoring changes an anchor but not the ID made from the original, so an ID can't always be recomputed.

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD", "SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be interpreted as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

---

# 1. Scope

This document defines the sync protocol: the replica model, the GraphQL wire protocol, comment and asset synchronization, authorization, and live editing sessions. It builds on the document format defined in the [verso Specification](verso-spec.md). References written **spec §N** point to that document. A bare "Section N" refers to this one.

An implementation can conform to the document format without implementing this protocol. The command-line behavior of the reference client (`verso push`, `verso pull`, `verso share`) is described in the [CLI Reference](verso-cli.md).

These sections were sections 17–21 of the v1.0 specification before it was split, together with §23.5 (asset sync), §24.3 item 11 (concurrent pushes), Appendix B.5, and Appendix F.5. Appendix C maps the old section numbers to the new ones.

---

# 2. Synchronization Model

Each local copy is a **replica**. Replicas store the full revision DAG, comments, suggestions, and sync cursors.

## 2.1 Push

```
verso push <stem>.md [<remote>]
```

`<remote>` is a remote name (default: `origin`) or a document share URL (CLI Reference, `verso share`).

| Condition | Result |
|-----------|--------|
| Remote HEAD is ancestor of local HEAD | Fast-forward push |
| Heads are equal | No revisions to send. Comments, suggestions and contributors still sync |
| Local HEAD is ancestor of remote HEAD | Push rejected (pull first) |
| Diverged | Push rejected (pull and merge first) |

## 2.2 Pull

```
verso pull <target> [<remote>]
```

`<target>` is `<stem>.md` or a document share URL (CLI Reference, `verso share`). `<remote>` (default: `origin`) is allowed only when `<target>` is `<stem>.md`. With a URL target, it MUST NOT be given. Pull fetches revision objects, comments, and suggestions. If remote HEAD descends from local HEAD, fast-forward. If diverged, inform the user that a merge is required (do NOT auto-merge).

If a fast-forward pull from a non-null local HEAD encounters uncommitted changes in the working copy, the implementation MUST still store the fetched revision objects, asset blobs, comments, and suggestions, MUST NOT overwrite the working copy, and MUST NOT advance HEAD. It MUST fail with an error telling the user to commit their changes before pulling again, so the subsequent pull sees diverged histories and directs a merge instead of fast-forwarding. Keeping HEAD unchanged prevents the next commit from descending from the remote revision with pre-pull text and silently reverting remote edits.

When a pull succeeds and either advances HEAD or finds local HEAD equal to or ahead of remote HEAD, the implementation MUST re-anchor all comments and suggestions to HEAD, through the revisions on the way, as spec §14.10 says. This includes those that came with the pull. A server MUST do the same when it accepts a `push`, for the comments and suggestions that it stores. It MAY reject a push that would take too much work instead (Section 3.2). When histories have diverged or a fast-forward is refused, it MUST NOT re-anchor them against local HEAD.

**Background sync.** The local daemon (CLI Reference, `verso daemon`) and `verso serve --sync` sync without a user at the terminal. Unlike interactive `verso pull`, a background sync MAY auto-merge diverged histories, under these rules:

1. It MUST do its network I/O without holding the store lock. Then, holding the lock, it MUST read HEAD, the working copy, and the comments and suggestions again, and decide from that state, not the state before the fetch. If the remote has been changed since, it MUST NOT apply what it fetched.
2. It MUST store fetched revision objects, asset blobs and contributors whatever it decides, except that the record of the replica's own author keeps its local name and email, so that a change to them is pushed rather than undone. The own author is the contributor that a commit in the replica would be recorded as at that time, wherever the name and email are set (CLI Reference, Section 8). If it can't be found out, for example because a configuration file is invalid, the sync goes on as if there were none. An `agent` that only one copy of a record has is kept (spec §5.1.4). If both copies have one, the remote's is kept, even for the replica's own author, so that replicas spelling it differently (`Claude` and `claude` share an ID) converge.
3. If the working copy or an asset file HEAD tracks or the working copy references has uncommitted changes, or the working copy is missing, and remote HEAD has revisions local HEAD lacks, it MUST NOT change HEAD, the working copy, or the stored comments and suggestions. It reports the document as **remote ahead**. It MAY hold the remote's comments and suggestions in memory, for display, until a later sync can merge.
4. With a clean working copy, it fast-forwards, or merges as `verso merge` does (spec §8, §12.1). If the histories have no common ancestor, or `[merge] auto_resolve = false` and the merge settled any overlapping edit by last-writer-wins (in the text, or an asset file both sides changed, spec §23.5), it MUST NOT merge, and MUST NOT change HEAD, the working copy, or the stored comments and suggestions. It reports a **conflict** until the user merges.
5. It MUST NOT write conflict markers into the working copy.
6. It MUST replace the working copy only if the file still holds the text it read under the lock, by writing a temporary file and renaming it over the working copy, and MUST do so before moving HEAD. If the file changed, HEAD stays, and the document is remote ahead. With no local HEAD, only an existing empty working copy counts as clean. Asset files are updated after HEAD moves, the same way: each is replaced only if it still holds the bytes it was checked to hold, and is otherwise kept. An asset file that can't be written is reported, and written by a later sync.
7. After moving HEAD, it MUST merge the remote's comments and suggestions (Section 4.2) and re-anchor them to HEAD through the revisions on the way (spec §14.10), as a pull does.
8. The local daemon MUST NOT sync a document whose config has `[sync] excluded = true` (spec Appendix E). It pushes only committed state (Section 2.1), never the working copy. It MUST NOT push to a remote whose `auto_push` is `false`, or, if the remote doesn't set it, when `[sync] auto_push` is (spec Appendix E). It MUST check these, and that the remote is still the same one, under the lock it reads what it pushes under, so that nothing committed after the user changed any of them is sent. When a push is rejected as not a fast-forward, it MAY repeat the sync from step 1.
9. A program that syncs documents the user didn't name, as the local daemon does, MUST NOT upload anything to a remote before the user agreed to that for the document (CLI Reference, "Consent to uploads"). Sharing the document counts as agreeing. Having pushed or pulled it, or its being up to date with the remote, doesn't. It MUST check this under the lock too. It MUST NOT contact a remote that was never used on the machine, such as one that came with a copy of the document, before the user allowed it.

Interactive `verso pull` keeps the rules above this paragraph: it never auto-merges.

---

# 3. Wire Protocol

## 3.1 Discovery

Remote endpoints are configured in the `[remotes]` section of `.verso.<stem>/config.toml` (spec §6.3):

```toml
[remotes]
origin = { url = "https://example.com", doc_id = "DOC_ID" }
```

The `url` field is the base server URL. The `doc_id` field is the server-assigned document identifier; it MAY be absent until after `verso share` or equivalent initial sync. A `doc_id` MUST match `[A-Za-z0-9_-]+` (ASCII letters, digits, `_` and `-`), because clients put it in URLs, as a single path segment, and in file names. It MUST NOT be `d`, which would make document links ambiguous (Section 3.5). It SHOULD be long and random: clients look up local copies by `doc_id` alone, so IDs from different servers must not collide, and where the link is the only access control it must not be guessable. The GraphQL endpoint is `{url}/graphql`.

## 3.2 GraphQL Schema

The wire protocol uses GraphQL over HTTP. All operations are sent as POST requests to the `/graphql` endpoint. All revision IDs are lowercase hex strings.

The schema below is also in [`sync.graphql`](sync.graphql); the two are identical. It covers only the operations in this section.

- A server MUST have every field, argument and input field in this schema, with the type given here, including whether it can be `null`. It MAY leave out `documentSyncStates` (see "What a server needs" in Known gaps), the parts for owner keys (Section 3.6), and `capabilities` if it would list nothing there.
- The names of input types and scalars are part of the protocol, because operations name them (`$input: PushInput!`). The names of the output types and of the two root types are not, so a client MUST NOT use them, for example in a fragment.
- A server MAY have more types, fields and arguments. An argument or input field it adds MUST be optional.

### Schema Overview

```graphql
scalar JSON

schema {
  query: QueryRoot
  mutation: MutationRoot
}

type QueryRoot {
  "What this server supports."
  capabilities: ServerCapabilities!
  document(id: ID!): Document
  documentSyncStates(ids: [ID!]!): [DocumentSyncState!]!
  "The document that was created with this owner key, or null (Section 3.6)."
  documentByOwnerKey(ownerKey: String!): Document
}

type MutationRoot {
  createDocument(input: CreateDocumentInput!): CreateDocumentResult!
  push(id: ID!, input: PushInput!): PushResult!
  pull(id: ID!, input: PullInput!): PullResult!
  "Delete a document for good. Needs its owner key (Section 3.6)."
  deleteDocument(id: ID!, ownerKey: String!): DeleteDocumentResult!
}

"""
What a server supports. Clients hide what isn't there.
"""
type ServerCapabilities {
  """
  The names of the features that this server has. Clients can ask any server for this
  list, whereas asking for a field that a server doesn't know makes the whole query fail.
  """
  features: [String!]!
}

type Document {
  id: ID!
  head: String!
  revisionCount: Int!
}

type DocumentSyncState {
  docId: ID!
  head: String
  "Digest over the synced state of comments and suggestions (Section 4.4)."
  commentsDigest: String!
  updatedAt: String
}

input CreateDocumentInput {
  initialHead: String!
  objects: [RevisionObjectInput!]!
  comments: [JSON!]
  suggestions: [JSON!]
  assetBlobs: [AssetBlobInput!]
  "Contributor records (spec §5.1.2): at least those the comments and suggestions refer to."
  contributors: [JSON!]
  "A secret that the client made, to delete the document with later (Section 3.6)."
  ownerKey: String
}

input PushInput {
  newHead: String!
  objects: [RevisionObjectInput!]!
  comments: [JSON!]
  suggestions: [JSON!]
  assetBlobs: [AssetBlobInput!]
  "Contributor records (spec §5.1.2): at least those the comments and suggestions refer to."
  contributors: [JSON!]
  "The document's file name. A server MAY ignore it."
  filename: String
}

input PullInput {
  "The client's HEAD, or an empty string if it has none."
  clientHead: String!
  have: [String!]
  haveAssetHashes: [String!]
  "When given, assetBlobs includes only these hashes, within assetsScope."
  wantAssetHashes: [String!]
  "Asset transfer scope: \"all\" (default), \"recent:<N>\", or \"head\" (spec §23.5)."
  assetsScope: String
}

input RevisionObjectInput {
  "The revision in verso's text storage format."
  revisionData: String!
  "Base64-encoded content blob."
  contentBlob: String!
}

input AssetBlobInput {
  "Lowercase hex SHA256 of the asset's contents."
  hash: String!
  size: Int!
  "Base64-encoded asset bytes."
  content: String!
}

type CreateDocumentResult {
  id: ID!
  head: String!
}

type DeleteDocumentResult {
  id: ID!
}

type PushResult {
  head: String!
  revisionCount: Int!
}

type PullResult {
  head: String!
  objects: [RevisionObjectOutput!]!
  comments: [JSON!]!
  suggestions: [JSON!]!
  contributors: [JSON!]!
  assetBlobs: [AssetBlobOutput!]!
}

type RevisionObjectOutput {
  revisionData: String!
  contentBlob: String!
}

type AssetBlobOutput {
  hash: String!
  size: Int!
  content: String!
}
```

`haveAssetHashes` on `PullInput` lists asset blob hashes the client already holds, so the server's `PullResult.assetBlobs` omits them. `wantAssetHashes` limits `assetBlobs` to the listed hashes (Section 5.2). There is no equivalent field on `PushInput`: `push` has no result-side `assetBlobs` for a server to trim, and v1.0 defines no query the client could use beforehand to learn which hashes the server already has, so a client-declared "what I have" on push would have no consumer. A pushing client MUST send `assetBlobs` for every new or changed asset referenced by the pushed revisions, except blobs it knows the server holds (see "push" below); the server MUST deduplicate by hash on receipt (an already-known hash is a no-op, not an error) rather than relying on the client to have skipped it. `assetBlobs` carries the binary content itself; the server MUST NOT merge asset blobs by path or by timestamp — blobs are immutable and content-addressed, so a hash either is or is not already present.

A document made with `createDocument` always has a head. If a server also has documents with no revisions, their `head` MUST be an empty string in `document` and `pull`, and `null` in `documentSyncStates`. The daemon's background sync supports such documents; `verso pull` does not.

The sync protocol has no subscriptions. They are reserved for the document API (a draft, in `spec/api/`), and for future live editing sessions (Section 7).

### createDocument

Create a new shared document on the server. Used by `verso share` on first push.

```graphql
mutation CreateDocument($input: CreateDocumentInput!) {
  createDocument(input: $input) {
    id
    head
  }
}
```

The `initialHead` MUST reference a revision present in the provided `objects` array. Objects carry no separate ID: the server computes each `rev_id` from the text storage format, and `initialHead` MUST match one of them. It MUST validate each `contentBlob` as for `push`, rejecting the request before assigning a document ID if any check fails. If any object in `objects` has a non-empty asset list, `assetBlobs` MUST include every blob those lists reference, except any the client knows the server holds; the server MUST verify each blob's SHA256 against its declared `hash` (Section 5.3) and reject the request — before assigning a document ID — if it neither receives nor holds a required blob (see "push" for what counts as held), or if one fails verification. This mirrors push's validation (see "push" below) so a document can never be created with a head whose required asset blobs were never uploaded. The server assigns a new document ID, which MUST be valid (Section 3.1), and returns it. A client MUST reject an invalid one.

The returned `head` MUST be the document's head once the request is stored, so it equals `initialHead`. A client SHOULD check that, and report a failure if `head` is missing or different. The document exists by then, so the client MUST still save its `doc_id` as below, and not send `createDocument` again.

With an `ownerKey`, only whoever has that key can delete the document. Section 3.6 says when a client may send one, and how it finds the document if the reply is lost. If the key is in use, the request MUST fail with `OWNER_KEY_IN_USE`, and if it doesn't have the form given there, with `OWNER_KEY_REJECTED`.

Comments, suggestions, and contributors in the input are validated as for `push`: the server MUST apply the same comment and suggestion validation, including the contributor-registration rules (spec §4.2 and §4.3).

The client MUST save the server URL and returned `doc_id` in the `[remotes]` section of `.verso.<stem>/config.toml`.

### capabilities

What the server supports beyond what every server has, as a list of names.

```graphql
query GetFeatures {
  capabilities {
    features
  }
}
```

The only name in this protocol is `ownerKeys` (Section 3.6). The document API (`spec/api/`) has more, and clients MUST ignore names they don't know. A server without any of them MAY leave out `capabilities`, as servers from before it do.

### document (query)

Returns document metadata and current head. This serves as the equivalent of an info endpoint.

```graphql
query GetDocument($id: ID!) {
  document(id: $id) {
    id
    head
    revisionCount
  }
}
```

Returns `null` if the document never existed. If it was deleted, the query MUST fail with `DOCUMENT_DELETED` (Section 3.6).

### documentSyncStates (query)

Returns the head and comments digest of several documents in one request, so a client can find the documents that need a sync without pulling each one. It is read-only.

```graphql
query GetSyncStates($ids: [ID!]!) {
  documentSyncStates(ids: $ids) {
    docId
    head
    commentsDigest
    updatedAt
  }
}
```

- The result has one entry per distinct ID that names a document, in the order requested. The server MUST leave out IDs that do not exist, were deleted or are malformed, rather than fail the request. Clients MUST match entries by `docId`, not by position.
- If reading a document from storage fails while the server answers the request, it MUST return a GraphQL error rather than leave that document out.
- A document needs a sync when `head` differs from the client's head or `commentsDigest` differs from the digest the client computes over its own records (Section 4.4).
- `updatedAt` is the latest timestamp recorded on the head revision or on any comment or suggestion, or `null` if there is none. It comes from client clocks and is informational: clients MUST NOT use it to decide whether a document changed.
- The server MAY limit the number of IDs per GraphQL request, adding up the distinct IDs of each `documentSyncStates` field in it. A request over the limit MUST fail with a GraphQL error whose `extensions.code` is `TOO_MANY_IDS` and whose `extensions.limit` is the limit. The limit SHOULD be at least 100.

### documentByOwnerKey (query)

Finds the document that was created with an owner key (Section 3.6), for a client that never got the reply to its `createDocument`.

```graphql
query GetDocumentByOwnerKey($ownerKey: String!) {
  documentByOwnerKey(ownerKey: $ownerKey) {
    id
    head
  }
}
```

Returns `null` if no document was created with the key. If the document was deleted, it MUST fail with `DOCUMENT_DELETED`. If the key doesn't have the form that Section 3.6 gives, it MUST fail with `OWNER_KEY_REJECTED`: `null` would mean that the client can create a document with it.

### deleteDocument

Deletes a document from the server for good.

```graphql
mutation DeleteDocument($id: ID!, $ownerKey: String!) {
  deleteDocument(id: $id, ownerKey: $ownerKey) {
    id
  }
}
```

The server MUST check these in this order. If one fails, the request changes nothing:

1. If `ownerKey` doesn't have the form that Section 3.6 gives, the request MUST fail with `OWNER_KEY_REJECTED`, whether or not there is such a document.
2. If the document was already deleted, the request MUST fail with `DOCUMENT_DELETED`, whichever key it has. So a client that never got the reply can send the request again, and take this error to mean that the document is gone.
3. If the document never existed, the request MUST fail with an error that has neither of these codes, whichever key it has.
4. If `ownerKey` isn't the key the document was created with, or the document has no key, the request MUST fail with `OWNER_KEY_REJECTED`.

In addition:

- A server MAY limit how often a client can try, and check that at any point. A request that fails with `RATE_LIMITED` MUST have deleted nothing.
- The result means that the document is deleted: from then on, the rules for deleted documents in Section 3.6 apply.

### push

Push new revisions to the server. Only valid if `newHead` is the server's current head or descends from it (fast-forward).

```graphql
mutation Push($id: ID!, $input: PushInput!) {
  push(id: $id, input: $input) {
    head
    revisionCount
  }
}
```

The returned `head` MUST be the document's head once this push is stored, so it equals `newHead`, even if another push has moved the head by the time the server answers. A client SHOULD check that, and report a failed push if `head` is missing or different. The push may then have been stored or not, as after a lost response (below).

The server computes the `rev_id` of each revision object. `newHead` MUST match one of them or a revision the server already has. If it does, but is neither the server's current head nor a descendant of it, the server MUST reject the push as not a fast-forward, with a GraphQL error whose `extensions.code` is `CONFLICT` (Section 3.4). A server MUST NOT use `CONFLICT` for any other error on `push`, such as a `newHead` that matches no revision. The message is for people, and clients MUST NOT depend on its wording, except that a client MAY recognize an error without a code by its text, for servers written before the code was specified.

A server that rejects a push, for any reason, MUST NOT change the document: it MUST NOT store any of the push's revisions, comments, suggestions or contributors, or change the head or the file name. Only asset blobs can be left over. A server can have stored a blob before it learns that it has to reject the push, for example because another push arrived at the same moment, or filled up the document. As long as no revision refers to the blob, the server MAY keep it, and MAY delete it at any time. Such a blob is not part of the document: the server MUST NOT return or serve it through the document, or count it towards a limit on the document. It doesn't count as a blob that the server holds when a later push leaves it out (see below), so a push that needs it has to include it.

A client therefore has to assume that nothing from a rejected push has arrived, not even its asset blobs. After a `CONFLICT`, it pulls, merges if the histories diverged, and pushes again, with everything that the server still lacks.

The rule is for one `push`. If a GraphQL request has several `push` fields, some can succeed and others be rejected. A comment or suggestion that loses to the stored one (Section 4.2) was merged, not rejected.

**Large pushes.** Re-anchoring on a push (Section 2.2) takes work that grows with the number of revisions times the number of open comments and suggestions, and one that is new to the server can be for a revision long before the push. A server MAY reject a push that would take more than it allows for one request, with the code `PUSH_TOO_LARGE` (Section 3.4). It MUST then reject the whole push, as above, and MUST NOT leave out revisions when it re-anchors. It SHOULD NOT use this code for a push that has at most one new revision, and no comments or suggestions that are new to it, since a client can't make that any smaller.

After a `PUSH_TOO_LARGE`, a client MAY send the same in several pushes, one after another:

- **Fewer revisions.** `newHead` can be any revision between the server's head and the client's HEAD, if it descends from the server's head. Its objects are those of the revisions that it descends from and that the server lacks.
- **Fewer comments and suggestions.** They can be spread over several pushes, also with the same `newHead`. One that is for an earlier revision takes less work if it comes with the first push that has that revision.

The result is the same as for a single push, except where a merge on the way makes a difference (spec §14.10). The reference CLI doesn't do this: it sends everything that the server lacks in one push, and shows the server's message if that is rejected.

A storage or internal failure is not a rejection, and neither is a lost response. The push may then have been stored in full, but MUST NOT be stored in part, except that asset blobs can be left over as above. The client MUST check the server's state, for example by pulling, before it assumes that the push was stored, or that it wasn't. An error with the code `DOCUMENT_FULL`, `STORAGE_FULL`, `RATE_LIMITED`, `PUSH_TOO_LARGE`, `CONFLICT` or `DOCUMENT_DELETED` always means a rejection (Section 3.4), so a server can't use one if it may have stored the push. Any other error can mean either. Sending the same push again, as Section 3.3 allows after some failures, assumes neither. The answer is only about that attempt: if it is rejected, the earlier one may still have been stored.

If `newHead` equals the current head, `objects` MAY be empty, and the server MUST still merge the comments, suggestions and contributors. This is how a client sends new comments without a new revision. A revision the server already has MUST be accepted and changes nothing.

If the document does not exist, `push` and `pull` MUST return a GraphQL error. A development server that keeps documents only in memory MAY create the document on `push` instead, but not one that was deleted: for those, both MUST fail with `DOCUMENT_DELETED` (Section 3.6).

For each object, the server MUST verify that the SHA256 of the decoded `contentBlob` matches the revision's `content_hash`, and that the decoded content is in canonical form: applying the canonicalization of spec §3 to it MUST return the same bytes. If either check fails for any object, the server MUST reject the whole `push` or `createDocument`. It MUST then store nothing from a `createDocument`, and nothing from a `push` except leftover asset blobs as above. A matching hash does not imply canonical content, and merges are only guaranteed to be byte-identical across implementations on canonical input (spec §8.4). The error for non-canonical content SHOULD name the revision. This requirement applies to content received on `push` and `createDocument`; content a server stored before enforcing it MAY still be returned by `pull`.

> **Unicode versions:** spec §3.7 requires NFC but does not fix a Unicode version. A server whose normalization data is newer than the client's may normalize newly encoded characters differently, and so reject content the client considers canonical. This affects only content containing characters that the client's Unicode version does not define.

For every asset entry newly introduced by the pushed revisions, `assetBlobs` MUST include the corresponding blob; the server MUST verify each blob's SHA256 against its declared `hash` and reject the push if any required blob is missing or fails verification (Section 5.3). A blob whose hash the server already holds MAY be omitted by the client and MUST be treated as a no-op by the server if sent again. The server MUST check an omitted blob against the ones it holds. A blob counts as one that the server holds only if a revision of a document that exists refers to it. One that is left over from a rejected push, or that only deleted documents use and that waits for its deletion (Section 3.6), doesn't: a `push` or `createDocument` that needs it and leaves it out MUST be rejected. Otherwise anyone who knows its hash could get the blob through a new document. It MAY reject a blob that no revision in the request references.

Comments and suggestions are JSON values matching the schemas defined in spec §4.2 and §4.3. The server MUST merge them into its stored set as defined in Section 4.2, and the request's `contributors` as defined in Section 4.5. It MUST merge the `contributors` before checking that comments and suggestions name known ones.

### pull

Pull revisions the client does not have.

```graphql
mutation Pull($id: ID!, $input: PullInput!) {
  pull(id: $id, input: $input) {
    head
    objects {
      revisionData
      contentBlob
    }
    comments
    suggestions
    contributors
    assetBlobs {
      hash
      size
      content
    }
  }
}
```

The `have` array SHOULD contain all known revision IDs. The server returns all revisions reachable from its head that are not in the `have` set. `clientHead` is informational: it is empty when the client has no HEAD, and a server MUST NOT reject that. `contributors` MUST include every contributor that the returned comments and suggestions name, except reserved ones (spec §5.5); the CLI fails the pull if one is missing. It SHOULD include every record the server has (Section 4.5). Clients MUST validate each received revision by recomputing its `rev_id`.

`assetsScope` selects which asset blobs `assetBlobs` includes, using the transfer scopes of spec §23.5: `"all"` (default, or if omitted) returns every blob referenced by any revision reachable from the server's head, whether or not that revision is in `have`, that is not already listed in `haveAssetHashes`; `"recent:<N>"` and `"head"` narrow that set as spec §23.5 defines for those modes. `haveAssetHashes` applies within whatever scope `assetsScope` selects — it never causes the server to return blobs outside that scope. Clients MUST verify each received blob's SHA256 against its declared `hash` before writing it to the local cache (Section 5.3).

## 3.3 Transport Requirements

1. HTTPS MUST be used for the built-in default server and for any URL the implementation did not get from the user. Implementations MAY accept an `http://` URL the user gives explicitly (for example, a local development server). Implementations MUST NOT fall back to plaintext HTTP on their own.
2. Implementations SHOULD support HTTP/2.
3. All GraphQL operations MUST be sent as HTTP POST requests with `Content-Type: application/json`. The request body MUST be a JSON object with `query` (string) and optionally `variables` (object) fields.
4. A server MUST NOT compress a response unless the request's `Accept-Encoding` allows it. A client MUST NOT compress a request unless it knows the server accepts that. The CLI uses no compression.
5. Implementations SHOULD set timeouts. The CLI gives up after 15 seconds without a connection, or 120 seconds without receiving any data.
6. Clients MAY retry transient failures (5xx, timeouts), but not `createDocument` without an owner key, which could create the document twice. With one, a client asks for the document first (Section 3.6). The CLI does not retry them.
7. GraphQL errors (non-2xx status or `errors` array in response) MUST be surfaced to the user, except a `PULL_TOO_LARGE` error that the client recovers from by pulling in batches (Section 5.2). For push rejections, the code `CONFLICT` tells a push that is not a fast-forward from other failures (Section 3.2). A server SHOULD return errors that carry a code (Section 3.4), and push rejections, with HTTP 200: for any other status the CLI shows the status and raw body, and acts on neither the code nor the message, except as Section 3.4 says for status 400.
8. A server SHOULD NOT redirect requests to `/graphql`.

## 3.4 Error Codes

A GraphQL error can carry a code in `extensions.code`, so that a client can act on it without parsing the message. This table lists every code in the protocol. An extra field is next to the code, in `extensions`.

| Code | Meaning | Extra field | Retry? |
|---|---|---|---|
| `DOCUMENT_FULL` | The write would take this document past a limit | | No |
| `STORAGE_FULL` | The server is out of storage and accepts no writes | | Not automatically |
| `RATE_LIMITED` | Too many requests | `retryAfter`, in whole seconds | After `retryAfter` |
| `PULL_TOO_LARGE` | The asset blobs a pull selects exceed the server's cap (Section 5.2) | `limit`, in bytes | In batches |
| `PUSH_TOO_LARGE` | Re-anchoring for this push would take more work than the server allows (Section 3.2) | | In smaller pushes |
| `CONFLICT` | The push is not a fast-forward (Section 3.2) | | After pulling, and merging if diverged |
| `DOCUMENT_DELETED` | The document was deleted from the server, and stays deleted (Section 3.6) | | No |
| `OWNER_KEY_REJECTED` | The owner key isn't the document's, the document has none, or the key is malformed (Section 3.2) | | No |
| `OWNER_KEY_IN_USE` | A document was already created with the owner key (Section 3.6) | | After asking `documentByOwnerKey` |
| `TOO_MANY_IDS` | The request has too many `documentSyncStates` IDs (Section 3.2) | `limit`, a number of IDs | With fewer IDs |

```json
{
  "data": null,
  "errors": [{
    "message": "Too many requests from your address. Try again in 20 minutes.",
    "extensions": { "code": "RATE_LIMITED", "retryAfter": 1200 }
  }]
}
```

1. Limits are optional. A server that enforces one of these SHOULD use its code. For `PULL_TOO_LARGE`, `TOO_MANY_IDS` and `PUSH_TOO_LARGE`, Sections 5.2 and 3.2 require it. `CONFLICT` is not a limit, and Section 3.2 requires it. Neither are the codes for deleted documents and owner keys, which Section 3.6 requires. A `RATE_LIMITED` error SHOULD carry `retryAfter`; without it, the client chooses how long to wait.
2. When a server rejects a `push` or `createDocument` with a code from this table, it MUST store nothing from that mutation. The only exception is for `push`: Section 3.2 allows leftover asset blobs that are not part of the document. A `deleteDocument` that fails with one, other than `DOCUMENT_DELETED`, MUST have deleted nothing.
3. The message of a `DOCUMENT_FULL`, `STORAGE_FULL`, `RATE_LIMITED` or `PUSH_TOO_LARGE` error SHOULD tell the user what to do next, since `verso push`, `verso pull` and `verso share` show it unchanged. It SHOULD be short: the daemon shows errors on one line, cut to 500 characters, and puts `push failed: ` before the message when a push fails.
4. The message of an error with a code from this table SHOULD NOT contain `documentSyncStates` or `capabilities`. A client can take an error that names `capabilities` to mean that the server has no owner keys (Section 3.6). The daemon takes any error that names `documentSyncStates` to mean that the server doesn't have that query (see "What a server needs" in Known gaps), and then asks for each recently used document in full.
5. Errors with a code SHOULD be returned as HTTP 200 with an `errors` array. The CLI reads codes only from successful responses (Section 3.3), except for `DOCUMENT_DELETED`, `OWNER_KEY_REJECTED` and `OWNER_KEY_IN_USE`: a server MUST return these with HTTP status 200 or 400, and a client MUST act on them with either.
6. Clients MUST treat an error with an unknown code as an ordinary error, like one without a code.

The "Retry?" column says when sending the request again can help. The CLI does not read `retryAfter`. Its commands do not retry `DOCUMENT_FULL`, `STORAGE_FULL`, `RATE_LIMITED`, `PUSH_TOO_LARGE` or `CONFLICT`; for `CONFLICT`, `verso push` prints the steps to recover. After a `CONFLICT`, a background sync (the daemon or `verso serve --sync`) starts over at once, up to twice (Section 2.2). Otherwise the daemon tries a failed sync again at growing intervals, whatever the code (CLI Reference, `verso daemon`), and repeats a failed `documentSyncStates` query at its usual interval.

## 3.5 Document Links

A document's link (its share link) is made from the remote's `url`, without a slash at the end, and its `doc_id`:

```
{url}/d/{doc_id}
{url}/d/{doc_id}/{name}
```

`{name}` only makes the link readable. The CLI puts the document's file name there, without `.md` and percent-encoded as a single path segment. Clients build these links themselves; no response contains one.

Such a link means the document's latest revision: the one that is the server's head when the link is opened. Either form can name one exact revision instead, with `rev` in the query:

```
{url}/d/{doc_id}?rev=<rev_id>
{url}/d/{doc_id}/{name}?rev=<rev_id>
```

"Revision links" below has the rules for these.

**Servers.**

- A server that has web pages for documents SHOULD answer `GET {url}/d/{doc_id}` with the document's page or a redirect to it. A server whose pages are elsewhere needs only this redirect for the links clients print to work.
- It SHOULD answer `GET {url}/d/{doc_id}/{name}` the same way, whatever `{name}` is. The name can be out of date, so a server MUST NOT use it to choose the document.
- It MAY serve the document's assets at longer paths under `{url}/d/{doc_id}/`, such as `{url}/d/{doc_id}/assets/diagram.png` (Section 5.6), which can name a revision too. These can't be confused with `{name}`, because an asset's path starts with its directory.
- Where its pages offer a link to copy, that link SHOULD have one of the two forms above, with or without `rev`, because clients can't read a `doc_id` from any other.
- A server without web pages for documents still conforms to this protocol. Documents sync as usual, but the links that clients print for them don't open.

**Clients.** A client that accepts a link to say which document it means, as `verso push`, `verso pull` and `verso remote add` do, reads `url` and `doc_id` from the end of its path, as the CLI Reference describes under `verso remote add`. It MUST reject a link whose `doc_id` is not valid (Section 3.1), and MUST NOT decode or repair it. It sends its requests to `{url}/graphql` and doesn't need to fetch the link itself. These rules don't apply where a link only names a server, as in `verso share <stem>.md <url>`, which ignores the link's path (CLI Reference, Section 9).

**Revision links.**

- Only the query parameter `rev` names a revision. Nothing in the fragment does, as fragments are for places in the document, such as headings.
- Software that makes such a link MUST write the full `rev_id`, in lowercase as everywhere. Software that reads one MUST also accept a prefix of at least 8 characters, if it matches exactly one revision of the document. A prefix that matches more than one is an error.
- If the named revision can't be given, the answer MUST be an error, and MUST NOT be the latest revision, or any other, in its place. This is so if `rev` is invalid (too short, too long, or not lowercase hexadecimal), empty or there more than once, and if the revision is unknown, was never pushed, or is not available for another reason. An error MAY offer a link to the latest revision.
- These rules hold for every form in which a server answers a document's address: a web page, and Markdown or JSON if it has those. An error in place of Markdown or JSON MUST have an HTTP error status, so that it isn't taken for the document. A redirect to the document's page MUST keep the revision.
- A link grants no access. A server applies the same rules as for reading that revision in any other way, and MAY refuse.
- A client that uses a link only to say which document it means, as `verso push` and `verso pull` do, MAY ignore `rev`. A client that opens the document itself through the link MUST NOT ignore it. If it can only work on the latest revision it has, as `verso mcp` does, it MUST fail unless that is the named one.
- Software that doesn't know `rev` ignores it and shows the latest revision, without saying so. A client that needs the exact revision MUST NOT take an answer for it unless the answer says which revision it is, or the client can check that itself, for example with revisions from `pull`.

## 3.6 Owner Keys

An **owner key** is a secret that only whoever shared a document has. It proves that they shared it, which nothing else does: anyone can write any name on a revision, and anyone with the link can read and edit. With the key they can delete the document. A server that has accounts MAY later also let them claim the document with it.

The key changes nothing about who can read or edit. The operations for it are in Section 3.2.

**What a server supports.** Owner keys are optional, for servers and clients.

- A server that has them MUST list `ownerKeys` in `capabilities.features`. It MUST then have the input field `ownerKey` of `createDocument`, `documentByOwnerKey` and `deleteDocument`, and follow this section. A server without them MAY leave out all three.
- A client MUST ask for `capabilities.features` before it sends a key, in any operation, and MUST NOT send one to a server that doesn't list `ownerKeys`. Such a server would refuse the whole request, and could repeat the key in its error message or log.
- A server doesn't have owner keys if `features` doesn't list them, if `capabilities` is missing from the response, or if the response has HTTP status 200 or 400 and a GraphQL error whose `message` names `capabilities` and that has no code from Section 3.4, as an older server's does. If an error has a `path`, the server knows the field and failed to answer, so that doesn't count. Neither does a `capabilities` or `features` that is `null` or malformed. The client can then share without a key, and SHOULD say that the document can't be deleted with one. After any other failure, such as an error page of a proxy that repeats the request, the client doesn't know. It MUST NOT share without a key then, unless the user agrees.
- `createDocument` without a key works as before, so older clients can share on a server with owner keys. The document then has no key and can't get one later. In particular, a server MUST NOT give a key to, or accept one from, somebody because they have the link. The same goes for documents from before the server had owner keys.

**The key.** `verso_owner_` followed by 64 lowercase hexadecimal digits, which are 32 bytes from a cryptographically secure random number generator. A server MUST reject a key of another form with `OWNER_KEY_REJECTED`, in each of the three operations (Section 3.2), before it looks for a document. The client MUST make a new key for each document it creates, so that a server learns only the keys of its own documents.

**In the client.**

1. The client makes the key, and MUST save it before it sends it, together with the server's URL and the `initialHead`. If it can't save the key, it MUST NOT send it, and MUST tell the user.
2. Once it has the reply, it saves the returned `id` with the key. From then on the key is found by server and document ID, never by the path of a file.
3. If the reply is lost, the key stays saved without an ID. Before the client creates a document on that server again, it looks for such keys that it saved for the same local copy, and whose `initialHead` is that copy's `HEAD` or an ancestor of it, and asks `documentByOwnerKey` for each. If there is a document, that is the one: the client uses its `id` as if the reply had arrived. If there is none, the client sends `createDocument` with the same key. The server takes a key only once, so this can't make a second document, even if the first request is still on its way. If the answer is `DOCUMENT_DELETED`, the earlier request had arrived and its document was deleted since: the key can't be used again, so the client notes that with the key, makes a new one, and SHOULD tell the user. The history alone doesn't say which copy was shared: a client MUST NOT use the key for another copy, whose changes would then appear under the first one's link. So it saves something with the key that tells the copies on its computer apart, also when one is moved to where another was. If it can't tell, it makes a new key. It SHOULD then ask `documentByOwnerKey` for the other copy's key too, and show the user that document's link and how to delete it, as nothing else can tell them.
   When a `createDocument` with a key fails and the server may have stored the document, the client SHOULD say so, and how to find or delete it.
4. Keys MUST be kept in files that only the user can read (`0600`), outside the `.verso.<stem>/` directory. A client MUST NOT put a key in a document, a bundle, a URL, a log or an error message. Errors from the server can repeat the request, so the client MUST remove the key from them.
5. A key MUST only be sent to the server it was made for, and in the body of a request. The client MUST parse the URL in the same way to look up the key, to show the user the server, and to send the request: `https://a\@b` can be read as either server, and can come from a document's config that somebody else wrote. The client MUST NOT follow a redirect with it, or when it asks for `capabilities.features` to decide whether to send one. Over `http` to a host that isn't loopback, anyone on the way can read the key, or take `ownerKeys` out of the answer. A client SHOULD warn the user before it sends either request there.
6. After the document is deleted, the client SHOULD keep the key and note the deletion with it. If the server is wrong about that, or loses its memory of it, the key is still the only way to delete the document.

**In the server.**

1. It MUST store only a cryptographic hash of the key, such as SHA-256, and MUST NOT return the key or the hash in any response. A fast hash without a salt is enough, as the key is random and long. It SHOULD compare hashes in constant time.
2. It MUST NOT log a key or put one in an error message. This includes logs of whole requests, and the messages of a GraphQL library, which can repeat the variables.
3. No two documents can have the same key. A `createDocument` with one that is in use, or was used by a document that has been deleted, MUST fail with `OWNER_KEY_IN_USE`. It MUST check that in one step with creating the document, and MUST store the document and the hash of its key together or not at all. So after `OWNER_KEY_IN_USE`, `documentByOwnerKey` MUST return the document or fail with `DOCUMENT_DELETED`, never return `null`: a client that got `null` would try the same key forever.
4. `documentByOwnerKey` returns the document's ID, and whoever has the ID can read and edit the document. So a leaked key gives away the document too, not only the right to delete it.

**Deleted documents.** These rules hold however a document was deleted, also on a server without owner keys.

1. Once a document is deleted, the server MUST NOT give out any of it: not through the operations in Section 3.2, its links (Section 3.5), its assets (Section 5.6), or an open WebSocket. It MUST delete the revisions, comments, suggestions and contributors. It MUST also delete the asset blobs that no other document uses, but MAY do that later, within a time that it tells its users. Until then, it MUST NOT return or serve such a blob through the deleted document, and MUST NOT count it as one that it holds when a request leaves it out (Section 3.2). Backups MAY keep all of these for a limited time. Before the server deletes an asset blob, it MUST make sure that no `push` or `createDocument` that is under way relies on the blob being there. Otherwise another document could lose an image.
2. It MUST remember that the document was deleted, by keeping its ID, and the hash of its key if it had one. It MUST NOT use the ID again. A restore from a backup MUST NOT bring a deleted document back, so the server has to keep the list of deleted documents apart from the backup, or apply it again after the restore. The server MUST record the deletion first, in one step, before it removes any content and before it answers `deleteDocument`. From then on the document counts as deleted, and the server MUST finish removing the content by itself, also after a crash or a restart. Only the asset blobs that rule 1 lets it delete later MAY wait for a cleanup that its operator runs. The operator MUST run it within the time that the server tells its users. No client will ask again, as `DOCUMENT_DELETED` tells it that the document is gone. A development server that keeps documents only in memory MAY forget them, and which were deleted, when it stops.
3. `document`, `push`, `pull` and `deleteDocument` for its ID, and `documentByOwnerKey` for its key, MUST fail with `DOCUMENT_DELETED`. Only a malformed owner key comes first (Section 3.2). For an ID that never existed they MUST NOT, so a client can tell the two apart. `documentSyncStates` leaves out both, and a client learns the reason from a `pull`.
4. So a push from an old copy MUST NOT bring the document back. That also holds for a push that arrives while the document is being deleted: the server does one after the other, and a push that comes second fails with `DOCUMENT_DELETED`.
5. The document's page SHOULD answer with HTTP status 410.

**When a client gets `DOCUMENT_DELETED`** for a document it has a copy of, it MUST keep the copy and its history, and MUST tell the user why it no longer syncs. A background sync MUST stop, and not try again by itself. The client MUST NOT create the document again unless the user asks for that.

Deleting a document doesn't reach copies that others have pulled. A client SHOULD say so before it deletes one.

**Losing a key.** Nobody can recover a lost key, not even the server, as it has only the hash. The CLI Reference describes how to move keys to another computer (`verso unshare`).

---

# 4. Comment Synchronization

## 4.1 Record-Level Merge

Sync uses **last-writer-wins (LWW)** per record, keyed by `last_modified`. One version of a comment or suggestion wins as a whole; its fields are never combined with those of the losing version.

| Field | Strategy |
|-------|----------|
| `status`, `last_modified` | Taken from the winning record. |
| `resolved_at`, `resolved_by`, `deleted_at` (comments) | Taken from the winning record. |
| `applied_at`, `applied_in_rev`, `accepted_by`, `rejected_by`, `rejection_reason` (suggestions) | Taken from the winning record. |
| `body`, `replacement`, and the other fields set at creation | Immutable after creation. Edits to a comment are expressed as reply comments. |
| `anchor` | Local to each replica. Sent with a new record as its starting point, then re-computed by re-anchoring it up to local HEAD (spec §14.10). Never overwritten by a merge. |

The fields in the first three rows are the **mutable synced fields**.

## 4.2 Sync Operations

Pull and push MUST apply the same rules:

1. **New objects:** If an ID from the incoming records is not present, add the record.
2. **Updated objects:** If the ID is present, the incoming record wins if:
   - its `last_modified` is a later instant than the existing record's, or
   - both are the same instant and its canonical synced JSON (Section 4.4) is greater, comparing UTF-8 bytes.

   Timestamps MUST be compared as parsed instants, not as strings: `2026-01-01T00:00:00Z` and `2026-01-01T00:00:00.000Z` are equal. A timestamp parses only if it matches the `date-time` rule of [RFC 3339 §5.6](https://www.rfc-editor.org/rfc/rfc3339#section-5.6) and names a valid date and time; a space in place of `T` does not match. Fractional digits after the ninth are ignored. Second `60` is valid in any minute and falls after second `59` and before the next minute. A `last_modified` that is missing or does not parse is earlier than any that does; two of them compare by the bytes of the original strings (a missing one as the empty string), then by canonical synced JSON.

   When the incoming record wins, the replica MUST copy only the mutable synced fields onto its existing record, treating a missing field as `null`. It MUST keep its own `anchor` and any state derived from it. When the incoming record does not win, the existing record is unchanged.

   An incoming record whose `type` differs from that of the existing record with the same ID is malformed and MUST NOT replace it. A missing `type` counts as `"comment"`. An ID MUST NOT be used by both a comment and a suggestion: the server MUST reject a `push` or `createDocument` that would add such a pair.

   Some JSON libraries give a special meaning to an object key of their own, so a record holding that key may not parse again once stored. An implementation MAY refuse a comment, suggestion or contributor record that contains such a key at any depth, or a bundle holding one, and SHOULD name the key in the error. The reference implementation refuses `$serde_json::private::RawValue`. If its JSON library has already replaced the object holding the key with other JSON, it checks the result instead.

   JSON libraries also limit how deeply they read nested values. An implementation MAY refuse a record nested more than 100 levels deep, counting the record itself as the first.
3. **Deleted objects:** Tombstone with `"status": "deleted"` and `deleted_at`. Tombstones MUST be retained for at least 90 days.

## 4.3 Sync Order

Sync MUST proceed in this order:

1. Push/pull revision objects first.
2. Transfer asset blobs the receiver does not already have (Section 5).
3. Sync comments and suggestions.
4. Re-anchor comments and suggestions to local HEAD when required by Section 2.2, through the revisions on the way (spec §14.10).

This ordering is REQUIRED. Implementations MUST NOT interleave revision sync with comment sync.

## 4.4 Comments Digest

The comments digest tells replicas whether their comments and suggestions are in the same synced state. Replicas whose records match have the same digest even when their anchors differ.

The **canonical synced JSON** of a record is a JSON object with exactly these keys, in this order:

```
{"id":...,"type":"comment","status":...,"last_modified":...,"resolved_at":...,"resolved_by":...,"deleted_at":...}
{"id":...,"type":"suggestion","status":...,"last_modified":...,"applied_at":...,"applied_in_rev":...,"accepted_by":...,"rejected_by":...,"rejection_reason":...}
```

1. The first form is for comments and the second for suggestions. A record whose `type` is not `"suggestion"` uses the first form.
2. The JSON has no whitespace between tokens. A field missing from the record is written as `null`. Values are written as stored; timestamps are not reformatted.
3. In strings, `"` and `\` are escaped as `\"` and `\\`. U+0008, U+0009, U+000A, U+000C, and U+000D are escaped as `\b`, `\t`, `\n`, `\f`, and `\r`. Other characters below U+0020 are escaped as `\u00xx` with lowercase hex digits. All other characters are literal UTF-8.

To compute the digest:

1. Take the current record for each ID, comments and suggestions together. Leave out records with no `id`.
2. Sort by `id` in ascending byte order.
3. Write each record's canonical synced JSON followed by one `\n` (U+000A). With no records, the result is the empty string.
4. The digest is the lowercase hex SHA-256 of those UTF-8 bytes.

`anchor`, `anchor_state`, `contributor_name`, and `contributor_email` are left out because they are local or display-only. The fields set at creation are left out because the `id` commits to them (spec §4.4).

## 4.5 Contributors

A server MUST merge the `contributors` of a `push` or `createDocument` into the document's stored records (spec §5.1.2) by `id`, one at a time in the order given:

1. **New ID:** add the record.
2. **Known ID:** the incoming record replaces the stored one, except that if the incoming record has no `agent` and the stored one does, the result keeps the stored `agent`.

Clients MUST NOT send a record whose `agent` is `null` or a string that breaks the rules of spec §5.1.2. A server MAY reject a request with such a record. If it accepts the record, it MUST treat the `agent` as absent and MUST NOT store it. Spec §5.1.4 lets an implementation keep either record; in sync, the incoming one wins.

- Contributor records have no timestamp: the last record the server receives wins. The server MUST NOT merge `name` and `email` separately.
- A stored record that the request does not include is unchanged. Clients cannot delete one.
- The server MUST reject a request with a record whose `id`, `name` or `email` is missing or not a string, or whose `agent` is present and neither a string nor `null`. The CLI fails every pull that returns such a record.
- The server MUST reject a request with a record whose `id` is not 16 lowercase hex characters (spec §5.1.1). That includes the reserved identities (spec §5.5), which are never registered. Clients MUST NOT send a record for a reserved identity.
- The server MUST NOT reject a record because its `id`, if it has that form, differs from the one computed from its `email` and `agent` (spec §5.1.1). An existing ID is used as stored.
- When the server rejects a `push` or `createDocument`, it MUST NOT store any of its contributor records. A storage or internal failure is not a rejection. After one, the records of a `push` may have been stored, but only along with everything else in it (Section 3.2).

`pull` SHOULD return every stored record, not only those that comments and suggestions name. Revisions name contributors too, and when the server's `contributors` lack a record the CLI has, its background sync pushes again, possibly on every sync.

Clients MUST also merge the records a pull returns by rules 1 and 2, except for the replica's own author, whose record keeps its local name and email (Section 2.2, rule 2, which holds for an interactive pull too).

---

# 5. Asset Synchronization

Spec §23 defines assets, their transfer scopes (spec §23.5), and how asset lists merge. This section defines how asset blobs move during sync.

## 5.1 Sync Order

Assets travel with revisions. Sync order is defined in Section 4.3: revision objects (which include asset metadata) first, then the asset blobs the receiver does not already have (Section 5.2), then comments and suggestions. A single `push` or `createDocument` request carries all of these together; the order governs how the receiver processes them.

## 5.2 Transfer Scope

By default, sync transfers **all** blobs the receiver lacks, not merely those referenced by the new head, so a recipient can check out any revision in the document's history and see its assets as they were. A client MAY narrow this with one of the transfer scopes in spec §23.5 (`all`, `recent:<N>`, `head`), sent as `assetsScope` on pull.

On pull, the protocol MUST support a `have_asset_hashes` field (`haveAssetHashes` in the GraphQL schema) listing hashes the client already holds, so the server skips blobs already present in its response; this is independent of transfer scope and applies at every scope level. Push has no equivalent negotiation in v1.0 (Section 5.5) — a pushing client sends every blob its own new/changed asset entries require, except ones it knows the server holds, and the server deduplicates by hash on receipt.

A server MAY cap the asset bytes it returns in one GraphQL request, counted as the base64-encoded length of the selected blobs. Each blob counts at least once, and once for each time the query selects its `content`. If a request contains several `pull` fields, they share the cap. When the blobs a pull selects do not fit in what is left of the cap, the server MUST fail the whole pull with a GraphQL error rather than omit blobs. The error MUST carry `extensions.code` = `"PULL_TOO_LARGE"` and the cap in bytes as `extensions.limit`, and its message SHOULD tell the client to narrow `assetsScope`. A pull that does not select `assetBlobs` is never subject to the cap.

`wantAssetHashes` limits `assetBlobs` to the listed hashes. The server returns the listed blobs that `assetsScope` selects and `haveAssetHashes` does not list, and ignores any other listed hash. If the field is omitted, every blob in scope that the client lacks is returned. A server that caps pulls MUST support it.

A client that receives `PULL_TOO_LARGE` MAY narrow `assetsScope`, or MAY fetch the same blobs over several pulls:

1. Pull without selecting `assetBlobs`, and save the revisions.
2. Apply the caller's scope to those revisions, starting from the `head` field of the result, to get the hashes and sizes of the blobs it lacks.
3. Request those blobs in batches that fit within `limit`, one pull per request, listing each batch in `wantAssetHashes` with `assetsScope` set to `"all"`.

The client has already applied the caller's scope in step 2. Using `"all"` in step 3 keeps every listed blob in scope even if the server's head moves between batches.

## 5.3 Integrity

Whichever side receives an asset blob — a server receiving `assetBlobs` on `createDocument` or `push`, or a client receiving `assetBlobs` on `pull` — MUST compute the SHA256 of the decoded bytes and reject the blob if it does not match the declared `hash`, and MUST reject the blob if the decoded byte length does not match the declared `size`. A receiver MUST NOT write a blob to its cache before this check passes. This is the sync-time analog of the checks spec §22.5 and §22.6 already require for bundles: without it, a corrupt or malicious sender could poison the content-addressed cache under a hash the receiver will later trust without re-verification.

## 5.4 API Fields

`createDocument`, push, and pull all carry a field for binary content (hash, size, base64-encoded bytes) — `createDocument` and push so the server can validate and store the blobs a new head or new revisions require, pull so the server can return them. Pull additionally has a `have_asset_hashes`-style negotiation field so the server can omit blobs the client already has, a `wantAssetHashes` field so the client can ask for specific blobs, and a transfer-scope field mapping to the scopes in spec §23.5; push and `createDocument` have no such fields, since neither response carries blobs for the client to trim, and v1.0 defines no query a client could use beforehand to learn which hashes the server already holds. See Section 3.2 for the GraphQL schema (`assetBlobs`, `haveAssetHashes`, `wantAssetHashes`, `assetsScope`).

## 5.5 Push Negotiation

A push has no way to ask which blobs the server holds. A client can leave out the blobs referenced by the server's head and its ancestors, when it has those revisions locally, as the CLI does. It re-uploads any other blob the server already holds. The server deduplicates by hash on receipt, so this costs bandwidth, not correctness. It works against any future tightening of the server's request-size limit, since a redundant `assetBlobs` payload inflates exactly the request bodies such a limit would constrain. v1.0 accepts this cost because closing it needs either a client-side "what does the server have" query before push, or a hashes-held field on `PushResult` the client can cache for next time — both are additive, backward-compatible extensions, not changes to what is specified here, so they are left to a follow-up.

## 5.6 HTTP Serving

A server MAY serve a hosted document's assets over HTTP, for web pages that show the document. The CLI does not use this, and the URL pattern is up to the server. A server that does MUST keep a document's HTML and SVG files from running script in its own origin, for example with a `Content-Security-Policy: sandbox` header. A request path is looked up in the **head revision's own asset list** to obtain a blob hash; a path absent from that list is a 404. `.` segments don't count in this (spec §23.3), as a path can be recorded with them (`assets/./diagram.png`) and browsers drop them from addresses. The server does not consult `assets_dirs` — the asset list is an exact allowlist for the revision, so a lookup miss is the whole access-control check.

An asset's address can name one revision with `rev` in its query, as a document's link does: `…/assets/diagram.png?rev=<rev_id>`. Then:

- The path is looked up in **that revision's** asset list instead, in the same way. The answer MUST be a 404 if the document has no such revision (even if another document on the server does), if the path isn't in that list, or if the server doesn't have the blob. It MUST NOT be the head revision's file, or any other, in its place.
- Before v0.1.0, paths were recorded as the text has them, without decoding percent-encoding: `assets/a%20b.png`, for a file with that very name. So if no entry has the requested path, the server MUST take an entry whose path, percent-decoded once, is the requested one, if there is one. It MUST NOT take one whose path the revision's content references as it is (spec §23.3): with `![](assets/a%2520b.png)`, the entry above is for that image.
- What Section 3.5 says about `rev` in links applies: which values are valid, that a prefix of at least 8 characters is accepted if it matches exactly one revision, and that naming a revision grants no access to it. The answer to a `rev` that is invalid, empty, ambiguous or there more than once MUST have an HTTP error status, and MUST NOT be a file.
- The file is kept from running script as above, also if the head revision no longer has it.

Software that doesn't know `rev` here ignores it and sends the head revision's file, without saying so. A client that needs the revision's own file MUST NOT take a successful answer for it, unless it knows that the server supports this, or compares the file's SHA256 with the hash in that revision's asset list.

---

# 6. Authorization

> **Not yet implemented.** The CLI sends no credentials, so a server for it has to accept requests without them. This section records the intended model and may change. It does not yet cover `createDocument`, `deleteDocument` (which needs the owner key, Section 3.6), or comments sent through `push`.

The protocol uses a minimal authorization model. The hosted service is responsible for access control.

## 6.1 Access Levels

| Level | Description |
|-------|-------------|
| **Read** | Retrieve revisions, comments, suggestions |
| **Comment** | Create/modify comments and suggestions. Implies Read. |
| **Write** | Push revisions, resolve comments, apply suggestions, open sessions. Implies Comment. |

## 6.2 Operations and Required Access

| Operation | Required Access |
|-----------|----------------|
| Pull revisions | Read |
| Push revisions | Write |
| Create/modify comments | Comment |
| Create/modify suggestions | Comment |
| Resolve comments | Write |
| Apply suggestions | Write |
| Open live session | Write |
| Join live session | Configurable (Read or Write) |
| Fetch asset blob (Section 5.6) | Read |

## 6.3 Mechanism

- Bearer tokens via `Authorization: Bearer <token>` header.
- Token format/issuance is outside scope.
- Where a server requires authorization, invalid or missing tokens MUST result in a GraphQL error (or HTTP 401 if rejected at the transport layer before reaching the GraphQL endpoint). Insufficient access MUST result in a GraphQL error describing the required access level.
- Local-only usage requires no authorization.

---

# 7. Live Editing Sessions

> **Not yet implemented.** No released server or client supports live editing sessions. This section records the intended design and may change before it is implemented.

Live editing sessions allow real-time collaborative editing via a hosted service.

## 7.1 Session Model

- Created by the hosted service (the "host").
- Starts from a base revision: `session_base = <rev_id>`.
- Has a unique `session_id` (UUID v4).
- Internal editing protocol (CRDT, OT) is NOT specified by verso.
- Produces periodic **checkpoints**: materialized revisions committed to the DAG.

## 7.2 Session Lifecycle

### Open
Host creates session, records `session_id` and `session_base`. The `session_base` MUST be an existing revision.

### Active
Participants edit collaboratively. Internal state is opaque to verso.

### Checkpoint
Host materializes current state as a new revision:

- First checkpoint: `parents = [session_base]`
- Subsequent checkpoints: `parents = [last_checkpoint]`
- All checkpoints MUST include: the revision's `session` line (spec §4.1.2) set to the session ID, and `contributor = "session:<session_id>"` (a reserved identity per spec §5.5)

Checkpoints SHOULD be created every 5 minutes or every 50 edits, whichever comes first.

### Close
Final checkpoint created. Session marked `"status": "closed"`. No further edits accepted.

## 7.3 Concurrent Push During Session

If a push arrives while a session is active:

1. The pushed revision MUST be added to the DAG immediately.
2. The session continues from its current base.
3. At the next checkpoint, if the pushed revision is not an ancestor of the session base, a merge is required.
4. The host SHOULD auto-merge and rebase the session onto the result. Merges always produce clean output (spec §8.3.5); the number of LWW-resolved edits MUST be reported to the session participant.

## 7.4 Session Metadata

Sessions are tracked in `.verso.<stem>/sessions.jsonl` (created on first session use, not at `verso new`):

```json
{
  "session_id": "<uuid>",
  "base_rev": "<rev_id>",
  "status": "active",
  "opened_at": "<ISO8601>",
  "closed_at": null,
  "checkpoints": ["<rev_id_1>"],
  "host_url": "https://..."
}
```

Implementations MUST append new records (append-only). When a session closes, a new line with `"status": "closed"` is appended. Readers MUST use the last record for a given `session_id`.

---

# 8. Edge Cases

1. **Concurrent pushes.** Server MUST serialize pushes. Losers get a `CONFLICT` error (Section 3.2).
2. **Disjoint histories.** Merge rules for replicas with no common ancestor are in spec §24.3.

---

# Appendix A: Transport Security

- HTTPS MUST be used for the built-in default server and for any URL the implementation did not get from the user. Implementations MAY accept an `http://` URL the user gives explicitly (for example, a local development server), and MUST NOT fall back to plaintext HTTP on their own (Section 3.3).
- Every HTTPS connection, including to a user-supplied server, MUST use TLS 1.2 or later.
- Server certificates MUST be validated against system trust store.
- Bearer tokens and owner keys (Section 3.6) MUST be stored with permissions no more than `0600`.

Content integrity, identity, and privacy considerations for the document itself are in spec Appendix B.

---

# Appendix B: Design Rationale

## B.1 Why GraphQL over HTTP

The protocol is a few queries and mutations sent as JSON POST requests to a single `/graphql` endpoint (Section 3.2), so a client needs only an HTTP library and a JSON encoder, and requests can be inspected with standard HTTP tools. The schema is the contract between client and server, and subscriptions give live editing sessions (Section 7) a place to attach without changing the existing operations.

---

# Appendix C: Section Map

Sections in this document and where they were in the v1.0 specification before the split:

| Old (verso-spec.md) | New (this document) |
|---|---|
| §17 Synchronization Model | Section 2 |
| §18 Wire Protocol | Section 3 |
| §19 Comment Synchronization | Section 4 |
| §23.5 Synchronization Protocol: sync order, `have_asset_hashes`, Integrity, API, push negotiation, HTTP serving | Section 5 (transfer scopes and asset merge stay in spec §23.5) |
| §21 Authorization | Section 6 |
| §20 Live Editing Sessions | Section 7 |
| §24.3 item 11, Concurrent pushes | Section 8 |
| Appendix B.5 Transport Security | Appendix A |
| Appendix F.5 Why a REST wire protocol | Appendix B.1 (rewritten: the protocol is GraphQL) |
