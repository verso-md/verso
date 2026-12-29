# Verso Project Justfile

default:
    @just --list

# One-time repo setup (hooks, etc.)
setup:
    git config core.hooksPath .githooks

# Install verso CLI from latest source, rebuilding the web UI first if it changed
install:
    @scripts/build-ui.sh --if-changed || { echo "error: the web UI build failed, so verso was not installed. Fix the error above, then run: just install" >&2; exit 1; }
    cargo build --release --bin verso
    cp target/release/verso ~/.cargo/bin/verso.tmp && mv ~/.cargo/bin/verso.tmp ~/.cargo/bin/verso

# Pull latest and install, rebuilding the web UI if it changed
update:
    git pull && just install

# Pull latest, rebuild the web UI even if it didn't change, and install
update-all:
    git pull && just ui-build && just install

# Build all crates
build:
    cargo build --workspace

# Build with release optimizations
build-release:
    cargo build --workspace --release

# Verify verso-core still compiles to WebAssembly.
#
# verso-core is the pure format kernel: canonicalization, hashing, diff3 merge,
# and anchor re-anchoring. It has no clocks, no randomness, no async, no threads
# and no networking, which is what lets a browser run the identical code rather
# than a reimplementation of it. This recipe is the guard on that property, so
# an accidental dependency on std::fs, SystemTime, or a native-only crate fails
# here rather than at the point someone tries to build for the browser.
#
# Must be `-p verso-core`, never `--workspace`: verso-cli pulls
# tokio and reqwest, neither of which builds for wasm32.
#
# The second command is for WASM runtimes outside a browser: wasm-bindgen makes the
# module import JavaScript functions, which those don't have.
wasm-check:
    cargo check -p verso-core --target wasm32-unknown-unknown
    @tree=$(cargo tree -p verso-core --target wasm32-unknown-unknown -e normal --prefix none) || exit 1; \
    if echo "$tree" | grep -E '^(wasm-bindgen|js-sys|web-sys) '; then \
        echo "error: verso-core must not need JavaScript (see 'cargo tree -p verso-core --target wasm32-unknown-unknown -i wasm-bindgen')"; exit 1; \
    fi

# nextest doesn't run doctests, and the example of verso-api shows how to use it.
# Run all tests (requires cargo-nextest: cargo install cargo-nextest)
test:
    cargo nextest run --workspace
    cargo test --doc -p verso-api

# Run tests with output
test-verbose:
    cargo nextest run --workspace --no-capture

# Run clippy linter with warnings as errors
lint:
    cargo clippy --workspace --all-targets -- -D warnings

# Automatically fix clippy lints where possible
fix-clippy:
    cargo clippy --workspace --all-targets --fix --allow-dirty --allow-staged

# Format code
fmt:
    cargo fmt --all

# Check formatting without modifying files
fmt-check:
    cargo fmt --all -- --check

# Audit dependencies for known vulnerabilities (requires cargo-audit: cargo install cargo-audit)
audit:
    cargo audit

# What needs which notice, and why: docs/dev/releasing.md, "Third-party notices".
# With `npm ci`, as in release.yml: `npm install` can change package-lock.json, and
# the notices would be for other versions than those in a release.
#
# Rewrite the third-party notices after a dependency changed (requires: cargo install --locked cargo-about@0.9.3 --features cli)
notices:
    cd ui && npm ci
    node scripts/notices/generate.mjs

# Fail if the third-party notices are out of date or a dependency's license isn't allowed (requires cargo-about, as above)
notices-check:
    cd ui && npm ci
    node scripts/notices/generate.mjs --check

# CI runs the same recipes, split across the ui, lint and
# test jobs in .github/workflows/ci.yml; keep them in step.
#
# Run all checks: UI build, type-check and tests, then Rust format, lint and tests
check: ui-build-if-changed ui-check ui-test fmt-check lint test
    @echo "✓ All checks passed!"

# Clean build artifacts
clean:
    cargo clean

# Fail if spec/verso-spec.md changed since `base` without a spec/CHANGES.md entry
spec-changes-check base="origin/main":
    scripts/check-spec-changes.sh {{ base }}

# CHANGELOG.md is built from commit subjects (see cliff.toml). It is not the
# spec's change history: that is spec/CHANGES.md, written by hand.
#
# Generate the repo's CHANGELOG.md for release notes, not the spec's (requires: cargo install git-cliff)
changelog:
    git-cliff -o CHANGELOG.md

# Preview the repo changelog without writing (requires: cargo install git-cliff)
changelog-preview:
    git-cliff

# Build the verso-ui SPA
ui-build:
    scripts/build-ui.sh

# Build the verso-ui SPA only if something under ui/ changed. Rewriting ui/dist
# makes cargo recompile verso-cli, which embeds it. The
# install always runs: ui/dist can be current while ui/node_modules is missing or
# from another branch, and ui-check and ui-test need the right packages.
[private]
ui-build-if-changed:
    scripts/build-ui.sh --if-changed
    cd ui && npm install

# Run verso-ui dev server (with proxy to verso serve backend)
ui-dev:
    cd ui && npm run dev

# Run verso-ui unit tests
ui-test:
    cd ui && npm run test

# Type-check verso-ui (svelte-check on the TypeScript 7 native compiler).
# ui/package.json needs both `typescript` (6.x, used by svelte-check to transform
# .svelte files) and `@typescript/native` (7.x, runs the diagnostics via --tsgo).
# `--tsgo` is experimental in svelte-check; if this breaks after an `npm update`,
# check whether svelte-check changed the packages it needs for TS 7.
ui-check:
    cd ui && npm run check

# Copy the built UI into crates/verso-cli/ui-dist/ for `cargo package`/`cargo publish`.
#
# `cargo package` only ships the crate's own directory, so the published
# verso-cli carries this copy of ui/dist (see crates/verso-cli/build.rs).
# Source maps are left out: they are three quarters of ui/dist and would push
# the .crate toward crates.io's 10 MB limit. Run `just ui-build` first.
stage-cli-ui:
    test -f ui/dist/index.html || (echo "ui/dist is not built; run: just ui-build" >&2; exit 1)
    rsync -a --delete --exclude='*.map' --exclude=.inputs-hash ui/dist/ crates/verso-cli/ui-dist/

# Dry-run the crates.io publish of verso-core, verso-api and verso-cli (needs `just ui-build` first).
#
# `--dry-run` doesn't apply crates.io's 10 MB upload limit, so this checks the
# .crate sizes itself and fails above 8 MB, leaving headroom for the real publish.
publish-check: stage-cli-ui
    #!/usr/bin/env bash
    set -euo pipefail
    # Remove old .crate files so the size check below only sees this run's.
    find target/package -name 'verso-*.crate' -delete 2>/dev/null || true
    cargo publish --dry-run --locked --allow-dirty -p verso-core -p verso-api -p verso-cli
    limit=$((8 * 1024 * 1024))
    found=0
    while IFS= read -r crate; do
        found=1
        size=$(wc -c < "$crate" | tr -d ' ')
        echo "$crate: $size bytes"
        if [ "$size" -gt "$limit" ]; then
            echo "error: $crate is over 8 MB; crates.io rejects uploads over 10 MB" >&2
            exit 1
        fi
    done < <(find target/package -name 'verso-*.crate')
    if [ "$found" = 0 ]; then
        echo "error: no .crate files found under target/package after the dry run" >&2
        exit 1
    fi

# Build everything (UI + Rust)
build-all: ui-build build

# Show project information
info:
    @echo "verso - Portable Markdown-native document format"
    @echo "Rust version: `rustc --version`"
    @echo "Cargo version: `cargo --version`"
