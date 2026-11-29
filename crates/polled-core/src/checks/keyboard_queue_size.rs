// Polled - Windows input health check & per-game peripheral profiles
// Copyright (C) 2026 k1jaa
// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::checks::{CheckReport, HealthCheck, SavedValue, Severity};
use crate::error::{PolledError, Result};
use crate::win::{RegHive, SystemEnv};

const KBDCLASS_SUBKEY: &str = r"SYSTEM\CurrentControlSet\Services\kbdclass\Parameters";
const QUEUE_SIZE_VAL: &str = "KeyboardDataQueueSize";
const DEFAULT_QUEUE_SIZE: u32 = 100;

/// Inspects `kbdclass\Parameters\KeyboardDataQueueSize` and flags dangerously small queue sizes
/// (< 50) that can silently drop keypresses or rapid-trigger releases on 4K/8K HE keyboards
/// during brief frame hitches.
pub struct KeyboardDataQueueSizeCheck;

impl HealthCheck for KeyboardDataQueueSizeCheck {
    fn id(&self) -> &str {
        "keyboard_data_queue_size"
    }

    fn name(&self) -> &str {
        "Keyboard Driver Queue Size (kbdclass)"
    }

    fn requires_elevation(&self) -> bool {
        true
    }

    fn elevation_reason(&self) -> Option<&str> {
        Some("Updating KeyboardDataQueueSize writes to HKLM\\SYSTEM\\CurrentControlSet\\Services\\kbdclass\\Parameters (reboot required; fully reversible via Undo).")
    }

    fn requires_reboot(&self) -> bool {
        true
    }

    fn scan(&self, env: &dyn SystemEnv) -> Result<CheckReport> {
        let val = env.reg_get_dword(RegHive::Hklm, KBDCLASS_SUBKEY, QUEUE_SIZE_VAL)?;

        let (severity, current_value) = match val {
            None => (
                Severity::Ok,
                "Windows default (100 packets — safe for 1K–8K Hz)".to_string(),
            ),
            Some(v) if v < 50 => (
                Severity::Warn,
                format!("{v} packets (too small for 4K/8K HE keyboards — risk of dropped keys)"),
            ),
            Some(v) if v > 250 => (
                Severity::Info,
                format!("{v} packets (larger than Windows default 100)"),
            ),
            Some(v) => (Severity::Ok, format!("{v} packets (0x{v:X})")),
        };

        Ok(CheckReport {
            id: self.id().to_string(),
            name: self.name().to_string(),
            current_value,
            recommended_value: "64–100 packets (Windows default 100)".to_string(),
            reason: "The kbdclass ring buffer holds pending HID keyboard packets until Windows drains them. Lowering it below 50 (a common old tweak-pack myth) can drop keypresses or rapid-trigger releases on 4K/8K Hz Hall-Effect keyboards during frame hitches."
                .to_string(),
            severity,
            can_fix: true,
            is_optional_tweak: false,
            requires_elevation: self.requires_elevation(),
            elevation_reason: self.elevation_reason().map(str::to_string),
            requires_relogin: false,
            requires_reboot: true,
        })
    }

    fn capture_state(&self, env: &dyn SystemEnv) -> Result<SavedValue> {
        let value = env.reg_get_dword(RegHive::Hklm, KBDCLASS_SUBKEY, QUEUE_SIZE_VAL)?;
        Ok(SavedValue::RegistryDword {
            hive: RegHive::Hklm,
            subkey: KBDCLASS_SUBKEY.to_string(),
            name: QUEUE_SIZE_VAL.to_string(),
            value,
        })
    }

    fn apply_fix(&self, env: &dyn SystemEnv) -> Result<()> {
        env.reg_set_dword(
            RegHive::Hklm,
            KBDCLASS_SUBKEY,
            QUEUE_SIZE_VAL,
            DEFAULT_QUEUE_SIZE,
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
    fn warns_on_tiny_keyboard_queue_size_restores_to_100_and_undoes() {
        let env = MockEnv::new();
        let check = KeyboardDataQueueSizeCheck;
        assert!(!check.is_optional_tweak());
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Ok);

        env.reg_set_dword(RegHive::Hklm, KBDCLASS_SUBKEY, QUEUE_SIZE_VAL, 20)
            .unwrap();
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Warn);

        let saved = check.capture_state(&env).unwrap();
        check.apply_fix(&env).unwrap();
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Ok);
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, KBDCLASS_SUBKEY, QUEUE_SIZE_VAL)
                .unwrap(),
            Some(100)
        );

        check.undo(&env, &saved).unwrap();
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, KBDCLASS_SUBKEY, QUEUE_SIZE_VAL)
                .unwrap(),
            Some(20)
        );
    }
}
