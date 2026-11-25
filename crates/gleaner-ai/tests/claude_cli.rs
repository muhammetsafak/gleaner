//! `ClaudeCliProvider` against a fake `claude` executable.
//!
//! The fake is a tiny program compiled once per test run with `rustc`, so the same test
//! works on every platform (no shell or batch scripts). Next to its own executable it reads
//! `mode.txt` and `response.json`, and it records what it was given in `args.txt` and
//! `stdin.txt`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use gleaner_ai::{AiError, AiProvider, CallPolicy, ClaudeCliProvider, Request, Task};
use gleaner_core::config::{ProviderConfig, ProviderKind};
use serde_json::{Value, json};

const FAKE_CLAUDE_SOURCE: &str = r#"
use std::io::Read;
use std::time::Duration;

fn main() {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    let mut stdin = String::new();
    std::io::stdin().read_to_string(&mut stdin).unwrap();
    let args: Vec<String> = std::env::args().skip(1).collect();
    fs::write(dir.join("args.txt"), args.join("\n")).unwrap();
    fs::write(dir.join("stdin.txt"), &stdin).unwrap();
    {
        use std::io::Write;
        let mut count = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("count.txt"))
            .unwrap();
        count.write_all(b"x").unwrap();
    }
    let mode = fs::read_to_string(dir.join("mode.txt")).unwrap_or_default();
    match mode.trim() {
        "sleep" => {
            fs::write(dir.join("pid.txt"), std::process::id().to_string()).unwrap();
            std::thread::sleep(Duration::from_secs(30));
            fs::write(dir.join("finished.txt"), "done").unwrap();
        }
        "fail" => {
            eprintln!("boom: something broke");
            std::process::exit(3);
        }
        "garbage" => print!("this is not json"),
        _ => print!("{}", fs::read_to_string(dir.join("response.json")).unwrap()),
    }
}
"#;

/// Compiles the fake once and returns its path.
fn fake_binary() -> &'static Path {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fake-claude-build");
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("fake_claude.rs");
        let source_text = format!("use std::fs;\n{FAKE_CLAUDE_SOURCE}");
        fs::write(&source, source_text).unwrap();
        let binary = dir.join(format!("fake-claude{}", std::env::consts::EXE_SUFFIX));
        let status = Command::new("rustc")
            .args(["--edition", "2021", "-o"])
            .arg(&binary)
            .arg(&source)
            // Run from the workspace so the pinned toolchain applies.
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status()
            .expect("rustc must be available to build the fake claude executable");
        assert!(status.success(), "building the fake claude failed");
        binary
    })
}

/// A private copy of the fake with its control files.
struct Fixture {
    dir: tempfile::TempDir,
    binary: PathBuf,
}

impl Fixture {
    fn new(mode: &str, response: Option<Value>) -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let binary = dir
            .path()
            .join(format!("claude{}", std::env::consts::EXE_SUFFIX));
        fs::copy(fake_binary(), &binary).unwrap();
        fs::write(dir.path().join("mode.txt"), mode).unwrap();
        if let Some(response) = response {
            fs::write(dir.path().join("response.json"), response.to_string()).unwrap();
        }
        Self { dir, binary }
    }

    fn envelope(result: &str) -> Value {
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": result,
            "usage": {"input_tokens": 5, "output_tokens": 3}
        })
    }

    fn provider(&self) -> ClaudeCliProvider {
        let config = ProviderConfig {
            kind: ProviderKind::ClaudeCli,
            model: None,
            base_url: None,
            command: Some(self.binary.to_string_lossy().into_owned()),
            timeout_secs: 30,
            max_retries: 0,
        };
        ClaudeCliProvider::new("sub", &config).unwrap()
    }

    /// Like `new`, but the executable is reached through a `claude.cmd` wrapper, the way an
    /// npm install of Claude Code looks on Windows: `cmd.exe` starts the real program as a
    /// child process.
    #[cfg(windows)]
    fn new_cmd_wrapper(mode: &str, response: Option<Value>) -> Self {
        let fixture = Self::new(mode, response);
        let wrapper = fixture.dir.path().join("claude.cmd");
        fs::write(&wrapper, "@echo off\r\n\"%~dp0claude.exe\" %*\r\n").unwrap();
        Self {
            binary: wrapper,
            ..fixture
        }
    }

    fn calls(&self) -> usize {
        self.read("count.txt").len()
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }
}

/// Whether the process with this id still exists.
fn process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .expect("tasklist must be available");
        String::from_utf8_lossy(&output.stdout).contains(&pid.to_string())
    }
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|status| status.success())
    }
}

