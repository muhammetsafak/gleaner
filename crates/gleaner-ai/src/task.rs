//! The kinds of work the application asks an AI provider to do.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::provider::AiError;

/// A unit of AI work. Configuration routes each task to a named provider
/// (`[ai.tasks] mail_classify = "local"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Task {
    MailClassify,
    MailSummarize,
    MailDraft,
    FeedScore,
    Digest,
}

impl Task {
    /// Every task, in a stable order.
    pub const ALL: [Task; 5] = [
        Task::MailClassify,
        Task::MailSummarize,
        Task::MailDraft,
        Task::FeedScore,
        Task::Digest,
    ];

    /// The name used in configuration and logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Task::MailClassify => "mail_classify",
            Task::MailSummarize => "mail_summarize",
            Task::MailDraft => "mail_draft",
            Task::FeedScore => "feed_score",
            Task::Digest => "digest",
        }
    }
}

impl fmt::Display for Task {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Task {
    type Err = AiError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Task::ALL
            .into_iter()
            .find(|task| task.as_str() == name)
            .ok_or_else(|| AiError::UnknownTask(name.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for task in Task::ALL {
            assert_eq!(task.as_str().parse::<Task>().unwrap(), task);
            assert_eq!(task.to_string(), task.as_str());
        }
    }

    #[test]
    fn unknown_name_is_rejected() {
        assert!(matches!(
            "mail_delete".parse::<Task>(),
            Err(AiError::UnknownTask(name)) if name == "mail_delete"
        ));
    }
}
