mod author_rules;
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
mod licenses;
mod mcp;
mod ops;
mod owner_keys;
mod remote_api;
mod search;
mod serve;
mod settings;
mod state;
mod sync;
mod sync_line;
mod terminal;
mod time;
mod unshare;
mod watch;

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    let args = cli::parse();
    cli::run(args).await
}
