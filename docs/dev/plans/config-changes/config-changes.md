# Config changes

**Status:** plan, reviewed 2026-12-26 from the product, UX and engineering sides. Not implemented.

**Proposal:** fix three bugs in how a document's `config.toml` is written and shared, make the CLI and
the browser agree on who the author is and show it, add a small `verso config` command, and let the
user config pick an author by folder.

The need behind it: some documents under a work email and others under a personal one, including
documents that already exist, without editing TOML in each.

## Where settings are today

| Scope | Stored in | Changed by |
|---|---|---|
| User, on one machine | `~/.verso/config.toml` | Editing the file |
| One document | `.verso.<stem>/config.toml` | Editing the file; `share`, `remote`, `daemon exclude`/`include`; the first command that needs an author |
| Local daemon | `~/.verso/state.db` | `verso daemon` commands, the Home page |

`VERSO_*` environment variables and command-line options override some of these. The settings of
verso-server are out of scope.

## Problems

### Bugs

Each was reproduced with the CLI at `c846471`.

1. **A store carries its owner's identity.** `verso pack` copies `config.toml` whole, including
   `[author]`, which beats the environment. Alice packs a document, Bob unpacks it and commits with
   his own `VERSO_AUTHOR_*` set, and the revision is recorded as Alice's. The same happens with a
   copied store, such as one committed to git. `examples/demo` ships with an `[author]`, so anyone who
   commits to a copy of it is "Alice Example". `unpack --force` replaces Bob's own `[author]` too.
2. **Changing the email keeps the old contributor ID.** `[author] contributor_id` is saved beside the
   email and reused. New revisions then have the old email's ID, and `verso log` shows the old
   revisions with the new email. `merge --from` a bundle packed after that relabels the old revisions
   in the recipient's store as well. From reading the code, so does background sync.
3. **Some commands delete settings they don't know.** `verso remote add` removed an `[x-team]` section
   and `[defaults] message_required`. The first commit to a document without `[author]` does the same.
   Appendix E says unknown sections MUST be preserved. The cause is `Store::write_config`, which writes
   only the fields of `Config`.

### Usability

4. **The identity in use is hard to see.** `commit` doesn't say who it commits as, `status` shows who
   made HEAD and not who makes the next revision, and the web UI shows the email only in a tooltip.
5. **The browser and the CLI can use different authors.** Local web writes use the document's
   `[author]`, else the identity stored in the browser. They ignore the environment, the user config and
   git.
6. **Different identities for different folders need git.** `includeIf` in `~/.gitconfig` works, but
   only in git repositories, and only without a global `[author]` or `VERSO_AUTHOR_*`.
7. **Half an identity fails.** With only `email` in a document's `[author]`, commands stop with
   ``missing field `name` ``. In the user config, it is ignored without a message.
8. **Nothing shows the settings in effect**, or where they came from.
9. **Documents can be pinned in two places**, the Home page and `[daemon] pinned`. Unpinning on the
   Home page does nothing for a document that the config also pins.

## Decisions

- **A document keeps its saved author.** Looking the author up on every write would make rule changes
  apply by themselves, but could also switch a work document to a personal email unnoticed. A warning
  and a command to switch documents cover the cases where the saved author is wrong.
- **The contributor ID is always computed from the email.** The formula hasn't changed since IDs were
  introduced, so a saved ID that doesn't match comes from an edit. Someone who changes their email
  becomes a second contributor, which is what spec §5.1.1 describes. Servers keep accepting records
  whose ID doesn't match.
- **The saved author stays in the document's config**, not `state.db`. For stores in git, there is the
  warning below.
- **`[daemon] pinned` stays.** The Home page shows "pinned by config" for those documents, and doesn't
  offer to unpin them.
- **An explicit `--global` command may create `~/.verso/config.toml`**, once there is one.

## Steps

Each step is at least one pull request.

### 1. Preserve settings

This comes first: once bundles have no `[author]`, every recipient's first commit writes the config,
which today deletes unknown settings.

- Replace the uses of `write_config` outside tests with edits of single keys, under the store's lock
  and written atomically. Edit a remote in place too, so unknown keys inside it survive.
  `rewrite_assets_dir_alias` uses a plain `fs::write` and needs the same.
- Use `toml_edit`, which keeps comments. It is a new dependency of the shipped binary, so it needs
  `just notices` and a dependency review.

### 2. Get the identity right, and show it

- **Bundles:** `pack` leaves out `[author]`, and `unpack` ignores one in an older bundle. `--force`
  keeps the replaced store's author, or none if that had none or can't be read. `unpack` prints the
  identity that the next commit will use and how to change it.
