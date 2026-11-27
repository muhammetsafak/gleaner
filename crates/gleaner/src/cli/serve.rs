//! `gleaner serve`: the web interface on `127.0.0.1` plus the background scheduler.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Args;
use gleaner_ai::Registry;
use gleaner_core::{AppPaths, Secrets};
use gleaner_feeds::{Pipeline, Store};
use gleaner_mail::{ImapConnector, Pipeline as MailPipeline};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use super::feeds::open_runtime;
use crate::scheduler::{Scheduler, feed_cycle_job, mail_cycle_job, refresh_on_notify};
use crate::web::{self, AppState, MailWeb};

#[derive(Debug, Args)]
pub struct ServeArgs {}

pub async fn run(paths: &AppPaths, _args: ServeArgs) -> anyhow::Result<()> {
    let (config, database) = open_runtime(paths)?;
    let secrets = Secrets::keyring();
    let registry = Arc::new(Registry::from_config(&config.ai, &secrets)?);
    let pipeline = Arc::new(Pipeline::new(
        database.clone(),
        Arc::clone(&registry),
        config.feeds.clone(),
    )?);
    let mail_pipeline = Arc::new(MailPipeline::new(
        database.clone(),
        registry,
        config.mail.clone(),
        secrets.clone(),
    ));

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
    .with_mail(MailWeb::new(
        Arc::clone(&mail_pipeline),
        Arc::new(ImapConnector::new(secrets)),
        config.ai.providers.keys().cloned().collect(),
    ))
    .with_refresh(Arc::clone(&refresh));

    let interval = Duration::from_secs(u64::from(config.feeds.refresh_interval_minutes) * 60);
    let mut scheduler = Scheduler::new();
    scheduler.add(feed_cycle_job(Arc::clone(&pipeline), interval));
    scheduler.add(mail_cycle_job(
        mail_pipeline,
        Duration::from_secs(u64::from(config.mail.sync_interval_minutes) * 60),
    ));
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
