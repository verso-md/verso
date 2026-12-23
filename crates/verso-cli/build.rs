//! Picks the SPA directory that `src/serve.rs` embeds, and fails the build
//! with an actionable message when it hasn't been built.
//!
//! There are two places the SPA can come from:
//!
//! - In the repo, `ui/dist` at the workspace root, built by `just ui-build`.
//!   It is gitignored, so on a fresh clone `include_dir!` would panic with a
//!   bare "is not a directory" error. Checking here first names the fix.
//! - In a published crate (crates.io, or `cargo package`'s verify build),
//!   `ui-dist/` inside this crate. `cargo package` only ships the crate's own
//!   directory, so `just stage-cli-ui` copies `ui/dist` there before
//!   packaging. It is gitignored too, and listed in `package.include`.
//!
//! The repo is detected by `ui/package.json` at the workspace root (and this
//! crate sitting at `crates/verso-cli` under it), so a stale
//! `ui-dist/` left in a checkout never shadows a fresh `just ui-build`.
//!
//! The chosen path reaches `include_dir!` through `VERSO_UI_DIST`.
//!
//! It also picks the `LICENSE` that `verso licenses` prints. The one in this crate
//! is a symlink to the one at the workspace root, and a checkout without symlinks
//! (the default of Git for Windows) has a file with only the path in its place. So
//! in the repo, `VERSO_LICENSE` is the one at the root.

use std::path::Path;

fn main() {
    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by cargo");
    let manifest_dir = Path::new(&manifest_dir);
    let repo_ui = manifest_dir.join("../../ui");
    // Both checks, so a crate vendored next to some other project's `ui/`
    // doesn't take this branch.
    let in_repo = repo_ui.join("package.json").is_file()
        && manifest_dir
            .join("../../crates/verso-cli/build.rs")
            .is_file();
    let dist = if in_repo {
        repo_ui.join("dist")
    } else {
        manifest_dir.join("ui-dist")
    };

    // Rerun when the UI is (re)built so the check clears without `cargo clean`.
    println!("cargo:rerun-if-changed=build.rs");
    // Only paths that exist: cargo treats a missing one as always changed,
    // which would rebuild a packaged crate on every `cargo build`.
    if in_repo {
        println!(
            "cargo:rerun-if-changed={}",
            repo_ui.join("package.json").display()
        );
    }
    println!("cargo:rerun-if-changed={}", dist.display());

    if !dist.join("index.html").is_file() {
        if in_repo {
            eprintln!(
                "\nerror: the verso UI has not been built (ui/dist/index.html is missing).\n\
                 \n\
                 verso-cli embeds the web UI at compile time. Build it first from the repo root, then rerun cargo:\n\
                 \n    just ui-build\n\
                 \nor, without `just`:\n\
                 \n    cd ui && npm ci && npm run build && cd ..\n"
            );
        } else {
            eprintln!(
                "\nerror: this verso-cli package has no embedded web UI ({} is missing).\n\
                 \n\
                 The package was built without first copying the UI into the crate. From the repo root, run:\n\
                 \n    just ui-build && just stage-cli-ui\n\
                 \nthen package again.\n",
                dist.join("index.html").display()
            );
        }
        std::process::exit(1);
    }

    println!("cargo:rustc-env=VERSO_UI_DIST={}", dist.display());

    let license = if in_repo {
        manifest_dir.join("../../LICENSE")
    } else {
        manifest_dir.join("LICENSE")
    };
    println!("cargo:rustc-env=VERSO_LICENSE={}", license.display());
}
