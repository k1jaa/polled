// Polled - Windows input health check & per-game peripheral profiles
// Copyright (C) 2026 k1jaa
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::BTreeSet;

use crate::checks::{CheckReport, HealthCheck, SavedValue, Severity};
use crate::error::{PolledError, Result};
use crate::win::{RegHive, SystemEnv, UsbPowerDeviceKind};

/// Audits and reversibly disables device-level USB power-saving flags on connected HID mice,
/// wireless receivers, and USB Root Hubs (`EnhancedPowerManagementEnabled`,
/// `SelectiveSuspendEnabled`, `AllowIdleIrpInD3`, `WDF\IdleInWorkingState`).
///
/// Only clears existing non-zero flags discovered on active devices (never creates new keys on
/// clean devices). All prior values are saved to `baseline_snapshot.json` before mutating.
pub struct UsbPowerManagementCheck;

impl HealthCheck for UsbPowerManagementCheck {
    fn id(&self) -> &str {
        "usb_power_management"
    }

    fn name(&self) -> &str {
        "USB Mouse & Root Hub Power Saving"
    }

    fn can_fix(&self) -> bool {
        true
    }

    fn requires_elevation(&self) -> bool {
        true
    }

    fn elevation_reason(&self) -> Option<&str> {
        Some("Disabling USB device/hub power saving writes 0 to flagged Device Parameters under HKLM\\SYSTEM\\CurrentControlSet\\Enum\\USB (reboot required; fully reversible via Undo).")
    }

    fn requires_reboot(&self) -> bool {
        true
    }

    fn scan(&self, env: &dyn SystemEnv) -> Result<CheckReport> {
        let devices = env.list_usb_power_devices()?;

        let mice_flagged: Vec<&str> = devices
            .iter()
            .filter(|d| d.kind == UsbPowerDeviceKind::MouseOrDongle && d.power_saving_enabled)
            .map(|d| d.name.as_str())
            .collect();
        let hubs_flagged = devices
            .iter()
            .filter(|d| d.kind == UsbPowerDeviceKind::RootHub && d.power_saving_enabled)
            .count();
        let total_mice = devices
            .iter()
            .filter(|d| d.kind == UsbPowerDeviceKind::MouseOrDongle)
            .count();
        let total_hubs = devices
            .iter()
            .filter(|d| d.kind == UsbPowerDeviceKind::RootHub)
            .count();
        let fixable_any = devices
            .iter()
            .any(|d| d.power_saving_enabled && !d.active_reg_flags.is_empty());

        let (severity, current_value, reason, can_fix_now) = if !mice_flagged.is_empty() {
            (
                Severity::Warn,
                format!(
                    "Power saving enabled on {} ({} USB hub{} also flagged)",
                    mice_flagged.join(", "),
                    hubs_flagged,
                    if hubs_flagged == 1 { "" } else { "s" }
                ),
                "Device-level USB power saving is enabled on a connected mouse/receiver, which can cause wake stutters or wireless micro-disconnects. Fix clears the flagged power-off values on your mouse and USB Root Hubs (reboot required; fully reversible via Undo).",
                fixable_any,
            )
        } else if hubs_flagged > 0 {
            let hub_summary = format!(
                "{hubs_flagged}/{total_hubs} USB Root Hub{} allow power-off",
                if total_hubs == 1 { "" } else { "s" }
            );
            let value = if total_mice > 0 {
                format!(
                    "{total_mice} connected {} clean · {hub_summary}",
                    if total_mice == 1 { "mouse" } else { "mice" }
                )
            } else {
                hub_summary
            };
            (
                Severity::Info,
                value,
                "Your connected mouse has no device-level suspend flag, though Windows still allows powering off one or more USB Root Hubs. You can click Fix to disable Root Hub power-off flags cleanly (reboot required; fully reversible via Undo).",
                fixable_any,
            )
        } else if total_mice == 0 && total_hubs == 0 {
            (
                Severity::Info,
                "No USB mouse or Root Hub power flags found".to_string(),
                "No device-level USB power management entries were detected in the Windows USB registry tree.",
                false,
            )
        } else {
            (
                Severity::Ok,
                format!(
                    "No suspend flags on {total_mice} connected {} and {total_hubs} USB Root Hub{}",
                    if total_mice == 1 { "mouse" } else { "mice" },
                    if total_hubs == 1 { "" } else { "s" }
                ),
                "No explicit device-level USB power-saving flags are active on your connected mice or USB Root Hubs.",
                false,
            )
        };

        Ok(CheckReport {
            id: self.id().to_string(),
            name: self.name().to_string(),
            current_value,
            recommended_value: "Power-off disabled on mouse & active USB hub".to_string(),
            reason: reason.to_string(),
            severity,
            can_fix: can_fix_now,
            is_optional_tweak: false,
            requires_elevation: true,
            elevation_reason: self.elevation_reason().map(str::to_string),
            requires_relogin: false,
            requires_reboot: true,
        })
    }

