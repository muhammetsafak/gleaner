//! Background scheduler: runs named jobs on fixed intervals until shut down.
//!
//! Jobs run once immediately at start and then every `interval`. A failing or panicking job is
//! logged and retried on its next tick; it never takes the scheduler down. The feed cycle is
//! registered by `gleaner serve` (see [`feed_cycle_job`]), and so is the mail cycle (see
//! [`mail_cycle_job`]).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gleaner_feeds::Pipeline;
use gleaner_mail::Pipeline as MailPipeline;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval};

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

/// Least time between two regenerations of the daily mail digest. Every regeneration costs one
/// AI call per provider, so a busy mailbox must not rewrite it on every cycle.
pub const DIGEST_MIN_GAP: Duration = Duration::from_secs(60 * 60);

/// Decides when the mail job rewrites the digest: only after new mail was triaged, and not more
/// often than [`DIGEST_MIN_GAP`].
#[derive(Debug, Default)]
struct DigestGate {
    /// Mail was triaged since the digest was last written successfully.
    stale: bool,
    last_attempt: Option<Instant>,
}

impl DigestGate {
    fn note_triaged(&mut self, triaged: usize) {
        if triaged > 0 {
            self.stale = true;
        }
    }

    fn is_due(&self, now: Instant) -> bool {
        self.stale
            && self
                .last_attempt
                .is_none_or(|last| now.duration_since(last) >= DIGEST_MIN_GAP)
    }

    /// Records an attempt. A digest that failed or hit the call limit stays stale and is tried
    /// again after the gap.
    fn attempted(&mut self, now: Instant, complete: bool) {
        self.last_attempt = Some(now);
        self.stale = !complete;
    }
}

