//! macOS: a launchd user agent in `~/Library/LaunchAgents`.

use std::path::PathBuf;

use super::{Action, FileWrite, ServiceSpec, Step, xml_escape};

/// launchd label, also the plist file stem.
pub const LABEL: &str = "dev.gleaner";

/// `~/Library/LaunchAgents/dev.gleaner.plist`.
pub fn plist_path(spec: &ServiceSpec) -> PathBuf {
    spec.home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

fn log_dir(spec: &ServiceSpec) -> PathBuf {
    spec.home.join("Library").join("Logs").join("Gleaner")
}

/// The launch agent property list.
pub fn plist(spec: &ServiceSpec) -> String {
    let exe = xml_escape(&spec.exe.to_string_lossy());
    // macOS paths always use `/`, so the log path is built as text to stay host independent.
    let log = xml_escape(&format!(
        "{}/Library/Logs/Gleaner/gleaner.log",
        spec.home.to_string_lossy()
    ));

    let mut environment = String::new();
    if !spec.env.is_empty() {
        environment.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
        for (key, value) in &spec.env {
            environment.push_str(&format!(
                "    <key>{}</key>\n    <string>{}</string>\n",
                xml_escape(key),
                xml_escape(value)
            ));
        }
        environment.push_str("  </dict>\n");
    }

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>serve</string>
  </array>
{environment}  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

fn domain_target(spec: &ServiceSpec) -> String {
    format!("gui/{}/{LABEL}", spec.uid)
}

fn domain(spec: &ServiceSpec) -> String {
    format!("gui/{}", spec.uid)
}

/// Writes the plist and (re)loads the agent, which starts it because of `RunAtLoad`.
pub fn install(spec: &ServiceSpec) -> Vec<Action> {
    let path = plist_path(spec);
    let path_arg = path.to_string_lossy().into_owned();
    let agents_dir = path.parent().map(PathBuf::from).unwrap_or_default();
    vec![
        Action::CreateDir(agents_dir),
        Action::CreateDir(log_dir(spec)),
        Action::Write(FileWrite {
            path,
            contents: plist(spec),
            encoding: super::Encoding::Utf8,
        }),
        // A previous registration must be unloaded first; it is fine when there is none.
        Action::Run(Step::new("launchctl", &["bootout", &domain_target(spec)]).tolerant()),
        Action::Run(Step::new(
            "launchctl",
            &["bootstrap", &domain(spec), &path_arg],
        )),
    ]
}

/// Unloads the agent and deletes the plist.
pub fn uninstall(spec: &ServiceSpec) -> Vec<Action> {
    vec![
        Action::Run(Step::new("launchctl", &["bootout", &domain_target(spec)]).tolerant()),
        Action::Remove(plist_path(spec)),
    ]
}
