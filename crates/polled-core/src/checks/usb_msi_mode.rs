// Polled - Windows input health check & per-game peripheral profiles
// Copyright (C) 2026 k1jaa
// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::checks::{CheckReport, HealthCheck, SavedValue, Severity};
use crate::error::{PolledError, Result};
use crate::win::{RegHive, SystemEnv};

const MSI_VALUE_NAME: &str = "MSISupported";

/// Reversible opt-in audit and fixer for PCI xHCI USB 3.x Host Controller Message Signaled
/// Interrupts (MSI) vs legacy line-based IRQ sharing.
///
/// Only modifies xHCI controllers that already expose `MessageSignaledInterruptProperties` with
/// `MSISupported = 0` — never blindly creates MSI keys on unknown hardware. Every modified
/// controller path and prior value is recorded in `baseline_snapshot.json` for full rollback.
pub struct UsbXhciMsiCheck;

impl HealthCheck for UsbXhciMsiCheck {
    fn id(&self) -> &str {
        "usb_xhci_msi"
    }

    fn name(&self) -> &str {
        "USB xHCI Controller MSI Interrupts"
    }

    fn can_fix(&self) -> bool {
        true
    }

    fn is_optional_tweak(&self) -> bool {
        true
    }

    fn requires_elevation(&self) -> bool {
        true
    }

    fn elevation_reason(&self) -> Option<&str> {
        Some("Enabling USB xHCI MSI mode writes MSISupported=1 under HKLM\\SYSTEM\\CurrentControlSet\\Enum\\PCI (reboot required; fully reversible via Undo).")
    }

    fn requires_reboot(&self) -> bool {
        true
    }

    fn scan(&self, env: &dyn SystemEnv) -> Result<CheckReport> {
        let controllers = env.list_usb_controllers()?;
        if controllers.is_empty() {
            return Ok(CheckReport {
                id: self.id().to_string(),
                name: self.name().to_string(),
                current_value: "No PCI USB xHCI controllers found".to_string(),
                recommended_value: "MSI enabled (MSISupported = 1)".to_string(),
                reason:
                    "Could not enumerate PCI USB xHCI controllers from the Windows device tree."
                        .to_string(),
                severity: Severity::Info,
                can_fix: false,
                is_optional_tweak: true,
                requires_elevation: true,
                elevation_reason: self.elevation_reason().map(str::to_string),
                requires_relogin: false,
                requires_reboot: true,
            });
        }

        let total = controllers.len();
        let msi_on = controllers
            .iter()
            .filter(|c| c.msi_supported == Some(true))
            .count();
        let legacy: Vec<&str> = controllers
            .iter()
            .filter(|c| c.msi_supported == Some(false))
            .map(|c| c.name.as_str())
            .collect();
        let fixable_legacy = controllers
            .iter()
            .any(|c| c.msi_supported == Some(false) && !c.msi_reg_path.is_empty());

        let (severity, current_value, reason, can_fix_now) = if !legacy.is_empty() {
            (
                Severity::Warn,
                format!(
                    "{msi_on}/{total} xHCI controllers using MSI · legacy IRQ on: {}",
                    legacy.join(", ")
                ),
                "A USB 3.x xHCI controller has MSI disabled (using legacy line-based IRQ sharing), which can increase USB interrupt latency on high-polling mice. Apply sets MSISupported=1 (reboot required; fully reversible via Undo).",
                fixable_legacy,
            )
        } else if msi_on == total {
            (
                Severity::Ok,
                format!(
                    "MSI enabled on all {total} USB xHCI controller{}",
                    if total == 1 { "" } else { "s" }
                ),
                "All USB 3.x xHCI host controllers use low-latency Message Signaled Interrupts (MSI) instead of shared legacy IRQs.",
                false,
            )
        } else {
            (
                Severity::Info,
                format!("{msi_on}/{total} xHCI controllers explicitly set MSISupported=1"),
                "Windows defaults modern xHCI USB controllers to MSI when supported by firmware/driver (unset entries are left untouched for safety).",
                false,
            )
        };

        Ok(CheckReport {
            id: self.id().to_string(),
            name: self.name().to_string(),
            current_value,
            recommended_value: "MSI enabled on all xHCI controllers".to_string(),
            reason: reason.to_string(),
            severity,
            can_fix: can_fix_now,
            is_optional_tweak: true,
            requires_elevation: true,
            elevation_reason: self.elevation_reason().map(str::to_string),
            requires_relogin: false,
            requires_reboot: true,
        })
    }

