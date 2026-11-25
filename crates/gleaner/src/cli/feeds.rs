//! `gleaner feeds ...`.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use gleaner_core::AppPaths;

use super::not_implemented;

#[derive(Debug, Args)]
pub struct FeedsArgs {
    #[command(subcommand)]
    pub command: FeedsCommand,
}

#[derive(Debug, Subcommand)]
pub enum FeedsCommand {
    /// Import feeds from an OPML file.
    Import {
        /// Path of the OPML file.
        path: PathBuf,
    },
    /// List subscribed feeds.
    List,
    /// Subscribe to a feed.
    Add {
        /// Feed URL.
        url: String,
    },
    /// Unsubscribe from a feed.
    Remove {
        /// Feed ID as shown by `feeds list`.
        id: i64,
    },
    /// Fetch all feeds now.
    Fetch,
}

pub async fn run(_paths: &AppPaths, args: FeedsArgs) -> anyhow::Result<()> {
    let name = match args.command {
        FeedsCommand::Import { .. } => "feeds import",
        FeedsCommand::List => "feeds list",
        FeedsCommand::Add { .. } => "feeds add",
        FeedsCommand::Remove { .. } => "feeds remove",
        FeedsCommand::Fetch => "feeds fetch",
    };
    Err(not_implemented(name))
}
