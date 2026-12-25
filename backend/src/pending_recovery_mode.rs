//! The legacy startup recovery cannot distinguish a stale request from a live
//! request owned by another replica, so it remains gated by this setting.
//! `legacy_single_instance` is for isolated compatibility testing only.
//! The scheduled age-only orphan sweep is separate: it defaults to OFF and is
//! opted into via `ORPHAN_AUTO_CLEANUP` (re-enable + restart when a sweep is
//! wanted). There is no HTTP trigger; the sweep runs only from this cron.

use std::ffi::OsStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingRecoveryMode {
    Disabled,
    LegacySingleInstance,
}

impl PendingRecoveryMode {
    pub(crate) fn from_env() -> Result<Self, &'static str> {
        Self::parse(std::env::var_os("PENDING_LOG_RECOVERY_MODE").as_deref())
    }

    fn parse(value: Option<&OsStr>) -> Result<Self, &'static str> {
        match value {
            None => Ok(Self::Disabled),
            Some(value) if value == "disabled" => Ok(Self::Disabled),
            Some(value) if value == "legacy_single_instance" => Ok(Self::LegacySingleInstance),
            // Don't echo arbitrary environment values in logs.
            _ => Err(
                "PENDING_LOG_RECOVERY_MODE must be disabled or legacy_single_instance"
            ),
        }
    }

    pub(crate) fn allows_legacy_sweeps(self) -> bool {
        self == Self::LegacySingleInstance
    }
}

/// Whether the 5-minute orphan cleanup cron runs automatically. Default OFF:
/// the sweep only self-runs on an explicit opt-in (`ORPHAN_AUTO_CLEANUP` set to
/// `1`/`true`/`on`). Manual admin triggering stays available regardless.
pub(crate) fn orphan_auto_cleanup_enabled() -> bool {
    matches!(
        std::env::var_os("ORPHAN_AUTO_CLEANUP").as_deref(),
        Some(v) if v == "1" || v == "true" || v == "on"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_no_shared_database_sweep() {
        assert!(!PendingRecoveryMode::parse(None).unwrap().allows_legacy_sweeps());
        assert!(!PendingRecoveryMode::parse(Some(OsStr::new("disabled")))
            .unwrap()
            .allows_legacy_sweeps());
    }

    #[test]
    fn legacy_sweeps_require_explicit_exact_opt_in() {
        assert!(PendingRecoveryMode::parse(Some(OsStr::new("legacy_single_instance")))
            .unwrap()
            .allows_legacy_sweeps());
        for invalid in ["", "true", "ha", "single_instance", " legacy_single_instance "] {
            assert!(PendingRecoveryMode::parse(Some(OsStr::new(invalid))).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_input_is_not_treated_as_unset() {
        use std::os::unix::ffi::OsStrExt;
        assert!(PendingRecoveryMode::parse(Some(OsStr::from_bytes(&[0xff]))).is_err());
    }
}
