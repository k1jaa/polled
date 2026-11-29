// Polled - Windows input health check & per-game peripheral profiles
// Copyright (C) 2026 k1jaa
// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::checks::{CheckReport, HealthCheck, SavedValue, Severity};
use crate::error::{PolledError, Result};
use crate::win::{RegHive, SystemEnv};

const BG_APPS_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications";
const GLOBAL_USER_DISABLED: &str = "GlobalUserDisabled";

/// Optional reversible tweak disabling background execution of Microsoft Store / UWP apps
/// (`HKCU\...\BackgroundAccessApplications\GlobalUserDisabled = 1`).
///
/// Reduces unprompted background CPU/DPC wakeups from Store helpers, Widgets, Mail, and Photos
/// without affecting Win32 desktop apps (Discord, Steam, anti-cheats). No admin or reboot needed.
pub struct BackgroundAppsCheck;

impl HealthCheck for BackgroundAppsCheck {
    fn id(&self) -> &str {
        "background_apps"
    }

    fn name(&self) -> &str {
        "Disable Background UWP Apps"
    }

    fn is_optional_tweak(&self) -> bool {
        true
    }

    fn scan(&self, env: &dyn SystemEnv) -> Result<CheckReport> {
        let val = env.reg_get_dword(RegHive::Hkcu, BG_APPS_SUBKEY, GLOBAL_USER_DISABLED)?;
        let disabled = val == Some(1);

        let current_value = match val {
            Some(1) => "Disabled (GlobalUserDisabled = 1)".to_string(),
            Some(0) => "Allowed (GlobalUserDisabled = 0)".to_string(),
            Some(v) => format!("Custom ({v})"),
            None => "Allowed (Windows default)".to_string(),
        };

        Ok(CheckReport {
            id: self.id().to_string(),
            name: self.name().to_string(),
            current_value,
            recommended_value: "Disabled (GlobalUserDisabled = 1)".to_string(),
            reason: "Stops Microsoft Store / UWP apps (Widgets, Store helpers, Photos, Mail) from waking up in the background during games and causing CPU/DPC micro-spikes. Does not affect Win32 apps like Discord, Steam, or anti-cheats. Optional tweak—no admin required, fully reversible."
                .to_string(),
            severity: if disabled {
                Severity::Ok
            } else {
                Severity::Info
            },
            can_fix: true,
            is_optional_tweak: true,
            requires_elevation: false,
            elevation_reason: None,
            requires_relogin: false,
            requires_reboot: false,
        })
    }

    fn capture_state(&self, env: &dyn SystemEnv) -> Result<SavedValue> {
        let value = env.reg_get_dword(RegHive::Hkcu, BG_APPS_SUBKEY, GLOBAL_USER_DISABLED)?;
        Ok(SavedValue::RegistryDword {
            hive: RegHive::Hkcu,
            subkey: BG_APPS_SUBKEY.to_string(),
            name: GLOBAL_USER_DISABLED.to_string(),
            value,
        })
    }

    fn apply_fix(&self, env: &dyn SystemEnv) -> Result<()> {
        env.reg_set_dword(RegHive::Hkcu, BG_APPS_SUBKEY, GLOBAL_USER_DISABLED, 1)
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
    fn disables_background_uwp_apps_and_restores_original_state() {
        let env = MockEnv::new();
        let check = BackgroundAppsCheck;
        assert!(check.is_optional_tweak());
        assert!(!check.requires_elevation());

        let before = check.scan(&env).unwrap();
        assert_eq!(before.severity, Severity::Info);

        let saved = check.capture_state(&env).unwrap();
        check.apply_fix(&env).unwrap();
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Ok);
        assert_eq!(
            env.reg_get_dword(RegHive::Hkcu, BG_APPS_SUBKEY, GLOBAL_USER_DISABLED)
                .unwrap(),
            Some(1)
        );

        check.undo(&env, &saved).unwrap();
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Info);
        assert_eq!(
            env.reg_get_dword(RegHive::Hkcu, BG_APPS_SUBKEY, GLOBAL_USER_DISABLED)
                .unwrap(),
            None
        );
    }
}
