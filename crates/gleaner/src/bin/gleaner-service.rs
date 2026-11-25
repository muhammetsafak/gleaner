//! Console-less launcher for `gleaner serve`, started by the Windows Task Scheduler task.
//!
//! On Windows this is a GUI-subsystem program, so logging in never opens a console window.
//! Use `gleaner serve` for interactive runs; this binary logs to `gleaner.log` instead.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    gleaner::service::runner::run()
}
