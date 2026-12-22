#!/usr/bin/env bash
# Build the web UI into ui/dist.
#
#   scripts/build-ui.sh               always build
#   scripts/build-ui.sh --if-changed  skip the build if ui/dist is up to date
#
# Each build records a hash of everything under ui/ that can affect it in
# ui/dist/.inputs-hash. The hash lives there because Vite empties ui/dist when it
# builds: a build run some other way removes it, so the next --if-changed rebuilds.
set -euo pipefail

unset CDPATH # with it set, cd can print a path or go elsewhere
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
stamp="$root/ui/dist/.inputs-hash"

# Hash the names and contents of the UI's files. Contents rather than
# modification times, so switching branches and back doesn't cause a build.
inputs_hash() {
    local files names
    files=$(find "$root/ui" \
        \( -path '*/ui/node_modules' -o -path '*/ui/dist' -o -path '*/ui/.svelte-check' -o -path '*/ui/e2e' \) -prune \
        -o -type f ! -name .DS_Store -print | LC_ALL=C sort)
    # Without the checkout's own path, so moving it doesn't cause a build. git
    # gets full paths: it reads relative ones from the top of the repository.
    names=${files//"$root"/}
    {
        printf '%s\n' "$names"
        printf '%s\n' "$files" | git hash-object --no-filters --stdin-paths
    } | git hash-object --stdin
}

if [ "${1:-}" = --if-changed ] && [ -f "$root/ui/dist/index.html" ] && [ -f "$stamp" ]; then
    current=$(inputs_hash)
    if [ "$(cat "$stamp")" = "$current" ]; then
        echo "Web UI is up to date; skipping its build."
        exit 0
    fi
fi

cd "$root/ui"
npm install
# After `npm install`, which can rewrite package-lock.json, and before the
# build, so an edit made while it runs counts as a change next time.
built=$(inputs_hash)
npm run build
echo "$built" > "$stamp"
