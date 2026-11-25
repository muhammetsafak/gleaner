//! Adapter for the Claude Code CLI (`claude -p`), which lets a Claude subscription serve
//! AI calls.
//!
//! The prompt goes in through stdin, never through the argument list (arguments are visible
//! to every local process and have length limits). The CLI is isolated from the user's own
//! Claude Code setup: all built-in tools are off (`--tools ""`), no MCP server is loaded
//! (`--strict-mcp-config` with no `--mcp-config`), and `--safe-mode` drops CLAUDE.md, hooks,
//! skills, plugins and custom commands, and `--setting-sources ""` loads no settings file at
//! all, so the user's own preferences (for example the `language` setting) cannot change
//! the answers: the same prompt gives the same output on every machine. Mail content that
//! tries to talk the model into acting has nothing to act with. Authentication and model
//! selection still work, which is what lets a subscription serve the calls (`--bare` would
//! break that). Prompts that need a particular output language must say so themselves.
//!
//! On timeout the child process and everything it started is killed: `taskkill /T` on
//! Windows (the npm install of `claude` is a `.cmd` wrapper around `node`), a process-group
//! kill elsewhere.
//!
//! On Windows a bare command name (`claude`) is resolved through `PATH` and `PATHEXT`, so
//! the `claude.cmd` that npm installs is found; Rust would only try `claude.exe`.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use gleaner_core::config::ProviderConfig;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::provider::{AiError, AiProvider, CallPolicy, Request, Response, Usage};
use crate::schema::{self, Output, Prepared};

const DEFAULT_COMMAND: &str = "claude";
/// Largest stdout/stderr the adapter will buffer.
const MAX_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_ERROR_CHARS: usize = 200;

/// Runs `claude -p --output-format json` once per call.
pub struct ClaudeCliProvider {
    name: String,
    command: String,
    model: Option<String>,
    policy: CallPolicy,
}

impl fmt::Debug for ClaudeCliProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaudeCliProvider")
            .field("name", &self.name)
            .field("command", &self.command)
            .field("model", &self.model)
            .finish()
    }
}

impl ClaudeCliProvider {
    pub fn new(name: &str, config: &ProviderConfig) -> Result<Self, AiError> {
        let command = config
            .command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .unwrap_or(DEFAULT_COMMAND);
        Ok(Self {
            name: name.to_owned(),
            command: command.to_owned(),
            model: config
                .model
                .clone()
                .filter(|model| !model.trim().is_empty()),
            policy: CallPolicy::from_config(config),
        })
    }

    /// Replaces the timeout/retry policy.
    pub fn with_policy(mut self, policy: CallPolicy) -> Self {
        self.policy = policy;
        self
    }

    fn args(&self) -> Vec<String> {
        let mut args: Vec<String> = [
            "-p",
            "--output-format",
            "json",
            "--tools",
            "",
            "--no-session-persistence",
            "--safe-mode",
            "--strict-mcp-config",
            "--setting-sources",
            "",
        ]
        .map(str::to_owned)
        .into();
        if let Some(model) = &self.model {
            args.push("--model".to_owned());
            args.push(model.clone());
        }
        args
    }

    /// One process run: write the input, collect stdout, return the CLI's answer envelope.
    ///
    /// Everything happens in this future so that dropping it (the policy does that on
    /// timeout) runs the `KillTree` guard, which ends the whole process tree.
    async fn run_once(&self, input: &str) -> Result<Envelope, AiError> {
        let mut command = Command::new(resolve_command(&self.command));
        command
            .args(self.args())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Do not pick up a project's CLAUDE.md or settings from wherever we run.
            .current_dir(std::env::temp_dir());
        // `KillTree` ends the whole tree. Tokio's own `kill_on_drop` is left off on purpose: it
        // would kill only the direct child, and if that happened first `taskkill /T` could no
        // longer find the descendants through their dead parent.
        #[cfg(not(any(windows, unix)))]
        command.kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().map_err(|error| {
            AiError::Process(format!("cannot start '{}': {}", self.command, error.kind()))
        })?;
        let mut guard = KillTree(child.id());

        let mut stdin = child.stdin.take().expect("stdin was requested as piped");
        let mut stdout = child.stdout.take().expect("stdout was requested as piped");
        let mut stderr = child.stderr.take().expect("stderr was requested as piped");

        let write_input = async move {
            // The process may exit without reading everything; its exit status tells the story.
            let _ = stdin.write_all(input.as_bytes()).await;
            let _ = stdin.shutdown().await;
            drop(stdin);
        };
        let read_stdout = async move {
            let mut buffer = Vec::new();
            let _ = (&mut stdout)
                .take(MAX_OUTPUT_BYTES + 1)
                .read_to_end(&mut buffer)
                .await;
            buffer
        };
        let read_stderr = async move {
            let mut buffer = Vec::new();
            let _ = (&mut stderr)
                .take(MAX_OUTPUT_BYTES + 1)
                .read_to_end(&mut buffer)
                .await;
            buffer
        };

        let (status, (), out, err) =
            tokio::join!(child.wait(), write_input, read_stdout, read_stderr);
        // The process is gone; its id may be reused, so it must not be killed any more.
        guard.disarm();
        let status =
            status.map_err(|error| AiError::Process(format!("wait failed: {}", error.kind())))?;

        // Size first: a child that overflows the cap dies of a broken pipe, and "exited with
        // ..." would hide the real cause.
        if out.len() as u64 > MAX_OUTPUT_BYTES {
            return Err(AiError::BadResponse("the output is too large".into()));
        }
        if !status.success() {
            let detail = String::from_utf8_lossy(&err);
            let detail: String = detail.trim().chars().take(MAX_ERROR_CHARS).collect();
            return Err(process_error(format!("exited with {status}: {detail}")));
        }
        let envelope = parse_envelope(&out)?;
        if envelope.is_error {
            let detail = envelope.result.as_deref().unwrap_or_default();
            let detail: String = detail.trim().chars().take(MAX_ERROR_CHARS).collect();
            return Err(process_error(format!("claude reported an error: {detail}")));
        }
        Ok(envelope)
    }

