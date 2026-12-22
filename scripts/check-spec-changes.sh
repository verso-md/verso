#!/bin/sh
# Fail if spec/verso-spec.md changed without an entry added to or edited in
# spec/CHANGES.md.
#
#   scripts/check-spec-changes.sh [<base-ref>]     (default: origin/main)
#
# Compares HEAD with its merge base with <base-ref>, so commit first. Any
# change to the spec counts: normative constants such as the 0.7 threshold in
# §14.3 sit on lines with no MUST or SHOULD, so looking for keywords would miss
# them. For a change with no normative effect, set SPEC_EDITORIAL=true; CI does
# that when the pull request has the `spec-editorial` label.

set -eu

base=${1:-origin/main}
spec=spec/verso-spec.md
changes=spec/CHANGES.md

cd "$(git rev-parse --show-toplevel)"

# Fails here, rather than passing, if the base ref or merge base is missing
# (for example in a shallow clone).
spec_diff=$(git diff --no-renames --name-only "$base...HEAD" -- "$spec")
if [ -z "$spec_diff" ]; then
    echo "ok: $spec is unchanged"
    exit 0
fi

if [ "${SPEC_EDITORIAL:-}" = true ]; then
    echo "ok: $spec changed, marked editorial"
    exit 0
fi

# Entries are "- " list items, so a blank line or a heading is not enough.
changes_diff=$(git diff --no-renames --no-color --no-ext-diff "$base...HEAD" -- "$changes")
if printf '%s\n' "$changes_diff" | grep -q '^+- '; then
    echo "ok: $spec changed and $changes has a new or edited entry"
    exit 0
fi

cat >&2 <<MSG
error: $spec changed but $changes has no new entry.
Add an entry at the end of $changes describing the change. If the change has no
normative effect (typo, renumbering, clearer wording), add the spec-editorial
label to the pull request instead.
MSG
exit 1
