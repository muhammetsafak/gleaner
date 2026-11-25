//! `gleaner install` and `gleaner uninstall`.
//!
//! The definitions are built by pure functions in [`crate::service`]; this module gathers the
//! machine facts they need and runs the resulting plan (or only prints it with `--dry-run`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use clap::Args;
use gleaner_core::AppPaths;
use gleaner_core::paths::{CONFIG_DIR_ENV, DATA_DIR_ENV};

use crate::service::{
    Action, Plan, Platform, ServiceSpec, Step, plan_install, plan_uninstall, runner, windows,
};

#[derive(Debug, Args)]
pub struct InstallArgs {
    /// Print what would be installed without changing the system.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct UninstallArgs {
    /// Print what would be removed without changing the system.
    #[arg(long)]
    pub dry_run: bool,
}

pub async fn install(paths: &AppPaths, args: InstallArgs) -> anyhow::Result<()> {
    let platform = Platform::current();
    let spec = detect_spec(platform, paths)?;
    let plan = plan_install(platform, &spec)?;
    if platform == Platform::Windows {
        let service_exe = windows::service_exe(&spec);
        if !service_exe.is_file() {
            bail!(
                "{} was not found; it must sit next to gleaner.exe \
                 (build it with `cargo build -p gleaner`)",
                service_exe.display()
            );
        }
    }
    if args.dry_run {
        println!("{}", dry_run_report("install", &plan));
        return Ok(());
    }
    execute(&plan)?;
    println!(
        "Gleaner is registered with {} and is starting now; it also starts at every login.\n\
         Open http://127.0.0.1:7878/ (or the port set as `server.port` in the config).",
        platform.mechanism()
    );
    if platform == Platform::Windows {
        println!(
            "It runs without a window; its log is {}.",
            paths.data_dir().join(runner::LOG_FILE).display()
        );
    }
    Ok(())
}

pub async fn uninstall(paths: &AppPaths, args: UninstallArgs) -> anyhow::Result<()> {
    let platform = Platform::current();
    let spec = detect_spec(platform, paths)?;
    let plan = plan_uninstall(platform, &spec)?;
    if args.dry_run {
        println!("{}", dry_run_report("uninstall", &plan));
        return Ok(());
    }
    execute(&plan)?;
    println!(
        "Gleaner is no longer registered with {}. Your data and configuration were left in place.",
        platform.mechanism()
    );
    Ok(())
}

/// Text printed by `--dry-run`: a header and the plan, with a reminder that nothing ran.
pub fn dry_run_report(verb: &str, plan: &Plan) -> String {
    format!(
        "Dry run: `gleaner {verb}` would do the following (nothing was changed).\n{}",
        plan.render()
    )
}

/// Gathers the facts about this machine and process.
fn detect_spec(platform: Platform, paths: &AppPaths) -> anyhow::Result<ServiceSpec> {
    let exe = std::env::current_exe().context("cannot determine the path of this executable")?;
    let uid = if platform == Platform::Macos {
        current_uid()?
    } else {
        String::new()
    };
    build_spec(platform, exe, paths, |key| std::env::var_os(key), uid)
}

/// Builds the [`ServiceSpec`] from explicit inputs so it can be tested without a real machine.
pub fn build_spec(
    platform: Platform,
    exe: PathBuf,
    paths: &AppPaths,
    env: impl Fn(&str) -> Option<OsString>,
    uid: String,
) -> anyhow::Result<ServiceSpec> {
    if !exe.is_absolute() {
        bail!("the executable path {} is not absolute", exe.display());
    }
    let non_empty = |key: &str| env(key).filter(|value| !value.is_empty());

    // The service must see the same directories the user does, so any override in effect at
    // install time is carried into the definition.
    let mut service_env = Vec::new();
    for (key, dir) in [
        (CONFIG_DIR_ENV, paths.config_dir()),
        (DATA_DIR_ENV, paths.data_dir()),
    ] {
        if non_empty(key).is_some() {
            // The service starts in another working directory, so a relative override must be
            // resolved here, against the directory the user ran `install` from.
            let dir =
                std::path::absolute(dir).with_context(|| format!("cannot make {key} absolute"))?;
            let dir = dir
                .to_str()
                .with_context(|| format!("{key} is not valid UTF-8"))?;
            service_env.push((key.to_owned(), dir.to_owned()));
        }
    }

    let home = match platform {
        Platform::Windows => PathBuf::new(),
        Platform::Macos | Platform::Linux => non_empty("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .context("HOME is not set to an absolute path")?,
    };
    let xdg_config_home = non_empty("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute());

    let user = non_empty("USERNAME")
        .and_then(|name| name.into_string().ok())
        .map(
            |name| match non_empty("USERDOMAIN").map(OsString::into_string) {
                Some(Ok(domain)) => format!("{domain}\\{name}"),
                _ => name,
            },
        );

    Ok(ServiceSpec {
        exe,
        home,
        xdg_config_home,
        uid,
        user: if platform == Platform::Windows {
            user
        } else {
            None
        },
        env: service_env,
        work_dir: paths.data_dir().to_path_buf(),
    })
}

/// Numeric id of the current user, needed for the `gui/<uid>` launchd domain.
fn current_uid() -> anyhow::Result<String> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .context("cannot run `id -u`")?;
    if !output.status.success() {
        bail!("`id -u` failed");
    }
    let uid = String::from_utf8(output.stdout)
        .context("`id -u` printed non-UTF-8 output")?
        .trim()
        .to_owned();
    if uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
        bail!("`id -u` returned an unexpected value");
    }
    Ok(uid)
}

