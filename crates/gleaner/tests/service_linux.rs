//! Snapshot tests for the Linux systemd user unit. Pure functions only; `systemctl` is never run.

use std::path::PathBuf;

use gleaner::service::{
    Action, Encoding, Platform, ServiceSpec, linux, plan_install, plan_uninstall,
};

fn spec() -> ServiceSpec {
    ServiceSpec {
        exe: PathBuf::from("/opt/gleaner/gleaner"),
        home: PathBuf::from("/home/ada"),
        xdg_config_home: None,
        uid: String::new(),
        user: None,
        env: Vec::new(),
        work_dir: PathBuf::from("data"),
    }
}

const EXPECTED_UNIT: &str = "\
[Unit]
Description=Gleaner local mail triage and RSS brief service

[Service]
Type=simple
ExecStart=\"/opt/gleaner/gleaner\" serve
Restart=on-failure
RestartSec=10

[Install]
WantedBy=default.target
";

#[test]
fn service_linux_unit_matches_snapshot() {
    assert_eq!(linux::unit(&spec()), EXPECTED_UNIT);
}

#[test]
fn service_linux_unit_carries_directory_overrides() {
    let mut spec = spec();
    spec.env = vec![
        ("GLEANER_CONFIG_DIR".to_owned(), "/srv/g/config".to_owned()),
        ("GLEANER_DATA_DIR".to_owned(), "/srv/g/data".to_owned()),
    ];
    let expected = "\
[Unit]
Description=Gleaner local mail triage and RSS brief service

[Service]
Type=simple
ExecStart=\"/opt/gleaner/gleaner\" serve
Environment=\"GLEANER_CONFIG_DIR=/srv/g/config\"
Environment=\"GLEANER_DATA_DIR=/srv/g/data\"
Restart=on-failure
RestartSec=10

[Install]
WantedBy=default.target
";
    assert_eq!(linux::unit(&spec), expected);
}

#[test]
fn service_linux_unit_quotes_paths_with_spaces_and_special_characters() {
    let mut spec = spec();
    spec.exe = PathBuf::from("/opt/my apps/100%/gl\"ea$ner");
    spec.env = vec![("GLEANER_DATA_DIR".to_owned(), "/srv/100%/$x".to_owned())];
    let unit = linux::unit(&spec);
    assert!(
        unit.contains("ExecStart=\"/opt/my apps/100%%/gl\\\"ea$$ner\" serve\n"),
        "{unit}"
    );
    // `$` is only expanded in ExecStart, so the environment value keeps a single one.
    assert!(
        unit.contains("Environment=\"GLEANER_DATA_DIR=/srv/100%%/$x\"\n"),
        "{unit}"
    );
}

#[test]
fn service_linux_unit_path_honors_xdg_config_home() {
    assert_eq!(
        linux::unit_path(&spec()),
        PathBuf::from("/home/ada/.config/systemd/user/gleaner.service")
    );
    let mut spec = spec();
    spec.xdg_config_home = Some(PathBuf::from("/xdg"));
    assert_eq!(
        linux::unit_path(&spec),
        PathBuf::from("/xdg/systemd/user/gleaner.service")
    );
}

#[test]
fn service_linux_install_plan_writes_unit_then_enables_and_restarts_it() {
    let spec = spec();
    let plan = plan_install(Platform::Linux, &spec).expect("plan");
    assert_eq!(plan.actions.len(), 5, "{plan:#?}");
    assert_eq!(
        plan.actions[0],
        Action::CreateDir(PathBuf::from("/home/ada/.config/systemd/user"))
    );
    match &plan.actions[1] {
        Action::Write(write) => {
            assert_eq!(
                write.path,
                PathBuf::from("/home/ada/.config/systemd/user/gleaner.service")
            );
            assert_eq!(write.encoding, Encoding::Utf8);
            assert_eq!(write.contents, EXPECTED_UNIT);
        }
        other => panic!("expected a file write, got {other:?}"),
    }
    let commands: Vec<String> = plan.actions[2..]
        .iter()
        .map(|action| match action {
            Action::Run(step) => {
                assert!(!step.ignore_failure, "{step:?}");
                step.display()
            }
            other => panic!("expected a command, got {other:?}"),
        })
        .collect();
    assert_eq!(
        commands,
        vec![
            "systemctl --user daemon-reload",
            "systemctl --user enable gleaner.service",
            "systemctl --user restart gleaner.service",
        ]
    );
}

#[test]
fn service_linux_uninstall_plan_disables_removes_and_reloads() {
    let plan = plan_uninstall(Platform::Linux, &spec()).expect("plan");
    assert_eq!(
        plan.render().replace('\\', "/"),
        "Platform: systemd user unit\n\
         run systemctl --user disable --now gleaner.service  (failure ignored)\n\
         remove /home/ada/.config/systemd/user/gleaner.service\n\
         run systemctl --user daemon-reload  (failure ignored)\n"
    );
}