    fn interpret(&self, prepared: &Prepared, envelope: Envelope) -> Result<Response, AiError> {
        let result = envelope.result.unwrap_or_default();
        if result.trim().is_empty() {
            return Err(AiError::BadResponse("the answer contains no text".into()));
        }
        let (text, json) = prepared.finish(Output::Text(result))?;
        Ok(Response {
            text,
            json,
            provider: self.name.clone(),
            model: envelope.model.or_else(|| self.model.clone()),
            usage: envelope.usage.map(|usage| Usage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
            }),
        })
    }
}

#[async_trait]
impl AiProvider for ClaudeCliProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn complete(&self, request: &Request) -> Result<Response, AiError> {
        let prepared = schema::prepare(request)?;
        let input = compose_input(request);
        let envelope = self
            .policy
            .run(&self.name, || self.run_once(&input))
            .await?;
        self.interpret(&prepared, envelope)
    }
}

/// Hides the console window a background service would otherwise flash.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Substrings of CLI error text that mean "try again later" (overload, rate limit, a
/// dropped connection) rather than "this will never work" (credits, auth, bad flags).
const TRANSIENT_MARKERS: [&str; 12] = [
    "overloaded",
    "rate limit",
    "rate_limit",
    "too many requests",
    "temporarily",
    "econnreset",
    "etimedout",
    " 429",
    " 502",
    " 503",
    " 504",
    " 529",
];

/// Classifies a CLI failure so the retry policy can tell transient errors from permanent ones.
fn process_error(message: String) -> AiError {
    let lowered = message.to_lowercase();
    if TRANSIENT_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
    {
        AiError::Transient(message)
    } else {
        AiError::Process(message)
    }
}

/// Kills a process and all its descendants when dropped while armed. Dropping the attempt
/// future (timeout, cancellation) is what triggers it.
struct KillTree(Option<u32>);

impl KillTree {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for KillTree {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            // `taskkill` takes a noticeable fraction of a second; do not stall the async
            // runtime thread that is dropping us.
            std::thread::spawn(move || kill_tree(pid));
        }
    }
}

