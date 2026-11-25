//! `gleaner serve`.

use clap::Args;
use gleaner_core::AppPaths;

use super::not_implemented;

#[derive(Debug, Args)]
pub struct ServeArgs {}

pub async fn run(_paths: &AppPaths, _args: ServeArgs) -> anyhow::Result<()> {
    Err(not_implemented("serve"))
}
