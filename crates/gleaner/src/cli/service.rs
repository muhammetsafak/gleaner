//! `gleaner install` and `gleaner uninstall`.

use clap::Args;
use gleaner_core::AppPaths;

use super::not_implemented;

#[derive(Debug, Args)]
pub struct InstallArgs {
    /// Print what would be installed without changing the system.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct UninstallArgs {
    /// Print what would be removed without changing the system.
    #[arg(long)]
    pub dry_run: bool,
}

pub async fn install(_paths: &AppPaths, _args: InstallArgs) -> anyhow::Result<()> {
    Err(not_implemented("install"))
}

pub async fn uninstall(_paths: &AppPaths, _args: UninstallArgs) -> anyhow::Result<()> {
    Err(not_implemented("uninstall"))
}
