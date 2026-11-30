//! Snapshot tests for the macOS launchd agent. Pure functions only; `launchctl` is never run.

use std::path::PathBuf;

use gleaner::service::{
    Action, Encoding, Platform, ServiceSpec, macos, plan_install, plan_uninstall,
};

fn spec() -> ServiceSpec {
    ServiceSpec {
        exe: PathBuf::from("/Applications/Gleaner/gleaner"),
        home: PathBuf::from("/Users/ada"),
        xdg_config_home: None,
        uid: "501".to_owned(),
        user: None,
        env: Vec::new(),
        work_dir: PathBuf::from("data"),
    }
}

const EXPECTED_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>dev.gleaner</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Applications/Gleaner/gleaner</string>
    <string>serve</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>StandardOutPath</key>
  <string>/Users/ada/Library/Logs/Gleaner/gleaner.log</string>
  <key>StandardErrorPath</key>
  <string>/Users/ada/Library/Logs/Gleaner/gleaner.log</string>
</dict>
</plist>
"#;

const EXPECTED_PLIST_WITH_ENV: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>dev.gleaner</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Applications/Gleaner/gleaner</string>
    <string>serve</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>GLEANER_CONFIG_DIR</key>
    <string>/tmp/a&amp;b/config</string>
    <key>GLEANER_DATA_DIR</key>
    <string>/tmp/a&amp;b/data</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>StandardOutPath</key>
  <string>/Users/ada/Library/Logs/Gleaner/gleaner.log</string>
  <key>StandardErrorPath</key>
  <string>/Users/ada/Library/Logs/Gleaner/gleaner.log</string>
</dict>
</plist>
"#;

#[test]
fn service_macos_plist_matches_snapshot() {
    assert_eq!(macos::plist(&spec()), EXPECTED_PLIST);
}

#[test]
fn service_macos_plist_carries_and_escapes_directory_overrides() {
    let mut spec = spec();
    spec.env = vec![
        (
            "GLEANER_CONFIG_DIR".to_owned(),
            "/tmp/a&b/config".to_owned(),
        ),
        ("GLEANER_DATA_DIR".to_owned(), "/tmp/a&b/data".to_owned()),
    ];
    assert_eq!(macos::plist(&spec), EXPECTED_PLIST_WITH_ENV);
}

#[test]
fn service_macos_install_plan_writes_plist_then_reloads_the_agent() {
    let spec = spec();
    let plan = plan_install(Platform::Macos, &spec).expect("plan");
    let plist_path = PathBuf::from("/Users/ada/Library/LaunchAgents/dev.gleaner.plist");
    assert_eq!(macos::plist_path(&spec), plist_path);

    assert_eq!(plan.actions.len(), 5, "{plan:#?}");
    assert_eq!(
        plan.actions[0],
        Action::CreateDir(PathBuf::from("/Users/ada/Library/LaunchAgents"))
    );
    assert_eq!(
        plan.actions[1],
        Action::CreateDir(PathBuf::from("/Users/ada/Library/Logs/Gleaner"))
    );
    match &plan.actions[2] {
        Action::Write(write) => {
            assert_eq!(write.path, plist_path);
            assert_eq!(write.encoding, Encoding::Utf8);
            assert_eq!(write.contents, EXPECTED_PLIST);
        }
        other => panic!("expected a file write, got {other:?}"),
    }
    let Action::Run(bootout) = &plan.actions[3] else {
        panic!("expected bootout");
    };
    assert_eq!(bootout.display(), "launchctl bootout gui/501/dev.gleaner");
    assert!(
        bootout.ignore_failure,
        "a first install has nothing to boot out"
    );
    let Action::Run(bootstrap) = &plan.actions[4] else {
        panic!("expected bootstrap");
    };
    assert_eq!(
        bootstrap.display(),
        format!(
            "launchctl bootstrap gui/501 {}",
            macos::plist_path(&spec).to_string_lossy()
        )
    );
    assert!(!bootstrap.ignore_failure);
}

#[test]
fn service_macos_uninstall_plan_boots_out_and_deletes_the_plist() {
    let plan = plan_uninstall(Platform::Macos, &spec()).expect("plan");
    assert_eq!(plan.actions.len(), 2, "{plan:#?}");
    let Action::Run(bootout) = &plan.actions[0] else {
        panic!("expected bootout");
    };
    assert_eq!(bootout.display(), "launchctl bootout gui/501/dev.gleaner");
    assert!(bootout.ignore_failure);
    assert_eq!(
        plan.actions[1],
        Action::Remove(PathBuf::from(
            "/Users/ada/Library/LaunchAgents/dev.gleaner.plist"
        ))
    );
}
