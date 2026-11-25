//! Background scheduler: runs named jobs on fixed intervals until shut down.
//!
//! Jobs run once immediately at start and then every `interval`. A failing or panicking job is
//! logged and retried on its next tick; it never takes the scheduler down. The feed cycle is
//! registered by `gleaner serve` (see [`feed_cycle_job`]); the mail cycle by a later phase.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use gleaner_feeds::Pipeline;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, interval};

type JobFuture = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>;
type JobFn = Arc<dyn Fn() -> JobFuture + Send + Sync>;

/// A recurring unit of work.
pub struct Job {
    name: String,
    interval: Duration,
    run: JobFn,
}

impl Job {
    /// Creates a job that calls `run` every `interval`.
    ///
    /// # Panics
    ///
    /// Panics if `interval` is zero.
    pub fn new<F, Fut>(name: impl Into<String>, interval: Duration, run: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        assert!(!interval.is_zero(), "job interval must be non-zero");
        Self {
            name: name.into(),
            interval,
            run: Arc::new(move || Box::pin(run())),
        }
    }
}

/// The recurring feed job: fetch every feed, then score what is new.
pub fn feed_cycle_job(pipeline: Arc<Pipeline>, interval: Duration) -> Job {
    Job::new("feed_cycle", interval, move || {
        let pipeline = Arc::clone(&pipeline);
        async move {
            let report = pipeline.run_cycle().await?;
            if let Some(reason) = &report.score.aborted {
                tracing::warn!(%reason, "feed scoring did not run");
            }
            Ok(())
        }
    })
}

/// Runs an extra feed cycle whenever `notify` fires (a feed was added in the web interface).
/// Bursts collapse into one pending run. Abort the returned handle to stop it.
pub fn refresh_on_notify(pipeline: Arc<Pipeline>, notify: Arc<Notify>) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            notify.notified().await;
            match pipeline.run_cycle().await {
                Ok(report) => {
                    if let Some(reason) = &report.score.aborted {
                        tracing::warn!(%reason, "feed scoring did not run");
                    }
                }
                Err(error) => tracing::warn!(%error, "feed refresh failed"),
            }
        }
    })
}

/// Collects jobs and starts them.
#[derive(Default)]
pub struct Scheduler {
    jobs: Vec<Job>,
}

impl Scheduler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a job.
    pub fn add(&mut self, job: Job) {
        self.jobs.push(job);
    }

    /// Number of registered jobs.
    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    /// Starts every job on the current tokio runtime.
    pub fn spawn(self) -> SchedulerHandle {
        let (shutdown, signal) = watch::channel(false);
        let tasks = self
            .jobs
            .into_iter()
            .map(|job| tokio::spawn(run_job(job, signal.clone())))
            .collect();
        SchedulerHandle { shutdown, tasks }
    }
}

/// Handle to running jobs.
pub struct SchedulerHandle {
    shutdown: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

impl SchedulerHandle {
    /// Stops all jobs after their current run finishes and waits for them.
    pub async fn shutdown(self) {
        // A send error only means every job loop already ended.
        let _ = self.shutdown.send(true);
        for task in self.tasks {
            if let Err(err) = task.await {
                tracing::error!(error = %err, "scheduler task ended abnormally");
            }
        }
    }
}

async fn run_job(job: Job, mut shutdown: watch::Receiver<bool>) {
    let mut ticker = interval(job.interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                // Run in its own task so a panic is contained and reported.
                match tokio::spawn((job.run)()).await {
                    Ok(Ok(())) => tracing::debug!(job = %job.name, "job finished"),
                    Ok(Err(err)) => tracing::warn!(job = %job.name, error = %format!("{err:#}"), "job failed"),
                    Err(err) => tracing::error!(job = %job.name, error = %err, "job panicked"),
                }
            }
            _ = shutdown.changed() => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn counting_job(counter: &Arc<AtomicUsize>, fail: bool) -> Job {
        let counter = Arc::clone(counter);
        Job::new("count", Duration::from_secs(10), move || {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                if fail {
                    anyhow::bail!("boom");
                }
                Ok(())
            }
        })
    }

    #[tokio::test(start_paused = true)]
    async fn runs_immediately_then_on_every_interval_until_shutdown() {
        let counter = Arc::new(AtomicUsize::new(0));
        let mut scheduler = Scheduler::new();
        scheduler.add(counting_job(&counter, false));
        assert_eq!(scheduler.len(), 1);
        let handle = scheduler.spawn();

        tokio::time::sleep(Duration::from_secs(25)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 3, "ticks at 0s, 10s, 20s");

        handle.shutdown().await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 3, "no runs after shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_job_keeps_running() {
        let counter = Arc::new(AtomicUsize::new(0));
        let mut scheduler = Scheduler::new();
        scheduler.add(counting_job(&counter, true));
        let handle = scheduler.spawn();

        tokio::time::sleep(Duration::from_secs(25)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 3);
        handle.shutdown().await;
    }

    #[test]
    #[should_panic(expected = "non-zero")]
    fn zero_interval_is_rejected_up_front() {
        let _ = Job::new("zero", Duration::ZERO, || async { Ok(()) });
    }

    #[tokio::test]
    async fn empty_scheduler_shuts_down_cleanly() {
        let scheduler = Scheduler::new();
        assert!(scheduler.is_empty());
        scheduler.spawn().shutdown().await;
    }
}