/// The recurring mail job: sync every enabled account and triage what is new, then (when new
/// mail was triaged and the gap allows) refresh the daily digest.
pub fn mail_cycle_job(pipeline: Arc<MailPipeline>, interval: Duration) -> Job {
    let gate = Arc::new(Mutex::new(DigestGate::default()));
    Job::new("mail_cycle", interval, move || {
        let pipeline = Arc::clone(&pipeline);
        let gate = Arc::clone(&gate);
        async move {
            let report = pipeline.run_cycle().await?;
            for account in report.accounts.iter().filter(|a| a.error.is_some()) {
                tracing::warn!(account = account.account_id, "mail sync failed");
            }
            for error in &report.triage.errors {
                tracing::warn!(%error, "mail triage problem");
            }

            let due = {
                let mut gate = gate.lock().unwrap_or_else(|p| p.into_inner());
                gate.note_triaged(report.triage.triaged);
                gate.is_due(Instant::now())
            };
            if due {
                let outcome = pipeline.digest(None).await;
                let complete = match &outcome {
                    Ok(digest) => digest.errors.is_empty() && !digest.limit_reached,
                    Err(_) => false,
                };
                gate.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .attempted(Instant::now(), complete);
                for error in outcome?.errors {
                    tracing::warn!(%error, "mail digest problem");
                }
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

    #[test]
    fn the_digest_gate_waits_for_new_mail_and_for_the_gap() {
        let start = Instant::now();
        let mut gate = DigestGate::default();
        assert!(!gate.is_due(start), "nothing triaged yet");

        gate.note_triaged(0);
        assert!(
            !gate.is_due(start),
            "a cycle that triaged nothing changes nothing"
        );

        gate.note_triaged(3);
        assert!(gate.is_due(start), "first digest is not held back");
        gate.attempted(start, true);
        assert!(
            !gate.is_due(start + DIGEST_MIN_GAP * 2),
            "complete and nothing new"
        );

        gate.note_triaged(1);
        assert!(!gate.is_due(start + DIGEST_MIN_GAP / 2), "inside the gap");
        assert!(gate.is_due(start + DIGEST_MIN_GAP), "gap over");
    }

    #[test]
    fn an_incomplete_digest_is_tried_again_after_the_gap() {
        let start = Instant::now();
        let mut gate = DigestGate::default();
        gate.note_triaged(1);
        gate.attempted(start, false);
        assert!(!gate.is_due(start + Duration::from_secs(60)));
        assert!(gate.is_due(start + DIGEST_MIN_GAP));
    }

    mod mail_job {
        use std::sync::Arc;

        use chrono::Utc;
        use gleaner_ai::{FakeProvider, Registry, Task};
        use gleaner_core::config::MailConfig;
        use gleaner_core::{Database, Secrets};
        use gleaner_mail::parse::ParsedMessage;
        use gleaner_mail::{
            AccountConfig, AuthMethod, Checkpoint, FetchBatch, FetchedMessage, MailStore, NewRule,
            PolicyStore, Security,
        };

        use super::*;

        const ANSWER: &str = r#"{"category":"urgent","reason":"r","summary":"Needs an answer.","expected_action":"Reply","deadline":"2026-11-28"}"#;

        /// One stored mail that a rule lets `fake` see; the account has no password, so the sync
        /// part of every cycle fails and only triage works on what is stored.
        fn pipeline() -> (Arc<MailPipeline>, FakeProvider, MailStore) {
            let db = Database::open_in_memory().expect("db");
            let store = MailStore::new(db.clone());
            let account = store
                .insert_account(&AccountConfig {
                    name: "work".into(),
                    email: "me@example.com".into(),
                    host: "imap.example.com".into(),
                    port: 993,
                    security: Security::Tls,
                    auth: AuthMethod::Password,
                    username: "me@example.com".into(),
                    folders: vec!["INBOX".into()],
                })
                .expect("account");
            PolicyStore::new(db.clone())
                .upsert_rule(&NewRule::for_account(account.id, vec!["fake".into()]))
                .expect("rule");
            store
                .apply_batch(
                    account.id,
                    "INBOX",
                    &FetchBatch {
                        uid_validity: 1,
                        reset: false,
                        checkpoint: Checkpoint {
                            uid_validity: 1,
                            last_uid: 1,
                        },
                        messages: vec![FetchedMessage {
                            uid: 1,
                            size: 10,
                            seen: false,
                            received_at: Some(Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()),
                            message: ParsedMessage {
                                subject: "Hello".into(),
                                from_addr: "a@example.org".into(),
                                body_text: "body".into(),
                                ..ParsedMessage::default()
                            },
                        }],
                        has_more: false,
                    },
                )
                .expect("store");

            let fake = FakeProvider::new("fake")
                .with_response(Task::MailClassify, ANSWER)
                .with_response(Task::Digest, r#"{"overview":"One mail needs you."}"#);
            let mut registry = Registry::new();
            registry.insert(Arc::new(fake.clone()));
            registry.route(Task::MailClassify, "fake").expect("route");
            registry.route(Task::MailSummarize, "fake").expect("route");
            registry.route(Task::Digest, "fake").expect("route");
            let pipeline = MailPipeline::new(
                db,
                Arc::new(registry),
                MailConfig::default(),
                Secrets::in_memory(),
            );
            (Arc::new(pipeline), fake, store)
        }

        #[tokio::test(start_paused = true)]
        async fn the_job_syncs_triages_and_writes_the_digest_once_per_gap() {
            let (pipeline, fake, _store) = pipeline();
            let job = mail_cycle_job(Arc::clone(&pipeline), Duration::from_secs(600));

            (job.run)().await.expect("first cycle");
            assert_eq!(
                fake.calls_for(Task::MailClassify),
                1,
                "the mail was triaged"
            );
            assert_eq!(fake.calls_for(Task::Digest), 1, "and a digest was written");
            let today = Utc::now().date_naive();
            let digest = pipeline.digest_store().get(today).unwrap().expect("digest");
            assert_eq!(digest.sections[0].overview, "One mail needs you.");

            // A cycle with nothing new: no triage call, no digest call.
            (job.run)().await.expect("second cycle");
            assert_eq!(fake.calls_for(Task::MailClassify), 1);
            assert_eq!(fake.calls_for(Task::Digest), 1);
        }
    }

    #[tokio::test]
    async fn empty_scheduler_shuts_down_cleanly() {
        let scheduler = Scheduler::new();
        assert!(scheduler.is_empty());
        scheduler.spawn().shutdown().await;
    }
}
