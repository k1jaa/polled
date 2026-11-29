// Polled - Windows input health check & per-game peripheral profiles
// Copyright (C) 2026 k1jaa
// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::checks::{CheckReport, HealthCheck, SavedValue, Severity};
use crate::error::{PolledError, Result};
use crate::win::{RegHive, SystemEnv};

const SYS_PROFILE_KEY: &str =
    r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile";
const NET_THROTTLING: &str = "NetworkThrottlingIndex";
const TARGET_NET_THROTTLING_OFF: u32 = 0xFFFF_FFFF;

/// Optional reversible tweak disabling Windows MMCSS multimedia network packet throttling
/// (`NetworkThrottlingIndex = 0xFFFFFFFF`).
///
/// Managed independently from `mmcss_gaming` so users can toggle network throttling without
/// altering CPU scheduling priority or `SystemResponsiveness`.
pub struct NetworkThrottlingCheck;

impl HealthCheck for NetworkThrottlingCheck {
    fn id(&self) -> &str {
        "network_throttling"
    }

    fn name(&self) -> &str {
        "Disable MMCSS Network Throttling"
    }

    fn is_optional_tweak(&self) -> bool {
        true
    }

    fn requires_elevation(&self) -> bool {
        true
    }

    fn elevation_reason(&self) -> Option<&str> {
        Some("Disabling MMCSS Network Throttling writes NetworkThrottlingIndex=0xFFFFFFFF under HKLM\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Multimedia\\SystemProfile (reboot required; fully reversible via Undo).")
    }

    fn requires_reboot(&self) -> bool {
        true
    }

    fn scan(&self, env: &dyn SystemEnv) -> Result<CheckReport> {
        let val = env.reg_get_dword(RegHive::Hklm, SYS_PROFILE_KEY, NET_THROTTLING)?;
        let disabled = val == Some(TARGET_NET_THROTTLING_OFF);

        let current_value = match val {
            Some(TARGET_NET_THROTTLING_OFF) => {
                "Disabled (0xFFFFFFFF — no packet throttling)".to_string()
            }
            Some(v) => format!("{v} packets/ms (Windows throttles non-multimedia traffic)"),
            None => "Windows default (10 packets/ms)".to_string(),
        };

        Ok(CheckReport {
            id: self.id().to_string(),
            name: self.name().to_string(),
            current_value,
            recommended_value: "Disabled (0xFFFFFFFF)".to_string(),
            reason: "Windows MMCSS throttles non-multimedia network traffic to 10 packets/ms whenever multimedia streams (Discord voice, browser audio, music) are active. Setting NetworkThrottlingIndex = 0xFFFFFFFF removes this cap to reduce network jitter. Optional tweak—reboot required, fully reversible."
                .to_string(),
            severity: if disabled {
                Severity::Ok
            } else {
                Severity::Info
            },
            can_fix: true,
            is_optional_tweak: true,
            requires_elevation: true,
            elevation_reason: self.elevation_reason().map(str::to_string),
            requires_relogin: false,
            requires_reboot: true,
        })
    }

    fn capture_state(&self, env: &dyn SystemEnv) -> Result<SavedValue> {
        let value = env.reg_get_dword(RegHive::Hklm, SYS_PROFILE_KEY, NET_THROTTLING)?;
        Ok(SavedValue::RegistryDword {
            hive: RegHive::Hklm,
            subkey: SYS_PROFILE_KEY.to_string(),
            name: NET_THROTTLING.to_string(),
            value,
        })
    }

    fn apply_fix(&self, env: &dyn SystemEnv) -> Result<()> {
        env.reg_set_dword(
            RegHive::Hklm,
            SYS_PROFILE_KEY,
            NET_THROTTLING,
            TARGET_NET_THROTTLING_OFF,
        )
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
    fn disables_network_throttling_and_restores_original_value() {
        let env = MockEnv::new();
        env.reg_set_dword(RegHive::Hklm, SYS_PROFILE_KEY, NET_THROTTLING, 10)
            .unwrap();

        let check = NetworkThrottlingCheck;
        assert!(check.is_optional_tweak());
        assert!(check.requires_elevation());
        assert!(check.requires_reboot());
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Info);

        let saved = check.capture_state(&env).unwrap();
        check.apply_fix(&env).unwrap();
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Ok);
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, SYS_PROFILE_KEY, NET_THROTTLING)
                .unwrap(),
            Some(TARGET_NET_THROTTLING_OFF)
        );

        check.undo(&env, &saved).unwrap();
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Info);
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, SYS_PROFILE_KEY, NET_THROTTLING)
                .unwrap(),
            Some(10)
        );
    }
}
