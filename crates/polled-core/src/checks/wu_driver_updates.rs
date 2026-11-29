// Polled - Windows input health check & per-game peripheral profiles
// Copyright (C) 2026 k1jaa
// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::checks::{CheckReport, HealthCheck, SavedValue, Severity};
use crate::error::{PolledError, Result};
use crate::win::{RegHive, SystemEnv};

const WU_POLICY_SUBKEY: &str = r"SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate";
const EXCLUDE_DRIVERS_VAL: &str = "ExcludeWUDriversInQualityUpdate";

/// Optional reversible tweak excluding third-party device driver packages from Windows Update
/// quality updates (`ExcludeWUDriversInQualityUpdate = 1`) while keeping Windows security updates
/// enabled. Prevents Windows Update from silently overwriting tuned GPU, audio, or NIC drivers.
pub struct WuDriverUpdatesCheck;

impl HealthCheck for WuDriverUpdatesCheck {
    fn id(&self) -> &str {
        "wu_driver_updates"
    }

    fn name(&self) -> &str {
        "Block Windows Update Driver Overwrites"
    }

    fn is_optional_tweak(&self) -> bool {
        true
    }

    fn requires_elevation(&self) -> bool {
        true
    }

    fn elevation_reason(&self) -> Option<&str> {
        Some("Excluding driver packages from Windows Update writes ExcludeWUDriversInQualityUpdate=1 under HKLM\\SOFTWARE\\Policies\\Microsoft\\Windows\\WindowsUpdate (security updates remain enabled; fully reversible via Undo).")
    }

    fn scan(&self, env: &dyn SystemEnv) -> Result<CheckReport> {
        let val = env.reg_get_dword(RegHive::Hklm, WU_POLICY_SUBKEY, EXCLUDE_DRIVERS_VAL)?;
        let excluded = val == Some(1);

        let current_value = match val {
            Some(1) => "Excluded (ExcludeWUDriversInQualityUpdate = 1)".to_string(),
            Some(0) => "Allowed (ExcludeWUDriversInQualityUpdate = 0)".to_string(),
            Some(v) => format!("Custom ({v})"),
            None => "Allowed (Windows default)".to_string(),
        };

        Ok(CheckReport {
            id: self.id().to_string(),
            name: self.name().to_string(),
            current_value,
            recommended_value: "Drivers excluded (1) · OS security updates unchanged".to_string(),
            reason: "Prevents Windows Update from silently overwriting tuned GPU, audio, chipset, or NIC drivers during regular quality updates while keeping Windows security and OS updates enabled. Optional tweak—fully reversible."
                .to_string(),
            severity: if excluded {
                Severity::Ok
            } else {
                Severity::Info
            },
            can_fix: true,
            is_optional_tweak: true,
            requires_elevation: true,
            elevation_reason: self.elevation_reason().map(str::to_string),
            requires_relogin: false,
            requires_reboot: false,
        })
    }

    fn capture_state(&self, env: &dyn SystemEnv) -> Result<SavedValue> {
        let value = env.reg_get_dword(RegHive::Hklm, WU_POLICY_SUBKEY, EXCLUDE_DRIVERS_VAL)?;
        Ok(SavedValue::RegistryDword {
            hive: RegHive::Hklm,
            subkey: WU_POLICY_SUBKEY.to_string(),
            name: EXCLUDE_DRIVERS_VAL.to_string(),
            value,
        })
    }

    fn apply_fix(&self, env: &dyn SystemEnv) -> Result<()> {
        env.reg_set_dword(RegHive::Hklm, WU_POLICY_SUBKEY, EXCLUDE_DRIVERS_VAL, 1)
    }

    fn undo(&self, env: &dyn SystemEnv, saved: &SavedValue) -> Result<()> {
        let SavedValue::RegistryDword {
            hive,
            subkey,
            name,
            value,
        } = saved
        else {
            return Err(PolledError::InvalidSnapshot {
                check_id: self.id().to_string(),
                detail: "Expected SavedValue::RegistryDword".to_string(),
            });
        };
        match value {
            Some(v) => env.reg_set_dword(*hive, subkey, name, *v),
            None => env.reg_delete_value(*hive, subkey, name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::mock::MockEnv;

    #[test]
    fn excludes_windows_update_drivers_and_restores_on_undo() {
        let env = MockEnv::new();
        let check = WuDriverUpdatesCheck;
        assert!(check.is_optional_tweak());
        assert!(check.requires_elevation());
        assert!(!check.requires_reboot());
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Info);

        let saved = check.capture_state(&env).unwrap();
        check.apply_fix(&env).unwrap();
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Ok);
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, WU_POLICY_SUBKEY, EXCLUDE_DRIVERS_VAL)
                .unwrap(),
            Some(1)
        );

        check.undo(&env, &saved).unwrap();
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Info);
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, WU_POLICY_SUBKEY, EXCLUDE_DRIVERS_VAL)
                .unwrap(),
            None
        );
    }
}
