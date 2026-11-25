//! `gleaner accounts ...`.

use clap::{Args, Subcommand};
use gleaner_core::AppPaths;

use super::not_implemented;

#[derive(Debug, Args)]
pub struct AccountsArgs {
    #[command(subcommand)]
    pub command: AccountsCommand,
}

#[derive(Debug, Subcommand)]
pub enum AccountsCommand {
    /// Add a mail account interactively (the password goes to the OS keyring).
    Add,
    /// List configured accounts.
    List,
    /// Test the connection of an account.
    Test {
        /// Account ID as shown by `accounts list`.
        id: i64,
    },
    /// Fetch new mail for an account now.
    Sync {
        /// Account ID as shown by `accounts list`.
        id: i64,
    },
    /// Allow an AI provider to process mail of an account.
    Allow {
        /// Account ID as shown by `accounts list`.
        id: i64,
        /// Provider name from the `[ai.providers]` config section.
        provider: String,
    },
}

pub async fn run(_paths: &AppPaths, args: AccountsArgs) -> anyhow::Result<()> {
    let name = match args.command {
        AccountsCommand::Add => "accounts add",
        AccountsCommand::List => "accounts list",
        AccountsCommand::Test { .. } => "accounts test",
        AccountsCommand::Sync { .. } => "accounts sync",
        AccountsCommand::Allow { .. } => "accounts allow",
    };
    Err(not_implemented(name))
}
