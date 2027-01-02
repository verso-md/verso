# Merge policy

Rules for merging a pull request without a person. Gru's merge judge reads this file; without the
`gru:auto-merge` label, a maintainer merges. The reasons for the review gate are in `CLAUDE.md`.

Decide which rules apply by path from the list of changed files, not from the diff alone.

## Needs a person

Escalate if the pull request does any of these, whatever its reviews say:

- **Changes what existing documents mean:** gives a stored revision, comment, suggestion or contributor
  another ID, stops accepting one that was valid, or changes the result of canonicalization or of a
  merge. Changing the expected values in existing conformance fixtures (`spec/fixtures/`) or stored
  sample documents is a sign of this. Adding new cases isn't.
- **Changes how verso is built, released or installed:** `.github/`, `install.sh`, `.githooks/`,
  `scripts/`, or a `build.rs`. `scripts/notices/` is an exception.
- **Weakens a security check:** authentication, the daemon's token, the origin checks, consent to
  upload, or limits on untrusted input.
- **Can lose, publish or delete a user's documents, or handles a secret:** sharing, syncing, deleting,
  or where keys and tokens are kept.
- **Breaks an existing user or server:** removes or changes a command, option, JSON field or protocol
  operation that worked before. Adding one doesn't.
- **Changes what agents are told to do:** `CLAUDE.md`, `.claude/`, `crates/verso-cli/src/guides/`, or the
  instructions of the MCP server.
- **Leaves a decision to the maintainer**, in its description or in a reply, that affects whether to
  merge it.

## Needs an independent review

This applies to changes under `crates/verso-core/`, `crates/verso-api/` or `spec/`, and to `Cargo.toml`,
`Cargo.lock`, `package.json` and `package-lock.json` in any folder.

Merge only if a review on the pull request:

- says that it is independent, by a person or an agent that didn't write the change. Agents post from
  the maintainer's account, so go by what the review says, not by the account.
- covers the latest commit. If commits came after it, there must be a later independent review of them,
  even if they only fix its findings.
- says what it checked, of those that apply: offsets and Unicode, conformance to the spec, cost per
  item, and new dependencies.
- has no blocking finding left open.

These don't count: the author's own checks, a statement in the description that a review took place, a
review by Copilot alone, or passing CI.

If the review is missing or doesn't cover the latest commit, wait for it. Escalate if it doesn't come.

A new dependency also needs the review to say why it is needed and that its license and maintenance were
looked at.

## Can merge

Everything else can merge once its feedback is addressed. These don't need a person by themselves:

- Optional suggestions that were declined with a sound reason.
- A note about something for the release notes, if the description of the pull request has it. Release
  notes are generated from merged pull requests.
- A platform or setup that wasn't tested, if the description says so and a review accepted it.
- Follow-up work that is out of scope and named in the description.