    fn capture_state(&self, env: &dyn SystemEnv) -> Result<SavedValue> {
        let devices = env.list_usb_power_devices()?;
        let mut unique_targets: BTreeSet<(String, String)> = BTreeSet::new();
        for dev in devices {
            if dev.power_saving_enabled {
                for (subkey, val_name) in dev.active_reg_flags {
                    if !subkey.is_empty() && !val_name.is_empty() {
                        unique_targets.insert((subkey, val_name));
                    }
                }
            }
        }

        let mut entries = Vec::with_capacity(unique_targets.len());
        for (subkey, val_name) in unique_targets {
            let exact = env
                .reg_get_dword(RegHive::Hklm, &subkey, &val_name)?
                .or(Some(1));
            entries.push((subkey, val_name, exact));
        }

        Ok(SavedValue::UsbPowerFlags { entries })
    }

    fn apply_fix(&self, env: &dyn SystemEnv) -> Result<()> {
        let devices = env.list_usb_power_devices()?;
        let mut unique_targets: BTreeSet<(String, String)> = BTreeSet::new();
        for dev in devices {
            if dev.power_saving_enabled {
                for (subkey, val_name) in dev.active_reg_flags {
                    if !subkey.is_empty() && !val_name.is_empty() {
                        unique_targets.insert((subkey, val_name));
                    }
                }
            }
        }

        for (subkey, val_name) in unique_targets {
            env.reg_set_dword(RegHive::Hklm, &subkey, &val_name, 0)?;
        }
        Ok(())
    }

