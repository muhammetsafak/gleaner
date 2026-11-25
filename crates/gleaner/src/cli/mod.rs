//! Command line interface.

pub mod accounts;
pub mod brief;
pub mod feeds;
pub mod serve;
pub mod service;

use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use gleaner_core::AppPaths;
use tracing_subscriber::EnvFilter;

/// Gleaner: triage mail and condense RSS feeds into a morning brief.
#[derive(Debug, Parser)]
#[command(name = "gleaner", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the local web service and background scheduler.
    Serve(serve::ServeArgs),
    /// Manage RSS feeds.
    Feeds(feeds::FeedsArgs),
    /// Manage mail accounts.
    Accounts(accounts::AccountsArgs),
    /// Print the morning brief.
    Brief(brief::BriefArgs),
    /// Register Gleaner to start automatically at login.
    Install(service::InstallArgs),
    /// Remove the automatic start registration.
    Uninstall(service::UninstallArgs),
    /// Inspect configuration.
    Config(ConfigArgs),
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print the configuration and data locations.
    Path,
}

/// Parses the process arguments, runs the command and returns the process exit code.
pub fn run() -> ExitCode {
    let cli = Cli::parse();
    init_tracing();

    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|runtime| runtime.block_on(dispatch(cli)));

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// Executes a parsed command.
pub async fn dispatch(cli: Cli) -> anyhow::Result<()> {
    let paths = AppPaths::discover()?;
    match cli.command {
        Command::Serve(args) => serve::run(&paths, args).await,
        Command::Feeds(args) => feeds::run(&paths, args).await,
        Command::Accounts(args) => accounts::run(&paths, args).await,
        Command::Brief(args) => brief::run(&paths, args).await,
        Command::Install(args) => service::install(&paths, args).await,
        Command::Uninstall(args) => service::uninstall(&paths, args).await,
        Command::Config(ConfigArgs {
            command: ConfigCommand::Path,
        }) => {
            println!("{}", config_path_report(&paths));
            Ok(())
        }
    }
}

/// Text printed by `gleaner config path`.
pub fn config_path_report(paths: &AppPaths) -> String {
    format!(
        "config file: {}\nconfig dir:  {}\ndata dir:    {}\ndatabase:    {}",
        paths.config_file().display(),
        paths.config_dir().display(),
        paths.data_dir().display(),
        paths.database_file().display(),
    )
}

/// Error returned by commands whose implementation lands in a later phase.
pub(crate) fn not_implemented(command: &str) -> anyhow::Error {
    anyhow::anyhow!("`gleaner {command}` is not implemented yet")
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    // A second initialization (for example in tests) is harmless, so the error is ignored.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_top_level_command() {
        for args in [
            &["gleaner", "serve"][..],
            &["gleaner", "feeds", "import", "feeds.opml"],
            &["gleaner", "feeds", "list"],
            &["gleaner", "feeds", "add", "https://example.com/feed.xml"],
            &["gleaner", "feeds", "remove", "3"],
            &["gleaner", "feeds", "fetch"],
            &["gleaner", "accounts", "add"],
            &["gleaner", "accounts", "list"],
            &["gleaner", "accounts", "test", "1"],
            &["gleaner", "accounts", "sync", "1"],
            &["gleaner", "accounts", "allow", "1", "local"],
            &["gleaner", "brief", "--stdout"],
            &["gleaner", "install", "--dry-run"],
            &["gleaner", "uninstall", "--dry-run"],
            &["gleaner", "config", "path"],
        ] {
            Cli::try_parse_from(args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        }
    }

    #[test]
    fn rejects_unknown_commands() {
        assert!(Cli::try_parse_from(["gleaner", "send-mail"]).is_err());
    }

    #[test]
    fn config_path_report_lists_all_locations() {
        let paths = AppPaths::from_dirs("cfg", "data");
        let report = config_path_report(&paths);
        assert!(report.contains("config.toml"), "{report}");
        assert!(report.contains("gleaner.sqlite"), "{report}");
        assert_eq!(report.lines().count(), 4);
    }

    #[test]
    fn not_implemented_error_names_the_command() {
        let message = not_implemented("feeds list").to_string();
        assert!(message.contains("gleaner feeds list"), "{message}");
        assert!(message.contains("not implemented"), "{message}");
    }
}
