//! `gleaner serve`: the web interface on `127.0.0.1` plus the background scheduler.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Args;
use gleaner_ai::Registry;
use gleaner_core::{AppPaths, Secrets};
use gleaner_feeds::{Pipeline, Store};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use super::feeds::open_runtime;
use crate::scheduler::{Scheduler, feed_cycle_job, refresh_on_notify};
use crate::web::{self, AppState};

#[derive(Debug, Args)]
pub struct ServeArgs {}

pub async fn run(paths: &AppPaths, _args: ServeArgs) -> anyhow::Result<()> {
    let (config, database) = open_runtime(paths)?;
    let registry = Registry::from_config(&config.ai, &Secrets::keyring())?;
    let pipeline = Arc::new(Pipeline::new(
        database.clone(),
        Arc::new(registry),
        config.feeds.clone(),
    )?);

    // Loopback only; the address is not configurable (ADR-001).
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, config.server.port));
    let listener = TcpListener::bind(address).await.with_context(|| {
        format!("cannot listen on {address}; is Gleaner already running, or is the port taken?")
    })?;

    let refresh = Arc::new(Notify::new());
    let state = AppState::new(
        Store::new(database),
        config.feeds.clone(),
        config.server.port,
    )
    .with_refresh(Arc::clone(&refresh));

    let interval = Duration::from_secs(u64::from(config.feeds.refresh_interval_minutes) * 60);
    let mut scheduler = Scheduler::new();
    scheduler.add(feed_cycle_job(Arc::clone(&pipeline), interval));
    let scheduler = scheduler.spawn();
    let refresher = refresh_on_notify(pipeline, refresh);

    println!("Gleaner is running at http://{address}/ (Ctrl+C to stop)");
    let served = axum::serve(listener, web::router(state))
        .with_graceful_shutdown(async {
            if let Err(error) = tokio::signal::ctrl_c().await {
                tracing::error!(%error, "cannot listen for Ctrl+C; stopping");
            }
        })
        .await;

    refresher.abort();
    scheduler.shutdown().await;
    served.context("web server failed")
}
