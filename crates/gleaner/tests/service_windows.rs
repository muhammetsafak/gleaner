//! Snapshot tests for the Windows Task Scheduler definition. The plan functions are pure, so
//! these run on every platform and never touch the real scheduler.

use std::path::PathBuf;

use gleaner::service::{
    Action, Encoding, Platform, ServiceError, ServiceSpec, plan_install, plan_uninstall, windows,
};

fn spec() -> ServiceSpec {
    ServiceSpec {
        exe: PathBuf::from(r"C:\Program Files\Gleaner\gleaner.exe"),
        home: PathBuf::new(),
        xdg_config_home: None,
        uid: String::new(),
        user: Some(r"LAB\ada".to_owned()),
        env: Vec::new(),
        work_dir: PathBuf::from("data"),
    }
}

const EXPECTED_TASK_XML: &str = r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Starts Gleaner (local mail triage and RSS brief) at logon.</Description>
    <URI>\Gleaner</URI>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>LAB\ada</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>LAB\ada</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>C:\Program Files\Gleaner\gleaner-service.exe</Command>
    </Exec>
  </Actions>
</Task>
"#;

#[test]
fn service_windows_task_xml_matches_snapshot() {
    assert_eq!(windows::task_xml(&spec()), EXPECTED_TASK_XML);
}

#[test]
fn service_windows_task_xml_without_known_user_omits_user_id() {
    let mut spec = spec();
    spec.user = None;
    let xml = windows::task_xml(&spec);
    assert!(!xml.contains("<UserId>"), "{xml}");
    assert!(xml.contains("<LogonTrigger>"), "{xml}");
}

#[test]
fn service_windows_task_xml_escapes_markup_in_paths_and_user() {
    let mut spec = spec();
    spec.exe = PathBuf::from(r"C:\R&D <tools>\gleaner.exe");
    spec.user = Some(r"A&B\o'neil".to_owned());
    let xml = windows::task_xml(&spec);
    assert!(
        xml.contains(r"<Command>C:\R&amp;D &lt;tools&gt;\gleaner-service.exe</Command>"),
        "{xml}"
    );
    assert!(
        xml.contains(r"<UserId>A&amp;B\o&apos;neil</UserId>"),
        "{xml}"
    );
}

#[test]
fn service_windows_install_plan_imports_then_removes_the_xml_and_starts_the_task() {
    let spec = spec();
    let plan = plan_install(Platform::Windows, &spec).expect("plan");
    let file = spec.work_dir.join("gleaner-task.xml");
    let file_arg = file.to_string_lossy().into_owned();

    assert_eq!(plan.actions.len(), 5, "{plan:#?}");
    assert_eq!(plan.actions[0], Action::CreateDir(spec.work_dir.clone()));
    match &plan.actions[1] {
        Action::Write(write) => {
            assert_eq!(write.path, file);
            assert_eq!(write.encoding, Encoding::Utf16LeBom);
            assert_eq!(write.contents, EXPECTED_TASK_XML);
        }
        other => panic!("expected a file write, got {other:?}"),
    }
    let commands: Vec<String> = plan
        .actions
        .iter()
        .filter_map(|action| match action {
            Action::Run(step) => Some(step.display()),
            _ => None,
        })
        .collect();
    assert_eq!(
        commands,
        vec![
            format!("schtasks /Create /TN Gleaner /XML {file_arg} /F"),
            "schtasks /Run /TN Gleaner".to_owned(),
        ]
    );
    assert_eq!(plan.actions[3], Action::Remove(file));
}

#[test]
fn service_windows_uninstall_plan_ends_then_deletes_the_task() {
    let plan = plan_uninstall(Platform::Windows, &spec()).expect("plan");
    assert_eq!(
        plan.render(),
        "Platform: Task Scheduler\n\
         run schtasks /End /TN Gleaner  (failure ignored)\n\
         run schtasks /Delete /TN Gleaner /F\n"
    );
}

#[test]
fn service_windows_refuses_directory_overrides_it_cannot_carry() {
    let mut spec = spec();
    spec.env = vec![("GLEANER_DATA_DIR".to_owned(), "elsewhere".to_owned())];
    assert_eq!(
        plan_install(Platform::Windows, &spec),
        Err(ServiceError::WindowsEnvUnsupported)
    );
    // Removing the task needs no environment, so uninstall still works.
    assert!(plan_uninstall(Platform::Windows, &spec).is_ok());
}

#[test]
fn service_windows_task_runs_the_windowless_service_binary_without_wrapper_or_arguments() {
    let xml = windows::task_xml(&spec());
    assert!(!xml.contains("conhost"), "{xml}");
    assert!(!xml.contains("<Arguments>"), "{xml}");
    // A non-zero exit of the task's own process is what lets RestartOnFailure apply.
    assert!(xml.contains("<RestartOnFailure>"), "{xml}");
}

#[test]
fn service_windows_service_exe_sits_next_to_gleaner_exe() {
    assert_eq!(
        windows::service_exe(&spec()),
        PathBuf::from(r"C:\Program Files\Gleaner\gleaner-service.exe")
    );
    let mut bare = spec();
    bare.exe = PathBuf::from("gleaner.exe");
    assert_eq!(
        windows::service_exe(&bare),
        PathBuf::from("gleaner-service.exe")
    );
}

#[test]
fn service_windows_xml_is_written_as_utf16_with_byte_order_mark() {
    let plan = plan_install(Platform::Windows, &spec()).expect("plan");
    let Action::Write(file) = &plan.actions[1] else {
        panic!("expected a file write");
    };
    let bytes = file.bytes();
    assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
    let units: Vec<u16> = bytes[2..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    assert_eq!(
        String::from_utf16(&units).expect("utf-16"),
        EXPECTED_TASK_XML
    );
}