/// Runs a plan against the real system.
///
/// When a step fails, the file removals still ahead are performed before the error is
/// returned, so a failed install does not leave its transient task XML behind.
fn execute(plan: &Plan) -> anyhow::Result<()> {
    for (index, action) in plan.actions.iter().enumerate() {
        if let Err(error) = execute_action(action) {
            for later in &plan.actions[index + 1..] {
                if let Action::Remove(path) = later {
                    let _ = std::fs::remove_file(path);
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

fn execute_action(action: &Action) -> anyhow::Result<()> {
    match action {
        Action::CreateDir(path) => std::fs::create_dir_all(path)
            .with_context(|| format!("cannot create directory {}", path.display())),
        Action::Write(file) => write_file(&file.path, &file.bytes()),
        Action::Run(step) => run_step(step),
        Action::Remove(path) => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| format!("cannot remove {}", path.display())),
        },
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    std::fs::write(path, bytes).with_context(|| format!("cannot write {}", path.display()))
}

fn run_step(step: &Step) -> anyhow::Result<()> {
    let output = Command::new(&step.program)
        .args(&step.args)
        .output()
        .with_context(|| format!("cannot run `{}`", step.display()))?;
    if output.status.success() || step.ignore_failure {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    bail!("`{}` failed ({}): {detail}", step.display(), output.status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| OsString::from(value))
        }
    }

    fn exe() -> PathBuf {
        std::env::current_dir()
            .expect("cwd")
            .join("bin")
            .join("gleaner")
    }

    fn home() -> PathBuf {
        std::env::current_dir().expect("cwd").join("home")
    }

    #[test]
    fn service_spec_carries_directory_overrides_only_when_set() {
        let paths = AppPaths::from_dirs("cfg", "data");
        let home = home();
        let home_text = home.to_str().expect("utf-8");

        let plain = build_spec(
            Platform::Linux,
            exe(),
            &paths,
            lookup(&[("HOME", home_text)]),
            String::new(),
        )
        .expect("spec");
        assert!(plain.env.is_empty());
        assert_eq!(plain.home, home);

        let overridden = build_spec(
            Platform::Linux,
            exe(),
            &paths,
            lookup(&[
                ("HOME", home_text),
                (CONFIG_DIR_ENV, "cfg"),
                (DATA_DIR_ENV, ""),
            ]),
            String::new(),
        )
        .expect("spec");
        // A relative override is resolved against the current directory, not carried as is.
        let absolute = std::path::absolute("cfg").expect("absolute");
        assert!(absolute.is_absolute());
        assert_eq!(
            overridden.env,
            vec![(
                CONFIG_DIR_ENV.to_owned(),
                absolute.to_str().expect("utf-8").to_owned()
            )]
        );
    }

    #[test]
    fn service_spec_requires_absolute_executable_and_home() {
        let paths = AppPaths::from_dirs("cfg", "data");
        let relative = build_spec(
            Platform::Linux,
            PathBuf::from("gleaner"),
            &paths,
            lookup(&[]),
            String::new(),
        );
        assert!(relative.is_err());

        let no_home = build_spec(Platform::Linux, exe(), &paths, lookup(&[]), String::new());
        assert!(no_home.is_err());

        let windows = build_spec(Platform::Windows, exe(), &paths, lookup(&[]), String::new());
        assert!(windows.is_ok(), "Windows does not need HOME");
    }

    #[test]
    fn service_spec_ignores_relative_xdg_config_home_and_builds_windows_user() {
        let paths = AppPaths::from_dirs("cfg", "data");
        let home = home();
        let spec = build_spec(
            Platform::Linux,
            exe(),
            &paths,
            lookup(&[
                ("HOME", home.to_str().expect("utf-8")),
                ("XDG_CONFIG_HOME", "relative/dir"),
            ]),
            String::new(),
        )
        .expect("spec");
        assert_eq!(spec.xdg_config_home, None);

        let spec = build_spec(
            Platform::Windows,
            exe(),
            &paths,
            lookup(&[("USERNAME", "ada"), ("USERDOMAIN", "LAB")]),
            String::new(),
        )
        .expect("spec");
        assert_eq!(spec.user.as_deref(), Some("LAB\\ada"));
    }

    #[test]
    fn service_failed_step_still_removes_the_transient_files_ahead() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("task.xml");
        std::fs::write(&file, b"x").expect("write");
        let plan = Plan {
            platform: Platform::Windows,
            actions: vec![
                Action::Run(Step::new("gleaner-no-such-program-for-tests", &[])),
                Action::Remove(file.clone()),
            ],
        };
        assert!(execute(&plan).is_err());
        assert!(!file.exists(), "the transient file must be cleaned up");
    }

    #[test]
    fn service_dry_run_report_names_files_and_commands_without_running_them() {
        let paths = AppPaths::from_dirs("cfg", "data");
        let home = home();
        let spec = build_spec(
            Platform::Linux,
            exe(),
            &paths,
            lookup(&[("HOME", home.to_str().expect("utf-8"))]),
            String::new(),
        )
        .expect("spec");
        let plan = plan_install(Platform::Linux, &spec).expect("plan");
        let report = dry_run_report("install", &plan);
        assert!(report.contains("nothing was changed"), "{report}");
        assert!(report.contains("gleaner.service"), "{report}");
        assert!(
            report.contains("run systemctl --user enable gleaner.service"),
            "{report}"
        );
    }
}
