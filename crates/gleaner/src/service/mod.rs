//! Automatic start at login (Task Scheduler, launchd, systemd user unit).
//!
//! Every platform module is a set of pure functions that turn a [`ServiceSpec`] into a
//! [`Plan`]: an ordered list of directories to create, files to write and commands to run.
//! Nothing here touches the system; `cli::service` executes (or just prints) the plan. All
//! three modules compile on every OS so each definition can be tested everywhere.

pub mod linux;
pub mod macos;
pub mod runner;
pub mod windows;

use std::fmt::Write as _;
use std::path::PathBuf;

use thiserror::Error;

/// Operating systems Gleaner installs itself on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Macos,
    Linux,
}

impl Platform {
    /// The platform this binary was compiled for.
    pub const fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Macos
        } else {
            Self::Linux
        }
    }

    /// Name of the autostart mechanism, for messages.
    pub const fn mechanism(self) -> &'static str {
        match self {
            Self::Windows => "Task Scheduler",
            Self::Macos => "launchd",
            Self::Linux => "systemd user unit",
        }
    }
}

/// Everything the definitions depend on, gathered once by the CLI layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSpec {
    /// Absolute path of the `gleaner` binary to start.
    pub exe: PathBuf,
    /// Home directory (macOS and Linux; unused on Windows).
    pub home: PathBuf,
    /// `XDG_CONFIG_HOME`, when set to an absolute path (Linux).
    pub xdg_config_home: Option<PathBuf>,
    /// Numeric user id for `launchctl` domains (macOS; empty elsewhere).
    pub uid: String,
    /// `DOMAIN\user` the Windows task runs as, when known.
    pub user: Option<String>,
    /// Environment variables the service must start with (directory overrides).
    pub env: Vec<(String, String)>,
    /// Scratch directory for the transient task XML (Windows).
    pub work_dir: PathBuf,
}

/// Why a [`ServiceSpec`] cannot be turned into a definition.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ServiceError {
    /// A value contains a control character, which would corrupt the generated definition.
    #[error("{0} contains a control character")]
    ControlCharacter(&'static str),
    /// Task Scheduler cannot carry environment variables to the task.
    #[error(
        "GLEANER_CONFIG_DIR / GLEANER_DATA_DIR are set, but a Task Scheduler task cannot carry \
         environment variables; unset them to install with the default directories"
    )]
    WindowsEnvUnsupported,
}

/// One external command in a [`Plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub program: String,
    pub args: Vec<String>,
    /// A failing step is not an error (for example stopping a service that is not running).
    pub ignore_failure: bool,
}

impl Step {
    pub(crate) fn new(program: &str, args: &[&str]) -> Self {
        Self {
            program: program.to_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            ignore_failure: false,
        }
    }

    pub(crate) fn tolerant(mut self) -> Self {
        self.ignore_failure = true;
        self
    }

    /// The command as a shell-like line, quoting arguments that need it.
    pub fn display(&self) -> String {
        let mut line = self.program.clone();
        for arg in &self.args {
            line.push(' ');
            if arg.is_empty() || arg.contains(char::is_whitespace) {
                let _ = write!(line, "\"{arg}\"");
            } else {
                line.push_str(arg);
            }
        }
        line
    }
}

/// How a definition file is encoded on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    /// UTF-16 little endian with a byte order mark (what `schtasks /XML` expects).
    Utf16LeBom,
}

/// A file the plan writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileWrite {
    pub path: PathBuf,
    pub contents: String,
    pub encoding: Encoding,
}

impl FileWrite {
    /// The bytes to put on disk.
    pub fn bytes(&self) -> Vec<u8> {
        match self.encoding {
            Encoding::Utf8 => self.contents.clone().into_bytes(),
            Encoding::Utf16LeBom => {
                let mut bytes = vec![0xFF, 0xFE];
                for unit in self.contents.encode_utf16() {
                    bytes.extend_from_slice(&unit.to_le_bytes());
                }
                bytes
            }
        }
    }
}

/// One ordered step of an install or uninstall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    CreateDir(PathBuf),
    Write(FileWrite),
    Run(Step),
    /// Removes a file; a file that does not exist is not an error.
    Remove(PathBuf),
}

/// Ordered actions that install or remove the autostart registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub platform: Platform,
    pub actions: Vec<Action>,
}