    fn undo(&self, env: &dyn SystemEnv, saved: &SavedValue) -> Result<()> {
        let SavedValue::UsbPowerFlags { entries } = saved else {
            return Err(PolledError::InvalidSnapshot {
                check_id: self.id().to_string(),
                detail: "Expected SavedValue::UsbPowerFlags".to_string(),
            });
        };
        for (subkey, val_name, original) in entries {
            match original {
                Some(v) => env.reg_set_dword(RegHive::Hklm, subkey, val_name, *v)?,
                None => env.reg_delete_value(RegHive::Hklm, subkey, val_name)?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::mock::MockEnv;
    use crate::win::UsbPowerDevice;

    #[test]
    fn distinguishes_clean_hub_info_and_mouse_warn_states() {
        let env = MockEnv::new();
        env.set_usb_power_devices(vec![
            UsbPowerDevice {
                name: "Pulsar X2 CrazyLight (3710:5406)".to_string(),
                kind: UsbPowerDeviceKind::MouseOrDongle,
                power_saving_enabled: false,
                detail: "Power saving disabled".to_string(),
                active_reg_flags: Vec::new(),
            },
            UsbPowerDevice {
                name: "USB Root Hub (USB 3.0)".to_string(),
                kind: UsbPowerDeviceKind::RootHub,
                power_saving_enabled: false,
                detail: "Hub power-off disabled".to_string(),
                active_reg_flags: Vec::new(),
            },
        ]);
        let clean = UsbPowerManagementCheck.scan(&env).unwrap();
        assert_eq!(clean.severity, Severity::Ok);
        assert!(!clean.can_fix);

        let hub_wdf =
            r"SYSTEM\CurrentControlSet\Enum\USB\ROOT_HUB30\4&1111&0&0\Device Parameters\WDF"
                .to_string();
        env.set_usb_power_devices(vec![
            UsbPowerDevice {
                name: "Pulsar X2 CrazyLight (3710:5406)".to_string(),
                kind: UsbPowerDeviceKind::MouseOrDongle,
                power_saving_enabled: false,
                detail: "No flags".to_string(),
                active_reg_flags: Vec::new(),
            },
            UsbPowerDevice {
                name: "USB Root Hub (USB 3.0)".to_string(),
                kind: UsbPowerDeviceKind::RootHub,
                power_saving_enabled: true,
                detail: "Windows allowed to power off hub".to_string(),
                active_reg_flags: vec![(hub_wdf, "IdleInWorkingState".to_string())],
            },
        ]);
        let hub_info = UsbPowerManagementCheck.scan(&env).unwrap();
        assert_eq!(hub_info.severity, Severity::Info);
        assert!(hub_info.can_fix);

        let mouse_dp =
            r"SYSTEM\CurrentControlSet\Enum\USB\VID_3554&PID_F510\6&2222&0&1\Device Parameters"
                .to_string();
        env.set_usb_power_devices(vec![UsbPowerDevice {
            name: "LAMZU 4K Receiver (3554:F510)".to_string(),
            kind: UsbPowerDeviceKind::MouseOrDongle,
            power_saving_enabled: true,
            detail: "EnhancedPowerManagementEnabled=1".to_string(),
            active_reg_flags: vec![(mouse_dp, "EnhancedPowerManagementEnabled".to_string())],
        }]);
        let r = UsbPowerManagementCheck.scan(&env).unwrap();
        assert_eq!(r.severity, Severity::Warn);
        assert!(r.can_fix);
        assert!(r.current_value.contains("LAMZU 4K Receiver"));
    }

    #[test]
    fn fixes_flagged_mouse_and_root_hub_power_saving_and_restores_on_undo() {
        let env = MockEnv::new();
        let mouse_dp =
            r"SYSTEM\CurrentControlSet\Enum\USB\VID_3554&PID_F510\6&2222&0&1\Device Parameters"
                .to_string();
        let hub_wdf =
            r"SYSTEM\CurrentControlSet\Enum\USB\ROOT_HUB30\4&1111&0&0\Device Parameters\WDF"
                .to_string();

        env.reg_set_dword(
            RegHive::Hklm,
            &mouse_dp,
            "EnhancedPowerManagementEnabled",
            1,
        )
        .unwrap();
        env.reg_set_dword(RegHive::Hklm, &mouse_dp, "SelectiveSuspendEnabled", 1)
            .unwrap();
        env.reg_set_dword(RegHive::Hklm, &hub_wdf, "IdleInWorkingState", 1)
            .unwrap();

        env.set_usb_power_devices(vec![
            UsbPowerDevice {
                name: "LAMZU 4K Receiver (3554:F510)".to_string(),
                kind: UsbPowerDeviceKind::MouseOrDongle,
                power_saving_enabled: true,
                detail: "Power saving enabled".to_string(),
                active_reg_flags: vec![
                    (
                        mouse_dp.clone(),
                        "EnhancedPowerManagementEnabled".to_string(),
                    ),
                    (mouse_dp.clone(), "SelectiveSuspendEnabled".to_string()),
                ],
            },
            UsbPowerDevice {
                name: "USB Root Hub (USB 3.0)".to_string(),
                kind: UsbPowerDeviceKind::RootHub,
                power_saving_enabled: true,
                detail: "Windows allowed to power off hub".to_string(),
                active_reg_flags: vec![(hub_wdf.clone(), "IdleInWorkingState".to_string())],
            },
        ]);

        let before = UsbPowerManagementCheck.scan(&env).unwrap();
        assert_eq!(before.severity, Severity::Warn);
        assert!(before.can_fix);
        assert!(before.requires_elevation);
        assert!(before.requires_reboot);

        let saved = UsbPowerManagementCheck.capture_state(&env).unwrap();
        UsbPowerManagementCheck.apply_fix(&env).unwrap();

        let after = UsbPowerManagementCheck.scan(&env).unwrap();
        assert_eq!(after.severity, Severity::Ok);
        assert!(!after.can_fix);
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, &mouse_dp, "EnhancedPowerManagementEnabled")
                .unwrap(),
            Some(0)
        );
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, &mouse_dp, "SelectiveSuspendEnabled")
                .unwrap(),
            Some(0)
        );
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, &hub_wdf, "IdleInWorkingState")
                .unwrap(),
            Some(0)
        );

        UsbPowerManagementCheck.undo(&env, &saved).unwrap();
        let restored = UsbPowerManagementCheck.scan(&env).unwrap();
        assert_eq!(restored.severity, Severity::Warn);
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, &mouse_dp, "EnhancedPowerManagementEnabled")
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, &hub_wdf, "IdleInWorkingState")
                .unwrap(),
            Some(1)
        );
    }
}
