//! Windows: a Task Scheduler task that runs `gleaner-service.exe` at the user's logon.
//!
//! `gleaner-service.exe` is a second binary built with the Windows GUI subsystem, so it has no
//! console window to show or close, and it logs to a file in the data directory. Unlike a
//! wrapper such as `conhost --headless` it is the task's own process, so a crash reaches Task
//! Scheduler as a non-zero exit code and `RestartOnFailure` applies.
//!
//! The task is imported from an XML definition rather than created from `schtasks` flags,
//! because the flag form cannot lift the default 72 hour execution limit or the battery
//! restrictions, both of which would silently kill a long-running service.

use std::path::PathBuf;

use super::{Action, Encoding, FileWrite, ServiceError, ServiceSpec, Step, xml_escape};

/// Name of the scheduled task.
pub const TASK_NAME: &str = "Gleaner";

/// File name of the windowless service binary shipped next to `gleaner.exe`.
pub const SERVICE_EXE: &str = "gleaner-service.exe";

/// File name of the transient task definition written before import.
const TASK_FILE: &str = "gleaner-task.xml";

/// The windowless service binary: `gleaner-service.exe` in the directory of `gleaner.exe`.
pub fn service_exe(spec: &ServiceSpec) -> PathBuf {
    // Plain string handling keeps this independent of the host's path separator rules.
    let exe = spec.exe.to_string_lossy();
    match exe.rfind(['\\', '/']) {
        Some(index) => PathBuf::from(format!("{}{SERVICE_EXE}", &exe[..=index])),
        None => PathBuf::from(SERVICE_EXE),
    }
}

/// Location of the transient task definition.
pub fn task_file(spec: &ServiceSpec) -> PathBuf {
    spec.work_dir.join(TASK_FILE)
}

/// The Task Scheduler definition (schema 1.4) for the logon task.
pub fn task_xml(spec: &ServiceSpec) -> String {
    let user = spec
        .user
        .as_deref()
        .map(|user| format!("<UserId>{}</UserId>", xml_escape(user)));
    let trigger_user = user
        .as_deref()
        .map(|user| format!("\n      {user}"))
        .unwrap_or_default();
    let principal_user = user
        .as_deref()
        .map(|user| format!("\n      {user}"))
        .unwrap_or_default();
    let command = xml_escape(&service_exe(spec).to_string_lossy());

    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Starts Gleaner (local mail triage and RSS brief) at logon.</Description>
    <URI>\{TASK_NAME}</URI>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>{trigger_user}
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">{principal_user}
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
      <Command>{command}</Command>
    </Exec>
  </Actions>
</Task>
"#
    )
}

/// Imports the task, then starts it for the current session.
pub fn install(spec: &ServiceSpec) -> Result<Vec<Action>, ServiceError> {
    if !spec.env.is_empty() {
        return Err(ServiceError::WindowsEnvUnsupported);
    }
    let file = task_file(spec);
    let file_arg = file.to_string_lossy().into_owned();
    Ok(vec![
        Action::CreateDir(spec.work_dir.clone()),
        Action::Write(FileWrite {
            path: file.clone(),
            contents: task_xml(spec),
            encoding: Encoding::Utf16LeBom,
        }),
        Action::Run(Step::new(
            "schtasks",
            &["/Create", "/TN", TASK_NAME, "/XML", &file_arg, "/F"],
        )),
        Action::Remove(file),
        Action::Run(Step::new("schtasks", &["/Run", "/TN", TASK_NAME])),
    ])
}

/// Stops the running task and deletes it.
pub fn uninstall() -> Vec<Action> {
    vec![
        Action::Run(Step::new("schtasks", &["/End", "/TN", TASK_NAME]).tolerant()),
        Action::Run(Step::new("schtasks", &["/Delete", "/TN", TASK_NAME, "/F"])),
    ]
}