impl Plan {
    /// Human readable description, printed by `--dry-run`.
    pub fn render(&self) -> String {
        let mut out = format!("Platform: {}\n", self.platform.mechanism());
        for action in &self.actions {
            match action {
                Action::CreateDir(path) => {
                    let _ = writeln!(out, "create directory {}", path.display());
                }
                Action::Write(file) => {
                    let _ = writeln!(out, "write {}:", file.path.display());
                    for line in file.contents.lines() {
                        let _ = writeln!(out, "    {line}");
                    }
                }
                Action::Run(step) => {
                    let note = if step.ignore_failure {
                        "  (failure ignored)"
                    } else {
                        ""
                    };
                    let _ = writeln!(out, "run {}{note}", step.display());
                }
                Action::Remove(path) => {
                    let _ = writeln!(out, "remove {}", path.display());
                }
            }
        }
        out
    }
}

/// Plan that registers Gleaner to start at login and starts it now.
pub fn plan_install(platform: Platform, spec: &ServiceSpec) -> Result<Plan, ServiceError> {
    validate(spec)?;
    let actions = match platform {
        Platform::Windows => windows::install(spec)?,
        Platform::Macos => macos::install(spec),
        Platform::Linux => linux::install(spec),
    };
    Ok(Plan { platform, actions })
}

/// Plan that stops Gleaner and removes the registration.
pub fn plan_uninstall(platform: Platform, spec: &ServiceSpec) -> Result<Plan, ServiceError> {
    validate(spec)?;
    let actions = match platform {
        Platform::Windows => windows::uninstall(),
        Platform::Macos => macos::uninstall(spec),
        Platform::Linux => linux::uninstall(spec),
    };
    Ok(Plan { platform, actions })
}

/// Rejects control characters (newlines would let a value inject extra directives).
fn validate(spec: &ServiceSpec) -> Result<(), ServiceError> {
    let has_control = |text: &str| text.chars().any(char::is_control);
    if has_control(&spec.exe.to_string_lossy()) {
        return Err(ServiceError::ControlCharacter("executable path"));
    }
    if has_control(&spec.home.to_string_lossy()) {
        return Err(ServiceError::ControlCharacter("home directory"));
    }
    if has_control(&spec.uid) || spec.user.as_deref().is_some_and(has_control) {
        return Err(ServiceError::ControlCharacter("user"));
    }
    if spec
        .env
        .iter()
        .any(|(key, value)| has_control(key) || has_control(value))
    {
        return Err(ServiceError::ControlCharacter("environment variable"));
    }
    Ok(())
}

/// Escapes text for an XML element or attribute value.
pub(crate) fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec() -> ServiceSpec {
        ServiceSpec {
            exe: PathBuf::from("/opt/gleaner/gleaner"),
            home: PathBuf::from("/home/ada"),
            xdg_config_home: None,
            uid: "501".to_owned(),
            user: Some("WORKGROUP\\ada".to_owned()),
            env: Vec::new(),
            work_dir: PathBuf::from("/data/gleaner"),
        }
    }

    #[test]
    fn current_platform_matches_target_os() {
        let platform = Platform::current();
        assert_eq!(platform == Platform::Windows, cfg!(target_os = "windows"));
        assert_eq!(platform == Platform::Macos, cfg!(target_os = "macos"));
        assert!(!platform.mechanism().is_empty());
    }

    #[test]
    fn service_spec_with_control_characters_is_rejected() {
        let mut spec = sample_spec();
        spec.exe = PathBuf::from("/opt/gleaner\nExecStop=/bin/evil");
        for platform in [Platform::Windows, Platform::Macos, Platform::Linux] {
            assert_eq!(
                plan_install(platform, &spec),
                Err(ServiceError::ControlCharacter("executable path"))
            );
            assert_eq!(
                plan_uninstall(platform, &spec),
                Err(ServiceError::ControlCharacter("executable path"))
            );
        }

        let mut spec = sample_spec();
        spec.env = vec![("GLEANER_DATA_DIR".to_owned(), "a\rb".to_owned())];
        assert_eq!(
            plan_install(Platform::Linux, &spec),
            Err(ServiceError::ControlCharacter("environment variable"))
        );
    }

    #[test]
    fn service_xml_escape_covers_markup_characters() {
        assert_eq!(
            xml_escape("a&b<c>\"d\"'e'"),
            "a&amp;b&lt;c&gt;&quot;d&quot;&apos;e&apos;"
        );
    }

    #[test]
    fn service_step_display_quotes_arguments_with_spaces() {
        let step = Step::new("launchctl", &["bootstrap", "gui/501", "/Users/a b/x.plist"]);
        assert_eq!(
            step.display(),
            "launchctl bootstrap gui/501 \"/Users/a b/x.plist\""
        );
    }

    #[test]
    fn service_utf16_bytes_start_with_byte_order_mark() {
        let file = FileWrite {
            path: PathBuf::from("x.xml"),
            contents: "a\u{e9}".to_owned(),
            encoding: Encoding::Utf16LeBom,
        };
        assert_eq!(file.bytes(), vec![0xFF, 0xFE, b'a', 0x00, 0xE9, 0x00]);
    }
}
