//! `gleaner brief`.

use clap::Args;
use gleaner_core::AppPaths;

use super::not_implemented;

#[derive(Debug, Args)]
pub struct BriefArgs {
    /// Print the brief as plain text instead of opening the web page.
    #[arg(long)]
    pub stdout: bool,
}

pub async fn run(_paths: &AppPaths, _args: BriefArgs) -> anyhow::Result<()> {
    Err(not_implemented("brief"))
}
