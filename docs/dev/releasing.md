# Releasing the verso CLI

Pushing a `v<version>` tag runs `.github/workflows/release.yml`, which builds
`verso`, publishes a GitHub Release, and then publishes `verso-core` and
`verso-cli` to crates.io and updates the Homebrew tap (full releases only; see
[crates.io](#cratesio) and [Homebrew](#homebrew)).
Each GitHub Release contains:

- `verso-<version>-<target>.tar.gz` for `aarch64-apple-darwin`,
  `x86_64-apple-darwin`, `x86_64-unknown-linux-musl` and
  `aarch64-unknown-linux-musl`. Each archive holds a
  `verso-<version>-<target>/` directory with the `verso` binary, `LICENSE`
  and `README.md`. The Linux builds are statically linked against musl, so
  they run on any distribution.
- `SHA256SUMS`, with one line per archive in `sha256sum` format.
- Release notes generated from the pull requests merged since the previous
  release.

`install.sh` at the repo root installs from these releases, and vso.pub serves
it at `https://vso.pub/install.sh`. It expects the archive names and layout
above, so change both together.

## Cut a release

1. Bump `version` under `[workspace.package]` in `Cargo.toml`, and the
   `verso-core` version under `[workspace.dependencies]` to match. Run
   `cargo check` so `Cargo.lock` picks up the new version.
2. Open a PR with the bump and merge it to `main`.
3. Tag the merge commit and push the tag:

   ```sh
   git checkout main && git pull
   git tag v0.2.0
   git push origin v0.2.0
   ```

4. Watch the Release workflow under the repo's Actions tab. When it
   finishes, the release is on the Releases page.

The workflow fails before building anything if the tag isn't exactly `v`
followed by `workspace.package.version`. To fix a mismatch, delete the tag
(`git push origin :v0.2.0 && git tag -d v0.2.0`), fix the version, and tag
again.

If a build fails for a transient reason (a runner or network error),
re-run the failed jobs from the Actions tab. If the publish step created the
release but failed partway through uploading, re-running it uploads the
assets again over the partial ones. Re-runs build the same tagged commit, so
a fix that needs a code change means a new tag: delete the old one (and the
release, if it was created, with `gh release delete v0.2.0 --cleanup-tag`),
merge the fix, then tag and push again. That only works while neither
crate has reached crates.io: once `verso-core` or `verso-cli` is published
at a version, that version's code is fixed there. Retagging changed code at
the same version would give the GitHub binaries and the crates.io packages
different code under one version number, because the `crates` job skips
versions that are already published. So after either crate is published,
ship a fix as a new version: bump it, merge, and tag that. Re-running jobs
on the unchanged tagged commit is still fine.

## Homebrew

After a full release is published, the `homebrew` job writes
`Formula/verso.rb` to the
[verso-md/homebrew-tap](https://github.com/verso-md/homebrew-tap)
repository, so `brew install verso-md/tap/verso` installs the new version.
`.github/scripts/homebrew-formula.sh` renders the formula from the release's
`SHA256SUMS`, with a URL and SHA256 for each macOS and Linux archive. The
formula's test runs `verso --version`. Pre-releases leave the tap alone.

The job pushes to the tap over SSH with a deploy key. The tap repository has
a read-write deploy key, and its private half is stored as the
`HOMEBREW_TAP_DEPLOY_KEY` Actions secret on this repository. The job writes
the key to a 0600 file in the runner's temp directory, removes it when the
step ends, and pins github.com's published SSH host keys in a job-local
`known_hosts`. If GitHub rotates its host keys, update the list in
`release.yml` from `https://api.github.com/meta` (`ssh_keys`). If the secret
is missing, the job fails with a message saying so;
add the secret and re-run the job. A re-run whose formula matches the tap's
makes no commit. The job only updates the tap for the repository's latest
release, so re-running it for an older tag leaves the tap alone instead of
rolling it back. The job runs in a `homebrew-tap` concurrency group shared by
all tags, so tap updates from two releases tagged close together run one
after the other instead of racing.

To check a formula before a release, render it from a release's checksums:

```sh
gh release download v0.2.0-rc.1 --pattern SHA256SUMS --dir /tmp/sums
.github/scripts/homebrew-formula.sh 0.2.0-rc.1 /tmp/sums/SHA256SUMS
```

## crates.io

After the GitHub Release is published, the `crates` job publishes
`verso-core` and then `verso-cli`, so `cargo install verso-cli` installs the
same version.

It needs a crates.io API token with the `publish-new` and `publish-update`
scopes, stored as the `CARGO_REGISTRY_TOKEN` secret of the `crates-io`
environment, not as a repository secret. Any workflow run on any branch or
tag can read a repository secret, so anyone who can push a tag on a commit
with an edited `release.yml` could read the token. An environment secret is
only given to jobs that name the environment, after the environment's
protection rules pass.

Set up the environment before tagging the first full release. GitHub creates
an environment with no protection rules the first time a workflow names it,
so a release tagged before this setup runs `crates` without an approval
gate (it then fails at the missing-secret check). Under Settings →
Environments → `crates-io`:

1. **Deployment branches and tags:** choose "Selected branches and tags" and
   add a tag rule for `v*`, so a workflow on some other branch that names
   `crates-io` can't get the secret.
2. **Required reviewers:** add the maintainer. GitHub's free plan only offers
   required reviewers on public repositories. If more than one person can
   push tags, add a second trusted reviewer and then tick "Prevent
   self-review", so a release one reviewer tags needs the other's approval.
   With only one reviewer listed, leave it off: that reviewer couldn't
   approve their own releases, and nobody else could either.
3. **Environment secrets:** add `CARGO_REGISTRY_TOKEN`.

The required reviewer is what stops the attack above. The `v*` tag rule
keeps out branch runs and other refs, but a `v*` tag pushed on a commit with
an edited `release.yml` passes it. Until a reviewer is set, the token is
only as safe as the trust in everyone who can push tags. Where it's
available, a tag ruleset on `v*` that turns on "Restrict creations",
"Restrict updates" and "Restrict deletions", with only trusted releasers on
its bypass list, also closes that gap. Restricting creation alone isn't
enough: moving an existing `v*` tag to another commit also runs the
workflow.

If `CARGO_REGISTRY_TOKEN` was ever a repository secret, delete it under
Settings → Secrets and variables → Actions. A job that names the
environment can still read repository secrets, so a leftover one keeps the
token readable by every workflow. Revoke that token on crates.io and use a
new one for the environment.

With a required reviewer set, the `crates` job waits for review once the
GitHub Release is published. To approve it, open the run from the Actions
tab, click **Review deployments**, tick `crates-io`, and click **Approve and
deploy**. Check first that the run is for the tag you pushed and that
`release.yml` on that commit is what you expect, since an approved job runs
that commit's workflow with the token. **Reject** fails the `crates` job
without publishing, so the run shows as failed. A job nobody approves
within 30 days fails the same way. Re-running the job asks for approval
again. The `homebrew` job doesn't depend on `crates`, so the tap updates
while `crates` waits.

A crate version that is already on crates.io is skipped, so if the job fails
partway (for example, verso-core published but verso-cli didn't), re-run it
on the same tagged commit from the Actions tab (within 30 days, while the
run's UI artifact is still kept). If the fix needs a code change, bump the
version instead (see above). crates.io versions can't be deleted, only
yanked (`cargo yank --version 0.2.0 verso-cli`), so the job doesn't run for
pre-releases, and a pre-release run never asks for approval. If the secret
is missing, the job fails at the start of its publish step with a message
saying so; add it to the `crates-io` environment and re-run the job.

`cargo package` ships only a crate's own directory, but `verso` embeds the
web UI from `ui/dist` at the repo root. So `verso-cli` publishes with a copy
of it in `crates/verso-cli/ui-dist/` (gitignored, listed in
`package.include`). `crates/verso-cli/build.rs` embeds `ui/dist` when it is
building inside the repo, and `ui-dist/` otherwise. `just stage-cli-ui`
makes the copy, leaving out source maps to keep the `.crate` small. Because
cargo sees the gitignored copy as an uncommitted change, publishing uses
`--allow-dirty`; the job first checks that nothing else in the checkout is
modified.

`crates/verso-core/LICENSE` and `crates/verso-cli/LICENSE` are symlinks to
the root `LICENSE`, so both packages ship it. On a checkout with
`core.symlinks=false` (the Git for Windows default), each becomes a text
file containing `../../LICENSE`, and a package built there would ship that
instead. Package and publish from macOS or Linux.

CI runs `just publish-check` on every PR, which stages the UI and runs
`cargo publish --dry-run` for both crates. `--dry-run` doesn't apply
crates.io's 10 MB upload limit, so `publish-check` also fails if either
`.crate` is over 8 MB. The release job runs the same recipe before
publishing. To try the package locally:

```sh
just ui-build && just stage-cli-ui
cargo package --allow-dirty -p verso-core -p verso-cli
```

`cargo package -p verso-cli` on its own fails until `verso-core` is on
crates.io, since the packaged `verso-cli` depends on it by version. Packaging
both together resolves it from a local registry instead. To install the
result before verso-core is published, point the dependency at the packaged
copy:

```sh
cargo install --path target/package/verso-cli-0.1.0 \
  --config "patch.crates-io.verso-core.path=\"$PWD/target/package/verso-core-0.1.0\""
```

## Pre-releases

A version with a SemVer pre-release suffix, such as `0.2.0-rc.1` tagged as
`v0.2.0-rc.1`, publishes as a GitHub pre-release. Pre-releases are never
marked latest, so `install.sh` skips them unless asked for one:

```sh
curl -fsSL https://vso.pub/install.sh | sh -s -- --version v0.2.0-rc.1
```

You can tag a pre-release from a branch to try the workflow without merging
the version bump. Full releases must be tagged on `main`: the workflow fails
a non-pre-release tag whose commit isn't on `main`, since that release
becomes the one `install.sh` installs by default. Delete the tag and release afterwards
(`gh release delete v0.2.0-rc.1 --cleanup-tag`).