/// Polls until the fake (whose pid it recorded) is gone or `limit` passes. Returns whether it
/// died. Killing a process tree can take a moment on a busy machine, so this waits rather
/// than sleeping a fixed time.
async fn wait_until_dead(fixture: &Fixture, limit: Duration) -> bool {
    let pid: u32 = fixture
        .read("pid.txt")
        .trim()
        .parse()
        .expect("the fake must have recorded its pid before hanging");
    let deadline = std::time::Instant::now() + limit;
    while std::time::Instant::now() < deadline {
        if !process_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

#[tokio::test]
async fn sends_the_prompt_on_stdin_and_reads_the_json_envelope() {
    let fixture = Fixture::new("ok", Some(Fixture::envelope("The summary.")));
    let secret_marker = "PRIVATE-MAIL-BODY-9f3a";
    let request = Request::new(Task::MailSummarize, format!("Summarize: {secret_marker}"))
        .with_system("You summarize mail.");

    let response = fixture.provider().complete(&request).await.unwrap();

    assert_eq!(response.text, "The summary.");
    assert!(response.json.is_none());
    assert_eq!(response.provider, "sub");
    let usage = response.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (5, 3));

    let stdin = fixture.read("stdin.txt");
    assert!(
        stdin.starts_with("You summarize mail.\n\nSummarize: "),
        "{stdin}"
    );
    assert!(stdin.contains(secret_marker));

    let args: Vec<String> = fixture
        .read("args.txt")
        .split('\n')
        .map(str::to_owned)
        .collect();
    assert_eq!(
        args,
        [
            "-p",
            "--output-format",
            "json",
            "--tools",
            "",
            "--no-session-persistence",
            "--safe-mode",
            "--strict-mcp-config",
            "--setting-sources",
            ""
        ]
    );
    assert!(!args.iter().any(|arg| arg.contains(secret_marker)));
}

#[tokio::test]
async fn passes_the_configured_model() {
    let fixture = Fixture::new("ok", Some(Fixture::envelope("hi")));
    let config = ProviderConfig {
        kind: ProviderKind::ClaudeCli,
        model: Some("haiku".to_owned()),
        base_url: None,
        command: Some(fixture.binary.to_string_lossy().into_owned()),
        timeout_secs: 30,
        max_retries: 0,
    };
    let provider = ClaudeCliProvider::new("sub", &config).unwrap();
    provider
        .complete(&Request::new(Task::Digest, "x"))
        .await
        .unwrap();
    let args = fixture.read("args.txt");
    assert!(args.ends_with("--model\nhaiku"), "{args}");
}

#[tokio::test]
async fn structured_output_is_extracted_from_the_result_and_validated() {
    let schema = json!({
        "type": "object",
        "properties": {"priority": {"enum": ["high", "low"]}},
        "required": ["priority"]
    });
    let request = Request::new(Task::MailClassify, "Classify.").with_schema(schema);

    let good = Fixture::new(
        "ok",
        Some(Fixture::envelope(
            "Here you go:\n```json\n{\"priority\": \"high\"}\n```",
        )),
    );
    let response = good.provider().complete(&request).await.unwrap();
    assert_eq!(response.json.unwrap(), json!({"priority": "high"}));
    // The schema travels to the model inside the stdin text.
    assert!(
        good.read("stdin.txt")
            .contains(r#""required":["priority"]"#)
    );

    let bad = Fixture::new("ok", Some(Fixture::envelope(r#"{"priority": "whenever"}"#)));
    let error = bad.provider().complete(&request).await.unwrap_err();
    assert!(matches!(error, AiError::SchemaViolation(_)), "{error:?}");

    let prose = Fixture::new("ok", Some(Fixture::envelope("I would rather not.")));
    let error = prose.provider().complete(&request).await.unwrap_err();
    assert!(matches!(error, AiError::OutputNotJson(_)), "{error:?}");
}

#[tokio::test]
async fn an_error_envelope_and_a_failing_process_are_errors() {
    let error_envelope = Fixture::new(
        "ok",
        Some(json!({"type": "result", "is_error": true, "result": "credit balance is too low"})),
    );
    let error = error_envelope
        .provider()
        .complete(&Request::new(Task::Digest, "x"))
        .await
        .unwrap_err();
    match error {
        AiError::Process(message) => assert!(message.contains("credit balance"), "{message}"),
        other => panic!("unexpected error: {other:?}"),
    }

    let failing = Fixture::new("fail", None);
    let error = failing
        .provider()
        .complete(&Request::new(Task::Digest, "x"))
        .await
        .unwrap_err();
    match error {
        AiError::Process(message) => assert!(message.contains("boom"), "{message}"),
        other => panic!("unexpected error: {other:?}"),
    }

    let garbage = Fixture::new("garbage", None);
    let error = garbage
        .provider()
        .complete(&Request::new(Task::Digest, "x"))
        .await
        .unwrap_err();
    assert!(matches!(error, AiError::BadResponse(_)), "{error:?}");
}

#[tokio::test]
async fn a_missing_executable_is_a_process_error() {
    let config = ProviderConfig {
        kind: ProviderKind::ClaudeCli,
        model: None,
        base_url: None,
        command: Some("definitely-not-installed-claude".to_owned()),
        timeout_secs: 5,
        max_retries: 0,
    };
    let error = ClaudeCliProvider::new("sub", &config)
        .unwrap()
        .complete(&Request::new(Task::Digest, "x"))
        .await
        .unwrap_err();
    assert!(matches!(error, AiError::Process(_)), "{error:?}");
}

#[tokio::test]
async fn a_hung_process_is_killed_on_timeout() {
    let fixture = Fixture::new("sleep", None);
    let provider = fixture
        .provider()
        .with_policy(CallPolicy::new(Duration::from_millis(500), 0));

    let started = std::time::Instant::now();
    let error = provider
        .complete(&Request::new(Task::Digest, "x"))
        .await
        .unwrap_err();
    assert!(matches!(error, AiError::Timeout(_)), "{error:?}");
    assert!(
        started.elapsed() < Duration::from_millis(1900),
        "returned too late"
    );
    // The input did reach the process before it hung.
    assert_eq!(fixture.read("stdin.txt"), "x");

    // The fake sleeps for 30 seconds; a killed process must be gone long before that (taskkill is slow on a busy machine, hence the generous limit).
    assert!(
        wait_until_dead(&fixture, Duration::from_secs(20)).await,
        "the process was not killed on timeout"
    );
}

#[tokio::test]
async fn temporary_cli_errors_are_retried_and_permanent_ones_are_not() {
    let policy =
        CallPolicy::new(Duration::from_secs(30), 2).with_base_delay(Duration::from_millis(1));

    let overloaded = Fixture::new(
        "ok",
        Some(
            json!({"type": "result", "is_error": true, "result": "API Error: 529 overloaded_error"}),
        ),
    );
    let error = overloaded
        .provider()
        .with_policy(policy)
        .complete(&Request::new(Task::Digest, "x"))
        .await
        .unwrap_err();
    assert!(matches!(error, AiError::Transient(_)), "{error:?}");
    assert_eq!(overloaded.calls(), 3, "initial attempt plus two retries");

    let out_of_credit = Fixture::new(
        "ok",
        Some(json!({"type": "result", "is_error": true, "result": "credit balance is too low"})),
    );
    out_of_credit
        .provider()
        .with_policy(policy)
        .complete(&Request::new(Task::Digest, "x"))
        .await
        .unwrap_err();
    assert_eq!(out_of_credit.calls(), 1);
}

#[tokio::test]
async fn oversized_output_is_reported_as_such() {
    // The fake prints `response.json` verbatim; make it larger than the 4 MiB cap.
    let big = "y".repeat(5 * 1024 * 1024);
    let fixture = Fixture::new("ok", Some(Fixture::envelope(&big)));
    let error = fixture
        .provider()
        .complete(&Request::new(Task::Digest, "x"))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, AiError::BadResponse(message) if message.contains("too large")),
        "{error:?}"
    );
}

/// npm installs Claude Code on Windows as `claude.cmd`; Rust alone would only look for
/// `claude.exe`. The wrapper starts the real program as a child of `cmd.exe`.
#[cfg(windows)]
#[tokio::test]
async fn a_cmd_wrapper_works_and_its_whole_process_tree_dies_on_timeout() {
    let ok = Fixture::new_cmd_wrapper("ok", Some(Fixture::envelope("through cmd")));
    let response = ok
        .provider()
        .complete(&Request::new(Task::Digest, "via wrapper"))
        .await
        .unwrap();
    assert_eq!(response.text, "through cmd");
    assert_eq!(ok.read("stdin.txt"), "via wrapper");
    assert!(ok.read("args.txt").contains("--safe-mode"));

    let hung = Fixture::new_cmd_wrapper("sleep", None);
    // cmd.exe plus the fake can take well over a second to start on a busy machine, and the
    // fake records its pid only once it runs. The timeout must outlast that start-up, or the
    // tree is killed before there is a grandchild to check.
    let provider = hung
        .provider()
        .with_policy(CallPolicy::new(Duration::from_secs(6), 0));
    let error = provider
        .complete(&Request::new(Task::Digest, "x"))
        .await
        .unwrap_err();
    assert!(matches!(error, AiError::Timeout(_)), "{error:?}");
    // The sleeping program is a grandchild of this process (cmd.exe in between).
    assert!(
        wait_until_dead(&hung, Duration::from_secs(20)).await,
        "the child of cmd.exe survived the timeout"
    );
}
