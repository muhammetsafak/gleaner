//! Automatic start at login (Task Scheduler, launchd, systemd user unit).
//!
//! The per-platform definitions arrive in phase 14; this module only names the platform.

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_platform_matches_target_os() {
        let platform = Platform::current();
        assert_eq!(platform == Platform::Windows, cfg!(target_os = "windows"));
        assert_eq!(platform == Platform::Macos, cfg!(target_os = "macos"));
        assert!(!platform.mechanism().is_empty());
    }
}