    fn capture_state(&self, env: &dyn SystemEnv) -> Result<SavedValue> {
        let controllers = env.list_usb_controllers()?;
        let mut entries = Vec::new();
        for ctrl in controllers {
            if ctrl.msi_supported == Some(false) && !ctrl.msi_reg_path.is_empty() {
                let exact = env
                    .reg_get_dword(RegHive::Hklm, &ctrl.msi_reg_path, MSI_VALUE_NAME)?
                    .or(Some(0));
                entries.push((ctrl.msi_reg_path, exact));
            }
        }
        Ok(SavedValue::PciMsiMode { entries })
    }

    fn apply_fix(&self, env: &dyn SystemEnv) -> Result<()> {
        let controllers = env.list_usb_controllers()?;
        let targets: Vec<_> = controllers
            .into_iter()
            .filter(|c| c.msi_supported == Some(false) && !c.msi_reg_path.is_empty())
            .collect();
        for ctrl in targets {
            env.reg_set_dword(RegHive::Hklm, &ctrl.msi_reg_path, MSI_VALUE_NAME, 1)?;
        }
        Ok(())
    }

    fn undo(&self, env: &dyn SystemEnv, saved: &SavedValue) -> Result<()> {
        let SavedValue::PciMsiMode { entries } = saved else {
            return Err(PolledError::InvalidSnapshot {
                check_id: self.id().to_string(),
                detail: "Expected PciMsiMode saved snapshot value".to_string(),
            });
        };
        for (path, original) in entries {
            match original {
                Some(val) => env.reg_set_dword(RegHive::Hklm, path, MSI_VALUE_NAME, *val)?,
                None => env.reg_delete_value(RegHive::Hklm, path, MSI_VALUE_NAME)?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::mock::MockEnv;
    use crate::win::UsbControllerInfo;

    #[test]
    fn fixes_legacy_xhci_msi_and_restores_original_zero_on_undo() {
        let env = MockEnv::new();
        assert_eq!(UsbXhciMsiCheck.scan(&env).unwrap().severity, Severity::Ok);

        let xhci_path = r"SYSTEM\CurrentControlSet\Enum\PCI\VEN_1022&DEV_149C\0000\Device Parameters\Interrupt Management\MessageSignaledInterruptProperties".to_string();
        env.reg_set_dword(RegHive::Hklm, &xhci_path, MSI_VALUE_NAME, 0)
            .unwrap();
        env.set_usb_controllers(vec![UsbControllerInfo {
            name: "AMD USB 3.10 eXtensible Host Controller".to_string(),
            msi_supported: Some(false),
            msi_reg_path: xhci_path.clone(),
        }]);

        let before = UsbXhciMsiCheck.scan(&env).unwrap();
        assert_eq!(before.severity, Severity::Warn);
        assert!(before.can_fix);
        assert!(before.is_optional_tweak);
        assert!(before.requires_elevation);
        assert!(before.requires_reboot);

        let saved = UsbXhciMsiCheck.capture_state(&env).unwrap();
        UsbXhciMsiCheck.apply_fix(&env).unwrap();

        let after = UsbXhciMsiCheck.scan(&env).unwrap();
        assert_eq!(after.severity, Severity::Ok);
        assert!(!after.can_fix);
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, &xhci_path, MSI_VALUE_NAME)
                .unwrap(),
            Some(1)
        );

        UsbXhciMsiCheck.undo(&env, &saved).unwrap();
        let restored = UsbXhciMsiCheck.scan(&env).unwrap();
        assert_eq!(restored.severity, Severity::Warn);
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, &xhci_path, MSI_VALUE_NAME)
                .unwrap(),
            Some(0)
        );
    }

    #[test]
    fn reports_info_and_non_fixable_when_xhci_msi_unset() {
        let env = MockEnv::new();
        env.set_usb_controllers(vec![UsbControllerInfo {
            name: "Intel USB 3.20 eXtensible Host Controller".to_string(),
            msi_supported: None,
            msi_reg_path: String::new(),
        }]);
        let report = UsbXhciMsiCheck.scan(&env).unwrap();
        assert_eq!(report.severity, Severity::Info);
        assert!(!report.can_fix);
    }
}
