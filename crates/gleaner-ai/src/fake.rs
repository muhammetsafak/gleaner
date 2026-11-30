//! A deterministic provider for tests and QA. It never touches the network or a process.
//!
//! Unscripted calls answer with a fixed text, or, when the request has a schema, with a
//! minimal document that satisfies it. Scripted answers go through the same validation as
//! real output, so a test can check how callers react to a malformed answer.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;

use crate::provider::{AiError, AiProvider, Request, Response};
use crate::schema::{self, Output};
use crate::task::Task;

/// How many requests are kept. `kind = "fake"` is a valid config entry, so a long-running
/// QA instance must not accumulate every prompt it ever saw.
const MAX_RECORDED_REQUESTS: usize = 256;

#[derive(Default)]
struct State {
    /// Answers consumed first-in first-out, regardless of task.
    queue: VecDeque<Result<String, AiError>>,
    /// Fixed answers that repeat for every call of a task.
    fixed: HashMap<Task, String>,
    /// The most recent requests, capped at `MAX_RECORDED_REQUESTS`.
    requests: VecDeque<Request>,
    /// Calls per task; unlike `requests` this never forgets.
    task_calls: HashMap<Task, usize>,
}

struct Inner {
    name: String,
    calls: AtomicUsize,
    state: Mutex<State>,
}

/// Cheap to clone; clones share the call counter and script, so a test can keep a handle
/// while the registry owns another.
#[derive(Clone)]
pub struct FakeProvider {
    inner: Arc<Inner>,
}

impl FakeProvider {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(Inner {
                name: name.into(),
                calls: AtomicUsize::new(0),
                state: Mutex::new(State::default()),
            }),
        }
    }

    /// Every call of `task` answers with `text` (unless a queued answer is pending).
    pub fn with_response(self, task: Task, text: impl Into<String>) -> Self {
        self.state().fixed.insert(task, text.into());
        self
    }

    /// Adds a one-shot answer for the next unanswered call, whatever its task.
    pub fn queue_response(&self, text: impl Into<String>) {
        self.state().queue.push_back(Ok(text.into()));
    }

    /// Makes the next unanswered call fail with `error`.
    pub fn queue_error(&self, error: AiError) {
        self.state().queue.push_back(Err(error));
    }

    /// Number of `complete` calls so far, including failed ones.
    pub fn calls(&self) -> usize {
        self.inner.calls.load(Ordering::SeqCst)
    }

    /// Number of calls made for `task`.
    pub fn calls_for(&self, task: Task) -> usize {
        self.state().task_calls.get(&task).copied().unwrap_or(0)
    }

    /// The most recent requests (at most 256), oldest first.
    pub fn requests(&self) -> Vec<Request> {
        self.state().requests.iter().cloned().collect()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // A poisoned lock only means another test thread panicked; the data is still usable.
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait]
impl AiProvider for FakeProvider {
    fn name(&self) -> &str {
        &self.inner.name
    }

    async fn complete(&self, request: &Request) -> Result<Response, AiError> {
        self.inner.calls.fetch_add(1, Ordering::SeqCst);
        let prepared = schema::prepare(request)?;

        let scripted = {
            let mut state = self.state();
            if state.requests.len() == MAX_RECORDED_REQUESTS {
                state.requests.pop_front();
            }
            state.requests.push_back(request.clone());
            *state.task_calls.entry(request.task).or_default() += 1;
            match state.queue.pop_front() {
                Some(entry) => Some(entry),
                None => state.fixed.get(&request.task).cloned().map(Ok),
            }
        };
        let output = match scripted {
            Some(Err(error)) => return Err(error),
            Some(Ok(text)) => Output::Text(text),
            None => match &request.schema {
                Some(schema) => Output::Json(schema::sample_value(schema)),
                None => Output::Text(format!("[fake:{}] {}", self.inner.name, request.task)),
            },
        };
        let (text, json) = prepared.finish(output)?;
        Ok(Response {
            text,
            json,
            provider: self.inner.name.clone(),
            model: Some("fake".to_owned()),
            usage: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn counts_calls_and_records_requests() {
        let fake = FakeProvider::new("fake");
        fake.complete(&Request::new(Task::Digest, "a"))
            .await
            .unwrap();
        fake.complete(&Request::new(Task::FeedScore, "b"))
            .await
            .unwrap();
        fake.complete(&Request::new(Task::Digest, "c"))
            .await
            .unwrap();
        assert_eq!(fake.calls(), 3);
        assert_eq!(fake.calls_for(Task::Digest), 2);
        assert_eq!(fake.requests()[1].prompt, "b");
    }

    #[tokio::test]
    async fn only_recent_requests_are_kept_but_counts_stay_exact() {
        let fake = FakeProvider::new("fake");
        for index in 0..(MAX_RECORDED_REQUESTS + 10) {
            fake.complete(&Request::new(Task::Digest, format!("prompt {index}")))
                .await
                .unwrap();
        }
        let kept = fake.requests();
        assert_eq!(kept.len(), MAX_RECORDED_REQUESTS);
        assert_eq!(kept[0].prompt, "prompt 10");
        assert_eq!(fake.calls(), MAX_RECORDED_REQUESTS + 10);
        assert_eq!(fake.calls_for(Task::Digest), MAX_RECORDED_REQUESTS + 10);
    }

    #[tokio::test]
    async fn unscripted_structured_calls_conform_to_the_schema() {
        let fake = FakeProvider::new("fake");
        let schema = json!({
            "type": "object",
            "required": ["label"],
            "properties": {"label": {"enum": ["spam", "ham"]}}
        });
        let response = fake
            .complete(&Request::new(Task::MailClassify, "x").with_schema(schema))
            .await
            .unwrap();
        assert_eq!(response.json.unwrap(), json!({"label": "spam"}));
    }

    #[tokio::test]
    async fn scripted_answers_are_validated_too() {
        let fake = FakeProvider::new("fake");
        fake.queue_response("not json at all");
        let schema = json!({"type": "object"});
        let error = fake
            .complete(&Request::new(Task::MailClassify, "x").with_schema(schema))
            .await
            .unwrap_err();
        assert!(matches!(error, AiError::OutputNotJson(_)));
        assert_eq!(fake.calls(), 1);
    }

    #[tokio::test]
    async fn queued_answers_come_before_fixed_ones() {
        let fake = FakeProvider::new("fake").with_response(Task::Digest, "fixed");
        fake.queue_response("once");
        fake.queue_error(AiError::Transport("down".into()));
        let request = Request::new(Task::Digest, "x");
        assert_eq!(fake.complete(&request).await.unwrap().text, "once");
        assert!(fake.complete(&request).await.is_err());
        assert_eq!(fake.complete(&request).await.unwrap().text, "fixed");
        assert_eq!(fake.complete(&request).await.unwrap().text, "fixed");
    }
}
