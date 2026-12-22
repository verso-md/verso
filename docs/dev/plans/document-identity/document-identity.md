# Document identity

**Status:** idea, not scheduled (2026-11-24). Nothing on the roadmap needs it yet. This note
records the option and its open questions so they're ready when a feature does.

**Proposal:** give each document a unique, verifiable identity by adding a random nonce to the
preimage of its root revision. The root revision ID then identifies the document on every host,
with no separate claim to trust.

## Why there is no identity today

A verso document has no host-independent identifier.

- **`doc_id` is per server.** The server assigns it in `createDocument` (spec §18.2). A document
  shared to two servers, or twice to one server, has a different `doc_id` on each. The same
  `[remotes]` table can hold several remotes, each with its own `doc_id`.
- **The root revision ID isn't unique.** Revision IDs hash the parents, contributor ID, message,
  content hash, and assets (`Revision::build_preimage`, `crates/verso-core/src/objects.rs:79`).
  `created_at` is excluded, and the contributor ID is itself a hash of the email (§5.1). So the same
  person making the same first commit in two unrelated documents produces the same root ID. This was
  observed on 2026-11-20: two `verso new` + first commit runs under one git identity gave both stores
  root `b88447df…`. Templates and trivial first commits make this likely.
- **The head revision ID changes on every commit** and differs between replicas that are out of sync.

Revision graphs can say whether two copies share ancestry, but that's a relationship check, not a
key a server can index.

## What would use it

None of these is planned, which is why this note is deferred.

- `verso share` noticing that the document already exists on the target server and offering to
  attach to it instead of creating a duplicate. This needs a server lookup by identity.
- Cross-document links that survive moving between hosts.
- UI that tells a user "you already have this document locally."

## Options

### Genesis nonce in the root revision (recommended)

Add an optional line, for example `genesis:<128-bit random hex>`, to the revision preimage. Only
parentless revisions carry it, and `verso` writes it on the first commit.

- **For:** the identity is verified like everything else. Servers already recompute `rev_id` on
  push, so the identity can't be forged or mis-copied. It travels wherever the history goes, needs no
  new storage, and leaves every later revision deterministic.
- **Against:** it changes the revision preimage and storage format (spec §4.1.1), so it needs the
  review gate and a compatibility story. Existing documents keep nonce-less roots.

### UUID in `config.toml`

Write a random UUID at `verso new`, store it in the document config, carry it in bundles, and send
it on `createDocument`. Keep it out of revision hashing.

- **For:** no change to revision hashing, so it's easier to ship.
- **Against:** it's an unverified claim. A server can't trust it for anything with consequences, such
  as merging two documents or access control. Copying a store or unpacking a bundle twice gives two
  diverging documents the same UUID, and the format would have to define when a document gets a new
  one. Existing documents would get one lazily, so two replicas of the same old document could each
  make up a different UUID.

### Do nothing

Identify documents by `(server, doc_id)` and answer "same document?" by comparing revision graphs.
This works until one of the features above is wanted.

## Open questions for the genesis nonce

1. **Storage format.** The nonce has to be in the revision's text storage format, not only in the
   preimage, because the server recomputes `rev_id` from it. Where exactly does the line go, and how
   do older readers treat it?
2. **Legacy roots.** Documents created before the change have nonce-less roots, so "identity = root
   ID" is only unique for newer documents. Re-rooting an old document would rewrite every revision
   ID, so it's probably not an option. Is a documented caveat acceptable?
3. **Documents with more than one root.** Merging unrelated histories is allowed today and produces
   a document with two roots (verified 2026-11-20). If unrelated merges become refused by default
   (separate issue), this becomes rare but still possible with the opt-in. The rule could be to pick
   the lexicographically smallest root, or to keep the identity of the history merged into.
4. **Forks.** A copied store or a second `unpack` shares the root, so it shares the identity. That's
   arguably right, since they share an origin, but then "same identity" means "same lineage," not
   "same document." Is that the meaning features need, or does something have to mint a new identity
   on fork?
5. **First consumer.** Deduping in `share` needs a server query by root ID, which is a schema
   addition. Design that query alongside the format change so the two don't diverge.
