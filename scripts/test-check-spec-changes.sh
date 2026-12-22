#!/bin/sh
# Tests for check-spec-changes.sh, run in a throwaway git repository.

set -eu

script=$(cd "$(dirname "$0")" && pwd)/check-spec-changes.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Ignore the caller's git environment (set inside hooks) and config.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE SPEC_EDITORIAL
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com

cd "$tmp"
git init -q
git checkout -q -b main
mkdir spec
printf 'Intro\n\n## 14.3 Scores\n\n- Score >= 0.7: ATTACHED.\n' > spec/verso-spec.md
printf '# Changes\n\n- first\n' > spec/CHANGES.md
echo readme > README.md
git add spec README.md
git commit -q -m base

failed=0
# expect <pass|fail> <description> [<env assignment>]
expect() {
    if env ${3:+"$3"} "$script" main > out 2>&1; then got=pass; else got=fail; fi
    if [ "$got" = "$1" ]; then
        echo "ok   $2"
    else
        echo "FAIL $2: expected $1, got $got"
        sed 's/^/     /' out
        failed=1
    fi
}
branch() { git checkout -q -f -b "$1" main; }
edit() { sed "$1" "$2" > edited && mv edited "$2"; }
commit() { git commit -q -a -m "$1"; }

branch unrelated
echo more >> README.md
commit unrelated
expect pass "spec unchanged"

branch constant
edit 's/0\.7/0.6/' spec/verso-spec.md
commit constant
expect fail "constant changed on a line with no keyword"
expect pass "same change, marked editorial" SPEC_EDITORIAL=true
expect fail "SPEC_EDITORIAL=false is not editorial" SPEC_EDITORIAL=false

echo >> spec/CHANGES.md
commit blank
expect fail "only a blank line added to the changelog"

echo '- second' >> spec/CHANGES.md
commit entry
expect pass "constant changed with an entry"

branch renumber
edit 's/14\.3/14.4/' spec/verso-spec.md
commit renumber
expect fail "renumbering, not marked"
expect pass "renumbering, marked editorial" SPEC_EDITORIAL=true

branch removed-entry
edit 's/0\.7/0.6/' spec/verso-spec.md
edit '/first/d' spec/CHANGES.md
commit removed-entry
expect fail "changelog lines only removed"

branch moved
git mv spec/verso-spec.md spec/other.md
commit moved
expect fail "spec renamed"

# main gains someone else's entry; it must not count for this branch, either
# from the branch itself or from the merge commit CI checks out.
git checkout -q main
echo '- from another branch' >> spec/CHANGES.md
commit other
git checkout -q constant~2
expect fail "entry on main only"
git merge -q --no-edit main
expect fail "entry on main only, merge commit"

if "$script" no-such-ref > /dev/null 2>&1; then
    echo "FAIL missing base ref: expected fail, got pass"
    failed=1
else
    echo "ok   missing base ref"
fi

exit "$failed"