- **Contributor ID:** one shared helper computes it for CLI writes, web writes, the ID sent to the UI
  and the record that sync protects. Writes of `[author]` remove a saved `contributor_id`. A blank email
  counts as no author.
- **Browser:** `verso serve` and the daemon resolve the author as the CLI does. The browser's own
  identity is used only if that finds none. The UI shows the email and its source.
- **Warning:** when the saved author's email differs from the one that would otherwise be used, a CLI
  or MCP write says so, with both emails and the command to change it.
- **Visibility:**

  ```
  [cd650b9bb754] Add budget (as Alice <alice@work.example>)
  ```

  `verso status` gets a line `Next commit as: Alice <alice@work.example> (from .verso.plan/config.toml)`.
  The first `share` of a document shows the identity before publishing, as it makes the email public.
- **Demo:** remove `[author]` from `examples/demo`.

### 3. `verso config`: list, and set the author

The file comes before the action, as in `verso remote`:

```
verso config [<file>] list [--json]
verso config [<file>] set author "Alice <alice@work.example>"
```

- `list` prints each value in effect, its source, and what it overrides. Outside a document, it shows
  the user's settings.

  ```
  author.email     alice@work.example       .verso.plan/config.toml
                   alice@personal.example   ~/.verso/config.toml (overridden)
  sync.auto_push   true                     default
  ```

- `list` includes `auto_push` of each remote. It leaves out `message_required`, which no code reads.
- `set author` takes name and email together, so it can't leave half an identity. It says that past
  revisions keep their author.
- Why a document isn't syncing belongs in `verso status`, in the words the Home page uses.

### 4. Authors by folder

In `~/.verso/config.toml`:

```toml
[author]
name = "Alice Author"
email = "alice@personal.example"

[[author_rules]]
path = "~/work/"
email = "alice@work.example"
```

- **Precedence:** the document's saved `[author]`, `VERSO_AUTHOR_*`, `author_rules`, the user's
  `[author]`, git config.
- `path` is a folder or a single document. The longest match wins. Paths are canonicalized and whole
  components compared, so `~/work` doesn't match `~/workshop`.
- `name` defaults to the one in `[author]`. A rule with no name, no email or a relative path is skipped
  with a warning, and doesn't make the rest of the file invalid.
- A rule that gives the document's saved author also silences the warning of step 2. That is how to
  confirm a deliberate difference.

For existing documents, a command lists the ones whose saved author differs from what the rules give,
and switches those the user picks:

```
$ verso config authors --under ~/work
plan.md      alice@personal.example -> alice@work.example
budget.md    alice@personal.example -> alice@work.example
Switch these 2 documents? Past revisions keep their author. [y/N]
```

It covers documents in the index (`state.db`), and never changes one without being asked.

### Later, if needed

`config get`, `config unset`, `config set` for other keys, and `--global`. If these are added:
`sync.excluded` has to go through `index::exclude`, which also updates `state.db`, and `--global`
needs a lock and must write through symlinks, for people who keep dotfiles elsewhere.

## What this doesn't fix

- **Revisions credited to the wrong person stay that way.** The contributor ID is part of the revision
  ID.
- **Changing an email doesn't remove the old one** from `contributors.jsonl`, bundles or shared copies.
- **Records already relabelled by bug 2 aren't repaired.** The next pull could undo a local repair.
- **Documents unpacked earlier keep the sender's `[author]`.** The warning points them out when the
  emails differ. The release notes should mention this.

## Spec and documentation changes

- Format spec: §22.5 (`pack`), §22.6 (`unpack`), Appendix E, and `CHANGES.md`. §6.3 says SHOULD where
  Appendix E says MUST about unknown sections: make both MUST. Implement `message_required` or remove it.
- CLI reference: §8–10, §14, and the new commands.
- README: the note on changing a document's author.

## Tests

- Unknown keys and comments survive `commit`, `share`, and `remote add` and `remove`.
- Bob's revisions are Bob's after unpacking a bundle, from an old or a new version, and after a browser
  edit. An old version can unpack and commit to a new bundle.
- `unpack --force` with and without an author in the old store.
- With a copied store, Bob is warned before his revision is recorded as Alice's.
- After an email edit, CLI, web, agent and sync writes agree on the ID, and old revisions keep the old
  email. Two replicas settle when one still has a saved ID.
- A new document under `~/work/` gets the work email from the CLI and the browser. `~/workshop` doesn't.
- Existing documents can be switched without editing TOML.

## Not verified yet

The review didn't run live sync, MCP or the web UI in a browser. Before step 2, reproduce bug 2 through
background sync and check local web writes in a browser.
