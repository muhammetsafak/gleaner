//! Linux: a systemd user unit in `~/.config/systemd/user`.

use std::path::PathBuf;

use super::{Action, Encoding, FileWrite, ServiceSpec, Step};

/// Unit name.
pub const UNIT_NAME: &str = "gleaner.service";

/// Directory holding user units: `$XDG_CONFIG_HOME/systemd/user`, else `~/.config/systemd/user`.
pub fn unit_dir(spec: &ServiceSpec) -> PathBuf {
    spec.xdg_config_home
        .clone()
        .unwrap_or_else(|| spec.home.join(".config"))
        .join("systemd")
        .join("user")
}

/// Full path of the unit file.
pub fn unit_path(spec: &ServiceSpec) -> PathBuf {
    unit_dir(spec).join(UNIT_NAME)
}

/// Quotes a value for a systemd unit file. `%` is always doubled (specifier expansion);
/// `$` is doubled too when `escape_dollar` is set (variable expansion in `ExecStart=`).
fn quote(value: &str, escape_dollar: bool) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' if escape_dollar => out.push_str("$$"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// The unit file contents.
pub fn unit(spec: &ServiceSpec) -> String {
    let exe = quote(&spec.exe.to_string_lossy(), true);
    let mut environment = String::new();
    for (key, value) in &spec.env {
        environment.push_str(&format!(
            "Environment={}\n",
            quote(&format!("{key}={value}"), false)
        ));
    }
    format!(
        "[Unit]\n\
         Description=Gleaner local mail triage and RSS brief service\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exe} serve\n\
         {environment}\
         Restart=on-failure\n\
         RestartSec=10\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

fn systemctl(args: &[&str]) -> Step {
    let mut full = vec!["--user"];
    full.extend_from_slice(args);
    Step::new("systemctl", &full)
}

/// Writes the unit, enables it for future logins and (re)starts it now.
pub fn install(spec: &ServiceSpec) -> Vec<Action> {
    vec![
        Action::CreateDir(unit_dir(spec)),
        Action::Write(FileWrite {
            path: unit_path(spec),
            contents: unit(spec),
            encoding: Encoding::Utf8,
        }),
        Action::Run(systemctl(&["daemon-reload"])),
        Action::Run(systemctl(&["enable", UNIT_NAME])),
        Action::Run(systemctl(&["restart", UNIT_NAME])),
    ]
}

/// Stops and disables the unit, then deletes it.
pub fn uninstall(spec: &ServiceSpec) -> Vec<Action> {
    vec![
        Action::Run(systemctl(&["disable", "--now", UNIT_NAME]).tolerant()),
        Action::Remove(unit_path(spec)),
        Action::Run(systemctl(&["daemon-reload"]).tolerant()),
    ]
}
