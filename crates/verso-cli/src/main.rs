mod catalog;
mod cli;
mod consent;
mod coordinator;
mod daemon;
mod error_code;
mod graphql;
mod guard;
mod guide;
mod heading_links;
mod home;
mod index;
mod ops;
// Nothing calls this until the `verso search` command is added.
#[allow(dead_code)]
mod search;
mod serve;
mod state;
mod sync;
mod time;
mod watch;

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    let args = cli::parse();
    cli::run(args).await
}