#[cfg(windows)]
fn kill_tree(pid: u32) {
    use std::os::windows::process::CommandExt;

    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

/// The child leads its own process group (`process_group(0)`), so `-pid` addresses the
/// whole group.
#[cfg(unix)]
fn kill_tree(pid: u32) {
    let _ = std::process::Command::new("kill")
        .args(["-KILL", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(any(windows, unix)))]
fn kill_tree(_pid: u32) {}

/// Resolves the executable to spawn. On Windows a bare name is looked up in `PATH` with each
/// `PATHEXT` extension, because Rust only appends `.exe` and would miss npm's `claude.cmd`.
/// Elsewhere, and for names that already contain a path or an extension, the command is
/// used as written.
fn resolve_command(command: &str) -> OsString {
    #[cfg(windows)]
    {
        let dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default();
        let pathext = std::env::var("PATHEXT").unwrap_or_default();
        if let Some(found) = resolve_in_path(command, &dirs, &pathext, |path| path.is_file()) {
            return found.into_os_string();
        }
    }
    OsString::from(command)
}

/// Pure part of the Windows lookup (platform independent so it can be unit tested): the first
/// `dir/command<ext>` that exists, for `ext` in `pathext`. `None` when the command already
/// has a directory part or an extension, or nothing matches.
#[cfg_attr(not(windows), allow(dead_code))]
fn resolve_in_path(
    command: &str,
    dirs: &[PathBuf],
    pathext: &str,
    exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if command.contains(['/', '\\', ':']) || Path::new(command).extension().is_some() {
        return None;
    }
    let pathext = if pathext.trim().is_empty() {
        ".COM;.EXE;.BAT;.CMD"
    } else {
        pathext
    };
    for dir in dirs {
        for extension in pathext.split(';').filter(|extension| !extension.is_empty()) {
            let candidate = dir.join(format!("{command}{extension}"));
            if exists(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// The text sent on stdin: system instructions, the prompt, and, for structured output,
/// the schema the answer must follow.
fn compose_input(request: &Request) -> String {
    let mut input = String::new();
    if let Some(system) = &request.system {
        input.push_str(system.trim_end());
        input.push_str("\n\n");
    }
    input.push_str(&request.prompt);
    if let Some(schema) = &request.schema {
        input.push_str(
            "\n\n---\nAnswer with a single JSON document that conforms to this JSON Schema. \
             Output only the JSON, with no commentary and no code fences.\n",
        );
        input.push_str(&schema.to_string());
    }
    input
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    is_error: bool,
    result: Option<String>,
    model: Option<String>,
    usage: Option<CliUsage>,
}

#[derive(Deserialize)]
struct CliUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}

/// Reads the CLI's JSON output: a single result object, or (in verbose modes) an array of
/// events whose last `result` event is the answer.
fn parse_envelope(stdout: &[u8]) -> Result<Envelope, AiError> {
    let value: Value = serde_json::from_slice(stdout)
        .map_err(|_| AiError::BadResponse("the CLI output is not JSON".into()))?;
    let object = match value {
        Value::Array(events) => events
            .into_iter()
            .rev()
            .find(|event| event.get("type").and_then(Value::as_str) == Some("result"))
            .ok_or_else(|| AiError::BadResponse("the CLI output has no result event".into()))?,
        other => other,
    };
    serde_json::from_value(object)
        .map_err(|_| AiError::BadResponse("the CLI result has an unexpected shape".into()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::task::Task;

    #[test]
    fn input_carries_system_prompt_and_schema() {
        let request = Request::new(Task::MailClassify, "the mail body")
            .with_system("You classify mail.")
            .with_schema(json!({"type": "object"}));
        let input = compose_input(&request);
        assert!(input.starts_with("You classify mail.\n\nthe mail body"));
        assert!(input.ends_with(r#"{"type":"object"}"#));
    }

    #[test]
    fn resolves_bare_names_through_pathext() {
        let dirs = [PathBuf::from("first"), PathBuf::from("second")];
        let only_cmd = |path: &Path| path == Path::new("second").join("claude.CMD");
        assert_eq!(
            resolve_in_path("claude", &dirs, ".COM;.EXE;.BAT;.CMD", only_cmd),
            Some(Path::new("second").join("claude.CMD"))
        );
        // An empty PATHEXT falls back to the Windows default.
        let only_exe = |path: &Path| path == Path::new("first").join("claude.EXE");
        assert_eq!(
            resolve_in_path("claude", &dirs, "", only_exe),
            Some(Path::new("first").join("claude.EXE"))
        );
        // Earlier extensions win within one directory.
        let both = |path: &Path| path.starts_with("first");
        assert_eq!(
            resolve_in_path("claude", &dirs, ".EXE;.CMD", both),
            Some(Path::new("first").join("claude.EXE"))
        );
        assert_eq!(resolve_in_path("claude", &dirs, ".EXE", |_| false), None);
    }

    #[test]
    fn explicit_paths_and_extensions_are_left_alone() {
        let dirs = [PathBuf::from("first")];
        for command in ["claude.cmd", r"C:\tools\claude", "./claude", "bin/claude"] {
            assert_eq!(
                resolve_in_path(command, &dirs, ".EXE", |_| true),
                None,
                "{command}"
            );
        }
    }

    #[test]
    fn transient_cli_errors_are_retryable_and_permanent_ones_are_not() {
        for message in [
            "claude reported an error: API Error: 529 overloaded_error",
            "exited with exit code: 1: Rate limit reached",
            "exited with exit code: 1: ECONNRESET",
        ] {
            assert!(
                process_error(message.to_owned()).is_retryable(),
                "{message}"
            );
        }
        for message in [
            "claude reported an error: credit balance is too low",
            "exited with exit code: 3: boom",
        ] {
            assert!(
                !process_error(message.to_owned()).is_retryable(),
                "{message}"
            );
        }
    }

    #[test]
    fn envelope_accepts_object_and_event_array() {
        let single =
            parse_envelope(br#"{"type":"result","result":"hi","is_error":false}"#).unwrap();
        assert_eq!(single.result.as_deref(), Some("hi"));
        let array = parse_envelope(
            br#"[{"type":"system"},{"type":"result","result":"last","is_error":false}]"#,
        )
        .unwrap();
        assert_eq!(array.result.as_deref(), Some("last"));
        assert!(parse_envelope(b"plain text").is_err());
    }
}
